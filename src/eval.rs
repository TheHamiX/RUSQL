//! Expression evaluation, scalar functions and aggregates.

use crate::params::Bindings;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use crate::ast::{
    BinaryOp, Collation, Expr, UnaryOp, WindowExpr, WindowFrame, WindowFrameBound,
    WindowFrameExclude, WindowFrameUnits,
};
use crate::error::{Error, Result};
use crate::value::Value;

/// A flat namespace for one joined row: (table, column, value). Names are
/// shared between the scopes of one source, so materialising a scope for every
/// scanned row copies references instead of reallocating names per cell.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub entries: Vec<(Rc<str>, Rc<str>, Value, Collation)>,
}

/// Effective direct column collation for an expression, when it is a column.
pub(crate) fn direct_column_collation(expr: &Expr, scope: &Scope) -> Option<Collation> {
    match expr {
        Expr::Column { table, name } => scope.column_collation(table.as_deref(), name),
        Expr::Cast { expr, .. } => direct_column_collation(expr, scope),
        _ => None,
    }
}

/// Collation for an expression used in ORDER BY, GROUP BY or index keys.
pub(crate) fn expression_collation(expr: &Expr, scope: &Scope) -> Collation {
    if let Some(c) = crate::collation::explicit_collation(expr) {
        return c;
    }
    direct_column_collation(expr, scope).unwrap_or(Collation::Binary)
}

fn comparison_collation(left: &Expr, right: &Expr, scope: &Scope) -> Collation {
    crate::collation::comparison_collation(left, right, &|expr| {
        direct_column_collation(expr, scope)
    })
}

pub(crate) fn table_label_matches(label: &str, wanted: &str) -> bool {
    if label.eq_ignore_ascii_case(wanted) {
        return true;
    }
    if let Some((schema, table)) = wanted.split_once('.') {
        if (schema.eq_ignore_ascii_case("temp") || schema.eq_ignore_ascii_case("main"))
            && label.eq_ignore_ascii_case(table)
        {
            return true;
        }
    }
    if let Some((schema, table)) = label.split_once('.') {
        if (schema.eq_ignore_ascii_case("temp") || schema.eq_ignore_ascii_case("main"))
            && table.eq_ignore_ascii_case(wanted)
        {
            return true;
        }
    }
    false
}

impl Scope {
    pub fn get(&self, table: Option<&str>, column: &str) -> Result<Value> {
        let mut found: Option<&Value> = None;
        for (label, name, value, _) in &self.entries {
            if name.eq_ignore_ascii_case(column)
                && table.is_none_or(|wanted| table_label_matches(label, wanted))
                && (table.is_some() || !label.eq_ignore_ascii_case("excluded"))
            {
                if found.is_some() && table.is_none() {
                    return Err(Error::new(format!("ambiguous column: {column}")));
                }
                found = Some(value);
            }
        }
        if found.is_none() && table.is_none() {
            for (label, name, value, _) in &self.entries {
                if label.eq_ignore_ascii_case("excluded") && name.eq_ignore_ascii_case(column) {
                    found = Some(value);
                    break;
                }
            }
        }
        if let Some(value) = found {
            return Ok(value.clone());
        }
        let full = match table {
            Some(t) => format!("{t}.{column}"),
            None => column.to_string(),
        };
        Err(Error::new(format!("no such column: {full}")))
    }
    pub(crate) fn column_collation(&self, table: Option<&str>, column: &str) -> Option<Collation> {
        for (label, name, _, collation) in &self.entries {
            if name.eq_ignore_ascii_case(column)
                && table.is_none_or(|wanted| table_label_matches(label, wanted))
                && (table.is_some() || !label.eq_ignore_ascii_case("excluded"))
            {
                return Some(*collation);
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Real(f64),
}

impl Num {
    fn f(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Real(f) => f,
        }
    }
}

fn to_num(v: &Value) -> Option<Num> {
    match v {
        Value::Integer(i) => Some(Num::Int(*i)),
        Value::Real(f) => Some(Num::Real(*f)),
        Value::Boolean(b) => Some(Num::Int(if *b { 1 } else { 0 })),
        _ => None,
    }
}

/// Low-level truthiness. NULL and BLOB fall back to false.
/// SQL evaluation uses `sql_truthy` to reject binary boolean operands.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Boolean(b) => *b,
        Value::Integer(i) => *i != 0,
        Value::Real(f) => *f != 0.0,
        Value::Text(s) => !s.is_empty(),
        Value::Blob(_) => false,
    }
}

pub(crate) fn sql_truthy(value: &Value) -> Result<bool> {
    if matches!(value, Value::Blob(_)) {
        Err(Error::new("BLOB cannot be used in a boolean context"))
    } else {
        Ok(truthy(value))
    }
}

pub(crate) fn sql_not(value: Value) -> Result<Value> {
    let truth = sql_truthy(&value)?;
    Ok(if value.is_null() {
        Value::Null
    } else {
        Value::Boolean(!truth)
    })
}

fn sql_and(left: &Value, right: &Value) -> Result<Value> {
    let l = sql_truthy(left)?;
    let r = sql_truthy(right)?;
    Ok(if (!left.is_null() && !l) || (!right.is_null() && !r) {
        Value::Boolean(false)
    } else if left.is_null() || right.is_null() {
        Value::Null
    } else {
        Value::Boolean(true)
    })
}

fn sql_or(left: &Value, right: &Value) -> Result<Value> {
    let l = sql_truthy(left)?;
    let r = sql_truthy(right)?;
    Ok(if l || r {
        Value::Boolean(true)
    } else if left.is_null() || right.is_null() {
        Value::Null
    } else {
        Value::Boolean(false)
    })
}

pub fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "count" | "sum" | "avg" | "min" | "max"
    )
}

/// `min(a, b, ...)` and `max(a, b, ...)` with two or more arguments are scalar
/// functions; the one-argument forms are aggregates like in SQLite.
pub(crate) fn is_aggregate_call(name: &str, arity: usize) -> bool {
    let lower = name.to_ascii_lowercase();
    is_aggregate_name(&lower) && !(matches!(lower.as_str(), "min" | "max") && arity > 1)
}

/// Validate function syntax without evaluating any argument. The binder calls
/// this even for empty inputs or expressions skipped by lazy evaluation.
pub(crate) fn validate_function(
    name: &str,
    arity: usize,
    distinct: bool,
    star: bool,
    filtered: bool,
) -> Result<()> {
    let lower = name.to_ascii_lowercase();
    let aggregate = is_aggregate_call(&lower, arity);
    if filtered && !aggregate {
        return Err(Error::new(
            "FILTER clause may only be used with aggregate functions",
        ));
    }
    if distinct && !aggregate {
        return Err(Error::new("DISTINCT is only valid in aggregate functions"));
    }
    if star && (lower != "count" || arity != 1 || distinct) {
        return Err(Error::new("'*' is only valid in COUNT(*)"));
    }
    let valid_arity = match lower.as_str() {
        "count" | "sum" | "avg" | "typeof" | "lower" | "upper" | "length" | "char_length"
        | "len" | "abs" | "floor" | "ceil" | "ceiling" | "sqrt" | "hex" | "quote" | "unicode"
        | "sign" | "ln" | "exp" | "log2" | "log10" | "likely" | "unlikely" => arity == 1,
        "min" | "max" => arity >= 1,
        "ifnull" | "nullif" | "power" | "pow" | "mod" | "instr" | "like" | "glob"
        | "likelihood" => arity == 2,
        "replace" => arity == 3,
        "iif" | "if" => arity == 3,
        "substr" | "substring" => arity == 2 || arity == 3,
        "round" => arity == 1 || arity == 2,
        "trim" | "ltrim" | "rtrim" => arity == 1 || arity == 2,
        "log" => arity == 1 || arity == 2,
        "unhex" => arity == 1 || arity == 2,
        "coalesce" => arity >= 1,
        "char" | "concat" => true,
        "concat_ws" => arity >= 2,
        "printf" | "format" => arity >= 1,
        "date" | "time" | "datetime" | "julianday" | "unixepoch" => true,
        "strftime" => arity >= 1,
        "timediff" => arity == 2,
        "json" | "jsonb" | "json_error_position" | "json_quote" => arity == 1,
        "json_array" | "jsonb_array" => true,
        "json_object" | "jsonb_object" => arity.is_multiple_of(2),
        "json_array_length" => arity == 1 || arity == 2,
        "json_extract" | "jsonb_extract" => arity >= 2,
        "json_insert" | "jsonb_insert" | "json_replace" | "jsonb_replace" | "json_set"
        | "jsonb_set" | "json_array_insert" | "jsonb_array_insert" => {
            arity >= 1 && !arity.is_multiple_of(2)
        }
        "json_patch" | "jsonb_patch" => arity == 2,
        "json_pretty" => arity == 1 || arity == 2,
        "json_remove" | "jsonb_remove" => arity >= 1,
        "json_type" => arity == 1 || arity == 2,
        "json_valid" => arity == 1 || arity == 2,
        _ => return Err(Error::new(format!("unknown function: {name}"))),
    };
    if valid_arity {
        Ok(())
    } else {
        Err(Error::new(format!(
            "invalid argument count for {lower}(): {arity}"
        )))
    }
}

pub fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function {
            name, args, filter, ..
        } => {
            is_aggregate_call(name, args.len())
                || args.iter().any(contains_aggregate)
                || filter.as_deref().is_some_and(contains_aggregate)
        }
        Expr::Unary { expr, .. } => contains_aggregate(expr),
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::IsNull { expr, .. } => contains_aggregate(expr),
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
            contains_aggregate(expr) || contains_aggregate(pattern)
        }
        Expr::Is { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || branches
                    .iter()
                    .any(|(a, b)| contains_aggregate(a) || contains_aggregate(b))
                || else_expr.as_deref().is_some_and(contains_aggregate)
        }
        Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => contains_aggregate(expr),
        Expr::InSubquery { expr, .. } => contains_aggregate(expr),
        _ => false,
    }
}

/// Validate window function syntax without evaluating any argument.
pub(crate) fn validate_window_function(
    name: &str,
    arity: usize,
    distinct: bool,
    star: bool,
) -> Result<()> {
    let lower = name.to_ascii_lowercase();
    if distinct {
        return Err(Error::new("DISTINCT is not supported in window functions"));
    }
    let valid = match lower.as_str() {
        "row_number" | "rank" | "dense_rank" => arity == 0 && !star,
        "count" => arity == 1,
        "sum" | "avg" | "min" | "max" => arity == 1 && !star,
        _ => {
            return Err(Error::new(format!(
                "unknown or unsupported window function: {name}"
            )))
        }
    };
    if valid {
        Ok(())
    } else {
        Err(Error::new(format!(
            "invalid argument count for window function {lower}()"
        )))
    }
}

/// Whether an expression contains a window function anywhere inside it.
pub(crate) fn contains_window(expr: &Expr) -> bool {
    if matches!(expr, Expr::Window(_)) {
        return true;
    }
    crate::validate::children(expr)
        .into_iter()
        .any(contains_window)
}

/// Replace each window call with a lookup column `__rusql_window.wN` and
/// collect the calls in slot order.
pub(crate) fn extract_windows(expr: &Expr, windows: &mut Vec<WindowExpr>) -> Expr {
    fn walk(expr: &Expr, windows: &mut Vec<WindowExpr>) -> Expr {
        if let Expr::Window(window) = expr {
            let slot = windows.len();
            windows.push(window.as_ref().clone());
            return Expr::Column {
                table: Some("__rusql_window".into()),
                name: format!("w{slot}"),
            };
        }
        match expr {
            Expr::Unary { op, expr } => Expr::Unary {
                op: *op,
                expr: Box::new(walk(expr, windows)),
            },
            Expr::Binary { left, op, right } => Expr::Binary {
                left: Box::new(walk(left, windows)),
                op: *op,
                right: Box::new(walk(right, windows)),
            },
            Expr::IsNull { expr, negated } => Expr::IsNull {
                expr: Box::new(walk(expr, windows)),
                negated: *negated,
            },
            Expr::Cast { expr, to } => Expr::Cast {
                expr: Box::new(walk(expr, windows)),
                to: *to,
            },
            Expr::Collate { expr, collation } => Expr::Collate {
                expr: Box::new(walk(expr, windows)),
                collation: *collation,
            },
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => Expr::Between {
                expr: Box::new(walk(expr, windows)),
                low: Box::new(walk(low, windows)),
                high: Box::new(walk(high, windows)),
                negated: *negated,
            },
            Expr::InList {
                expr,
                list,
                negated,
            } => Expr::InList {
                expr: Box::new(walk(expr, windows)),
                list: list.iter().map(|e| walk(e, windows)).collect(),
                negated: *negated,
            },
            Expr::Like {
                expr,
                pattern,
                negated,
            } => Expr::Like {
                expr: Box::new(walk(expr, windows)),
                pattern: Box::new(walk(pattern, windows)),
                negated: *negated,
            },
            Expr::Glob {
                expr,
                pattern,
                negated,
            } => Expr::Glob {
                expr: Box::new(walk(expr, windows)),
                pattern: Box::new(walk(pattern, windows)),
                negated: *negated,
            },
            Expr::Is {
                left,
                right,
                negated,
            } => Expr::Is {
                left: Box::new(walk(left, windows)),
                right: Box::new(walk(right, windows)),
                negated: *negated,
            },
            Expr::Case {
                operand,
                branches,
                else_expr,
            } => Expr::Case {
                operand: operand.as_ref().map(|e| Box::new(walk(e, windows))),
                branches: branches
                    .iter()
                    .map(|(a, b)| (walk(a, windows), walk(b, windows)))
                    .collect(),
                else_expr: else_expr.as_ref().map(|e| Box::new(walk(e, windows))),
            },
            Expr::Function {
                name,
                args,
                distinct,
                filter,
            } => Expr::Function {
                name: name.clone(),
                args: args.iter().map(|a| walk(a, windows)).collect(),
                distinct: *distinct,
                filter: filter.as_ref().map(|f| Box::new(walk(f, windows))),
            },
            other => other.clone(),
        }
    }
    walk(expr, windows)
}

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

/// Compare one ORDER BY value with a RANGE offset bound. NULL values are peers
/// with NULL only. DESC order negates the numeric axis so both directions use
/// the same threshold check.
fn range_offset_ok(
    cand: &Value,
    cur: &Value,
    k: i64,
    desc: bool,
    preceding: bool,
    is_start: bool,
) -> Result<bool> {
    if cur.is_null() {
        return Ok(cand.is_null());
    }
    if cand.is_null() {
        return Ok(false);
    }
    let value = cand
        .as_f64()
        .ok_or_else(|| Error::new("RANGE window frame offset requires numeric ORDER BY values"))?;
    let current = cur
        .as_f64()
        .ok_or_else(|| Error::new("RANGE window frame offset requires numeric ORDER BY values"))?;
    let k = k as f64;
    let cand = if desc { -value } else { value };
    let current = if desc { -current } else { current };
    let threshold = if preceding { current - k } else { current + k };
    Ok(if is_start {
        cand >= threshold
    } else {
        cand <= threshold
    })
}

/// Peer group ranges (inclusive, positions in `indices`) for a sorted partition.
fn peer_ranges(indices: &[usize], inputs: &[WindowInput]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < indices.len() {
        let mut end = start;
        while end + 1 < indices.len()
            && inputs[indices[end + 1]].order == inputs[indices[start]].order
        {
            end += 1;
        }
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

/// Whether EXCLUDE removes the row at `indices[other]` from the frame of the
/// row at `indices[position]`. Peers are defined by all ORDER BY values.
fn frame_excluded(
    frame: &WindowFrame,
    indices: &[usize],
    position: usize,
    other: usize,
    inputs: &[WindowInput],
) -> bool {
    match frame.exclude {
        WindowFrameExclude::NoOthers => false,
        WindowFrameExclude::CurrentRow => other == position,
        WindowFrameExclude::Group | WindowFrameExclude::Ties => {
            let current = &inputs[indices[position]].order;
            let peer = inputs[indices[other]].order == *current;
            if frame.exclude == WindowFrameExclude::Group {
                peer
            } else {
                peer && other != position
            }
        }
    }
}

/// Frame positions (inclusive) within one sorted partition for the row at
/// `position`, or `None` when the frame is empty.
fn frame_range(
    window: &WindowExpr,
    frame: &WindowFrame,
    indices: &[usize],
    position: usize,
    inputs: &[WindowInput],
) -> Result<Option<(usize, usize)>> {
    let n = indices.len() as i128;
    let p = position as i128;
    match frame.units {
        WindowFrameUnits::Rows => {
            let start = match frame.start {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::Preceding(k) => p - k as i128,
                WindowFrameBound::CurrentRow => p,
                WindowFrameBound::Following(k) => p + k as i128,
                WindowFrameBound::UnboundedFollowing => n,
            };
            let end = match frame.end {
                WindowFrameBound::UnboundedFollowing => n - 1,
                WindowFrameBound::Following(k) => p + k as i128,
                WindowFrameBound::CurrentRow => p,
                WindowFrameBound::Preceding(k) => p - k as i128,
                WindowFrameBound::UnboundedPreceding => -1,
            };
            let start = start.max(0);
            let end = end.min(n - 1);
            if start > end || end < 0 || start >= n {
                Ok(None)
            } else {
                Ok(Some((start as usize, end as usize)))
            }
        }
        WindowFrameUnits::Range => {
            if inputs[indices[position]].order.is_empty() {
                // Without ORDER BY every row is a peer, so all bounds collapse
                // to the whole partition.
                return Ok(Some((0, indices.len() - 1)));
            }
            let cur_key = &inputs[indices[position]].order;
            let mut peer_start = position;
            while peer_start > 0 && inputs[indices[peer_start - 1]].order == *cur_key {
                peer_start -= 1;
            }
            let mut peer_end = position;
            while peer_end + 1 < indices.len() && inputs[indices[peer_end + 1]].order == *cur_key {
                peer_end += 1;
            }
            let desc = window.order_by.first().is_some_and(|order| order.desc);
            let cur_value = &cur_key[0];
            let mut start = None;
            for j in 0..indices.len() {
                let ok = match frame.start {
                    WindowFrameBound::UnboundedPreceding => true,
                    WindowFrameBound::UnboundedFollowing => false,
                    WindowFrameBound::CurrentRow => j >= peer_start,
                    WindowFrameBound::Preceding(k) => range_offset_ok(
                        &inputs[indices[j]].order[0],
                        cur_value,
                        k,
                        desc,
                        true,
                        true,
                    )?,
                    WindowFrameBound::Following(k) => range_offset_ok(
                        &inputs[indices[j]].order[0],
                        cur_value,
                        k,
                        desc,
                        false,
                        true,
                    )?,
                };
                if ok {
                    start = Some(j);
                    break;
                }
            }
            let mut end = None;
            for j in (0..indices.len()).rev() {
                let ok = match frame.end {
                    WindowFrameBound::UnboundedFollowing => true,
                    WindowFrameBound::UnboundedPreceding => false,
                    WindowFrameBound::CurrentRow => j <= peer_end,
                    WindowFrameBound::Preceding(k) => range_offset_ok(
                        &inputs[indices[j]].order[0],
                        cur_value,
                        k,
                        desc,
                        true,
                        false,
                    )?,
                    WindowFrameBound::Following(k) => range_offset_ok(
                        &inputs[indices[j]].order[0],
                        cur_value,
                        k,
                        desc,
                        false,
                        false,
                    )?,
                };
                if ok {
                    end = Some(j);
                    break;
                }
            }
            match (start, end) {
                (Some(start), Some(end)) if start <= end => Ok(Some((start, end))),
                _ => Ok(None),
            }
        }
        WindowFrameUnits::Groups => {
            let peers = peer_ranges(indices, inputs);
            let group = peers
                .iter()
                .position(|&(start, end)| position >= start && position <= end)
                .unwrap_or(0) as i128;
            let total = peers.len() as i128;
            let start = match frame.start {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::Preceding(k) => group - k as i128,
                WindowFrameBound::CurrentRow => group,
                WindowFrameBound::Following(k) => group + k as i128,
                WindowFrameBound::UnboundedFollowing => total,
            };
            let end = match frame.end {
                WindowFrameBound::UnboundedFollowing => total - 1,
                WindowFrameBound::Following(k) => group + k as i128,
                WindowFrameBound::CurrentRow => group,
                WindowFrameBound::Preceding(k) => group - k as i128,
                WindowFrameBound::UnboundedPreceding => -1,
            };
            let start = start.max(0);
            let end = end.min(total - 1);
            if start > end || end < 0 || start >= total {
                Ok(None)
            } else {
                let first = peers[start as usize].0;
                let last = peers[end as usize].1;
                Ok(Some((first, last)))
            }
        }
    }
}

/// Compute one window function for every input row. Ranking functions number
/// rows within each partition; aggregate windows use the explicit frame when
/// present, otherwise the whole partition (no ORDER BY) or a running RANGE
/// frame that includes peers.
pub(crate) fn window_column(window: &WindowExpr, inputs: &[WindowInput]) -> Result<Vec<Value>> {
    let name = window.name.to_ascii_lowercase();
    let star = matches!(window.args.as_slice(), [Expr::Star]);
    let mut out = vec![Value::Null; inputs.len()];
    let mut groups: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (index, input) in inputs.iter().enumerate() {
        groups
            .entry(input.partition.clone())
            .or_default()
            .push(index);
    }
    for (_, mut indices) in groups {
        if !window.order_by.is_empty() {
            indices.sort_by(|&a, &b| {
                for (key, order) in window.order_by.iter().enumerate() {
                    let cmp = inputs[a].order[key].cmp(&inputs[b].order[key]);
                    if cmp != Ordering::Equal {
                        return if order.desc { cmp.reverse() } else { cmp };
                    }
                }
                Ordering::Equal
            });
        }
        match name.as_str() {
            "row_number" => {
                for (position, &index) in indices.iter().enumerate() {
                    out[index] = Value::Integer((position + 1) as i64);
                }
            }
            "rank" | "dense_rank" => {
                let mut rank = 1i64;
                let mut dense = 1i64;
                let mut previous: Option<&[Value]> = None;
                for (position, &index) in indices.iter().enumerate() {
                    let order = inputs[index].order.as_slice();
                    if previous != Some(order) {
                        rank = position as i64 + 1;
                        if previous.is_some() {
                            dense += 1;
                        }
                        previous = Some(order);
                    }
                    out[index] = Value::Integer(if name == "rank" { rank } else { dense });
                }
            }
            "count" | "sum" | "avg" | "min" | "max" => {
                if let Some(frame) = &window.frame {
                    for position in 0..indices.len() {
                        let mut acc = WindowAcc::new(&name);
                        if let Some((start, end)) =
                            frame_range(window, frame, &indices, position, inputs)?
                        {
                            for j in start..=end {
                                if !frame_excluded(frame, &indices, position, j, inputs) {
                                    acc.add(&inputs[indices[j]], star)?;
                                }
                            }
                        }
                        out[indices[position]] = acc.finish();
                    }
                    continue;
                }
                let mut acc = WindowAcc::new(&name);
                if window.order_by.is_empty() {
                    for &index in &indices {
                        acc.add(&inputs[index], star)?;
                    }
                    let value = acc.finish();
                    for &index in &indices {
                        out[index] = value.clone();
                    }
                } else {
                    let mut start = 0;
                    while start < indices.len() {
                        let key = inputs[indices[start]].order.clone();
                        let mut end = start;
                        while end < indices.len() && inputs[indices[end]].order == key {
                            end += 1;
                        }
                        for &index in &indices[start..end] {
                            acc.add(&inputs[index], star)?;
                        }
                        let value = acc.finish();
                        for &index in &indices[start..end] {
                            out[index] = value.clone();
                        }
                        start = end;
                    }
                }
            }
            _ => {
                return Err(Error::new(format!(
                    "unknown window function: {}",
                    window.name
                )))
            }
        }
    }
    Ok(out)
}

pub(crate) fn eval_const_int_bound(expr: &Expr, bindings: &Bindings<'_>) -> Result<usize> {
    let v = eval_expr_bound(expr, &Scope::default(), None, bindings)?;
    match v {
        Value::Integer(i) if i >= 0 => usize::try_from(i)
            .map_err(|_| Error::new("LIMIT/OFFSET is too large for this platform")),
        _ => Err(Error::new("LIMIT/OFFSET must be a non-negative integer")),
    }
}

pub(crate) fn eval_expr_bound(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    bindings.step(1)?;
    match expr {
        Expr::Parameter(p) => Ok(bindings.get(p.slot)?.clone()),
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column { table, name } => {
            crate::query::column(scope, table.as_deref(), name, bindings)
        }
        Expr::Collate { expr, .. } => eval_expr_bound(expr, scope, group, bindings),
        Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => {
            crate::query::eval_subquery(expr, scope, group, bindings)
        }
        Expr::Star => Err(Error::new("'*' is not allowed here")),
        Expr::Unary { op, expr } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            match op {
                UnaryOp::Neg => negate(&v),
                UnaryOp::Not => sql_not(v),
                UnaryOp::BitNot => bit_not(&v),
            }
        }
        Expr::Binary { left, op, right } => {
            let l = eval_expr_bound(left, scope, group, bindings)?;
            // A decisive left operand avoids evaluating a potentially invalid
            // or expensive right operand. UNKNOWN still needs the right side.
            if *op == BinaryOp::And && !l.is_null() && !sql_truthy(&l)? {
                return Ok(Value::Boolean(false));
            }
            if *op == BinaryOp::Or && sql_truthy(&l)? {
                return Ok(Value::Boolean(true));
            }
            let r = eval_expr_bound(right, scope, group, bindings)?;
            if *op == BinaryOp::Concat && !l.is_null() && !r.is_null() {
                reject_blobs([&l, &r])?;
                check_text_bytes(bindings, l.to_text().len().checked_add(r.to_text().len()))?;
            }
            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
            ) {
                eval_comparison(op, &l, &r, comparison_collation(left, right, scope))
            } else {
                eval_binary(op, &l, &r)
            }
        }
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => eval_function(
            name,
            args,
            *distinct,
            filter.as_deref(),
            scope,
            group,
            bindings,
        ),
        Expr::Window(_) => Err(Error::new("window function is not allowed here")),
        Expr::IsNull { expr, negated } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            Ok(Value::Boolean(v.is_null() != *negated))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            let lo = eval_expr_bound(low, scope, group, bindings)?;
            let hi = eval_expr_bound(high, scope, group, bindings)?;
            let lower = eval_comparison(
                &BinaryOp::GtEq,
                &v,
                &lo,
                comparison_collation(expr, low, scope),
            )?;
            let upper = eval_comparison(
                &BinaryOp::LtEq,
                &v,
                &hi,
                comparison_collation(expr, high, scope),
            )?;
            let inside = sql_and(&lower, &upper)?;
            if *negated {
                sql_not(inside)
            } else {
                Ok(inside)
            }
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            if list.is_empty() {
                return Ok(Value::Boolean(*negated));
            }
            if v.is_null() {
                return Ok(Value::Null);
            }
            let mut unknown = false;
            for item in list {
                let iv = eval_expr_bound(item, scope, group, bindings)?;
                if iv.is_null() {
                    unknown = true;
                } else if eval_comparison(
                    &BinaryOp::Eq,
                    &v,
                    &iv,
                    comparison_collation(expr, item, scope),
                )? == Value::Boolean(true)
                {
                    return Ok(Value::Boolean(!*negated));
                }
            }
            Ok(if unknown {
                Value::Null
            } else {
                Value::Boolean(*negated)
            })
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            let p = eval_expr_bound(pattern, scope, group, bindings)?;
            if v.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            reject_blobs([&v, &p])?;
            let matched = like_match(&v.to_text(), &p.to_text(), bindings)?;
            Ok(Value::Boolean(if *negated { !matched } else { matched }))
        }
        Expr::Glob {
            expr,
            pattern,
            negated,
        } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            let p = eval_expr_bound(pattern, scope, group, bindings)?;
            if v.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            reject_blobs([&v, &p])?;
            let matched = glob_match(&v.to_text(), &p.to_text(), bindings)?;
            Ok(Value::Boolean(if *negated { !matched } else { matched }))
        }
        Expr::Is {
            left,
            right,
            negated,
        } => {
            let l = eval_expr_bound(left, scope, group, bindings)?;
            let r = eval_expr_bound(right, scope, group, bindings)?;
            let equal = match (l.is_null(), r.is_null()) {
                (true, true) => true,
                (true, false) | (false, true) => false,
                _ => comparison_collation(left, right, scope).compare(&l, &r) == Ordering::Equal,
            };
            Ok(Value::Boolean(equal != *negated))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => eval_case(
            operand.as_deref(),
            branches,
            else_expr.as_deref(),
            scope,
            group,
            bindings,
        ),
        Expr::Cast { expr, to } => {
            let v = eval_expr_bound(expr, scope, group, bindings)?;
            v.cast_to(*to)
        }
    }
}

fn eval_case(
    operand: Option<&Expr>,
    branches: &[(Expr, Expr)],
    else_expr: Option<&Expr>,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    if let Some(op_expr) = operand {
        let op = eval_expr_bound(op_expr, scope, group, bindings)?;
        for (when, then) in branches {
            let wv = eval_expr_bound(when, scope, group, bindings)?;
            if !op.is_null()
                && !wv.is_null()
                && eval_comparison(
                    &BinaryOp::Eq,
                    &op,
                    &wv,
                    comparison_collation(op_expr, when, scope),
                )? == Value::Boolean(true)
            {
                return eval_expr_bound(then, scope, group, bindings);
            }
        }
    } else {
        for (when, then) in branches {
            let wv = eval_expr_bound(when, scope, group, bindings)?;
            if sql_truthy(&wv)? {
                return eval_expr_bound(then, scope, group, bindings);
            }
        }
    }
    match else_expr {
        Some(e) => eval_expr_bound(e, scope, group, bindings),
        None => Ok(Value::Null),
    }
}

pub(crate) fn negate(v: &Value) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Integer(i) => i
            .checked_neg()
            .map(Value::Integer)
            .ok_or_else(|| Error::new("integer overflow")),
        Value::Real(f) => Ok(Value::Real(-f)),
        Value::Boolean(b) => Ok(Value::Integer(if *b { -1 } else { 0 })),
        Value::Text(_) => Err(Error::new("cannot negate TEXT")),
        Value::Blob(_) => Err(Error::new("cannot negate BLOB")),
    }
}

pub(crate) fn add_values(a: &Value, b: &Value) -> Result<Value> {
    match (to_num(a), to_num(b)) {
        (Some(Num::Int(x)), Some(Num::Int(y))) => x
            .checked_add(y)
            .map(Value::Integer)
            .ok_or_else(|| Error::new("integer overflow")),
        (Some(x), Some(y)) => Ok(Value::Real(x.f() + y.f())),
        _ => Err(Error::new("cannot sum a non-numeric value")),
    }
}

fn zero_divisor_message(op: &BinaryOp) -> Error {
    Error::new(if *op == BinaryOp::Div {
        "division by zero"
    } else {
        "modulo by zero"
    })
}

fn eval_arith(op: &BinaryOp, a: &Value, b: &Value) -> Result<Value> {
    let (na, nb) = match (to_num(a), to_num(b)) {
        (Some(x), Some(y)) => (x, y),
        _ => {
            return Err(Error::new(format!(
                "cannot apply arithmetic to {} and {}",
                a.type_name(),
                b.type_name()
            )))
        }
    };

    if let (Num::Int(x), Num::Int(y)) = (na, nb) {
        if y == 0 && matches!(op, BinaryOp::Div | BinaryOp::Mod) {
            return Err(zero_divisor_message(op));
        }
        let result = match op {
            BinaryOp::Add => x.checked_add(y),
            BinaryOp::Sub => x.checked_sub(y),
            BinaryOp::Mul => x.checked_mul(y),
            BinaryOp::Div => x.checked_div(y),
            BinaryOp::Mod => x.checked_rem(y),
            _ => unreachable!(),
        };
        return result
            .map(Value::Integer)
            .ok_or_else(|| Error::new("integer overflow"));
    }

    let (x, y) = (na.f(), nb.f());
    let value = match op {
        BinaryOp::Add => x + y,
        BinaryOp::Sub => x - y,
        BinaryOp::Mul => x * y,
        BinaryOp::Div | BinaryOp::Mod => {
            if y == 0.0 {
                return Err(zero_divisor_message(op));
            }
            if *op == BinaryOp::Div {
                x / y
            } else {
                x % y
            }
        }
        _ => unreachable!(),
    };
    Ok(Value::Real(value))
}

/// Evaluate a comparison under the resolved collation.
pub(crate) fn eval_comparison(
    op: &BinaryOp,
    l: &Value,
    r: &Value,
    collation: Collation,
) -> Result<Value> {
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    let ord = collation.compare(l, r);
    let b = match op {
        BinaryOp::Eq => ord == Ordering::Equal,
        BinaryOp::Neq => ord != Ordering::Equal,
        BinaryOp::Lt => ord == Ordering::Less,
        BinaryOp::LtEq => ord != Ordering::Greater,
        BinaryOp::Gt => ord == Ordering::Greater,
        BinaryOp::GtEq => ord != Ordering::Less,
        _ => false,
    };
    Ok(Value::Boolean(b))
}

pub(crate) fn eval_binary(op: &BinaryOp, l: &Value, r: &Value) -> Result<Value> {
    match op {
        BinaryOp::And => sql_and(l, r),
        BinaryOp::Or => sql_or(l, r),
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => eval_comparison(op, l, r, Collation::Binary),
        BinaryOp::Concat => {
            if l.is_null() || r.is_null() {
                Ok(Value::Null)
            } else {
                reject_blobs([l, r])?;
                Ok(Value::Text(format!("{}{}", l.to_text(), r.to_text())))
            }
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            eval_arith(op, l, r)
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::Shl | BinaryOp::Shr => {
            let (Some(a), Some(b)) = (bit_int(l)?, bit_int(r)?) else {
                return Ok(Value::Null);
            };
            Ok(Value::Integer(match op {
                BinaryOp::BitAnd => a & b,
                BinaryOp::BitOr => a | b,
                BinaryOp::Shl => shift(a, b, true),
                BinaryOp::Shr => shift(a, b, false),
                _ => unreachable!(),
            }))
        }
    }
}

fn bit_int(value: &Value) -> Result<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Integer(i) => Ok(Some(*i)),
        Value::Boolean(b) => Ok(Some(i64::from(*b))),
        Value::Real(f) => {
            if !f.is_finite() || *f < i64::MIN as f64 || *f >= -(i64::MIN as f64) {
                Err(Error::new("REAL is outside the INTEGER range"))
            } else {
                Ok(Some(f.trunc() as i64))
            }
        }
        other => Err(Error::new(format!(
            "cannot apply a bitwise operator to {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn bit_not(value: &Value) -> Result<Value> {
    match bit_int(value)? {
        None => Ok(Value::Null),
        Some(v) => Ok(Value::Integer(!v)),
    }
}

/// SQLite shift rule: a negative count reverses the direction, and a count
/// magnitude of 64 or more yields zero (or the sign fill for right shifts).
fn shift(value: i64, amount: i64, left: bool) -> i64 {
    let left = if amount < 0 { !left } else { left };
    let amount = amount.unsigned_abs();
    if left {
        if amount >= 64 {
            0
        } else {
            value.wrapping_shl(amount as u32)
        }
    } else if amount >= 64 {
        if value < 0 {
            -1
        } else {
            0
        }
    } else {
        value >> (amount as u32)
    }
}

fn eval_function(
    name: &str,
    args: &[Expr],
    distinct: bool,
    filter: Option<&Expr>,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    let lower = name.to_ascii_lowercase();
    validate_function(
        &lower,
        args.len(),
        distinct,
        args.iter().any(|arg| matches!(arg, Expr::Star)),
        filter.is_some(),
    )?;
    if is_aggregate_call(&lower, args.len()) {
        if let Some(group) = bindings.disk_group() {
            return group.aggregate(&lower, args, distinct, filter, bindings);
        }
        let g = group.ok_or_else(|| {
            Error::new(format!("aggregate function {lower}() is not allowed here"))
        })?;
        return eval_aggregate(&lower, args, distinct, filter, g, bindings);
    }
    if distinct {
        return Err(Error::new("DISTINCT is only valid in aggregate functions"));
    }
    // Conditional and null-selection functions are lazy, like CASE.
    if matches!(lower.as_str(), "iif" | "if") {
        let cond = eval_expr_bound(&args[0], scope, group, bindings)?;
        let truthy = !cond.is_null() && sql_truthy(&cond)?;
        return eval_expr_bound(
            if truthy { &args[1] } else { &args[2] },
            scope,
            group,
            bindings,
        );
    }
    if matches!(lower.as_str(), "likely" | "unlikely" | "likelihood") {
        return eval_expr_bound(&args[0], scope, group, bindings);
    }
    if lower == "coalesce" || lower == "ifnull" {
        if (lower == "ifnull" && args.len() != 2) || args.is_empty() {
            return Err(Error::new(if lower == "ifnull" {
                "function ifnull() expects 2 arguments"
            } else {
                "function coalesce() expects at least 1 argument"
            }));
        }
        for arg in args {
            let value = eval_expr_bound(arg, scope, group, bindings)?;
            if !value.is_null() {
                return Ok(value);
            }
        }
        return Ok(Value::Null);
    }
    if crate::datetime::is_datetime_function(&lower) {
        let mut argv = Vec::with_capacity(args.len());
        for a in args {
            argv.push(eval_expr_bound(a, scope, group, bindings)?);
        }
        return crate::datetime::eval(&lower, &argv);
    }
    if crate::json::is_json_function(&lower) {
        return crate::json::eval_function(&lower, args, scope, group, bindings);
    }
    let mut argv = Vec::with_capacity(args.len());
    for a in args {
        argv.push(eval_expr_bound(a, scope, group, bindings)?);
    }
    eval_scalar(&lower, &argv, bindings)
}

/// Returns true when `value` should be kept for a (possibly DISTINCT)
/// aggregate: always true without DISTINCT, or on first sighting with it.
fn keep_distinct(
    value: &Value,
    seen: &mut Option<HashSet<Value>>,
    bytes: &mut usize,
    bindings: &Bindings<'_>,
) -> Result<bool> {
    match seen {
        Some(set) if !set.contains(value) => {
            let limits = bindings.execution_limits();
            limits.check_rows(set.len().saturating_add(1), "aggregate DISTINCT")?;
            limits.charge_bytes(bytes, value.payload_bytes(), "aggregate DISTINCT")?;
            Ok(set.insert(value.clone()))
        }
        Some(_) => Ok(false),
        None => Ok(true),
    }
}

fn filter_passes(filter: Option<&Expr>, scope: &Scope, bindings: &Bindings<'_>) -> Result<bool> {
    match filter {
        Some(expr) => sql_truthy(&eval_expr_bound(expr, scope, None, bindings)?),
        None => Ok(true),
    }
}

fn eval_aggregate(
    name: &str,
    args: &[Expr],
    distinct: bool,
    filter: Option<&Expr>,
    group: &[Scope],
    bindings: &Bindings<'_>,
) -> Result<Value> {
    if args.len() == 1 && matches!(args[0], Expr::Star) {
        if distinct {
            return Err(Error::new("DISTINCT cannot be used with '*'"));
        }
        if name == "count" {
            if filter.is_none() {
                return Ok(Value::Integer(group.len() as i64));
            }
            let mut n = 0i64;
            for s in group {
                if filter_passes(filter, s, bindings)? {
                    n = n
                        .checked_add(1)
                        .ok_or_else(|| Error::new("COUNT overflow"))?;
                }
            }
            return Ok(Value::Integer(n));
        }
        return Err(Error::new(format!("{name}(*) is not valid")));
    }
    if args.len() != 1 {
        return Err(Error::new(format!(
            "aggregate function {name}() takes exactly one argument"
        )));
    }
    // Accumulate each aggregate in one pass over the group, without
    // materializing a Vec<Value> per aggregate call. DISTINCT keeps a small
    // seen-set instead of a full vector plus a retain pass.
    let mut distinct_bytes = 0;
    match name {
        "count" => {
            let mut n = 0i64;
            let mut seen: Option<HashSet<Value>> =
                if distinct { Some(HashSet::new()) } else { None };
            for s in group {
                if !filter_passes(filter, s, bindings)? {
                    continue;
                }
                let v = eval_expr_bound(&args[0], s, None, bindings)?;
                if v.is_null() {
                    continue;
                }
                if !keep_distinct(&v, &mut seen, &mut distinct_bytes, bindings)? {
                    continue;
                }
                n += 1;
            }
            Ok(Value::Integer(n))
        }
        "sum" => {
            let mut acc = Value::Integer(0);
            let mut any = false;
            let mut seen: Option<HashSet<Value>> =
                if distinct { Some(HashSet::new()) } else { None };
            for s in group {
                if !filter_passes(filter, s, bindings)? {
                    continue;
                }
                let v = eval_expr_bound(&args[0], s, None, bindings)?;
                if v.is_null() || !keep_distinct(&v, &mut seen, &mut distinct_bytes, bindings)? {
                    continue;
                }
                acc = add_values(&acc, &v)?;
                any = true;
            }
            if any {
                Ok(acc)
            } else {
                Ok(Value::Null)
            }
        }
        "avg" => {
            let mut sum = 0.0;
            let mut count = 0usize;
            let mut seen: Option<HashSet<Value>> =
                if distinct { Some(HashSet::new()) } else { None };
            for s in group {
                if !filter_passes(filter, s, bindings)? {
                    continue;
                }
                let v = eval_expr_bound(&args[0], s, None, bindings)?;
                if v.is_null() || !keep_distinct(&v, &mut seen, &mut distinct_bytes, bindings)? {
                    continue;
                }
                sum += v
                    .as_f64()
                    .ok_or_else(|| Error::new("avg() requires numeric values"))?;
                count += 1;
            }
            if count == 0 {
                Ok(Value::Null)
            } else {
                Ok(Value::Real(sum / count as f64))
            }
        }
        "min" | "max" => {
            let mut best: Option<Value> = None;
            let mut seen: Option<HashSet<Value>> =
                if distinct { Some(HashSet::new()) } else { None };
            for s in group {
                if !filter_passes(filter, s, bindings)? {
                    continue;
                }
                let v = eval_expr_bound(&args[0], s, None, bindings)?;
                if v.is_null() || !keep_distinct(&v, &mut seen, &mut distinct_bytes, bindings)? {
                    continue;
                }
                match &mut best {
                    None => best = Some(v),
                    Some(b) => {
                        let better = if name == "min" {
                            v.cmp(b) == Ordering::Less
                        } else {
                            v.cmp(b) == Ordering::Greater
                        };
                        if better {
                            best = Some(v);
                        }
                    }
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        _ => unreachable!(),
    }
}

fn expect_arity(args: &[Value], n: usize, name: &str) -> Result<()> {
    if args.len() != n {
        Err(Error::new(format!(
            "function {name}() expects {n} argument(s), got {}",
            args.len()
        )))
    } else {
        Ok(())
    }
}

fn reject_blobs<'a>(args: impl IntoIterator<Item = &'a Value>) -> Result<()> {
    if args.into_iter().any(|v| matches!(v, Value::Blob(_))) {
        Err(Error::new("BLOB is not supported by this text operation"))
    } else {
        Ok(())
    }
}

fn check_text_bytes(bindings: &Bindings<'_>, bytes: Option<usize>) -> Result<()> {
    let bytes = bytes.ok_or_else(|| Error::new("scalar byte limit exceeded"))?;
    bindings
        .execution_limits()
        .charge_bytes(&mut 0, bytes, "scalar")
}

fn eval_scalar(name: &str, args: &[Value], bindings: &Bindings<'_>) -> Result<Value> {
    if matches!(
        name,
        "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "replace" | "concat"
    ) {
        reject_blobs(args)?;
    }
    match name {
        "coalesce" => {
            for v in args {
                if !v.is_null() {
                    return Ok(v.clone());
                }
            }
            Ok(Value::Null)
        }
        "ifnull" => {
            expect_arity(args, 2, name)?;
            if args[0].is_null() {
                Ok(args[1].clone())
            } else {
                Ok(args[0].clone())
            }
        }
        "nullif" => {
            expect_arity(args, 2, name)?;
            if !args[0].is_null() && !args[1].is_null() && args[0].cmp(&args[1]) == Ordering::Equal
            {
                Ok(Value::Null)
            } else {
                Ok(args[0].clone())
            }
        }
        "typeof" => {
            expect_arity(args, 1, name)?;
            Ok(Value::Text(args[0].type_name().to_ascii_lowercase()))
        }
        "lower" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                Ok(Value::Null)
            } else {
                let input = args[0].to_text();
                let size = input
                    .chars()
                    .flat_map(char::to_lowercase)
                    .try_fold(0usize, |size, c| size.checked_add(c.len_utf8()));
                check_text_bytes(bindings, size)?;
                bindings.step(input.chars().count() as u64)?;
                Ok(Value::Text(input.to_lowercase()))
            }
        }
        "upper" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                Ok(Value::Null)
            } else {
                let input = args[0].to_text();
                let size = input
                    .chars()
                    .flat_map(char::to_uppercase)
                    .try_fold(0usize, |size, c| size.checked_add(c.len_utf8()));
                check_text_bytes(bindings, size)?;
                bindings.step(input.chars().count() as u64)?;
                Ok(Value::Text(input.to_uppercase()))
            }
        }
        "length" | "char_length" | "len" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                Ok(Value::Null)
            } else if let Value::Blob(bytes) = &args[0] {
                Ok(Value::Integer(bytes.len() as i64))
            } else {
                Ok(Value::Integer(args[0].to_text().chars().count() as i64))
            }
        }
        "trim" | "ltrim" | "rtrim" => {
            if args.is_empty() || args.len() > 2 {
                return Err(Error::new(format!("{name}() expects 1 or 2 arguments")));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let s = args[0].to_text();
            let out = if let Some(set) = args.get(1) {
                let chars: Vec<char> = set.to_text().chars().collect();
                let in_set = |c: char| chars.contains(&c);
                match name {
                    "ltrim" => s.trim_start_matches(in_set).to_string(),
                    "rtrim" => s.trim_end_matches(in_set).to_string(),
                    _ => s.trim_matches(in_set).to_string(),
                }
            } else {
                match name {
                    "ltrim" => s.trim_start().to_string(),
                    "rtrim" => s.trim_end().to_string(),
                    _ => s.trim().to_string(),
                }
            };
            Ok(Value::Text(out))
        }
        "instr" => {
            expect_arity(args, 2, name)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            match (&args[0], &args[1]) {
                (Value::Blob(hay), Value::Blob(needle)) => {
                    if needle.is_empty() {
                        return Ok(Value::Integer(1));
                    }
                    let found = hay
                        .windows(needle.len())
                        .position(|window| window == needle.as_slice());
                    Ok(Value::Integer(found.map_or(0, |p| p as i64 + 1)))
                }
                (Value::Blob(_), _) | (_, Value::Blob(_)) => {
                    Err(Error::new("instr() requires two BLOBs or two text values"))
                }
                _ => {
                    let hay = args[0].to_text();
                    let needle = args[1].to_text();
                    if needle.is_empty() {
                        return Ok(Value::Integer(1));
                    }
                    Ok(Value::Integer(
                        hay.find(&needle)
                            .map_or(0, |byte| hay[..byte].chars().count() as i64 + 1),
                    ))
                }
            }
        }
        "hex" => {
            expect_arity(args, 1, name)?;
            let bytes: Vec<u8> = match &args[0] {
                Value::Null => Vec::new(),
                Value::Blob(bytes) => bytes.clone(),
                other => other.to_text().into_bytes(),
            };
            check_text_bytes(bindings, bytes.len().checked_mul(2))?;
            Ok(Value::Text(
                crate::value::encode_hex(&bytes).to_ascii_uppercase(),
            ))
        }
        "unhex" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(Error::new("unhex() expects 1 or 2 arguments"));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            reject_blobs(args)?;
            let ignore: Vec<char> = args
                .get(1)
                .map(|value| value.to_text().chars().collect())
                .unwrap_or_default();
            let mut digits = Vec::new();
            for ch in args[0].to_text().chars() {
                if ignore.contains(&ch) {
                    continue;
                }
                if !ch.is_ascii_hexdigit() {
                    return Ok(Value::Null);
                }
                digits.push(ch);
            }
            if digits.len() % 2 != 0 {
                return Ok(Value::Null);
            }
            let mut bytes = Vec::with_capacity(digits.len() / 2);
            for pair in digits.chunks(2) {
                let text: String = pair.iter().collect();
                let Ok(byte) = u8::from_str_radix(&text, 16) else {
                    return Ok(Value::Null);
                };
                bytes.push(byte);
            }
            Ok(Value::Blob(bytes))
        }
        "quote" => {
            expect_arity(args, 1, name)?;
            let text = match &args[0] {
                Value::Null => "NULL".to_string(),
                Value::Boolean(flag) => if *flag { "1" } else { "0" }.to_string(),
                Value::Integer(n) => n.to_string(),
                Value::Real(_) => args[0].to_text(),
                Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
                Value::Blob(bytes) => format!(
                    "X'{}'",
                    crate::value::encode_hex(bytes).to_ascii_uppercase()
                ),
            };
            Ok(Value::Text(text))
        }
        "unicode" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            reject_blobs([&args[0]])?;
            Ok(args[0]
                .to_text()
                .chars()
                .next()
                .map_or(Value::Null, |c| Value::Integer(c as i64)))
        }
        "char" => {
            let mut out = String::new();
            for value in args {
                let code = match value {
                    Value::Null => 0,
                    Value::Integer(i) => *i,
                    Value::Boolean(flag) => i64::from(*flag),
                    Value::Real(f) if f.is_finite() => *f as i64,
                    _ => 0,
                };
                let ch = u32::try_from(code)
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or('\u{FFFD}');
                out.push(ch);
            }
            check_text_bytes(bindings, Some(out.len()))?;
            Ok(Value::Text(out))
        }
        "sign" => {
            expect_arity(args, 1, name)?;
            let sign = match &args[0] {
                Value::Integer(i) => Some(i.signum()),
                Value::Boolean(flag) => Some(i64::from(*flag)),
                Value::Real(f) => Some(if *f > 0.0 {
                    1
                } else if *f < 0.0 {
                    -1
                } else {
                    0
                }),
                _ => None,
            };
            Ok(sign.map_or(Value::Null, Value::Integer))
        }
        "mod" => {
            expect_arity(args, 2, name)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            match (args[0].as_f64(), args[1].as_f64()) {
                (Some(x), Some(y)) if y != 0.0 => Ok(Value::Real(x % y)),
                _ => Ok(Value::Null),
            }
        }
        "min" | "max" => {
            if args.len() < 2 {
                return Err(Error::new(format!(
                    "{name}() expects at least 2 arguments here"
                )));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let mut best = &args[0];
            for value in &args[1..] {
                let better = if name == "min" {
                    value.cmp(best) == Ordering::Less
                } else {
                    value.cmp(best) == Ordering::Greater
                };
                if better {
                    best = value;
                }
            }
            Ok(best.clone())
        }
        "like" | "glob" => {
            expect_arity(args, 2, name)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            reject_blobs(args)?;
            let pattern = args[0].to_text();
            let text = args[1].to_text();
            let matched = if name == "like" {
                like_match(&text, &pattern, bindings)?
            } else {
                glob_match(&text, &pattern, bindings)?
            };
            Ok(Value::Boolean(matched))
        }
        "concat_ws" => {
            if args.len() < 2 {
                return Err(Error::new("concat_ws() expects a separator and a value"));
            }
            reject_blobs(args)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            let separator = args[0].to_text();
            let parts: Vec<String> = args[1..]
                .iter()
                .filter(|value| !value.is_null())
                .map(Value::to_text)
                .collect();
            let count = parts.len();
            let size = parts
                .iter()
                .try_fold(0usize, |size, part| size.checked_add(part.len()));
            let size = size.and_then(|size| {
                count
                    .saturating_sub(1)
                    .checked_mul(separator.len())
                    .and_then(|sep| size.checked_add(sep))
            });
            check_text_bytes(bindings, size)?;
            Ok(Value::Text(parts.join(&separator)))
        }
        "ln" | "log2" | "log10" | "exp" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            let Some(f) = args[0].as_f64() else {
                return Err(Error::new(format!("{name}() requires a number")));
            };
            let out = match name {
                "ln" => f.ln(),
                "log2" => f.log2(),
                "log10" => f.log10(),
                _ => f.exp(),
            };
            if matches!(name, "ln" | "log2" | "log10") && f <= 0.0 {
                Ok(Value::Null)
            } else {
                Ok(Value::Real(out))
            }
        }
        "log" => {
            if args.is_empty() || args.len() > 2 {
                return Err(Error::new("log() expects 1 or 2 arguments"));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            match (args[0].as_f64(), args.get(1).and_then(Value::as_f64)) {
                (Some(x), None) if x > 0.0 => Ok(Value::Real(x.log10())),
                (Some(base), Some(x)) if base > 1.0 && x > 0.0 => Ok(Value::Real(x.log(base))),
                _ => Ok(Value::Null),
            }
        }
        "printf" | "format" => sql_printf(args, bindings),
        "substr" | "substring" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(Error::new(format!("{name}() expects 2 or 3 arguments")));
            }
            if args.iter().any(|v| v.is_null()) {
                return Ok(Value::Null);
            }
            let chars: Vec<char> = if matches!(args[0], Value::Blob(_)) {
                Vec::new()
            } else {
                args[0].to_text().chars().collect()
            };
            let size = match &args[0] {
                Value::Blob(bytes) => bytes.len(),
                _ => chars.len(),
            };
            let start = args[1]
                .as_i64()
                .ok_or_else(|| Error::new(format!("{name}() requires an integer start")))?;
            let begin = if start > 0 {
                (start - 1) as usize
            } else if start < 0 {
                let n = size as i64 + start;
                n.max(0) as usize
            } else {
                0
            };
            let end = if args.len() == 3 {
                let len = args[2]
                    .as_i64()
                    .ok_or_else(|| Error::new(format!("{name}() requires an integer length")))?;
                let len = len.max(0) as usize;
                begin.saturating_add(len).min(size)
            } else {
                size
            };
            let begin = begin.min(size);
            if let Value::Blob(bytes) = &args[0] {
                Ok(Value::Blob(bytes[begin..end.max(begin)].to_vec()))
            } else {
                Ok(Value::Text(chars[begin..end.max(begin)].iter().collect()))
            }
        }
        "replace" => {
            expect_arity(args, 3, name)?;
            if args.iter().any(|v| v.is_null()) {
                return Ok(Value::Null);
            }
            let input = args[0].to_text();
            let from = args[1].to_text();
            let to = args[2].to_text();
            bindings.step(input.len() as u64)?;
            let count = input.matches(&from).count();
            let size = count
                .checked_mul(from.len())
                .and_then(|removed| input.len().checked_sub(removed))
                .and_then(|kept| {
                    count
                        .checked_mul(to.len())
                        .and_then(|added| kept.checked_add(added))
                });
            check_text_bytes(bindings, size)?;
            Ok(Value::Text(input.replace(&from, &to)))
        }
        "abs" => {
            expect_arity(args, 1, name)?;
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Integer(i) => i
                    .checked_abs()
                    .map(Value::Integer)
                    .ok_or_else(|| Error::new("integer overflow")),
                Value::Real(f) => Ok(Value::Real(f.abs())),
                other => Ok(Value::Real(
                    other
                        .as_f64()
                        .ok_or_else(|| Error::new("abs() requires a number"))?
                        .abs(),
                )),
            }
        }
        "floor" | "ceil" | "ceiling" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            if let Value::Integer(_) = args[0] {
                return Ok(args[0].clone());
            }
            match args[0].as_f64() {
                None => Err(Error::new(format!("{name}() requires a number"))),
                Some(f) => Value::Real(if name == "floor" { f.floor() } else { f.ceil() })
                    .coerce_to(crate::value::DataType::Integer),
            }
        }
        "round" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(Error::new("round() expects 1 or 2 arguments"));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let places = if args.len() == 2 {
                args[1]
                    .as_i64()
                    .ok_or_else(|| Error::new("round() requires an integer precision"))?
            } else {
                0
            };
            let places = i32::try_from(places)
                .ok()
                .filter(|precision| (-308..=308).contains(precision))
                .ok_or_else(|| Error::new("round() precision must be between -308 and 308"))?;
            match args[0].as_f64() {
                None => Err(Error::new("round() requires a number")),
                Some(f) => {
                    if !f.is_finite() {
                        return Ok(Value::Real(f));
                    }
                    let factor = 10f64.powi(places);
                    if !(f * factor).is_finite() {
                        return Ok(Value::Real(f));
                    }
                    Ok(Value::Real((f * factor).round() / factor))
                }
            }
        }
        "sqrt" => {
            expect_arity(args, 1, name)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            match args[0].as_f64() {
                None => Err(Error::new("sqrt() requires a number")),
                Some(f) if f < 0.0 => Err(Error::new("sqrt() of a negative number")),
                Some(f) => Ok(Value::Real(f.sqrt())),
            }
        }
        "power" | "pow" => {
            expect_arity(args, 2, name)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            match (args[0].as_f64(), args[1].as_f64()) {
                (Some(a), Some(b)) => Ok(Value::Real(a.powf(b))),
                _ => Err(Error::new(format!("{name}() requires numbers"))),
            }
        }
        "concat" => {
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let size = args.iter().try_fold(0usize, |size, value| {
                size.checked_add(value.to_text().len())
            });
            check_text_bytes(bindings, size)?;
            let mut out = String::new();
            for v in args {
                if v.is_null() {
                    return Ok(Value::Null);
                }
                out.push_str(&v.to_text());
            }
            Ok(Value::Text(out))
        }
        _ => Err(Error::new(format!("unknown function: {name}"))),
    }
}

/// `%`/`_` LIKE matcher with one DP row, so memory scales with text length
/// rather than the product of text length and pattern length. Wildcards match
/// Unicode characters, not UTF-8 bytes.
fn like_match(text: &str, pattern: &str, bindings: &Bindings<'_>) -> Result<bool> {
    bindings
        .execution_limits()
        .charge_bytes(&mut 0, text.len(), "LIKE")?;
    let length = text.chars().count();
    let work = length
        .saturating_add(1)
        .checked_mul(pattern.chars().count())
        .and_then(|work| u64::try_from(work).ok())
        .ok_or_else(|| Error::new("execution work limit exceeded"))?;
    bindings.step(work)?;
    let t: Vec<char> = text.chars().collect();
    let case_sensitive = bindings.case_sensitive_like();
    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    for character in pattern.chars() {
        bindings.step(0)?;
        let mut diagonal = dp[0];
        dp[0] = character == '%' && dp[0];
        for j in 1..=t.len() {
            let previous = dp[j];
            dp[j] = match character {
                '%' => dp[j] || dp[j - 1],
                '_' => diagonal,
                c => {
                    diagonal
                        && if case_sensitive {
                            t[j - 1] == c
                        } else {
                            t[j - 1].eq_ignore_ascii_case(&c)
                        }
                }
            };
            diagonal = previous;
        }
    }
    Ok(dp[t.len()])
}

enum GlobToken {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<GlobClassItem>,
    },
}

enum GlobClassItem {
    Char(char),
    Range(char, char),
}

fn glob_tokens(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                tokens.push(GlobToken::Star);
                i += 1;
            }
            '?' => {
                tokens.push(GlobToken::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let mut negated = false;
                if j < chars.len() && chars[j] == '^' {
                    negated = true;
                    j += 1;
                }
                let mut items = Vec::new();
                let mut closed = false;
                let mut first = true;
                while j < chars.len() {
                    if chars[j] == ']' && !first {
                        closed = true;
                        j += 1;
                        break;
                    }
                    if j + 2 < chars.len() && chars[j + 1] == '-' && chars[j + 2] != ']' {
                        items.push(GlobClassItem::Range(chars[j], chars[j + 2]));
                        j += 3;
                    } else {
                        items.push(GlobClassItem::Char(chars[j]));
                        j += 1;
                    }
                    first = false;
                }
                if closed {
                    tokens.push(GlobToken::Class { negated, items });
                    i = j;
                } else {
                    tokens.push(GlobToken::Literal('['));
                    i += 1;
                }
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

/// Case-sensitive SQLite `GLOB` matcher: `*`, `?` and `[...]` character classes
/// with `^` negation and `a-z` ranges. Memory is O(text length).
fn glob_match(text: &str, pattern: &str, bindings: &Bindings<'_>) -> Result<bool> {
    bindings
        .execution_limits()
        .charge_bytes(&mut 0, text.len(), "GLOB")?;
    let t: Vec<char> = text.chars().collect();
    let tokens = glob_tokens(pattern);
    let work = (tokens.len().saturating_add(1))
        .checked_mul(t.len().saturating_add(1))
        .and_then(|work| u64::try_from(work).ok())
        .ok_or_else(|| Error::new("execution work limit exceeded"))?;
    bindings.step(work)?;
    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    for token in &tokens {
        bindings.step(0)?;
        let mut next = vec![false; t.len() + 1];
        match token {
            GlobToken::Star => {
                let mut seen = false;
                for (j, slot) in next.iter_mut().enumerate() {
                    seen = seen || dp[j];
                    *slot = seen;
                }
            }
            GlobToken::Any => {
                for j in 0..t.len() {
                    if dp[j] {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Literal(expected) => {
                for j in 0..t.len() {
                    if dp[j] && t[j] == *expected {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Class { negated, items } => {
                for j in 0..t.len() {
                    if !dp[j] {
                        continue;
                    }
                    let c = t[j];
                    let hit = items.iter().any(|item| match item {
                        GlobClassItem::Char(x) => *x == c,
                        GlobClassItem::Range(a, b) => *a <= c && c <= *b,
                    });
                    if hit != *negated {
                        next[j + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    Ok(dp[t.len()])
}

#[derive(Clone, Copy, Default)]
struct PrintfFlags {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alt: bool,
}

fn numeric_prefix_f64(text: &str) -> Option<f64> {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut digits = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    trimmed[..i].parse::<f64>().ok()
}

fn numeric_i64(value: Option<&Value>) -> i64 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Integer(i)) => *i,
        Some(Value::Boolean(flag)) => i64::from(*flag),
        Some(Value::Real(f)) => {
            if f.is_nan() {
                0
            } else if *f >= i64::MAX as f64 {
                i64::MAX
            } else if *f <= i64::MIN as f64 {
                i64::MIN
            } else {
                f.trunc() as i64
            }
        }
        Some(Value::Text(s)) => {
            let trimmed = s.trim_start();
            let bytes = trimmed.as_bytes();
            let mut i = 0;
            if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                if let Ok(n) = trimmed[..i].parse::<i64>() {
                    return n;
                }
            }
            numeric_prefix_f64(trimmed).map_or(0, |f| {
                if f >= i64::MAX as f64 {
                    i64::MAX
                } else if f <= i64::MIN as f64 {
                    i64::MIN
                } else {
                    f.trunc() as i64
                }
            })
        }
        Some(Value::Blob(_)) => 0,
    }
}

fn numeric_f64(value: Option<&Value>) -> f64 {
    match value {
        None | Some(Value::Null) => 0.0,
        Some(Value::Integer(i)) => *i as f64,
        Some(Value::Boolean(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Real(f)) => *f,
        Some(Value::Text(s)) => numeric_prefix_f64(s).unwrap_or(0.0),
        Some(Value::Blob(_)) => 0.0,
    }
}

fn pad_formatted(text: String, prefix_len: usize, width: usize, left: bool, zero: bool) -> String {
    let len = text.chars().count();
    if len >= width {
        return text;
    }
    let pad = width - len;
    if left {
        let mut out = text;
        out.extend(std::iter::repeat_n(' ', pad));
        out
    } else if zero {
        let (prefix, rest) = text.split_at(prefix_len);
        let mut out = String::with_capacity(text.len() + pad);
        out.push_str(prefix);
        out.extend(std::iter::repeat_n('0', pad));
        out.push_str(rest);
        out
    } else {
        let mut out = String::with_capacity(text.len() + pad);
        out.extend(std::iter::repeat_n(' ', pad));
        out.push_str(&text);
        out
    }
}

fn format_exponent(magnitude: f64, precision: usize, upper: bool) -> String {
    let raw = format!("{:.*e}", precision, magnitude);
    let (mantissa, exponent) = raw
        .split_once('e')
        .expect("scientific format has an exponent");
    let exp: i32 = exponent.parse().unwrap_or(0);
    let marker = if upper { 'E' } else { 'e' };
    format!("{mantissa}{marker}{exp:+03}")
}

fn trim_fraction_zeros(text: &str) -> &str {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    }
}

fn format_general(magnitude: f64, precision: usize, upper: bool) -> String {
    let p = precision.max(1);
    if magnitude == 0.0 {
        return "0".into();
    }
    let sci = format!("{:.*e}", p - 1, magnitude);
    let (mantissa, exponent) = sci
        .split_once('e')
        .expect("scientific format has an exponent");
    let exp: i32 = exponent.parse().unwrap_or(0);
    if exp < -4 || exp >= p as i32 {
        let trimmed = trim_fraction_zeros(mantissa);
        let marker = if upper { 'E' } else { 'e' };
        format!("{trimmed}{marker}{exp:+03}")
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        let fixed = format!("{:.*}", decimals, magnitude);
        trim_fraction_zeros(&fixed).to_string()
    }
}

fn sql_printf(args: &[Value], bindings: &Bindings<'_>) -> Result<Value> {
    let Some(format_value) = args.first() else {
        return Err(Error::new("printf() requires a format string"));
    };
    if format_value.is_null() {
        return Ok(Value::Null);
    }
    reject_blobs([format_value])?;
    let fmt = format_value.to_text();
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut next_arg = 1usize;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c != '%' {
            out.push(c);
            continue;
        }
        if i < chars.len() && chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let mut flags = PrintfFlags::default();
        while i < chars.len() {
            match chars[i] {
                '-' => flags.left = true,
                '+' => flags.plus = true,
                ' ' => flags.space = true,
                '0' => flags.zero = true,
                '#' => flags.alt = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0usize;
        if i < chars.len() && chars[i] == '*' {
            i += 1;
            let w = args.get(next_arg).and_then(Value::as_i64).unwrap_or(0);
            next_arg += 1;
            if w < 0 {
                flags.left = true;
                width = usize::try_from(w.unsigned_abs()).unwrap_or(usize::MAX);
            } else {
                width = usize::try_from(w).unwrap_or(usize::MAX);
            }
        } else {
            while i < chars.len() && chars[i].is_ascii_digit() {
                width = width
                    .saturating_mul(10)
                    .saturating_add(chars[i] as usize - '0' as usize);
                i += 1;
            }
        }
        let mut precision = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            let mut precision_value = 0usize;
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                let value = args.get(next_arg).and_then(Value::as_i64).unwrap_or(0);
                next_arg += 1;
                if value > 0 {
                    precision_value = value as usize;
                }
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    precision_value = precision_value
                        .saturating_mul(10)
                        .saturating_add(chars[i] as usize - '0' as usize);
                    i += 1;
                }
            }
            precision = Some(precision_value.min(100_000));
        }
        if width > 100_000 {
            return Err(Error::new("printf() width is too large"));
        }
        if i >= chars.len() {
            out.push('%');
            break;
        }
        let conv = chars[i];
        i += 1;
        let value = args.get(next_arg);
        next_arg += 1;
        let rendered = match conv {
            'd' | 'i' => {
                let n = numeric_i64(value);
                let (negative, magnitude) = (n < 0, n.unsigned_abs());
                let mut digits = magnitude.to_string();
                if let Some(p) = precision {
                    if p == 0 && magnitude == 0 {
                        digits.clear();
                    } else if digits.len() < p {
                        digits = format!("{}{digits}", "0".repeat(p - digits.len()));
                    }
                }
                let sign = if negative {
                    "-"
                } else if flags.plus {
                    "+"
                } else if flags.space {
                    " "
                } else {
                    ""
                };
                let text = format!("{sign}{digits}");
                pad_formatted(
                    text,
                    sign.len(),
                    width,
                    flags.left,
                    flags.zero && precision.is_none(),
                )
            }
            'u' | 'o' | 'x' | 'X' => {
                let n = numeric_i64(value) as u64;
                let radix = match conv {
                    'o' => 8,
                    'x' | 'X' => 16,
                    _ => 10,
                };
                let mut digits = match radix {
                    8 => format!("{n:o}"),
                    16 => format!("{n:x}"),
                    _ => n.to_string(),
                };
                if conv == 'X' {
                    digits = digits.to_ascii_uppercase();
                }
                if let Some(p) = precision {
                    if p == 0 && n == 0 {
                        digits.clear();
                    } else if digits.len() < p {
                        digits = format!("{}{digits}", "0".repeat(p - digits.len()));
                    }
                }
                let prefix = if flags.alt && radix == 8 && !digits.starts_with('0') {
                    "0"
                } else if flags.alt && radix == 16 && n != 0 {
                    if conv == 'X' {
                        "0X"
                    } else {
                        "0x"
                    }
                } else {
                    ""
                };
                let text = format!("{prefix}{digits}");
                pad_formatted(
                    text,
                    prefix.len(),
                    width,
                    flags.left,
                    flags.zero && precision.is_none(),
                )
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let x = numeric_f64(value);
                let p = precision.unwrap_or(6);
                let (sign, body) = if x.is_nan() {
                    ("", "NaN".to_string())
                } else if x.is_infinite() {
                    let sign = if x < 0.0 {
                        "-"
                    } else if flags.plus {
                        "+"
                    } else if flags.space {
                        " "
                    } else {
                        ""
                    };
                    (sign, "Inf".to_string())
                } else {
                    let sign = if x.is_sign_negative() {
                        "-"
                    } else if flags.plus {
                        "+"
                    } else if flags.space {
                        " "
                    } else {
                        ""
                    };
                    let magnitude = x.abs();
                    let body = match conv {
                        'f' | 'F' => format!("{:.*}", p, magnitude),
                        'e' | 'E' => format_exponent(magnitude, p, conv == 'E'),
                        _ => format_general(magnitude, p, conv == 'G'),
                    };
                    (sign, body)
                };
                let text = format!("{sign}{body}");
                pad_formatted(text, sign.len(), width, flags.left, flags.zero)
            }
            's' => {
                let mut text = match value {
                    Some(v) if !v.is_null() => v.to_text(),
                    _ => String::new(),
                };
                if let Some(p) = precision {
                    text = text.chars().take(p).collect();
                }
                pad_formatted(text, 0, width, flags.left, false)
            }
            'q' => {
                let text = match value {
                    None | Some(Value::Null) => "(NULL)".to_string(),
                    Some(v) => v.to_text().replace('\'', "''"),
                };
                pad_formatted(text, 0, width, flags.left, false)
            }
            'Q' => {
                let text = match value {
                    None | Some(Value::Null) => "NULL".to_string(),
                    Some(v) => format!("'{}'", v.to_text().replace('\'', "''")),
                };
                pad_formatted(text, 0, width, flags.left, false)
            }
            'w' => {
                let text = match value {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => v.to_text().replace('"', "\"\""),
                };
                pad_formatted(text, 0, width, flags.left, false)
            }
            'c' => {
                let text: String = match value {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => v.to_text().chars().take(1).collect(),
                };
                pad_formatted(text, 0, width, flags.left, false)
            }
            _ => {
                out.push('%');
                out.push(conv);
                continue;
            }
        };
        out.push_str(&rendered);
    }
    check_text_bytes(bindings, Some(out.len()))?;
    bindings.step(out.len() as u64)?;
    Ok(Value::Text(out))
}

/// Evaluate with no parameter bindings, checking even skipped branches.
pub fn eval_expr(expr: &Expr, scope: &Scope, group: Option<&[Scope]>) -> Result<Value> {
    let bindings = Bindings::empty();
    crate::params::preflight_expr(expr, &bindings)?;
    eval_expr_bound(expr, scope, group, &bindings)
}
pub fn eval_const_int(expr: &Expr) -> Result<usize> {
    crate::params::preflight_expr(expr, &Bindings::empty())?;
    eval_const_int_bound(expr, &Bindings::empty())
}
