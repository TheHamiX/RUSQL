//! Resolved foreign keys shared by validation and PRAGMA foreign_key_check.
//! Resolve column order and parent collations once per constraint. Resident
//! engines build a lookup on first use. Disk engines probe the pinned source.
use super::{inner, parent_columns, positions};
use crate::ast::{Collation, Expr, TableConstraint};
use crate::catalog::{Catalog, Table};
use crate::params::Bindings;
use crate::v2::disk_query::DiskRead;
use crate::{Error, Result, Row, Value};
use std::collections::HashSet;

pub(crate) fn normalized(parent: &Table, offsets: &[usize], values: Row) -> Row {
    values
        .into_iter()
        .zip(offsets)
        .map(|(value, &i)| {
            parent.columns[i]
                .collation
                .unwrap_or_default()
                .normalize(value)
        })
        .collect()
}

/// An unfiltered simple index can narrow a search only if its key uses
/// the same collations as the referenced columns.
fn matching_index(
    cat: &Catalog,
    table: &Table,
    names: &[String],
    collations: &[Collation],
) -> Option<usize> {
    let indexes = crate::v2::plan::index_definitions(cat, table);
    indexes.iter().position(|index| {
        if index.where_clause.is_some() || index.keys.len() != names.len() {
            return false;
        }
        index
            .keys
            .iter()
            .zip(names)
            .zip(collations)
            .all(|((key, name), collation)| {
                let Expr::Column {
                    table: None,
                    name: field,
                } = &key.expr
                else {
                    return false;
                };
                key.collation == *collation && field.eq_ignore_ascii_case(name)
            })
    })
}

pub(crate) struct Reference<'a> {
    name: &'a str,
    child: Vec<usize>,
    parent: Option<&'a Table>,
    lookup: String,
    columns: Vec<String>,
    offsets: Vec<usize>,
    index: Option<usize>,
    available: Option<HashSet<Row>>,
}

pub(crate) fn references<'a>(
    cat: &'a Catalog,
    table: &'a Table,
    temporary: bool,
    disk: bool,
) -> Result<Vec<Reference<'a>>> {
    let mut out = Vec::new();
    for raw in cat
        .constraints_for_table_in(table, temporary)
        .into_iter()
        .flatten()
        .rev()
    {
        let TableConstraint::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            ..
        } = inner(raw)
        else {
            continue;
        };
        let child = positions(table, columns)?;
        let lookup = if !temporary && cat.table_is_temp(referenced_table) {
            format!("main.{referenced_table}")
        } else {
            referenced_table.clone()
        };
        let parent = cat.get_table(&lookup).ok();
        let mut fields = Vec::new();
        let mut offsets = Vec::new();
        let mut index = None;
        if let Some(parent) = parent {
            fields = parent_columns(cat, parent, referenced_columns)?;
            offsets = positions(parent, &fields)?;
            if child.len() != offsets.len() {
                return Err(Error::new("foreign key column count mismatch"));
            }
            if disk {
                let collations = offsets
                    .iter()
                    .map(|&i| parent.columns[i].collation.unwrap_or_default())
                    .collect::<Vec<_>>();
                index = matching_index(cat, parent, &fields, &collations);
            }
        }
        out.push(Reference {
            name: referenced_table,
            child,
            parent,
            lookup,
            columns: fields,
            offsets,
            index,
            available: None,
        });
    }
    Ok(out)
}

impl Reference<'_> {
    /// Resolve a candidate against a private insert batch. Unavailable and
    /// lossy lookup paths require materializing the normal statement view.
    pub(crate) fn staged(
        &self,
        row: &Row,
        table: &Table,
        mut lookup: impl FnMut(&str, usize, &Row) -> Result<Option<bool>>,
    ) -> Result<Option<bool>> {
        if self.child.iter().any(|&i| row[i].is_null()) {
            return Ok(Some(true));
        }
        let Some(parent) = self.parent else {
            return Ok(Some(false));
        };
        let target = normalized(parent, &self.offsets, super::key(row, &self.child));
        if std::ptr::eq(parent, table)
            && super::normalized_key(parent, row, &self.offsets) == target
        {
            return Ok(Some(true));
        }
        match self.index {
            Some(index) => lookup(&self.lookup, index, &target),
            None => Ok(None),
        }
    }

    fn valid(
        &mut self,
        row: &Row,
        source: Option<&dyn DiskRead>,
        b: &Bindings<'_>,
    ) -> Result<bool> {
        if self.child.iter().any(|&i| row[i].is_null()) {
            return Ok(true);
        }
        let Some(parent) = self.parent else {
            return Ok(false);
        };
        let target = normalized(parent, &self.offsets, super::key(row, &self.child));
        if let Some(source) = source {
            let candidates = match self.index {
                Some(i) => {
                    if let Some(present) = source.index_contains(&self.lookup, i, &target)? {
                        b.step(1)?;
                        return Ok(present);
                    }
                    source.planned_probe(Some(i), &self.lookup, &self.columns, &target)?
                }
                None => None,
            };
            let rows = match candidates {
                Some(rows) => rows,
                None => source.scan(&self.lookup)?,
            };
            for item in rows {
                b.step(1)?;
                let (_, other) = item?;
                if super::normalized_key(parent, &other, &self.offsets) == target {
                    return Ok(true);
                }
            }
            Ok(false)
        } else {
            if self.available.is_none() {
                let mut keys = HashSet::new();
                for other in &parent.rows {
                    b.step(1)?;
                    keys.insert(super::normalized_key(parent, other, &self.offsets));
                }
                self.available = Some(keys);
            }
            Ok(self.available.as_ref().unwrap().contains(&target))
        }
    }

    pub(crate) fn enforce(
        &mut self,
        table: &str,
        row: &Row,
        source: Option<&dyn DiskRead>,
        b: &Bindings<'_>,
    ) -> Result<()> {
        if self.valid(row, source, b)? {
            return Ok(());
        }
        Err(Error::new(if self.parent.is_none() {
            format!("foreign key references missing table '{}'", self.name)
        } else {
            format!("foreign key constraint failed on table '{table}'")
        }))
    }
}

/// The diagnostic always runs, even when write enforcement is disabled.
pub(crate) fn check(
    cat: &Catalog,
    arg: Option<&Value>,
    source: Option<&dyn DiskRead>,
    b: &Bindings<'_>,
    mut emit: impl FnMut(Row) -> Result<()>,
) -> Result<()> {
    let selected = match arg {
        Some(Value::Text(name)) => {
            cat.get_table(name)?;
            Some((Catalog::bare_table_name(name), cat.table_is_temp(name)))
        }
        Some(_) => return Err(Error::new("PRAGMA foreign_key_check requires a table name")),
        None => None,
    };
    let mut count = 0usize;
    let mut bytes = 0usize;
    let limits = b.execution_limits();
    for (name, temp, table, _) in cat.constraint_entries()? {
        if selected.as_ref().map_or(temp, |(filter, temporary)| {
            *temporary != temp || !filter.eq_ignore_ascii_case(&name)
        }) {
            continue;
        }
        let mut checks = references(cat, table, temp, source.is_some())?;
        if checks.is_empty() {
            continue;
        }
        let alias = table.integer_primary_key();
        let mut examine = |id: u64, row: &Row| -> Result<()> {
            b.step(1)?;
            for (i, check) in checks.iter_mut().enumerate() {
                if check.valid(row, source, b)? {
                    continue;
                }
                let id = match alias.and_then(|idx| row.get(idx)) {
                    Some(Value::Integer(pk)) => *pk,
                    _ => id as i64,
                };
                count = count.saturating_add(1);
                limits.check_rows(count, "foreign_key_check")?;
                let report = vec![
                    Value::Text(name.clone()),
                    Value::Integer(id),
                    Value::Text(check.name.into()),
                    Value::Integer(i as i64),
                ];
                limits.charge_bytes(
                    &mut bytes,
                    crate::query::batch::row_bytes(&report),
                    "foreign_key_check",
                )?;
                emit(report)?;
            }
            Ok(())
        };
        if let Some(source) = source.filter(|_| !temp) {
            let key = if cat.table_is_temp(&name) {
                format!("main.{name}")
            } else {
                name.clone()
            };
            for item in source.scan(&key)? {
                let (id, row) = item?;
                examine(id, &row)?;
            }
        } else {
            for (pos, row) in table.rows.iter().enumerate() {
                examine(pos as u64 + 1, row)?;
            }
        }
    }
    Ok(())
}
