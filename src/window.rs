//! Shared evaluation for resident and disk-backed windows.
use super::*;
use std::ops::Range;

/// Evaluated inputs for one row of a window calculation.
pub(crate) struct WindowInput {
    pub partition: Vec<Value>,
    pub order: Vec<Value>,
    pub args: Vec<Value>,
    /// False when a FILTER clause excluded this row from aggregate frames.
    pub included: bool,
}

struct WindowAcc {
    name: String,
    count: i64,
    sum: Value,
    real_sum: f64,
    best: Option<Value>,
}
impl WindowAcc {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            count: 0,
            sum: Value::Integer(0),
            real_sum: 0.0,
            best: None,
        }
    }
    fn add(&mut self, input: &WindowInput, star: bool) -> Result<()> {
        if !input.included {
            return Ok(());
        }
        if star {
            self.count = self
                .count
                .checked_add(1)
                .ok_or_else(|| Error::new("COUNT overflow"))?;
            return Ok(());
        }
        let value = &input.args[0];
        if value.is_null() {
            return Ok(());
        }
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| Error::new("COUNT overflow"))?;
        match self.name.as_str() {
            "sum" => self.sum = add_values(&self.sum, value)?,
            "avg" => {
                self.real_sum += value
                    .as_f64()
                    .ok_or_else(|| Error::new("avg() requires numeric values"))?
            }
            "min" if self.best.as_ref().is_none_or(|best| value < best) => {
                self.best = Some(value.clone());
            }
            "max" if self.best.as_ref().is_none_or(|best| value > best) => {
                self.best = Some(value.clone());
            }
            _ => {}
        }
        Ok(())
    }
    fn finish(&self) -> Value {
        match self.name.as_str() {
            "count" => Value::Integer(self.count),
            "sum" if self.count > 0 => self.sum.clone(),
            "avg" if self.count > 0 => Value::Real(self.real_sum / self.count as f64),
            "min" | "max" => self.best.clone().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }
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
        let args = if matches!(window.args.as_slice(), [Expr::Star]) {
            Vec::new()
        } else {
            window.args.iter().map(eval).collect::<Result<_>>()?
        };
        let included = match window.filter.as_deref() {
            Some(filter) => sql_truthy(&eval(filter)?)?,
            None => true,
        };
        Ok(Self {
            partition,
            order,
            args,
            included,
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
    fn input(&self, pos: usize) -> &WindowInput {
        &self.inputs[self.rows[pos]]
    }

    // Map an offset to the first included position (start) or one past the
    // last (end). Keep the integer path exact above the f64 mantissa limit.
    fn range_bound(&self, peers: &Range<usize>, offset: i64, end: bool) -> usize {
        let current = &self.input(peers.start).order[0];
        let delta = if self.descending { -offset } else { offset };
        let threshold = match current {
            Value::Integer(n) => match n.checked_add(delta) {
                Some(n) => Value::Integer(n),
                None => Value::Real(*n as f64 + delta as f64),
            },
            Value::Real(n) => Value::Real(*n + delta as f64),
            _ => return if end { peers.end } else { peers.start },
        };
        self.rows.partition_point(|&index| {
            let cmp = self.inputs[index].order[0].cmp(&threshold);
            let cmp = if self.descending { cmp.reverse() } else { cmp };
            cmp.is_lt() || (end && cmp.is_eq())
        })
    }
    fn boundary(&self, frame: &WindowFrame, group: usize, pos: usize, end: bool) -> usize {
        let offset = match if end { frame.end } else { frame.start } {
            WindowFrameBound::UnboundedPreceding => return 0,
            WindowFrameBound::UnboundedFollowing => return self.rows.len(),
            WindowFrameBound::Preceding(n) => -n,
            WindowFrameBound::Following(n) => n,
            WindowFrameBound::CurrentRow => 0,
        };
        let bound = |position: usize, n: usize| {
            (position as i128 + offset as i128 + i128::from(end)).clamp(0, n as i128) as usize
        };
        match frame.units {
            WindowFrameUnits::Rows => bound(pos, self.rows.len()),
            WindowFrameUnits::Groups => self
                .groups
                .get(bound(group, self.groups.len()))
                .map_or(self.rows.len(), |r| r.start),
            WindowFrameUnits::Range => {
                let peers = &self.groups[group];
                if offset == 0 {
                    if end {
                        peers.end
                    } else {
                        peers.start
                    }
                } else {
                    self.range_bound(peers, offset, end)
                }
            }
        }
    }
    /// A frame after EXCLUDE consists of at most three disjoint runs. This
    /// makes even a large nth_value offset independent of the frame width.
    fn frame(&self, frame: Option<&WindowFrame>, group: usize, pos: usize) -> [Range<usize>; 3] {
        let peers = &self.groups[group];
        let Some(frame) = frame else {
            return [0..peers.end, 0..0, 0..0];
        };
        let start = self.boundary(frame, group, pos, false);
        let end = self.boundary(frame, group, pos, true).max(start);
        let (exclude, keep) = match frame.exclude {
            WindowFrameExclude::NoOthers => return [start..end, 0..0, 0..0],
            WindowFrameExclude::CurrentRow => (pos..pos + 1, false),
            WindowFrameExclude::Group => (peers.clone(), false),
            WindowFrameExclude::Ties => (peers.clone(), true),
        };
        let middle = if keep && (start..end).contains(&pos) {
            pos..pos + 1
        } else {
            0..0
        };
        [
            start..exclude.start.clamp(start, end),
            middle,
            exclude.end.clamp(start, end)..end,
        ]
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
fn offset_value(part: &Partition<'_>, pos: usize, lead: bool) -> Value {
    let args = &part.input(pos).args;
    let offset = match args.get(1) {
        Some(value) => integer_arg(value),
        None => Some(1),
    };
    let target = offset.and_then(|n| {
        usize::try_from(pos as i128 + if lead { n as i128 } else { -(n as i128) }).ok()
    });
    if let Some(&index) = target.and_then(|p| part.rows.get(p)) {
        part.inputs[index].args[0].clone()
    } else {
        args.get(2).cloned().unwrap_or(Value::Null)
    }
}
fn frame_value(
    part: &Partition<'_>,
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
            let n = integer_arg(&part.input(pos).args[1])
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
    Ok(found.map_or(Value::Null, |index| part.input(index).args[0].clone()))
}
/// Produce one result per input in original row order. Each partition is
/// sorted stably, then ranking and frame evaluation share its peer boundaries.
pub(crate) fn window_column(
    window: &WindowExpr,
    inputs: &[WindowInput],
    b: &Bindings<'_>,
) -> Result<Vec<Value>> {
    let name = window.name.to_ascii_lowercase();
    let star = matches!(window.args.as_slice(), [Expr::Star]);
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
        let n = indices.len();
        let buckets = if name == "ntile" {
            bucket_count(&part.input(0).args[0], n)?
        } else {
            1
        };
        let mut cumulative = WindowAcc::new(&name);
        let mut through = 0;
        for (group, peers) in part.groups.iter().enumerate() {
            for pos in peers.clone() {
                b.step(1)?;
                out[indices[pos]] = match name.as_str() {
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
                    "lag" | "lead" => offset_value(&part, pos, name == "lead"),
                    "first_value" | "last_value" | "nth_value" => frame_value(
                        &part,
                        &name,
                        part.frame(window.frame.as_ref(), group, pos),
                        pos,
                    )?,
                    "count" | "sum" | "avg" | "min" | "max" => {
                        let frame = part.frame(window.frame.as_ref(), group, pos);
                        // Extend a prefix only once across all peers and all
                        // explicit unbounded-preceding frames without holes.
                        if frame[0].start == 0
                            && frame[0].end >= through
                            && frame[1].is_empty()
                            && frame[2].is_empty()
                        {
                            while through < frame[0].end {
                                b.step(1)?;
                                cumulative.add(part.input(through), star)?;
                                through += 1;
                            }
                            cumulative.finish()
                        } else {
                            let mut acc = WindowAcc::new(&name);
                            for j in frame.into_iter().flatten() {
                                b.step(1)?;
                                acc.add(part.input(j), star)?;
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
            }
        }
    }
    Ok(out)
}
