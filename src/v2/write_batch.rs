//! Private changes derived by stable identity, encoded once before WAL append.
use super::{ColumnId, Error, ErrorKind, Result, RowId, TableId};
use crate::{
    ast::{AlterTableAction, Statement},
    catalog::{Catalog, Table},
    exec,
    params::Bindings,
    QueryResult, Row, Value,
};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone)]
pub(crate) struct Identity {
    pub id: TableId,
    pub columns: Vec<ColumnId>,
    pub rows: Vec<RowId>,
}
#[derive(Debug, Clone, Default)]
pub(crate) struct State {
    pub catalog: Catalog,
    pub identities: BTreeMap<String, Identity>,
    pub metadata: BTreeMap<String, Vec<u8>>,
    pub commit_seq: u64,
    pub schema_version: u64,
    pub next_table: u64,
    pub next_column: u64,
    pub next_row: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct TableSchema {
    pub table: Table,
    pub identity: Identity,
}
/// Validated transaction changes. Payloads are independent of SQL names and PKs.
/// The SQL adapter currently stages a full in-memory catalog; the WAL contains
/// only this delta. This is not a paged, beyond-RAM SQL engine.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) schema: Option<Vec<TableSchema>>,
    pub(crate) puts: Vec<(TableId, RowId, Row)>,
    pub(crate) deletes: Vec<(TableId, RowId)>,
    pub(crate) metadata: Vec<(String, Option<Vec<u8>>)>,
    pub(crate) schema_version: u64,
    pub(crate) next_table: u64,
    pub(crate) next_column: u64,
    pub(crate) next_row: u64,
}
impl WriteBatch {
    pub fn row_puts(&self) -> usize {
        self.puts.len()
    }
    pub fn row_deletes(&self) -> usize {
        self.deletes.len()
    }
    pub fn schema_changed(&self) -> bool {
        self.schema.is_some()
    }
    pub fn metadata_changes(&self) -> usize {
        self.metadata.len()
    }
    pub fn is_empty(&self) -> bool {
        self.schema.is_none()
            && self.puts.is_empty()
            && self.deletes.is_empty()
            && self.metadata.is_empty()
    }
    pub(crate) fn between(before: &State, after: &State) -> Self {
        let mut batch = Self {
            schema_version: after.schema_version,
            next_table: after.next_table,
            next_column: after.next_column,
            next_row: after.next_row,
            ..Self::default()
        };
        if before.schema_version != after.schema_version {
            batch.schema = Some(after.schemas());
        }
        let old: BTreeMap<_, _> = before
            .identities
            .iter()
            .map(|(name, ids)| (ids.id, (ids, &before.catalog.tables[name])))
            .collect();
        for (name, ids) in &after.identities {
            let table = &after.catalog.tables[name];
            let previous = old.get(&ids.id);
            let prior: BTreeMap<_, _> = previous
                .map(|(ids, t)| ids.rows.iter().copied().zip(&t.rows).collect())
                .unwrap_or_default();
            let present: HashSet<_> = ids.rows.iter().copied().collect();
            for (&id, row) in ids.rows.iter().zip(&table.rows) {
                // Compare payload only AFTER the operation-established identity.
                if prior.get(&id).is_none_or(|old| *old != row) {
                    batch.puts.push((ids.id, id, row.clone()));
                }
            }
            for &id in prior.keys() {
                if !present.contains(&id) {
                    batch.deletes.push((ids.id, id));
                }
            }
        }
        for (key, value) in &after.metadata {
            if before.metadata.get(key) != Some(value) {
                batch.metadata.push((key.clone(), Some(value.clone())));
            }
        }
        for key in before.metadata.keys() {
            if !after.metadata.contains_key(key) {
                batch.metadata.push((key.clone(), None));
            }
        }
        batch
    }
}

fn allocate(counter: &mut u64) -> Result<u64> {
    *counter = counter
        .checked_add(1)
        .ok_or_else(|| Error::new(ErrorKind::ResourceLimit, "identity space exhausted"))?;
    Ok(*counter)
}
impl State {
    pub fn schemas(&self) -> Vec<TableSchema> {
        self.catalog
            .tables
            .iter()
            .map(|(name, table)| {
                let table = Table {
                    name: table.name.clone(),
                    columns: table.columns.clone(),
                    rows: Vec::new(),
                    indexes: table
                        .indexes
                        .iter()
                        .map(|(name, index)| {
                            (
                                name.clone(),
                                crate::catalog::IndexDef {
                                    name: index.name.clone(),
                                    columns: index.columns.clone(),
                                    unique: index.unique,
                                    map: BTreeMap::new(),
                                },
                            )
                        })
                        .collect(),
                };
                let original = &self.identities[name];
                let identity = Identity {
                    id: original.id,
                    columns: original.columns.clone(),
                    rows: Vec::new(),
                };
                TableSchema { table, identity }
            })
            .collect()
    }
    pub fn estimated_bytes(&self) -> usize {
        fn heap(value: &Value) -> usize {
            match value {
                Value::Text(s) => s.capacity(),
                Value::Blob(b) => b.capacity(),
                _ => 0,
            }
        }
        let mut bytes = std::mem::size_of::<Self>();
        for (name, t) in &self.catalog.tables {
            // Include schema/default and identity allocations as well as payload
            // rows: an empty table may still pin a large default value.
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(t.name.capacity())
                .saturating_add(
                    t.columns
                        .capacity()
                        .saturating_mul(std::mem::size_of::<crate::ast::ColumnDef>()),
                )
                .saturating_add(t.rows.capacity().saturating_mul(std::mem::size_of::<Row>()))
                .saturating_add(128);
            for column in &t.columns {
                bytes = bytes
                    .saturating_add(column.name.capacity())
                    .saturating_add(column.default.as_ref().map_or(0, heap));
            }
            for row in &t.rows {
                bytes = bytes
                    .saturating_add(row.capacity().saturating_mul(std::mem::size_of::<Value>()));
                for value in row {
                    bytes = bytes.saturating_add(heap(value));
                }
            }
            for (name, index) in &t.indexes {
                bytes = bytes
                    .saturating_add(name.capacity())
                    .saturating_add(index.name.capacity())
                    .saturating_add(
                        index
                            .columns
                            .capacity()
                            .saturating_mul(std::mem::size_of::<String>()),
                    )
                    .saturating_add(128);
                for column in &index.columns {
                    bytes = bytes.saturating_add(column.capacity());
                }
                for (key, positions) in &index.map {
                    bytes = bytes
                        .saturating_add(
                            positions
                                .capacity()
                                .saturating_mul(std::mem::size_of::<usize>()),
                        )
                        .saturating_add(key.capacity().saturating_mul(std::mem::size_of::<Value>()))
                        .saturating_add(128);
                    for value in key {
                        bytes = bytes.saturating_add(heap(value));
                    }
                }
            }
        }
        for (name, ids) in &self.identities {
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(
                    ids.columns
                        .capacity()
                        .saturating_mul(std::mem::size_of::<ColumnId>()),
                )
                .saturating_add(
                    ids.rows
                        .capacity()
                        .saturating_mul(std::mem::size_of::<RowId>()),
                )
                .saturating_add(128);
        }
        for (key, value) in &self.metadata {
            bytes = bytes
                .saturating_add(key.capacity())
                .saturating_add(value.capacity())
                .saturating_add(128);
        }
        bytes
    }
    pub fn execute(
        &mut self,
        stmt: &Statement,
        bindings: &Bindings<'_>,
        limits: crate::QueryLimits,
    ) -> Result<QueryResult> {
        crate::params::preflight(stmt, bindings)?;
        let dropped_column = if let Statement::AlterTable {
            name,
            action: AlterTableAction::DropColumn(column),
        } = stmt
        {
            Some(
                self.catalog
                    .get_table(name)?
                    .column_index(column)
                    .ok_or_else(|| crate::Error::new("no such column"))?,
            )
        } else {
            None
        };
        let result = if let Statement::Delete {
            table,
            where_clause,
        } = stmt
        {
            let t = self.catalog.get_table_mut(table)?;
            let mut scope = crate::validate::table_scope(t, &t.name);
            if let Some(expr) = where_clause {
                crate::validate::expression(expr, &scope, false, bindings)?;
            }
            let mut removed = HashSet::new();
            let positions = exec::lookup_index(t, &t.name, where_clause, bindings)
                .unwrap_or_else(|| (0..t.rows.len()).collect());
            for position in positions {
                let row = &t.rows[position];
                for (entry, value) in scope.entries.iter_mut().zip(row) {
                    entry.2 = value.clone();
                }
                if match where_clause {
                    Some(expr) => crate::eval::sql_truthy(&crate::eval::eval_expr_bound(
                        expr, &scope, None, bindings,
                    )?)?,
                    None => true,
                } {
                    removed.insert(position);
                }
            }
            t.remove_rows(&removed)?;
            let ids = self
                .identities
                .get_mut(&table.to_ascii_lowercase())
                .expect("table identity");
            let mut pos = 0;
            ids.rows.retain(|_| {
                let keep = !removed.contains(&pos);
                pos += 1;
                keep
            });
            QueryResult::Command {
                tag: "DELETE".into(),
                affected: removed.len(),
            }
        } else {
            exec::execute_stmt_bound(&mut self.catalog, stmt, bindings, limits)?
        };
        match stmt {
            Statement::CreateTable { name, .. } => {
                let name = name.to_ascii_lowercase();
                if !self.identities.contains_key(&name) {
                    let id = TableId(allocate(&mut self.next_table)?);
                    let mut columns = Vec::new();
                    for _ in &self.catalog.tables[&name].columns {
                        columns.push(ColumnId(allocate(&mut self.next_column)?));
                    }
                    self.identities.insert(
                        name,
                        Identity {
                            id,
                            columns,
                            rows: Vec::new(),
                        },
                    );
                    self.bump_schema()?;
                }
            }
            Statement::DropTable { name, .. } => {
                if self.identities.remove(&name.to_ascii_lowercase()).is_some() {
                    self.bump_schema()?;
                }
            }
            Statement::Insert { table, .. } => {
                let key = table.to_ascii_lowercase();
                let ids = self.identities.get_mut(&key).expect("table identity");
                while ids.rows.len() < self.catalog.tables[&key].rows.len() {
                    ids.rows.push(RowId(allocate(&mut self.next_row)?));
                }
            }
            Statement::AlterTable { name, action } => {
                let key = name.to_ascii_lowercase();
                match action {
                    AlterTableAction::RenameTo(new) => {
                        let ids = self.identities.remove(&key).expect("table identity");
                        self.identities.insert(new.to_ascii_lowercase(), ids);
                    }
                    AlterTableAction::AddColumn(_) => {
                        let id = ColumnId(allocate(&mut self.next_column)?);
                        self.identities
                            .get_mut(&key)
                            .expect("table identity")
                            .columns
                            .push(id);
                    }
                    AlterTableAction::DropColumn(_) => {
                        self.identities
                            .get_mut(&key)
                            .expect("table identity")
                            .columns
                            .remove(dropped_column.expect("column offset"));
                    }
                    AlterTableAction::RenameColumn { .. } => {}
                }
                self.bump_schema()?;
            }
            Statement::CreateIndex { .. } | Statement::DropIndex { .. } => self.bump_schema()?,
            _ => {}
        }
        Ok(result)
    }
    fn bump_schema(&mut self) -> Result<()> {
        self.schema_version = self
            .schema_version
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::ResourceLimit, "schema version exhausted"))?;
        Ok(())
    }
    pub fn apply(&mut self, batch: WriteBatch) -> Result<()> {
        if let Some(schemas) = batch.schema {
            let mut old: BTreeMap<_, _> = std::mem::take(&mut self.identities)
                .into_iter()
                .map(|(name, ids)| {
                    (
                        ids.id,
                        (
                            self.catalog.tables.remove(&name).expect("table identity"),
                            ids.rows,
                        ),
                    )
                })
                .collect();
            self.catalog.tables.clear();
            for mut schema in schemas {
                if let Some((table, rows)) = old.remove(&schema.identity.id) {
                    schema.table.rows = table.rows;
                    schema.identity.rows = rows;
                }
                let key = schema.table.name.to_ascii_lowercase();
                if self
                    .catalog
                    .tables
                    .insert(key.clone(), schema.table)
                    .is_some()
                {
                    return Err(Error::new(ErrorKind::Corruption, "duplicate table name"));
                }
                self.identities.insert(key, schema.identity);
            }
        }
        let names: BTreeMap<_, _> = self
            .identities
            .iter()
            .map(|(name, ids)| (ids.id, name.clone()))
            .collect();
        for (table, id) in batch.deletes {
            let name = names.get(&table).ok_or_else(|| {
                Error::new(ErrorKind::Corruption, "delete refers to missing table")
            })?;
            let ids = self.identities.get_mut(name).expect("table identity");
            let position =
                ids.rows.iter().position(|v| *v == id).ok_or_else(|| {
                    Error::new(ErrorKind::Corruption, "delete refers to missing row")
                })?;
            ids.rows.remove(position);
            self.catalog
                .tables
                .get_mut(name)
                .expect("table identity")
                .rows
                .remove(position);
        }
        for (table, id, row) in batch.puts {
            let name = names
                .get(&table)
                .ok_or_else(|| Error::new(ErrorKind::Corruption, "put refers to missing table"))?;
            let ids = self.identities.get_mut(name).expect("table identity");
            let t = self.catalog.tables.get_mut(name).expect("table identity");
            match ids.rows.iter().position(|v| *v == id) {
                Some(pos) => t.rows[pos] = row,
                None => {
                    ids.rows.push(id);
                    t.rows.push(row);
                }
            }
        }
        for (key, value) in batch.metadata {
            match value {
                Some(value) => {
                    self.metadata.insert(key, value);
                }
                None => {
                    self.metadata.remove(&key);
                }
            }
        }
        self.schema_version = batch.schema_version;
        self.next_table = batch.next_table;
        self.next_column = batch.next_column;
        self.next_row = batch.next_row;
        let mut tables = HashSet::new();
        let mut columns = HashSet::new();
        let mut rows = HashSet::new();
        for (name, ids) in &self.identities {
            let t = self.catalog.tables.get_mut(name).expect("table identity");
            if ids.id.0 == 0
                || ids.id.0 > self.next_table
                || !tables.insert(ids.id)
                || ids.columns.len() != t.columns.len()
                || ids.rows.len() != t.rows.len()
                || ids
                    .columns
                    .iter()
                    .any(|id| id.0 == 0 || id.0 > self.next_column || !columns.insert(*id))
                || ids
                    .rows
                    .iter()
                    .any(|id| id.0 == 0 || id.0 > self.next_row || !rows.insert(*id))
            {
                return Err(Error::new(
                    ErrorKind::Corruption,
                    "invalid stable identity metadata",
                ));
            }
            t.rebuild_indexes()
                .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
        }
        Ok(())
    }
}
