//! Validation and row evaluation for DML RETURNING clauses.
use std::rc::Rc;

use crate::ast::{Expr, SelectItem, Statement};
use crate::catalog::Table;
use crate::eval::{eval_expr_bound, Scope};
use crate::params::Bindings;
use crate::validate;
use crate::{Error, Result, Row};

enum ReturningValue<'a> {
    Column(usize),
    Expr(&'a Expr),
}

/// Validated RETURNING projection for one target table. Star items expand to
/// column indices; expression items borrow the parsed statement.
pub(crate) struct ReturningPlan<'a> {
    pub columns: Vec<String>,
    items: Vec<ReturningValue<'a>>,
}

impl<'a> ReturningPlan<'a> {
    pub(crate) fn compile(
        table: &Table,
        returning: &'a [SelectItem],
        bindings: &Bindings<'_>,
    ) -> Result<Self> {
        let scope = validate::table_scope(table, &table.name);
        let mut columns = Vec::new();
        let mut items = Vec::new();
        for item in returning {
            match item {
                SelectItem::Star => {
                    for (index, column) in table.columns.iter().enumerate() {
                        if !column.hidden {
                            columns.push(column.name.clone());
                            items.push(ReturningValue::Column(index));
                        }
                    }
                }
                SelectItem::QualifiedStar(qualifier) => {
                    if !qualifier.eq_ignore_ascii_case(&table.name) {
                        return Err(Error::new(format!("no such table: {qualifier}")));
                    }
                    for (index, column) in table.columns.iter().enumerate() {
                        if !column.hidden {
                            columns.push(column.name.clone());
                            items.push(ReturningValue::Column(index));
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    validate::expression(expr, &scope, false, bindings)?;
                    columns.push(
                        alias
                            .clone()
                            .unwrap_or_else(|| crate::exec::expr_name(expr)),
                    );
                    items.push(ReturningValue::Expr(expr));
                }
            }
        }
        Ok(Self { columns, items })
    }

    pub(crate) fn evaluate(
        &self,
        table: &Table,
        row: &Row,
        bindings: &Bindings<'_>,
        rows: &mut Vec<Row>,
        output_bytes: &mut usize,
    ) -> Result<()> {
        let limits = bindings.execution_limits();
        let label: Rc<str> = Rc::from(table.name.as_str());
        let scope = Scope {
            entries: table
                .columns
                .iter()
                .zip(row)
                .map(|(column, value)| {
                    (
                        label.clone(),
                        Rc::from(column.name.as_str()),
                        value.clone(),
                        column.collation.unwrap_or_default(),
                    )
                })
                .collect(),
        };
        let mut values = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let value = match item {
                ReturningValue::Column(index) => {
                    bindings.step(1)?;
                    row[*index].clone()
                }
                ReturningValue::Expr(expr) => eval_expr_bound(expr, &scope, None, bindings)?,
            };
            values.push(value);
        }
        limits.check_rows(rows.len().saturating_add(1), "output")?;
        let bytes = values.iter().fold(0usize, |sum, value| {
            sum.saturating_add(value.payload_bytes())
        });
        limits.charge_bytes(output_bytes, bytes, "output")?;
        rows.push(values);
        Ok(())
    }
}

pub(crate) fn has_returning(statement: &Statement) -> bool {
    match statement {
        Statement::Insert { returning, .. } | Statement::InsertSelect { returning, .. } => {
            !returning.is_empty()
        }
        Statement::Update { returning, .. } | Statement::Delete { returning, .. } => {
            !returning.is_empty()
        }
        Statement::With { body, .. } | Statement::WithRecursive { body, .. } => has_returning(body),
        _ => false,
    }
}
