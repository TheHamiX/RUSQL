//! Collation comparison and index-key normalization.
use std::cmp::Ordering;

use crate::ast::{Collation, Expr};
use crate::value::Value;

/// SQLite NOCASE folds ASCII A-Z only.
fn ascii_fold(text: &str) -> String {
    let bytes: Vec<u8> = text
        .bytes()
        .map(|b| {
            if b.is_ascii_uppercase() {
                b + 32
            } else {
                b
            }
        })
        .collect();
    String::from_utf8(bytes).expect("ASCII folding preserves UTF-8")
}

impl Collation {
    pub fn is_binary(self) -> bool {
        self == Self::Binary
    }
    /// Normalize a value for collated equality and index keys.
    pub fn normalize(self, value: Value) -> Value {
        match (self, value) {
            (Self::Binary, value) => value,
            (Self::NoCase, Value::Text(text)) => Value::Text(ascii_fold(&text)),
            (Self::RTrim, Value::Text(text)) => {
                Value::Text(text.trim_end_matches(' ').to_string())
            }
            (_, value) => value,
        }
    }
    /// Compare values under this collation; non-TEXT values keep Value order.
    pub fn compare(self, left: &Value, right: &Value) -> Ordering {
        match (left, right) {
            (Value::Text(a), Value::Text(b)) => match self {
                Self::Binary => a.cmp(b),
                Self::NoCase => ascii_fold(a).cmp(&ascii_fold(b)),
                Self::RTrim => a.trim_end_matches(' ').cmp(b.trim_end_matches(' ')),
            },
            _ => left.cmp(right),
        }
    }
}

/// Explicit postfix COLLATE on this expression, if any.
pub(crate) fn explicit_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Some(*collation),
        _ => None,
    }
}

/// Expression collation for index keys/ORDER BY without column-scope context.
pub(crate) fn expression_collation(expr: &Expr) -> Collation {
    match expr {
        Expr::Collate { collation, .. } => *collation,
        Expr::Cast { expr, .. } => expression_collation(expr),
        _ => Collation::Binary,
    }
}

/// SQLite comparison-collation precedence for two operands: explicit COLLATE
/// wins (left first), then a column's declared collation (left first), else
/// BINARY.
pub(crate) fn comparison_collation(
    left: &Expr,
    right: &Expr,
    column: &impl Fn(&Expr) -> Option<Collation>,
) -> Collation {
    if let Some(c) = explicit_collation(left) {
        return c;
    }
    if let Some(c) = explicit_collation(right) {
        return c;
    }
    if let Some(c) = column(left) {
        return c;
    }
    if let Some(c) = column(right) {
        return c;
    }
    Collation::Binary
}
