//! Expression, partial and collated index compilation and key evaluation.
use std::collections::BTreeMap;

use crate::ast::{Collation, Expr};
use crate::catalog::{IndexDef, IndexKey, Table};
use crate::error::{Error, Result};
use crate::eval::{eval_expr_bound, sql_truthy, Scope};
use crate::params::Bindings;
use crate::value::{Row, Value};

/// Scope for evaluating index expressions and partial predicates.
pub(crate) fn row_scope(table: &Table, row: &Row) -> Scope {
    let label = std::rc::Rc::<str>::from(table.name.as_str());
    Scope {
        entries: table
            .columns
            .iter()
            .zip(row)
            .map(|(column, value)| {
                (
                    label.clone(),
                    std::rc::Rc::from(column.name.as_str()),
                    value.clone(),
                    column.collation.unwrap_or_default(),
                )
            })
            .collect(),
    }
}

fn effective_key_collation(expr: &Expr, table: &Table) -> Collation {
    if let Some(collation) = crate::collation::explicit_collation(expr) {
        return collation;
    }
    match expr {
        Expr::Cast { expr, .. } => effective_key_collation(expr, table),
        Expr::Column { name, .. } => table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
            .and_then(|column| column.collation)
            .unwrap_or_default(),
        _ => Collation::Binary,
    }
}

fn check_index_expression(expr: &Expr, table: &Table) -> Result<()> {
    let mut pending = vec![expr];
    let scope = crate::validate::table_scope(table, &table.name);
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::Parameter(_) => {
                return Err(Error::new(
                    "parameters are not allowed in index expressions",
                ))
            }
            Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => {
                return Err(Error::new(
                    "subqueries are not allowed in index expressions",
                ))
            }
            Expr::Window(_) => {
                return Err(Error::new(
                    "window functions are not allowed in index expressions",
                ))
            }
            Expr::Star => return Err(Error::new("'*' is not allowed in an index expression")),
            Expr::Function { name, args, .. } => {
                if crate::eval::is_aggregate_call(name, args.len()) {
                    return Err(Error::new(format!(
                        "aggregate function {name}() is not allowed in an index expression"
                    )));
                }
            }
            Expr::Column {
                table: Some(label),
                name,
            } => {
                let bare = crate::catalog::Catalog::bare_table_name(label);
                if !bare.eq_ignore_ascii_case(&table.name) {
                    return Err(Error::new(format!(
                        "index expression references table '{label}', not '{}'",
                        table.name
                    )));
                }
                if table.column_index(name).is_none() {
                    return Err(Error::new(format!("no such column: {name}")));
                }
            }
            _ => {}
        }
        pending.extend(crate::validate::children(expr));
    }
    // Column existence, function arity and qualifier checks.
    crate::validate::expression(expr, &scope, false, &Bindings::empty())
}

fn check_where_expression(expr: &Expr, table: &Table) -> Result<()> {
    check_index_expression(expr, table).map_err(|error| {
        Error::new(
            error
                .message
                .replace("index expression", "partial index predicate"),
        )
    })
}

pub(crate) fn collation_for_expression(expr: &Expr, table: &Table) -> Collation {
    effective_key_collation(expr, table)
}

fn display_columns(columns: &[String], keys: &[Expr]) -> Vec<String> {
    if !columns.is_empty() && columns.len() == keys.len() {
        return columns.to_vec();
    }
    keys.iter()
        .map(|expr| {
            if let Expr::Column { table: None, name } = expr {
                name.clone()
            } else {
                crate::render::expr_sql(expr).unwrap_or_else(|_| "expr".to_string())
            }
        })
        .collect()
}

/// Validate a stored index definition against its table schema.
pub(crate) fn validate_index(table: &Table, index: &IndexDef) -> Result<()> {
    if index.keys.is_empty() {
        return Err(Error::new("an index needs at least one column"));
    }
    let mut seen = Vec::new();
    for key in &index.keys {
        check_index_expression(&key.expr, table)?;
        if let Expr::Column { table: None, name } = &key.expr {
            let position = table
                .column_index(name)
                .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
            if seen.contains(&position) {
                return Err(Error::new("duplicate index column"));
            }
            seen.push(position);
        }
    }
    if let Some(where_clause) = &index.where_clause {
        check_where_expression(where_clause, table)?;
    }
    Ok(())
}

/// Validate and compile one index definition from parsed expressions.
pub(crate) fn compile_index(
    table: &Table,
    name: &str,
    columns: &[String],
    keys: &[Expr],
    unique: bool,
    where_clause: Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<IndexDef> {
    let expressions = if keys.is_empty() {
        columns
            .iter()
            .map(|column| Expr::Column {
                table: None,
                name: column.clone(),
            })
            .collect::<Vec<_>>()
    } else {
        keys.to_vec()
    };
    if expressions.is_empty() {
        return Err(Error::new("an index needs at least one column"));
    }
    let scope = crate::validate::table_scope(table, &table.name);
    for expression in &expressions {
        check_index_expression(expression, table)?;
        crate::validate::expression(expression, &scope, false, bindings)?;
    }
    if let Some(where_clause) = &where_clause {
        check_where_expression(where_clause, table)?;
        crate::validate::expression(where_clause, &scope, false, bindings)?;
    }
    let mut seen = Vec::new();
    let mut index_keys = Vec::with_capacity(expressions.len());
    for expression in expressions {
        let collation = effective_key_collation(&expression, table);
        if let Expr::Column { table: None, name } = &expression {
            let position = table
                .column_index(name)
                .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
            if seen.contains(&position) {
                return Err(Error::new("duplicate column in index"));
            }
            seen.push(position);
            index_keys.push(IndexKey {
                expr: expression,
                collation,
            });
        } else {
            index_keys.push(IndexKey {
                expr: expression,
                collation,
            });
        }
    }
    let columns = display_columns(columns, &index_keys_expr(&index_keys));
    let mut index = IndexDef {
        name: name.to_string(),
        columns,
        unique,
        map: BTreeMap::new(),
        keys: index_keys,
        where_clause,
    };
    let mut map: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (position, row) in table.rows.iter().enumerate() {
        // Charge index-build work per scanned row before publishing the index.
        bindings.step(1)?;
        let Some(key) = key_for_row(table, &index, row)? else {
            continue;
        };
        if unique && !key.iter().any(Value::is_null) && map.contains_key(&key) {
            return Err(Error::new(format!(
                "cannot create unique index '{name}': duplicate values exist"
            )));
        }
        map.entry(key).or_default().push(position);
    }
    index.map = map;
    Ok(index)
}

fn index_keys_expr(keys: &[IndexKey]) -> Vec<Expr> {
    keys.iter().map(|key| key.expr.clone()).collect()
}

/// Compute an index key from explicit key expressions and predicate.
pub(crate) fn key_for_parts(
    table: &Table,
    keys: &[IndexKey],
    where_clause: Option<&Expr>,
    row: &Row,
) -> Result<Option<Vec<Value>>> {
    // Reading a simple index should never clone unrelated columns (especially
    // large BLOBs) just to construct an expression evaluation scope.
    if where_clause.is_none()
        && keys
            .iter()
            .all(|key| matches!(key.expr, Expr::Column { table: None, .. }))
    {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let Expr::Column { name, .. } = &key.expr else {
                unreachable!()
            };
            let value = table
                .column_index(name)
                .and_then(|pos| row.get(pos))
                .ok_or_else(|| Error::new(format!("unknown column '{name}'")))?;
            values.push(key.collation.normalize(value.clone()));
        }
        return Ok(Some(values));
    }
    let scope = row_scope(table, row);
    let empty = Bindings::empty();
    if let Some(where_clause) = where_clause {
        let value = eval_expr_bound(where_clause, &scope, None, &empty)?;
        if !sql_truthy(&value)? {
            return Ok(None);
        }
    }
    let mut key = Vec::with_capacity(keys.len());
    for key_def in keys {
        let value = eval_expr_bound(&key_def.expr, &scope, None, &empty)?;
        key.push(key_def.collation.normalize(value));
    }
    Ok(Some(key))
}

/// Compute the normalized index key for a row, or None when a partial index
/// predicate excludes it.
pub(crate) fn key_for_row(
    table: &Table,
    index: &IndexDef,
    row: &Row,
) -> Result<Option<Vec<Value>>> {
    key_for_parts(table, &index.keys, index.where_clause.as_ref(), row)
}

fn normalize_expr(expr: &Expr) -> Expr {
    match expr {
        Expr::Column { name, .. } => Expr::Column {
            table: None,
            name: name.to_ascii_lowercase(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(normalize_expr(expr)),
            collation: *collation,
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(normalize_expr(expr)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(normalize_expr(left)),
            op: *op,
            right: Box::new(normalize_expr(right)),
        },
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => Expr::Function {
            name: name.to_ascii_lowercase(),
            args: args.iter().map(normalize_expr).collect(),
            distinct: *distinct,
            filter: filter.as_deref().map(normalize_expr).map(Box::new),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(normalize_expr(expr)),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(normalize_expr(expr)),
            low: Box::new(normalize_expr(low)),
            high: Box::new(normalize_expr(high)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(normalize_expr(expr)),
            list: list.iter().map(normalize_expr).collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(normalize_expr(expr)),
            pattern: Box::new(normalize_expr(pattern)),
            negated: *negated,
        },
        Expr::Glob {
            expr,
            pattern,
            negated,
        } => Expr::Glob {
            expr: Box::new(normalize_expr(expr)),
            pattern: Box::new(normalize_expr(pattern)),
            negated: *negated,
        },
        Expr::Is {
            left,
            right,
            negated,
        } => Expr::Is {
            left: Box::new(normalize_expr(left)),
            right: Box::new(normalize_expr(right)),
            negated: *negated,
        },
        Expr::Cast { expr, to } => Expr::Cast {
            expr: Box::new(normalize_expr(expr)),
            to: *to,
        },
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: operand.as_deref().map(normalize_expr).map(Box::new),
            branches: branches
                .iter()
                .map(|(when, then)| (normalize_expr(when), normalize_expr(then)))
                .collect(),
            else_expr: else_expr.as_deref().map(normalize_expr).map(Box::new),
        },
        other => other.clone(),
    }
}

/// Strip an outer postfix COLLATE wrapper when the effective collation is
/// compared separately.
pub(crate) fn without_outer_collate(mut expr: &Expr) -> &Expr {
    while let Expr::Collate { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

/// Structural expression equivalence for planner index matching.
pub(crate) fn expressions_match(left: &Expr, right: &Expr) -> bool {
    normalize_expr(left) == normalize_expr(right)
}

/// Key-expression equivalence after removing outer COLLATE wrappers; callers
/// compare effective collations separately.
pub(crate) fn key_expressions_match(left: &Expr, right: &Expr) -> bool {
    normalize_expr(without_outer_collate(left)) == normalize_expr(without_outer_collate(right))
}

fn conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: crate::ast::BinaryOp::And,
        right,
    } = expr
    {
        conjuncts(left, out);
        conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

/// Whether a query predicate contains every top-level conjunct required by a
/// partial-index predicate.
pub(crate) fn predicate_implies(predicate: &Expr, index_where: &Expr) -> bool {
    let mut required = Vec::new();
    conjuncts(index_where, &mut required);
    let mut terms = Vec::new();
    conjuncts(predicate, &mut terms);
    required
        .iter()
        .all(|required| terms.iter().any(|term| expressions_match(term, required)))
}

pub(crate) fn index_uses_column(index: &IndexDef, column: &str) -> bool {
    fn uses(expr: &Expr, column: &str) -> bool {
        if let Expr::Column { name, .. } = expr {
            if name.eq_ignore_ascii_case(column) {
                return true;
            }
        }
        crate::validate::children(expr)
            .into_iter()
            .any(|child| uses(child, column))
    }
    index.keys.iter().any(|key| uses(&key.expr, column))
        || index
            .where_clause
            .as_ref()
            .is_some_and(|where_clause| uses(where_clause, column))
}

pub(crate) fn rename_column(index: &mut IndexDef, old: &str, new: &str) {
    fn rename(expr: &mut Expr, old: &str, new: &str) {
        if let Expr::Column { name, .. } = expr {
            if name.eq_ignore_ascii_case(old) {
                *name = new.to_string();
            }
        }
        match expr {
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. } => rename(expr, old, new),
            Expr::Binary { left, right, .. } => {
                rename(left, old, new);
                rename(right, old, new);
            }
            Expr::Function { args, filter, .. } => {
                for arg in args {
                    rename(arg, old, new);
                }
                if let Some(filter) = filter {
                    rename(filter, old, new);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                rename(expr, old, new);
                rename(low, old, new);
                rename(high, old, new);
            }
            Expr::InList { expr, list, .. } => {
                rename(expr, old, new);
                for item in list {
                    rename(item, old, new);
                }
            }
            Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
                rename(expr, old, new);
                rename(pattern, old, new);
            }
            Expr::Is { left, right, .. } => {
                rename(left, old, new);
                rename(right, old, new);
            }
            Expr::Case {
                operand,
                branches,
                else_expr,
            } => {
                if let Some(operand) = operand {
                    rename(operand, old, new);
                }
                for (when, then) in branches {
                    rename(when, old, new);
                    rename(then, old, new);
                }
                if let Some(else_expr) = else_expr {
                    rename(else_expr, old, new);
                }
            }
            _ => {}
        }
    }
    for key in &mut index.keys {
        rename(&mut key.expr, old, new);
    }
    if let Some(where_clause) = &mut index.where_clause {
        rename(where_clause, old, new);
    }
    if index.columns.len() == index.keys.len() {
        for column in &mut index.columns {
            if column.eq_ignore_ascii_case(old) {
                *column = new.to_string();
            }
        }
    }
}
