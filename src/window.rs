//! Shared evaluation for resident and disk-backed windows.
use super::*;
use std::borrow::Borrow;
use std::ops::Range;

/// Evaluated inputs for one row of a window calculation.
pub(crate) struct WindowInput {
    pub partition: Vec<Value>,
    pub order: Vec<Value>,
    pub args: Vec<Value>,
    /// False when a FILTER clause excluded this row from aggregate frames.
    pub included: bool,
    pub collation: Collation,
}

/// Check a window frame once at plan time, before any row is read.
pub(crate) fn validate_window_frame(window: &WindowExpr) -> Result<()> {
    let Some(frame) = &window.frame else {
        return Ok(());
    };
    let has_offset = matches!(
        frame.start,
        WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
    ) || matches!(
        frame.end,
        WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
    );
    if frame.units == WindowFrameUnits::Range && has_offset && window.order_by.len() != 1 {
        return Err(Error::new(
            "RANGE window frame with an offset requires exactly one ORDER BY term",
        ));
    }
    let rank = |bound: &WindowFrameBound| match bound {
        WindowFrameBound::UnboundedPreceding => 0u8,
        WindowFrameBound::Preceding(_) => 1,
        WindowFrameBound::CurrentRow => 2,
        WindowFrameBound::Following(_) => 3,
        WindowFrameBound::UnboundedFollowing => 4,
    };
    let ordered = match (&frame.start, &frame.end) {
        (WindowFrameBound::Preceding(a), WindowFrameBound::Preceding(b)) => a >= b,
        (WindowFrameBound::Following(a), WindowFrameBound::Following(b)) => a <= b,
        (WindowFrameBound::CurrentRow, WindowFrameBound::CurrentRow) => true,
        (start, end) => rank(start) < rank(end),
    };
    if !ordered
        || matches!(frame.start, WindowFrameBound::UnboundedFollowing)
        || matches!(frame.end, WindowFrameBound::UnboundedPreceding)
    {
        return Err(Error::new(
            "window frame start must not come after frame end",
        ));
    }
    Ok(())
}

impl WindowInput {
    pub(crate) fn evaluate(
        window: &WindowExpr,
        scope: &Scope,
        bindings: &Bindings<'_>,
    ) -> Result<Self> {
        let eval = |expr: &Expr| eval_expr_bound(expr, scope, None, bindings);
        let normalized = |expr: &Expr| Ok(expression_collation(expr, scope).normalize(eval(expr)?));
        let partition = window
            .partition_by
            .iter()
            .map(normalized)
            .collect::<Result<_>>()?;
        let order = window
            .order_by
            .iter()
            .map(|order| normalized(&order.expr))
            .collect::<Result<_>>()?;
        let included = filter_passes(window.filter.as_deref(), scope, bindings)?;
        let args = if !included || matches!(window.args.as_slice(), [Expr::Star]) {
            Vec::new()
        } else {
            window.args.iter().map(eval).collect::<Result<_>>()?
        };
        let collation = window
            .args
            .first()
            .map(|expr| expression_collation(expr, scope))
            .unwrap_or_default();
        Ok(Self {
            partition,
            order,
            args,
            included,
            collation,
        })
    }
}

/// Sorted partition offsets. A peer group is computed once, even for GROUPS
/// frames and large runs of equal ORDER BY values.
struct Partition<'a> {
    rows: &'a [usize],
    inputs: &'a [WindowInput],
    groups: Vec<Range<usize>>,
    descending: bool,
}
impl<'a> Partition<'a> {
    fn new(rows: &'a [usize], inputs: &'a [WindowInput], window: &WindowExpr) -> Self {
        let mut groups = Vec::new();
        let mut first = 0;
        for pos in 1..rows.len() {
            if inputs[rows[pos]].order != inputs[rows[first]].order {
                groups.push(first..pos);
                first = pos;
            }
        }
        groups.push(first..rows.len());
        Self {
            rows,
            inputs,
            groups,
            descending: window.order_by.first().is_some_and(|o| o.desc),
        }
    }
}

impl WindowPartition for Partition<'_> {
    fn len(&self) -> usize {
        self.rows.len()
    }
    fn groups(&self) -> usize {
        self.groups.len()
    }
    fn group_start(&self, group: usize) -> Result<usize> {
        Ok(self.groups.get(group).map_or(self.rows.len(), |r| r.start))
    }
    fn descending(&self) -> bool {
        self.descending
    }
    fn input(&self, pos: usize) -> Result<impl Borrow<WindowInput> + '_> {
        Ok(&self.inputs[self.rows[pos]])
    }
}

/// A sorted partition may borrow rows or read them from a scratch file. Only
/// peer boundaries and the argument records requested by the frame are needed.
pub(crate) trait WindowPartition {
    fn len(&self) -> usize;
    fn groups(&self) -> usize;
    /// The sentinel at groups() is the end of the partition.
    fn group_start(&self, group: usize) -> Result<usize>;
    fn descending(&self) -> bool;
    fn input(&self, pos: usize) -> Result<impl Borrow<WindowInput> + '_>;

    fn range_bound(&self, peers: &Range<usize>, offset: i64, end: bool) -> Result<usize> {
        let input = self.input(peers.start)?;
        let current = &input.borrow().order[0];
        let delta = if self.descending() { -offset } else { offset };
        let threshold = match current {
            Value::Integer(n) => match n.checked_add(delta) {
                Some(n) => Value::Integer(n),
                None => Value::Real(*n as f64 + delta as f64),
            },
            Value::Real(n) => Value::Real(*n + delta as f64),
            _ => return Ok(if end { peers.end } else { peers.start }),
        };
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let cmp = self.input(mid)?.borrow().order[0].cmp(&threshold);
            let cmp = if self.descending() {
                cmp.reverse()
            } else {
                cmp
            };
            if cmp.is_lt() || (end && cmp.is_eq()) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
    fn boundary(
        &self,
        frame: &WindowFrame,
        group: usize,
        peers: &Range<usize>,
        pos: usize,
        end: bool,
    ) -> Result<usize> {
        let offset = match if end { frame.end } else { frame.start } {
            WindowFrameBound::UnboundedPreceding => return Ok(0),
            WindowFrameBound::UnboundedFollowing => return Ok(self.len()),
            WindowFrameBound::Preceding(n) => -n,
            WindowFrameBound::Following(n) => n,
            WindowFrameBound::CurrentRow => 0,
        };
        let bound = |position: usize, n: usize| {
            (position as i128 + offset as i128 + i128::from(end)).clamp(0, n as i128) as usize
        };
        match frame.units {
            WindowFrameUnits::Rows => Ok(bound(pos, self.len())),
            WindowFrameUnits::Groups => self.group_start(bound(group, self.groups())),
            WindowFrameUnits::Range if offset == 0 => Ok(if end { peers.end } else { peers.start }),
            WindowFrameUnits::Range => self.range_bound(peers, offset, end),
        }
    }
    /// EXCLUDE produces at most three disjoint runs. A large nth_value
    /// offset therefore takes no additional visits to the frame's rows.
    fn frame(
        &self,
        frame: Option<&WindowFrame>,
        group: usize,
        peers: &Range<usize>,
        pos: usize,
    ) -> Result<[Range<usize>; 3]> {
        let Some(frame) = frame else {
            return Ok([0..peers.end, 0..0, 0..0]);
        };
        let start = self.boundary(frame, group, peers, pos, false)?;
        let end = self.boundary(frame, group, peers, pos, true)?.max(start);
        let (exclude, keep) = match frame.exclude {
            WindowFrameExclude::NoOthers => return Ok([start..end, 0..0, 0..0]),
            WindowFrameExclude::CurrentRow => (pos..pos + 1, false),
            WindowFrameExclude::Group => (peers.clone(), false),
            WindowFrameExclude::Ties => (peers.clone(), true),
        };
        let middle = if keep && (start..end).contains(&pos) {
            pos..pos + 1
        } else {
            0..0
        };
        Ok([
            start..exclude.start.clamp(start, end),
            middle,
            exclude.end.clamp(start, end)..end,
        ])
    }
}

fn integer_arg(value: &Value) -> Option<i64> {
    if let Value::Text(text) = value {
        let s = text.trim();
        return s
            .parse()
            .ok()
            .or_else(|| Value::Real(s.parse().ok()?).as_i64());
    }
    value.as_i64()
}
fn bucket_count(value: &Value, n: usize) -> Result<usize> {
    let count = match value {
        Value::Real(v) => Some(*v as i64),
        Value::Text(s) => s.trim().parse::<f64>().ok().map(|v| v as i64),
        _ => value.as_i64(),
    }
    .filter(|&k| k > 0)
    .ok_or_else(|| Error::new("argument of ntile must be a positive integer"))?;
    Ok((count as u64).min(n as u64) as usize)
}
fn bucket(pos: usize, n: usize, k: usize) -> Value {
    let width = n / k;
    let larger = n % k;
    let boundary = (width + 1) * larger;
    let ordinal = if pos < boundary {
        pos / (width + 1)
    } else {
        larger + (pos - boundary) / width
    };
    Value::Integer(ordinal as i64 + 1)
}
fn offset_value(part: &impl WindowPartition, pos: usize, lead: bool) -> Result<Value> {
    let input = part.input(pos)?;
    let args = &input.borrow().args;
    let offset = match args.get(1) {
        Some(value) => integer_arg(value),
        None => Some(1),
    };
    let target = offset.and_then(|n| {
        usize::try_from(pos as i128 + if lead { n as i128 } else { -(n as i128) }).ok()
    });
    if let Some(index) = target.filter(|&p| p < part.len()) {
        Ok(part.input(index)?.borrow().args[0].clone())
    } else {
        Ok(args.get(2).cloned().unwrap_or(Value::Null))
    }
}
fn frame_value(
    part: &impl WindowPartition,
    name: &str,
    frame: [Range<usize>; 3],
    pos: usize,
) -> Result<Value> {
    let found = if name == "last_value" {
        frame
            .into_iter()
            .rev()
            .find(|r| !r.is_empty())
            .map(|r| r.end - 1)
    } else {
        let mut offset = if name == "nth_value" {
            let n = integer_arg(&part.input(pos)?.borrow().args[1])
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    Error::new("second argument to nth_value must be a positive integer")
                })?;
            (n - 1) as u64
        } else {
            0
        };
        frame.into_iter().find_map(|r| {
            if offset < r.len() as u64 {
                Some(r.start + offset as usize)
            } else {
                offset -= r.len() as u64;
                None
            }
        })
    };
    match found {
        Some(index) => Ok(part.input(index)?.borrow().args[0].clone()),
        None => Ok(Value::Null),
    }
}
/// Produce one result per input in original row order. Each partition is
/// sorted stably, then ranking and frame evaluation share its peer boundaries.
pub(crate) fn window_column(
    window: &WindowExpr,
    inputs: &[WindowInput],
    b: &Bindings<'_>,
) -> Result<Vec<Value>> {
    let mut bytes = 0;
    let mut out = vec![Value::Null; inputs.len()];
    let mut partitions: BTreeMap<&[Value], Vec<usize>> = BTreeMap::new();
    for (index, input) in inputs.iter().enumerate() {
        partitions.entry(&input.partition).or_default().push(index);
    }
    for mut indices in partitions.into_values() {
        b.step(indices.len() as u64)?;
        if !window.order_by.is_empty() {
            indices.sort_by(|&a, &b| {
                for (key, order) in window.order_by.iter().enumerate() {
                    let cmp = inputs[a].order[key].cmp(&inputs[b].order[key]);
                    if !cmp.is_eq() {
                        return if order.desc { cmp.reverse() } else { cmp };
                    }
                }
                Ordering::Equal
            });
        }
        let part = Partition::new(&indices, inputs, window);
        evaluate_partition(window, &part, b, &mut bytes, |pos, value| {
            out[indices[pos]] = value;
            Ok(())
        })?;
    }
    Ok(out)
}

pub(crate) fn evaluate_partition(
    window: &WindowExpr,
    part: &impl WindowPartition,
    b: &Bindings<'_>,
    bytes: &mut usize,
    mut emit: impl FnMut(usize, Value) -> Result<()>,
) -> Result<()> {
    let name = window.name.to_ascii_lowercase();
    let aggregate = is_aggregate_call(&name, window.args.len());
    let n = part.len();
    let buckets = if name == "ntile" {
        bucket_count(&part.input(0)?.borrow().args[0], n)?
    } else {
        1
    };
    let mut cumulative = aggregate
        .then(|| Aggregate::new(&name, &window.args, b))
        .transpose()?;
    let mut through = 0;
    for group in 0..part.groups() {
        let peers = part.group_start(group)?..part.group_start(group + 1)?;
        for pos in peers.clone() {
            b.step(1)?;
            let value = match name.as_str() {
                "row_number" => Value::Integer(pos as i64 + 1),
                "rank" => Value::Integer(peers.start as i64 + 1),
                "dense_rank" => Value::Integer(group as i64 + 1),
                "percent_rank" => Value::Real(if n == 1 {
                    0.
                } else {
                    peers.start as f64 / (n - 1) as f64
                }),
                "cume_dist" => Value::Real(peers.end as f64 / n as f64),
                "ntile" => bucket(pos, n, buckets),
                "lag" | "lead" => offset_value(part, pos, name == "lead")?,
                "first_value" | "last_value" | "nth_value" => frame_value(
                    part,
                    &name,
                    part.frame(window.frame.as_ref(), group, &peers, pos)?,
                    pos,
                )?,
                _ if aggregate => {
                    let cumulative = cumulative.as_mut().unwrap();
                    let frame = part.frame(window.frame.as_ref(), group, &peers, pos)?;
                    // Extend a prefix only once across all peers and all
                    // explicit unbounded-preceding frames without holes.
                    if frame[0].start == 0
                        && frame[0].end >= through
                        && frame[1].is_empty()
                        && frame[2].is_empty()
                    {
                        while through < frame[0].end {
                            b.step(1)?;
                            let row = part.input(through)?;
                            let input = row.borrow();
                            if input.included {
                                cumulative.add(&input.args, input.collation, b)?;
                            }
                            through += 1;
                        }
                        cumulative.value()
                    } else {
                        let mut acc = Aggregate::new(&name, &window.args, b)?;
                        for j in frame.into_iter().flatten() {
                            b.step(1)?;
                            let row = part.input(j)?;
                            let input = row.borrow();
                            if input.included {
                                acc.add(&input.args, input.collation, b)?;
                            }
                        }
                        acc.finish()
                    }
                }
                _ => {
                    return Err(Error::new(format!(
                        "unknown window function: {}",
                        window.name
                    )))
                }
            };
            b.execution_limits()
                .charge_bytes(bytes, value.payload_bytes(), "window result")?;
            emit(pos, value)?;
        }
    }
    Ok(())
}
