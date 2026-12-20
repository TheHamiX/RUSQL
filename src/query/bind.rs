//! Bound offsets are Send + Sync. Runtime row evaluation borrows Values and
//! reuses the scalar engine's primitive semantics without carrying Rc scopes.
use crate::ast::{BinaryOp, Expr, UnaryOp};
use crate::catalog::Table;
use crate::{eval, Error, Result, Value};
use std::borrow::Cow;

#[derive(Clone, Debug)]
pub enum BoundExpr {
    Column(usize),
    Literal(Value),
    Unary(UnaryOp, Box<Self>),
    Binary(Box<Self>, BinaryOp, Box<Self>),
    IsNull(Box<Self>, bool),
}
impl BoundExpr {
    pub fn bind(expr: &Expr, table: &Table, label: &str) -> Result<Self> {
        Ok(match expr {
            Expr::Column {
                table: qualifier,
                name,
            } => {
                if qualifier
                    .as_ref()
                    .is_some_and(|q| !eval::table_label_matches(label, q))
                {
                    return Err(Error::new(format!(
                        "no such column: {}.{name}",
                        qualifier.as_ref().unwrap()
                    )));
                }
                Self::Column(
                    table
                        .column_index(name)
                        .ok_or_else(|| Error::new(format!("no such column: {name}")))?,
                )
            }
            Expr::Literal(value) => Self::Literal(value.clone()),
            Expr::Unary { op, expr } => Self::Unary(*op, Box::new(Self::bind(expr, table, label)?)),
            Expr::Binary { left, op, right } => {
                if *op == BinaryOp::Concat {
                    return Err(Error::new(
                        "unsupported streaming expression: concatenation",
                    ));
                }
                Self::Binary(
                    Box::new(Self::bind(left, table, label)?),
                    *op,
                    Box::new(Self::bind(right, table, label)?),
                )
            }
            Expr::IsNull { expr, negated } => {
                Self::IsNull(Box::new(Self::bind(expr, table, label)?), *negated)
            }
            _ => {
                return Err(Error::new(
                    "unsupported streaming expression; use the collecting API",
                ))
            }
        })
    }
    pub fn evaluate<'a>(&'a self, row: &'a [Value]) -> Result<Cow<'a, Value>> {
        Ok(match self {
            Self::Column(index) => Cow::Borrowed(
                row.get(*index)
                    .ok_or_else(|| Error::new("bound row width mismatch"))?,
            ),
            Self::Literal(value) => Cow::Borrowed(value),
            Self::Unary(op, expr) => {
                let value = expr.evaluate(row)?;
                Cow::Owned(match op {
                    UnaryOp::Neg => eval::negate(&value)?,
                    UnaryOp::Not => {
                        let truth = eval::sql_truthy(&value)?;
                        if value.is_null() {
                            Value::Null
                        } else {
                            Value::Boolean(!truth)
                        }
                    }
                    UnaryOp::BitNot => eval::bit_not(&value)?,
                })
            }
            Self::IsNull(expr, negated) => {
                Cow::Owned(Value::Boolean(expr.evaluate(row)?.is_null() != *negated))
            }
            Self::Binary(left, op, right) => {
                let left = left.evaluate(row)?;
                if *op == BinaryOp::And && !left.is_null() && !eval::sql_truthy(&left)? {
                    return Ok(Cow::Owned(Value::Boolean(false)));
                }
                if *op == BinaryOp::Or && eval::sql_truthy(&left)? {
                    return Ok(Cow::Owned(Value::Boolean(true)));
                }
                let right = right.evaluate(row)?;
                Cow::Owned(eval::eval_binary(op, &left, &right)?)
            }
        })
    }
    pub fn matches(&self, row: &[Value]) -> Result<bool> {
        eval::sql_truthy(self.evaluate(row)?.as_ref())
    }
    /// Bound the cloned output payload before projection allocation.
    pub fn output_bytes(&self, row: &[Value]) -> usize {
        match self {
            Self::Column(i) => row.get(*i).map_or(0, |v| match v {
                Value::Text(s) => s.len(),
                Value::Blob(b) => b.len(),
                _ => 0,
            }),
            Self::Literal(Value::Text(s)) => s.len(),
            Self::Literal(Value::Blob(b)) => b.len(),
            _ => 0,
        }
    }
}
