//! Private changes derived by stable identity, encoded once before WAL append.
use super::{ColumnId, Error, ErrorKind, Result, RowId, TableId};
use crate::{
    ast::{AlterTableAction, Statement, TableConstraint},
    catalog::{Catalog, Table},
    exec,
    params::Bindings,
    pragma::USER_VERSION_KEY,
    QueryResult, Row, Value,
};
use std::collections::{BTreeMap, HashSet};

/// Mirror `PRAGMA user_version` into metadata so WAL/checkpoints retain it.
pub(crate) fn sync_user_version(catalog: &Catalog, metadata: &mut BTreeMap<String, Vec<u8>>) {
    if catalog.user_version == 0 {
        metadata.remove(USER_VERSION_KEY);
    } else {
        metadata.insert(
            USER_VERSION_KEY.into(),
            catalog.user_version.to_le_bytes().to_vec(),
        );
    }
}

/// Rebuild the catalog's user version from durable metadata after recovery.
pub(crate) fn load_user_version(
    catalog: &mut Catalog,
    metadata: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    catalog.user_version = match metadata.get(USER_VERSION_KEY) {
        None => 0,
        Some(bytes) => {
            let bytes = <&[u8; 4]>::try_from(bytes.as_slice())
                .map_err(|_| Error::new(ErrorKind::Corruption, "invalid user_version metadata"))?;
            i32::from_le_bytes(*bytes)
        }
    };
    Ok(())
}

/// Mirror catalog ANALYZE statistics into metadata keys so WAL records,
/// checkpoints and recovery carry them with the schema.
pub(crate) fn sync_stats(catalog: &Catalog, metadata: &mut BTreeMap<String, Vec<u8>>) {
    let desired: BTreeMap<String, Vec<u8>> = catalog
        .stats
        .iter()
        .map(|(table, stats)| {
            (
                format!("stats:{}", table.to_ascii_lowercase()),
                stats.encode().into_bytes(),
            )
        })
        .collect();
    let stale: Vec<String> = metadata
        .keys()
        .filter(|key| key.starts_with("stats:") && !desired.contains_key(*key))
        .cloned()
        .collect();
    for key in stale {
        metadata.remove(&key);
    }
    for (key, value) in desired {
        metadata.insert(key, value);
    }
}

/// Rebuild catalog statistics from durable metadata after recovery.
pub(crate) fn load_stats(
    catalog: &mut Catalog,
    metadata: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    catalog.stats.clear();
    for (key, value) in metadata {
        let Some(name) = key.strip_prefix("stats:") else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if !catalog.tables.contains_key(&name) {
            continue;
        }
        let text = std::str::from_utf8(value).map_err(|_| {
            Error::new(
                ErrorKind::Corruption,
                "statistics metadata is not UTF-8",
            )
        })?;
        let stats = crate::stats::TableStats::decode(text)
            .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
        if catalog.stats.insert(name, stats).is_some() {
            return Err(Error::new(
                ErrorKind::Corruption,
                "duplicate statistics metadata",
            ));
        }
    }
    Ok(())
}

/// Mirror catalog triggers into metadata keys so checkpoints recover them.
pub(crate) fn sync_triggers(
    catalog: &Catalog,
    metadata: &mut BTreeMap<String, Vec<u8>>,
) -> crate::Result<()> {
    let mut desired = BTreeMap::new();
    for trigger in catalog.triggers.values() {
        let sql = crate::render::trigger_sql(trigger)?;
        desired.insert(format!("trigger:{}", trigger.name), sql.into_bytes());
    }
    let stale: Vec<String> = metadata
        .keys()
        .filter(|key| key.starts_with("trigger:") && !desired.contains_key(*key))
        .cloned()
        .collect();
    for key in stale {
        metadata.remove(&key);
    }
    for (key, value) in desired {
        metadata.insert(key, value);
    }
    Ok(())
}

/// Mirror attached catalogs into metadata keys so checkpoints and disk
/// commits keep connection attachments alive across statements.
pub(crate) fn sync_attached(
    catalog: &Catalog,
    metadata: &mut BTreeMap<String, Vec<u8>>,
) -> crate::Result<()> {
    let mut desired = BTreeMap::new();
    for (name, attached) in &catalog.attached {
        let (path, writable) = catalog
            .attached_files
            .get(name)
            .cloned()
            .unwrap_or_default();
        let mut bytes = Vec::new();
        bytes.push(u8::from(writable));
        bytes.extend_from_slice(path.to_string_lossy().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(attached.to_storage_string().as_bytes());
        desired.insert(format!("attach:{name}"), bytes);
    }
    let stale: Vec<String> = metadata
        .keys()
        .filter(|key| key.starts_with("attach:") && !desired.contains_key(*key))
        .cloned()
        .collect();
    for key in stale {
        metadata.remove(&key);
    }
    for (key, value) in desired {
        metadata.insert(key, value);
    }
    Ok(())
}

/// Mirror catalog views into metadata keys so checkpoints recover them.
pub(crate) fn sync_views(
    catalog: &Catalog,
    metadata: &mut BTreeMap<String, Vec<u8>>,
) -> crate::Result<()> {
    let mut desired = BTreeMap::new();
    for view in catalog.views.values() {
        let sql = crate::render::view_sql(view)?;
        desired.insert(format!("view:{}", view.name), sql.into_bytes());
    }
    let stale: Vec<String> = metadata
        .keys()
        .filter(|key| key.starts_with("view:") && !desired.contains_key(*key))
        .cloned()
        .collect();
    for key in stale {
        metadata.remove(&key);
    }
    for (key, value) in desired {
        metadata.insert(key, value);
    }
    Ok(())
}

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
    pub constraints: Vec<TableConstraint>,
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
                if prior.get(&id).is_none_or(|old| !same_stored_row(old, row)) {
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

// SQL equality intentionally merges numeric representations. Redo detection
// instead compares the exact stored variant and REAL payload bits.
fn same_stored_row(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| match (left, right) {
                (Value::Real(left), Value::Real(right)) => left.to_bits() == right.to_bits(),
                (Value::Null, Value::Null) => true,
                (Value::Integer(left), Value::Integer(right)) => left == right,
                (Value::Text(left), Value::Text(right)) => left == right,
                (Value::Blob(left), Value::Blob(right)) => left == right,
                (Value::Boolean(left), Value::Boolean(right)) => left == right,
                _ => false,
            })
}

fn constraint_heap(constraint: &TableConstraint) -> usize {
    fn strings(values: &Vec<String>) -> usize {
        values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<String>()),
            |bytes, value| bytes.saturating_add(value.capacity()),
        )
    }
    match constraint {
        TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } => {
            strings(columns)
        }
        TableConstraint::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            ..
        } => strings(columns)
            .saturating_add(referenced_table.capacity())
            .saturating_add(strings(referenced_columns)),
        TableConstraint::Named { name, constraint } => name
            .capacity()
            .saturating_add(std::mem::size_of::<TableConstraint>())
            .saturating_add(constraint_heap(constraint)),
        TableConstraint::Check { expr } => {
            use crate::ast::Expr;
            let mut bytes = 0usize;
            let mut pending = vec![expr];
            while let Some(expr) = pending.pop() {
                let children = crate::validate::children(expr);
                bytes = bytes
                    .saturating_add(children.len().saturating_mul(std::mem::size_of::<Expr>()));
                let heap = match expr {
                    Expr::Literal(Value::Text(value)) => value.capacity(),
                    Expr::Literal(Value::Blob(value)) => value.capacity(),
                    Expr::Column { table, name } => table
                        .as_ref()
                        .map_or(0, String::capacity)
                        .saturating_add(name.capacity()),
                    Expr::Function { name, args, .. } => name.capacity().saturating_add(
                        args.capacity()
                            .saturating_sub(args.len())
                            .saturating_mul(std::mem::size_of::<Expr>()),
                    ),
                    Expr::InList { list, .. } => list
                        .capacity()
                        .saturating_sub(list.len())
                        .saturating_mul(std::mem::size_of::<Expr>()),
                    Expr::Case { branches, .. } => branches
                        .capacity()
                        .saturating_sub(branches.len())
                        .saturating_mul(std::mem::size_of::<(Expr, Expr)>()),
                    _ => 0,
                };
                bytes = bytes.saturating_add(heap);
                pending.extend(children);
            }
            bytes
        }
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
                                    keys: index.keys.clone(),
                                    where_clause: index.where_clause.clone(),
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
                TableSchema {
                    table,
                    identity,
                    constraints: self
                        .catalog
                        .constraints
                        .get(name)
                        .cloned()
                        .unwrap_or_default(),
                }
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
        for (name, constraints) in &self.catalog.constraints {
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(
                    constraints
                        .capacity()
                        .saturating_mul(std::mem::size_of::<TableConstraint>()),
                )
                .saturating_add(128);
            for constraint in constraints {
                bytes = bytes.saturating_add(constraint_heap(constraint));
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
    fn temporary_target(catalog: &Catalog, statement: &Statement) -> bool {
        let mut statement = statement;
        while let Statement::With { body, .. } | Statement::WithRecursive { body, .. } = statement {
            statement = body;
        }
        match statement {
            Statement::CreateTable {
                name, temporary, ..
            }
            | Statement::CreateConstrainedTable {
                name, temporary, ..
            }
            | Statement::CreateTableAs {
                name, temporary, ..
            } => *temporary || Catalog::temp_qualified(name).is_some(),
            Statement::DropTable { name, .. } | Statement::AlterTable { name, .. } => {
                catalog.table_is_temp(name) || Catalog::temp_qualified(name).is_some()
            }
            Statement::CreateIndex { table, .. } => {
                catalog.table_is_temp(table) || Catalog::temp_qualified(table).is_some()
            }
            Statement::DropIndex { name, table, .. } => {
                if let Some(table) = table {
                    catalog.table_is_temp(table) || Catalog::temp_qualified(table).is_some()
                } else {
                    let key = name.to_ascii_lowercase();
                    catalog.temp.tables.values().any(|table| {
                        table
                            .indexes
                            .keys()
                            .any(|index| index.eq_ignore_ascii_case(&key))
                    })
                }
            }
            Statement::Insert { table, .. }
            | Statement::InsertSelect { table, .. }
            | Statement::Update { table, .. }
            | Statement::Delete { table, .. } => {
                catalog.table_is_temp(table) || Catalog::temp_qualified(table).is_some()
            }
            _ => false,
        }
    }

    pub fn execute(
        &mut self,
        stmt: &Statement,
        bindings: &Bindings<'_>,
        limits: crate::QueryLimits,
    ) -> Result<QueryResult> {
        crate::params::preflight(stmt, bindings)?;
        // WITH materialization stays in the executor; identity bookkeeping follows
        // its mutation body after the entire statement succeeds.
        let mut mutation = stmt;
        while let Statement::With { body, .. } = mutation {
            mutation = body;
        }
        let temporary = Self::temporary_target(&self.catalog, stmt);
        let dropped_column = if let Statement::AlterTable {
            name,
            action: AlterTableAction::DropColumn(column),
        } = mutation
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
        let (result, removals) = super::identity_tracking::capture(|| {
            exec::execute_stmt_bound(&mut self.catalog, stmt, bindings, limits)
        });
        let result = result.map_err(Error::from);
        sync_user_version(&self.catalog, &mut self.metadata);
        sync_stats(&self.catalog, &mut self.metadata);
        if result.is_err() && !bindings.partial_statement() {
            return Err(result.expect_err("checked error"));
        }
        let attached_target = match mutation {
            Statement::Insert { table, .. }
            | Statement::InsertSelect { table, .. }
            | Statement::Update { table, .. }
            | Statement::Delete { table, .. } => {
                table.contains('.')
                    && !table.split_once('.').is_some_and(|(schema, _)| {
                        schema.eq_ignore_ascii_case("temp") || schema.eq_ignore_ascii_case("main")
                    })
            }
            _ => false,
        };
        if attached_target {
            sync_views(&self.catalog, &mut self.metadata)?;
            sync_triggers(&self.catalog, &mut self.metadata)?;
            sync_attached(&self.catalog, &mut self.metadata)?;
            sync_stats(&self.catalog, &mut self.metadata);
            return result;
        }
        if !temporary {
            for (table, removed) in removals {
                let ids = self.identities.get_mut(&table).ok_or_else(|| {
                    Error::new(ErrorKind::Corruption, "missing table identity for removal")
                })?;
                if removed.iter().any(|&position| position >= ids.rows.len()) {
                    return Err(Error::new(
                        ErrorKind::Corruption,
                        "invalid row identity removal",
                    ));
                }
                let mut position = 0;
                ids.rows.retain(|_| {
                    let keep = !removed.contains(&position);
                    position += 1;
                    keep
                });
            }
            match mutation {
                Statement::CreateTable { name, .. }
                | Statement::CreateConstrainedTable { name, .. }
                | Statement::CreateTableAs { name, .. } => {
                    let name = Catalog::bare_table_name(name);
                    if !self.identities.contains_key(&name) {
                        let id = TableId(allocate(&mut self.next_table)?);
                        let mut columns = Vec::new();
                        for _ in &self.catalog.tables[&name].columns {
                            columns.push(ColumnId(allocate(&mut self.next_column)?));
                        }
                        let mut rows = Vec::new();
                        for _ in &self.catalog.tables[&name].rows {
                            rows.push(RowId(allocate(&mut self.next_row)?));
                        }
                        self.identities.insert(name, Identity { id, columns, rows });
                        self.bump_schema()?;
                    }
                }
                Statement::DropTable { name, .. } => {
                    if self
                        .identities
                        .remove(&Catalog::bare_table_name(name))
                        .is_some()
                    {
                        self.bump_schema()?;
                    }
                }
                Statement::AlterTable { name, action } => {
                    let key = Catalog::bare_table_name(name);
                    match action {
                        AlterTableAction::RenameTo(new) => {
                            let ids = self.identities.remove(&key).expect("table identity");
                            self.identities.insert(new.to_ascii_lowercase(), ids);
                        }
                        AlterTableAction::AddColumn(_)
                        | AlterTableAction::AddConstrainedColumn { .. } => {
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
                        AlterTableAction::RenameColumn { .. }
                        | AlterTableAction::AddConstraint(_)
                        | AlterTableAction::DropConstraint(_) => {}
                    }
                    self.bump_schema()?;
                }
                Statement::CreateIndex { .. } | Statement::DropIndex { .. } => {
                    self.bump_schema()?
                }
                Statement::CreateView { .. } | Statement::DropView { .. } => self.bump_schema()?,
                _ => {}
            }
            // Trigger bodies may append rows to other tables or a view target
            // may have no identity of its own; keep every identity aligned.
            let names: Vec<String> = self.identities.keys().cloned().collect();
            for name in names {
                let rows = self
                    .catalog
                    .tables
                    .get(&name)
                    .map_or(0, |table| table.rows.len());
                let ids = self.identities.get_mut(&name).expect("table identity");
                while ids.rows.len() < rows {
                    ids.rows.push(RowId(allocate(&mut self.next_row)?));
                }
            }
        }
        // Persist AUTOINCREMENT counters as metadata so recovery restores them.
        let desired: BTreeMap<String, Vec<u8>> = self
            .catalog
            .autoincrement
            .iter()
            .map(|(name, value)| (format!("autoinc:{name}"), value.to_le_bytes().to_vec()))
            .collect();
        let stale: Vec<String> = self
            .metadata
            .keys()
            .filter(|key| key.starts_with("autoinc:") && !desired.contains_key(*key))
            .cloned()
            .collect();
        for key in stale {
            self.metadata.remove(&key);
        }
        for (key, value) in desired {
            self.metadata.insert(key, value);
        }
        sync_views(&self.catalog, &mut self.metadata)?;
        sync_triggers(&self.catalog, &mut self.metadata)?;
        sync_attached(&self.catalog, &mut self.metadata)?;
        result
    }
    fn bump_schema(&mut self) -> Result<()> {
        self.schema_version = self
            .schema_version
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::ResourceLimit, "schema version exhausted"))?;
        Ok(())
    }
    pub fn apply(&mut self, batch: WriteBatch) -> Result<()> {
        let corrupt = |message| Error::new(ErrorKind::Corruption, message);
        if batch.schema_version < self.schema_version
            || batch.next_table < self.next_table
            || batch.next_column < self.next_column
            || batch.next_row < self.next_row
            || (batch.schema.is_none() && batch.schema_version != self.schema_version)
        {
            return Err(corrupt("regressed logical identity or schema frontier"));
        }
        let old_tables: BTreeMap<_, _> =
            self.identities.values().map(|ids| (ids.id, ids)).collect();
        if let Some(schemas) = &batch.schema {
            for schema in schemas {
                if schema.identity.id.0 <= self.next_table
                    && !old_tables.contains_key(&schema.identity.id)
                {
                    return Err(corrupt("reused table identity"));
                }
                for id in &schema.identity.columns {
                    if id.0 <= self.next_column
                        && !old_tables
                            .get(&schema.identity.id)
                            .is_some_and(|old| old.columns.contains(id))
                    {
                        return Err(corrupt("reused column identity"));
                    }
                }
            }
        }
        let mut metadata = HashSet::new();
        if batch
            .metadata
            .iter()
            .any(|(key, _)| key.is_empty() || !metadata.insert(key))
        {
            return Err(corrupt("empty or duplicate metadata key"));
        }
        let mut deleted = HashSet::new();
        for &(table, row) in &batch.deletes {
            if !deleted.insert((table, row)) {
                return Err(corrupt("duplicate logical delete"));
            }
        }
        let mut puts = HashSet::new();
        for (table, row, _) in &batch.puts {
            if !puts.insert((*table, *row)) || deleted.contains(&(*table, *row)) {
                return Err(corrupt("duplicate or conflicting logical put"));
            }
            if row.0 <= self.next_row
                && !old_tables
                    .get(table)
                    .is_some_and(|old| old.rows.contains(row))
            {
                return Err(corrupt("reused row identity"));
            }
        }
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
            self.catalog.constraints.clear();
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
                if !schema.constraints.is_empty() {
                    self.catalog
                        .constraints
                        .insert(key.clone(), schema.constraints);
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
        load_user_version(&mut self.catalog, &self.metadata)?;
        load_stats(&mut self.catalog, &self.metadata)?;
        self.catalog.autoincrement.clear();
        for (key, value) in &self.metadata {
            if let Some(name) = key.strip_prefix("autoinc:") {
                if let Ok(bytes) = <&[u8; 8]>::try_from(value.as_slice()) {
                    self.catalog
                        .autoincrement
                        .insert(name.to_string(), i64::from_le_bytes(*bytes));
                }
            }
        }
        {
            let State {
                catalog, metadata, ..
            } = self;
            catalog.views.clear();
            for (key, value) in metadata.iter() {
                if !key.starts_with("view:") {
                    continue;
                }
                let sql = std::str::from_utf8(value)
                    .map_err(|_| corrupt("view metadata is not UTF-8"))?;
                let mut parsed = crate::parser::parse_statements(sql)
                    .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
                if parsed.len() != 1 {
                    return Err(corrupt("invalid view metadata"));
                }
                let Statement::CreateView {
                    name,
                    columns,
                    query,
                    ..
                } = parsed.remove(0)
                else {
                    return Err(corrupt("view metadata is not a CREATE VIEW"));
                };
                let name = name.to_ascii_lowercase();
                if catalog.tables.contains_key(&name)
                    || catalog
                        .views
                        .insert(
                            name.clone(),
                            crate::catalog::ViewDef {
                                name,
                                columns,
                                query,
                            },
                        )
                        .is_some()
                {
                    return Err(corrupt("duplicate or conflicting view name"));
                }
            }
        }
        {
            let State {
                catalog, metadata, ..
            } = self;
            catalog.triggers.clear();
            for (key, value) in metadata.iter() {
                if !key.starts_with("trigger:") {
                    continue;
                }
                let sql = std::str::from_utf8(value)
                    .map_err(|_| corrupt("trigger metadata is not UTF-8"))?;
                let mut parsed = crate::parser::parse_statements(sql)
                    .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
                if parsed.len() != 1 {
                    return Err(corrupt("invalid trigger metadata"));
                }
                let Statement::CreateTrigger {
                    name,
                    timing,
                    event,
                    table,
                    when,
                    body,
                    ..
                } = parsed.remove(0)
                else {
                    return Err(corrupt("trigger metadata is not a CREATE TRIGGER"));
                };
                let def =
                    crate::catalog::trigger_from_create(&name, timing, event, &table, when, body)
                        .map_err(|_| corrupt("invalid trigger metadata"))?;
                let target_ok = match def.timing {
                    crate::ast::TriggerTiming::InsteadOf => {
                        catalog.views.contains_key(&def.table)
                            && !catalog.tables.contains_key(&def.table)
                    }
                    crate::ast::TriggerTiming::Before | crate::ast::TriggerTiming::After => {
                        catalog.tables.contains_key(&def.table)
                            && !catalog.views.contains_key(&def.table)
                    }
                };
                if !target_ok || catalog.triggers.insert(def.name.clone(), def).is_some() {
                    return Err(corrupt("invalid trigger target or duplicate name"));
                }
            }
        }
        {
            let State {
                catalog, metadata, ..
            } = self;
            catalog.attached.clear();
            catalog.attached_files.clear();
            for (key, value) in metadata.iter() {
                if !key.starts_with("attach:") {
                    continue;
                }
                let name = key.trim_start_matches("attach:").to_string();
                let Some((writable, rest)) = value.split_first() else {
                    continue;
                };
                let Some(sep) = rest.iter().position(|b| *b == 0) else {
                    continue;
                };
                let path =
                    std::path::PathBuf::from(String::from_utf8_lossy(&rest[..sep]).into_owned());
                let storage = std::str::from_utf8(&rest[sep + 1..])
                    .map_err(|_| corrupt("attached storage is not UTF-8"))?;
                let attached = Catalog::from_storage_string(storage)
                    .map_err(|_| corrupt("invalid attached catalog"))?;
                catalog.attached.insert(name.clone(), attached);
                catalog.attached_files.insert(name, (path, *writable != 0));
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
        crate::constraints::validate_local(&self.catalog)
            .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_rejects_regressed_frontiers_reused_rows_and_duplicate_operations() {
        let mut db = crate::v2::MemoryDatabase::new();
        db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
            .unwrap();
        let before = db.snapshot().unwrap().state.as_ref().clone();
        db.execute_sql("DELETE FROM t").unwrap();
        let deleted = db.snapshot().unwrap().state.as_ref().clone();
        let mut regressed = WriteBatch::between(&before, &deleted);
        regressed.next_column = 0;
        assert_eq!(
            before.clone().apply(regressed).unwrap_err().kind,
            ErrorKind::Corruption
        );
        let mut dropped = deleted.clone();
        dropped
            .execute(
                &Statement::DropTable {
                    name: "t".into(),
                    if_exists: false,
                },
                &Bindings::empty(),
                crate::QueryLimits::default(),
            )
            .unwrap();
        let regressed = WriteBatch::default();
        assert_eq!(
            dropped.clone().apply(regressed).unwrap_err().kind,
            ErrorKind::Corruption
        );
        let mut invalid_metadata = WriteBatch::between(&deleted, &deleted);
        invalid_metadata
            .metadata
            .push((String::new(), Some(vec![1])));
        assert_eq!(
            deleted.clone().apply(invalid_metadata).unwrap_err().kind,
            ErrorKind::Corruption
        );
        let mut reused = WriteBatch::between(&deleted, &deleted);
        reused.puts.push((
            deleted.identities["t"].id,
            RowId(1),
            vec![Value::Integer(2)],
        ));
        assert_eq!(
            deleted.clone().apply(reused).unwrap_err().kind,
            ErrorKind::Corruption
        );
        let mut duplicate = WriteBatch::between(&before, &deleted);
        duplicate.deletes.extend(duplicate.deletes.clone());
        assert_eq!(
            before.clone().apply(duplicate).unwrap_err().kind,
            ErrorKind::Corruption
        );
        db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
        let after = db.snapshot().unwrap().state.as_ref().clone();
        let mut duplicate = WriteBatch::between(&deleted, &after);
        duplicate.puts.extend(duplicate.puts.clone());
        assert_eq!(
            deleted.clone().apply(duplicate).unwrap_err().kind,
            ErrorKind::Corruption
        );
    }
}
