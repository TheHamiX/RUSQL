//! INSERT conflict resolution and UPSERT validation shared by both engines.
use std::collections::HashSet;
use std::rc::Rc;

use crate::ast::{
    Collation, ColumnDef, ConflictAlgorithm, Expr, OnConflict, OnConflictAction, TableConstraint,
};
use crate::catalog::{resolve_columns, Catalog, Table};
use crate::eval::{eval_expr_bound, sql_truthy, Scope};
use crate::params::Bindings;
use crate::validate;
use crate::{Error, Result, Row, Value};

fn inner(mut constraint: &TableConstraint) -> &TableConstraint {
    while let TableConstraint::Named {
        constraint: nested, ..
    } = constraint
    {
        constraint = nested;
    }
    constraint
}

#[derive(Debug, Clone)]
pub(crate) struct UniqueKey {
    pub positions: Vec<usize>,
    pub collations: Vec<Collation>,
    /// Explicit expression/partial unique index evaluated by name.
    pub index: Option<String>,
    pub name: Option<String>,
}

/// Every PRIMARY KEY / UNIQUE constraint, whether backed by an index or a table
/// constraint. Duplicate column sets are checked once.
pub(crate) fn unique_keys(cat: &Catalog, table: &Table) -> Result<Vec<UniqueKey>> {
    unique_keys_for(table, cat.constraints_for_table(table))
}

/// Unique keys for a cloned table descriptor in an explicit namespace.
pub(crate) fn unique_keys_in(
    cat: &Catalog,
    table: &Table,
    temporary: bool,
) -> Result<Vec<UniqueKey>> {
    unique_keys_for(table, cat.constraints_for_table_in(table, temporary))
}

fn unique_keys_for(
    table: &Table,
    constraints: Option<&Vec<TableConstraint>>,
) -> Result<Vec<UniqueKey>> {
    let mut keys = Vec::new();
    for index in table.indexes.values().filter(|index| index.unique) {
        let simple = index.where_clause.is_none()
            && index
                .keys
                .iter()
                .all(|key| matches!(&key.expr, Expr::Column { table: None, .. }));
        if !simple {
            keys.push(UniqueKey {
                positions: Vec::new(),
                collations: Vec::new(),
                index: Some(index.name.clone()),
                name: Some(index.name.clone()),
            });
            continue;
        }
        let positions = index
            .keys
            .iter()
            .map(|key| match &key.expr {
                Expr::Column { name, .. } => {
                    let position = table.column_index(name).ok_or_else(|| {
                        Error::new(format!("no such column: {name}"))
                    })?;
                    Ok(position)
                }
                _ => unreachable!("checked simple index key"),
            })
            .collect::<Result<Vec<_>>>()?;
        let collations = index
            .keys
            .iter()
            .map(|key| key.collation)
            .collect::<Vec<_>>();
        if !keys.iter().any(|key: &UniqueKey| {
            key.index.is_none()
                && key.positions == positions
                && key.collations == collations
        }) {
            keys.push(UniqueKey {
                positions,
                collations,
                index: None,
                name: Some(index.name.clone()),
            });
        }
    }
    for constraint in constraints.into_iter().flatten() {
        let columns = match inner(constraint) {
            TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } => {
                columns
            }
            _ => continue,
        };
        let positions = resolve_columns(&table.columns, columns)?;
        let collations = positions
            .iter()
            .map(|&position| table.columns[position].collation.unwrap_or_default())
            .collect::<Vec<_>>();
        if !keys.iter().any(|key| {
            key.index.is_none()
                && key.positions == positions
                && key.collations == collations
        }) {
            keys.push(UniqueKey {
                positions,
                collations,
                index: None,
                name: None,
            });
        }
    }
    Ok(keys)
}

pub(crate) fn key_values(
    table: &Table,
    row: &Row,
    key: &UniqueKey,
) -> Result<Option<Vec<Value>>> {
    let values = if let Some(name) = &key.index {
        let index = table
            .indexes
            .get(name)
            .or_else(|| {
                table
                    .indexes
                    .iter()
                    .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
                    .map(|(_, index)| index)
            })
            .ok_or_else(|| Error::new("missing unique index"))?;
        match crate::index::key_for_row(table, index, row)? {
            Some(values) => values,
            None => return Ok(None),
        }
    } else {
        key.positions
            .iter()
            .enumerate()
            .map(|(slot, &i)| {
                key.collations
                    .get(slot)
                    .copied()
                    .unwrap_or_default()
                    .normalize(row[i].clone())
            })
            .collect()
    };
    Ok(if values.iter().any(Value::is_null) {
        None
    } else {
        Some(values)
    })
}

pub(crate) fn matches(
    table: &Table,
    key: &UniqueKey,
    candidate: &Row,
    existing: &Row,
) -> Result<bool> {
    let Some(candidate) = key_values(table, candidate, key)? else {
        return Ok(false);
    };
    Ok(key_values(table, existing, key)?
        .is_some_and(|existing| existing == candidate))
}

pub(crate) fn unique_error(key: &UniqueKey) -> Error {
    match &key.name {
        Some(name) => Error::new(format!(
            "duplicate value violates unique constraint '{name}'"
        )),
        None => Error::new("duplicate value violates table key constraint"),
    }
}

fn row_scope(table: &Table, row: &Row) -> Scope {
    let label: Rc<str> = Rc::from(table.name.as_str());
    Scope {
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
    }
}

pub(crate) fn upsert_scope(table: &Table, existing: &Row, excluded: &Row) -> Scope {
    let table_label: Rc<str> = Rc::from(table.name.as_str());
    let excluded_label: Rc<str> = Rc::from("excluded");
    let mut entries = Vec::with_capacity(table.columns.len() * 2);
    for ((column, old), new) in table.columns.iter().zip(existing).zip(excluded) {
        let name: Rc<str> = Rc::from(column.name.as_str());
        let collation = column.collation.unwrap_or_default();
        entries.push((table_label.clone(), name.clone(), old.clone(), collation));
        entries.push((excluded_label.clone(), name, new.clone(), collation));
    }
    Scope { entries }
}

fn non_null_violation(columns: &[ColumnDef], row: &Row) -> Option<Error> {
    columns
        .iter()
        .zip(row)
        .find(|(column, value)| value.is_null() && (column.not_null || column.primary_key))
        .map(|(column, _)| Error::new(format!("column '{}' cannot be NULL", column.name)))
}

/// SQLite REPLACE fills a NULL in a NOT NULL column with its default when one
/// exists; otherwise the ordinary NOT NULL violation remains.
pub(crate) fn apply_replace_defaults(columns: &[ColumnDef], row: &mut Row) {
    for (column, value) in columns.iter().zip(row.iter_mut()) {
        if value.is_null() && (column.not_null || column.primary_key) {
            if let Some(default) = &column.default {
                *value = default.clone();
            }
        }
    }
}

/// Local row constraints (NOT NULL, PRIMARY KEY NULL and CHECK). Uniqueness is
/// checked separately because its conflict resolution depends on the clause.
pub(crate) fn check_row(
    cat: &Catalog,
    table: &Table,
    row: &Row,
    bindings: &Bindings<'_>,
) -> Result<()> {
    check_row_for(table, row, bindings, cat.constraints_for_table(table))
}

/// Local row constraints for a cloned descriptor in an explicit namespace.
pub(crate) fn check_row_in(
    cat: &Catalog,
    table: &Table,
    row: &Row,
    bindings: &Bindings<'_>,
    temporary: bool,
) -> Result<()> {
    check_row_for(
        table,
        row,
        bindings,
        cat.constraints_for_table_in(table, temporary),
    )
}

fn check_row_for(
    table: &Table,
    row: &Row,
    bindings: &Bindings<'_>,
    constraints: Option<&Vec<TableConstraint>>,
) -> Result<()> {
    if let Some(error) = non_null_violation(&table.columns, row) {
        return Err(error);
    }
    let scope = row_scope(table, row);
    for constraint in constraints.into_iter().flatten() {
        match inner(constraint) {
            TableConstraint::PrimaryKey { columns } => {
                let positions = resolve_columns(&table.columns, columns)?;
                if positions.iter().any(|&i| row[i].is_null()) {
                    return Err(Error::new("PRIMARY KEY columns cannot be NULL"));
                }
            }
            TableConstraint::Check { expr } => {
                let value = eval_expr_bound(expr, &scope, None, bindings)?;
                if !value.is_null() && !sql_truthy(&value)? {
                    return Err(Error::new(format!(
                        "CHECK constraint failed on table '{}'",
                        table.name
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) struct UpsertPlan<'a> {
    pub target: Option<usize>,
    pub update: bool,
    pub assignments: Vec<(usize, &'a Expr)>,
    pub where_clause: Option<&'a Expr>,
}

/// Validate a conflict target and every UPSERT expression even when the source
/// produces zero rows. Only plain columns matching a PRIMARY KEY or UNIQUE
/// constraint are accepted as targets.
pub(crate) fn resolve_upsert<'a>(
    table: &Table,
    keys: &[UniqueKey],
    on_conflict: &'a OnConflict,
    bindings: &Bindings<'_>,
) -> Result<UpsertPlan<'a>> {
    let mut target = None;
    if !on_conflict.target.is_empty() {
        let mut seen = HashSet::new();
        let mut wanted = Vec::with_capacity(on_conflict.target.len());
        for name in &on_conflict.target {
            let position = table
                .column_index(name)
                .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
            if !seen.insert(position) {
                return Err(Error::new(format!(
                    "duplicate column in ON CONFLICT target: {name}"
                )));
            }
            wanted.push(position);
        }
        wanted.sort_unstable();
        let index = keys
            .iter()
            .position(|key| {
                let mut positions = key.positions.clone();
                positions.sort_unstable();
                positions == wanted
            })
            .ok_or_else(|| {
                Error::new("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint")
            })?;
        target = Some(index);
    }
    let mut assignments = Vec::new();
    let mut where_clause = None;
    let mut update = false;
    match &on_conflict.action {
        OnConflictAction::Nothing => {}
        OnConflictAction::Update {
            assignments: list,
            where_clause: filter,
        } => {
            update = true;
            if target.is_none() {
                return Err(Error::new(
                    "ON CONFLICT DO UPDATE requires a conflict target",
                ));
            }
            let nulls = vec![Value::Null; table.columns.len()];
            let scope = upsert_scope(table, &nulls, &nulls);
            let mut seen = HashSet::new();
            for (name, expr) in list {
                let position = table
                    .column_index(name)
                    .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
                if !seen.insert(position) {
                    return Err(Error::new(format!(
                        "duplicate assignment to column: {name}"
                    )));
                }
                validate::expression(expr, &scope, false, bindings)?;
                assignments.push((position, expr));
            }
            if let Some(filter) = filter {
                validate::expression(filter, &scope, false, bindings)?;
            }
            where_clause = filter.as_ref();
        }
    }
    Ok(UpsertPlan {
        target,
        update,
        assignments,
        where_clause,
    })
}

pub(crate) fn update_row(
    table: &Table,
    existing: &Row,
    excluded: &Row,
    assignments: &[(usize, &Expr)],
    bindings: &Bindings<'_>,
) -> Result<Row> {
    let scope = upsert_scope(table, existing, excluded);
    let mut updated = existing.clone();
    for &(position, expr) in assignments {
        let value = eval_expr_bound(expr, &scope, None, bindings)?;
        updated[position] = value.coerce_to(table.columns[position].data_type)?;
    }
    Ok(updated)
}

/// Mark the error according to the statement's conflict algorithm. IGNORE and
/// REPLACE callers decide whether to skip or continue before calling this.
pub(crate) fn mark_error(
    algorithm: ConflictAlgorithm,
    bindings: &Bindings<'_>,
    error: Error,
) -> Error {
    match algorithm {
        ConflictAlgorithm::Fail => bindings.flag_partial_statement(),
        ConflictAlgorithm::Rollback => bindings.flag_rollback_transaction(),
        ConflictAlgorithm::Abort | ConflictAlgorithm::Ignore | ConflictAlgorithm::Replace => {}
    }
    error
}
