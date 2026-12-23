//! One accumulator per aggregate call. Memory, spill-backed groups and
//! window frames share the exact same NULL, collation and byte-limit rules.
use super::*;
use std::borrow::{Borrow, Cow};

pub(crate) enum Aggregate<'a> {
    Count(i64),
    Sum(Option<Value>),
    Real { sum: f64, count: u64, average: bool },
    Extremum { best: Option<Value>, max: bool },
    Concat(Option<String>),
    Json(crate::json::JsonGroup<'a>),
}

fn text(value: &Value) -> Result<Cow<'_, str>> {
    Ok(match value {
        Value::Text(s) => Cow::Borrowed(s),
        Value::Blob(bytes) => Cow::Borrowed(
            std::str::from_utf8(bytes)
                .map_err(|_| Error::new("invalid UTF-8 in string aggregate"))?,
        ),
        _ => Cow::Owned(value.to_text()),
    })
}

impl<'a> Aggregate<'a> {
    pub(crate) fn new(name: &str, args: &'a [Expr], b: &Bindings<'_>) -> Result<Self> {
        Ok(match name {
            "count" => Self::Count(0),
            "sum" => Self::Sum(None),
            "avg" | "total" => Self::Real {
                sum: 0.,
                count: 0,
                average: name == "avg",
            },
            "min" | "max" => Self::Extremum {
                best: None,
                max: name == "max",
            },
            "group_concat" | "string_agg" => Self::Concat(None),
            name if crate::json::is_group(name) => {
                Self::Json(crate::json::JsonGroup::new(name, args, b)?)
            }
            _ => return Err(Error::new("unknown aggregate")),
        })
    }
    pub(crate) fn add(
        &mut self,
        args: &[Value],
        collation: Collation,
        b: &Bindings<'_>,
    ) -> Result<()> {
        if let Self::Json(group) = self {
            return group.add(args, b);
        }
        if args.first().is_some_and(Value::is_null) {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n = n
                    .checked_add(1)
                    .ok_or_else(|| Error::new("COUNT overflow"))?
            }
            Self::Sum(sum) => {
                *sum = Some(add_values(
                    sum.as_ref().unwrap_or(&Value::Integer(0)),
                    &args[0],
                )?)
            }
            Self::Real {
                sum,
                count,
                average,
            } => {
                *sum += args[0].as_f64().ok_or_else(|| {
                    Error::new(if *average {
                        "avg() requires numeric values"
                    } else {
                        "total() requires numeric values"
                    })
                })?;
                *count += 1;
            }
            Self::Extremum { best, max } => {
                if best.as_ref().is_none_or(|old| {
                    let cmp = collation.compare(&args[0], old);
                    if *max {
                        cmp.is_gt()
                    } else {
                        cmp.is_lt()
                    }
                }) {
                    *best = Some(args[0].clone());
                }
            }
            Self::Concat(out) => {
                let sep = if out.is_none() {
                    Cow::Borrowed("")
                } else if let Some(separator) = args.get(1) {
                    text(separator)?
                } else {
                    Cow::Borrowed(",")
                };
                let value = text(&args[0])?;
                let out = out.get_or_insert_default();
                let mut used = out.len();
                b.execution_limits().charge_bytes(
                    &mut used,
                    sep.len().saturating_add(value.len()),
                    "string aggregate",
                )?;
                out.push_str(&sep);
                out.push_str(&value);
            }
            Self::Json(_) => unreachable!(),
        }
        Ok(())
    }
    pub(crate) fn value(&self) -> Value {
        match self {
            Self::Count(n) => Value::Integer(*n),
            Self::Sum(sum) | Self::Extremum { best: sum, .. } => sum.clone().unwrap_or(Value::Null),
            Self::Real {
                sum,
                count,
                average: true,
            } if *count > 0 => Value::Real(*sum / *count as f64),
            Self::Real { average: true, .. } => Value::Null,
            Self::Real { sum, .. } => Value::Real(*sum),
            Self::Concat(out) => out.clone().map_or(Value::Null, Value::Text),
            Self::Json(group) => group.value(),
        }
    }
    pub(crate) fn finish(self) -> Value {
        match self {
            Self::Concat(out) => out.map_or(Value::Null, Value::Text),
            Self::Json(group) => group.finish(),
            _ => self.value(),
        }
    }
}

pub(crate) fn filter_passes(
    filter: Option<&Expr>,
    scope: &Scope,
    b: &Bindings<'_>,
) -> Result<bool> {
    match filter {
        Some(expr) => sql_truthy(&eval_expr_bound(expr, scope, None, b)?),
        None => Ok(true),
    }
}

/// Disk DISTINCT uses the spill sorter instead of this resident set. The
/// ordinary disk path feeds each row directly and keeps no value relation.
pub(crate) fn accumulate<S: Borrow<Scope>>(
    name: &str,
    args: &[Expr],
    distinct: bool,
    filter: Option<&Expr>,
    rows: impl Iterator<Item = Result<S>>,
    b: &Bindings<'_>,
) -> Result<Value> {
    let mut acc = Aggregate::new(name, args, b)?;
    let mut seen = HashSet::new();
    let mut bytes = 0;
    let star = matches!(args, [Expr::Star]);
    let mut collation = None;
    for row in rows {
        let row = row?;
        let scope = row.borrow();
        if !filter_passes(filter, scope, b)? {
            continue;
        }
        if star {
            acc.add(&[], Collation::Binary, b)?;
            continue;
        }
        let value = eval_expr_bound(&args[0], scope, None, b)?;
        let collation = *collation.get_or_insert_with(|| expression_collation(&args[0], scope));
        if distinct {
            if value.is_null() && !crate::json::is_group(name) {
                continue;
            }
            let key = collation.normalize(value.clone());
            if seen.contains(&key) {
                continue;
            }
            let limits = b.execution_limits();
            limits.check_rows(seen.len().saturating_add(1), "aggregate DISTINCT")?;
            limits.charge_bytes(&mut bytes, key.payload_bytes(), "aggregate DISTINCT")?;
            seen.insert(key);
        }
        if let Some(arg) = args.get(1) {
            acc.add(
                &[value, eval_expr_bound(arg, scope, None, b)?],
                collation,
                b,
            )?;
        } else {
            acc.add(&[value], collation, b)?;
        }
    }
    Ok(acc.finish())
}
