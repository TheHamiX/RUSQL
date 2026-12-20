//! Atomic schema changes over one staged table at a time.

use std::collections::{BTreeMap, HashSet};

use crate::ast::{AlterTableAction, ColumnDef};
use crate::catalog::{Catalog, IndexDef, Table};
use crate::error::{Error, Result};
use crate::exec::QueryResult;
use crate::value::Value;

fn identifier(name: &str, kind: &str) -> Result<String> {
    if name.is_empty() {
        return Err(Error::new(format!("{kind} name cannot be empty")));
    }
    Ok(name.to_ascii_lowercase())
}

fn backing_index_name(table: &str, column: &str) -> String {
    format!("{table}_{column}_uniq")
}

/// Rename canonical constraint indexes together, preserving all other names.
/// Build the replacement map first so collisions never discard an index.
fn rename_backing_indexes(table: &mut Table, renames: &[(String, String)]) -> Result<()> {
    let mut indexes = BTreeMap::new();
    let mut names = HashSet::new();
    for (old_name, old_index) in &table.indexes {
        let new_name = renames
            .iter()
            .find(|(old, _)| old.eq_ignore_ascii_case(old_name))
            .map_or_else(|| old_name.clone(), |(_, new)| new.clone());
        if !names.insert(new_name.to_ascii_lowercase()) {
            return Err(Error::new(format!(
                "renaming would duplicate index '{new_name}'"
            )));
        }
        let mut index = old_index.clone();
        index.name = new_name.clone();
        indexes.insert(new_name, index);
    }
    table.indexes = indexes;
    Ok(())
}

fn canonical_backing_index(table: &Table, column: &ColumnDef) -> Option<String> {
    if !column.primary_key && !column.unique {
        return None;
    }
    let expected = backing_index_name(&table.name, &column.name);
    table
        .indexes
        .iter()
        .find(|(name, index)| {
            name.eq_ignore_ascii_case(&expected)
                && index.unique
                && index.columns.len() == 1
                && index.columns[0].eq_ignore_ascii_case(&column.name)
        })
        .map(|(name, _)| name.clone())
}

fn add_column(table: &mut Table, mut column: ColumnDef) -> Result<()> {
    column.name = identifier(&column.name, "column")?;
    if column.autoincrement {
        return Err(Error::new("cannot add an AUTOINCREMENT column"));
    }
    if table.column_index(&column.name).is_some() {
        return Err(Error::new(format!("duplicate column: {}", column.name)));
    }
    column.not_null |= column.primary_key;
    if column.primary_key && table.columns.iter().any(|c| c.primary_key) {
        return Err(Error::new("only one PRIMARY KEY column is supported"));
    }
    if let Some(value) = &column.default {
        let value = value.coerce_to(column.data_type)?;
        if column.not_null && value.is_null() {
            return Err(Error::new("NOT NULL column cannot default to NULL"));
        }
        column.default = Some(value);
    }
    let fill = column.default.clone().unwrap_or(Value::Null);
    if column.not_null && fill.is_null() && !table.rows.is_empty() {
        return Err(Error::new(
            "adding a NOT NULL column to a nonempty table requires a non-NULL default",
        ));
    }
    if column.primary_key || column.unique {
        let name = backing_index_name(&table.name, &column.name);
        if table
            .indexes
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(&name))
        {
            return Err(Error::new(format!("index '{name}' already exists")));
        }
        table.indexes.insert(
            name.clone(),
            IndexDef {
                name,
                columns: vec![column.name.clone()],
                unique: true,
                map: BTreeMap::new(),
                keys: vec![crate::catalog::IndexKey {
                    expr: crate::ast::Expr::Column {
                        table: None,
                        name: column.name.clone(),
                    },
                    collation: column.collation.unwrap_or_default(),
                }],
                where_clause: None,
            },
        );
    }
    table.columns.push(column);
    for row in &mut table.rows {
        row.push(fill.clone());
    }
    Ok(())
}

fn rename_column(table: &mut Table, old_name: &str, new_name: &str) -> Result<()> {
    let old_name = identifier(old_name, "column")?;
    let new_name = identifier(new_name, "column")?;
    let position = table
        .column_index(&old_name)
        .ok_or_else(|| Error::new(format!("no such column: {old_name}")))?;
    if table
        .column_index(&new_name)
        .is_some_and(|other| other != position)
    {
        return Err(Error::new(format!("duplicate column: {new_name}")));
    }
    let renames = canonical_backing_index(table, &table.columns[position])
        .map(|name| (name, backing_index_name(&table.name, &new_name)))
        .into_iter()
        .collect::<Vec<_>>();
    rename_backing_indexes(table, &renames)?;
    table.columns[position].name = new_name.clone();
    for index in table.indexes.values_mut() {
        for column in &mut index.columns {
            if column.eq_ignore_ascii_case(&old_name) {
                *column = new_name.clone();
            }
        }
        crate::index::rename_column(index, &old_name, &new_name);
    }
    Ok(())
}

fn drop_column(table: &mut Table, name: &str) -> Result<()> {
    let name = identifier(name, "column")?;
    let position = table
        .column_index(&name)
        .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
    if table.columns.len() == 1 {
        return Err(Error::new("cannot drop the last column of a table"));
    }
    let column = &table.columns[position];
    if column.primary_key || column.unique {
        return Err(Error::new(format!(
            "cannot drop constrained column '{name}'"
        )));
    }
    if table.indexes.values().any(|index| {
        index
            .columns
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&name))
            || crate::index::index_uses_column(index, &name)
    }) {
        return Err(Error::new(format!(
            "cannot drop indexed column '{name}'; drop its indexes first"
        )));
    }
    for row in &mut table.rows {
        if position >= row.len() {
            return Err(Error::new("stored row does not match the table schema"));
        }
        row.remove(position);
    }
    table.columns.remove(position);
    Ok(())
}

/// Stage the affected table, validate every row/index, then publish the change.
pub(crate) fn alter_table(
    cat: &mut Catalog,
    name: String,
    action: AlterTableAction,
) -> Result<QueryResult> {
    let target = cat;
    let mut staged = target.clone();
    let cat = &mut staged;
    if let AlterTableAction::DropColumn(column) = &action {
        crate::constraints::guard_drop_column(cat, &name, column)?;
    }
    let metadata_action = action.clone();
    let old_key = Catalog::bare_table_name(&name);
    let temporary = Catalog::temp_qualified(&name.to_ascii_lowercase()).is_some()
        || (Catalog::main_qualified(&name.to_ascii_lowercase()).is_none()
            && cat.temp.tables.contains_key(&old_key));
    let mut table = cat.get_table(&name)?.clone();
    let mut new_key = old_key.clone();
    match action {
        AlterTableAction::RenameTo(name) => {
            new_key = identifier(&name, "table")?;
            let exists = if temporary {
                cat.temp.tables.contains_key(&new_key)
            } else {
                cat.tables.contains_key(&new_key)
            };
            if new_key != old_key && exists {
                return Err(Error::new(format!("table '{new_key}' already exists")));
            }
            let renames = table
                .columns
                .iter()
                .filter_map(|column| {
                    canonical_backing_index(&table, column)
                        .map(|old| (old, backing_index_name(&new_key, &column.name)))
                })
                .collect::<Vec<_>>();
            rename_backing_indexes(&mut table, &renames)?;
            table.name = new_key.clone();
        }
        AlterTableAction::RenameColumn { old_name, new_name } => {
            rename_column(&mut table, &old_name, &new_name)?;
        }
        AlterTableAction::AddColumn(column) => add_column(&mut table, column)?,
        AlterTableAction::DropColumn(name) => drop_column(&mut table, &name)?,
        AlterTableAction::AddConstrainedColumn { column, .. } => add_column(&mut table, column)?,
        AlterTableAction::AddConstraint(_) | AlterTableAction::DropConstraint(_) => {}
    }
    table.rebuild_indexes()?;
    if temporary {
        if new_key != old_key {
            cat.temp.tables.remove(&old_key);
            if let Some(counter) = cat.temp.autoincrement.remove(&old_key) {
                cat.temp.autoincrement.insert(new_key.clone(), counter);
            }
        }
        cat.temp.tables.insert(new_key, table);
        crate::constraints::alter_metadata(cat, &old_key, &metadata_action, true)?;
    } else {
        if new_key != old_key {
            cat.tables.remove(&old_key);
            if let Some(counter) = cat.autoincrement.remove(&old_key) {
                cat.autoincrement.insert(new_key.clone(), counter);
            }
        }
        cat.tables.insert(new_key, table);
        crate::constraints::alter_metadata(cat, &old_key, &metadata_action, false)?;
    }
    *target = staged;
    Ok(QueryResult::command("ALTER TABLE"))
}

/// Resolve local index namespaces and preserve every column constraint.
pub(crate) fn drop_index(
    cat: &mut Catalog,
    name: String,
    table: Option<String>,
    if_exists: bool,
) -> Result<QueryResult> {
    let name = identifier(&name, "index")?;
    let candidates = match table {
        Some(table_name) => {
            let temporary = Catalog::temp_qualified(&table_name.to_ascii_lowercase()).is_some()
                || (Catalog::main_qualified(&table_name.to_ascii_lowercase()).is_none()
                    && cat
                        .temp
                        .tables
                        .contains_key(&Catalog::bare_table_name(&table_name)));
            let table = cat.get_table(&table_name)?;
            table
                .indexes
                .keys()
                .find(|index_name| index_name.eq_ignore_ascii_case(&name))
                .map(|index_name| {
                    vec![(
                        Catalog::bare_table_name(&table_name),
                        index_name.clone(),
                        temporary,
                    )]
                })
                .unwrap_or_default()
        }
        None => {
            let mut out = Vec::new();
            for (table_name, table) in &cat.tables {
                for index_name in table.indexes.keys() {
                    if index_name.eq_ignore_ascii_case(&name) {
                        out.push((table_name.clone(), index_name.clone(), false));
                    }
                }
            }
            for (table_name, table) in &cat.temp.tables {
                for index_name in table.indexes.keys() {
                    if index_name.eq_ignore_ascii_case(&name) {
                        out.push((table_name.clone(), index_name.clone(), true));
                    }
                }
            }
            out
        }
    };
    match candidates.as_slice() {
        [] if if_exists => Ok(QueryResult::command("DROP INDEX")),
        [] => Err(Error::new(format!("no such index: {name}"))),
        [(table_name, index_name, temporary)] => {
            let mut table = if *temporary {
                cat.temp
                    .tables
                    .get(table_name)
                    .ok_or_else(|| Error::new(format!("no such table: {table_name}")))?
                    .clone()
            } else {
                cat.tables
                    .get(table_name)
                    .ok_or_else(|| Error::new(format!("no such table: {table_name}")))?
                    .clone()
            };
            table.indexes.remove(index_name);
            table.rebuild_indexes()?;
            if *temporary {
                cat.temp.tables.insert(table_name.clone(), table);
            } else {
                cat.tables.insert(table_name.clone(), table);
            }
            Ok(QueryResult::command("DROP INDEX"))
        }
        _ => Err(Error::new(format!(
            "index '{name}' is ambiguous; specify its table with ON"
        ))),
    }
}
