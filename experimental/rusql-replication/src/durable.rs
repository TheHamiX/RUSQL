use super::*;
use rusql::v2::{disk::Snapshot, ErrorKind};
use rusql::{Database, DatabaseError as StorageError, Value};

#[derive(Debug)]
pub enum DurableError {
    Protocol(Error),
    Storage(StorageError),
    NotPersistent,
    AlreadyInitialized,
    MissingState,
    WrongIncarnation,
    TransactionActive,
    Stale,
    RecoveryRequired,
    InvalidTable,
    ProjectionMismatch,
}
impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for DurableError {}
impl From<Error> for DurableError {
    fn from(e: Error) -> Self {
        Self::Protocol(e)
    }
}
impl From<StorageError> for DurableError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

/// A bounded canonical protocol state persisted atomically with the disk engine.
/// The concrete Database type requires disk storage; a resident reference engine
/// cannot be supplied to this durable-ack adapter.
///
/// ```compile_fail
/// use rusql_replication::{DurableReplica, Replica};
/// fn cannot_ack_from_memory(memory: rusql::MemoryDatabase, state: Replica) {
///     let _ = DurableReplica::initialize(memory, "replica", state);
/// }
/// ```
/// Use SqlReplica for an SQL-visible live-row projection in the same transaction.
pub struct DurableReplica {
    db: Database,
    key: String,
    state: Replica,
    fenced: bool,
    table: Option<String>,
}
impl DurableReplica {
    pub fn initialize(
        db: Database,
        key: impl Into<String>,
        state: Replica,
    ) -> Result<Self, DurableError> {
        Self::initialize_inner(db, key.into(), state, None)
    }
    fn initialize_inner(
        db: Database,
        key: String,
        state: Replica,
        table: Option<String>,
    ) -> Result<Self, DurableError> {
        if !db.is_persistent() {
            return Err(DurableError::NotPersistent);
        }
        if db.in_transaction() {
            return Err(DurableError::TransactionActive);
        }
        let bytes = state.encode()?;
        let mut this = Self {
            db,
            key,
            state,
            fenced: false,
            table,
        };
        this.db.begin()?;
        let staged = (|| -> Result<(), DurableError> {
            if this.db.metadata(&this.key)?.is_some() {
                return Err(DurableError::AlreadyInitialized);
            }
            if let Some(table) = &this.table {
                this.db.execute_sql(&format!(
                    "CREATE TABLE {table} (identity TEXT PRIMARY KEY, payload BLOB NOT NULL)"
                ))?;
                this.db.set_metadata(
                    &format!("{}/projection", this.key),
                    table.as_bytes().to_vec(),
                )?;
                project(&mut this.db, table, &BTreeMap::new(), &this.state.rows)?;
            }
            this.db.set_metadata(&this.key, bytes)?;
            Ok(())
        })();
        if let Err(e) = staged {
            let _ = this.db.rollback();
            return Err(e);
        }
        this.db.commit()?;
        Ok(this)
    }
    /// For process restart only. Independent clones/backup restores must install
    /// a full new-epoch snapshot and fresh incarnation through membership control.
    pub fn open(
        db: Database,
        key: impl Into<String>,
        expected: Origin,
        limits: Limits,
    ) -> Result<Self, DurableError> {
        Self::open_inner(db, key.into(), expected, limits, None)
    }
    fn open_inner(
        db: Database,
        key: String,
        expected: Origin,
        limits: Limits,
        table: Option<String>,
    ) -> Result<Self, DurableError> {
        if !db.is_persistent() {
            return Err(DurableError::NotPersistent);
        }
        if db.in_transaction() {
            return Err(DurableError::TransactionActive);
        }
        let snapshot = db.snapshot()?;
        let bytes = snapshot.metadata(&key).ok_or(DurableError::MissingState)?;
        let state = Replica::decode(bytes, limits)?;
        if state.origin != expected {
            return Err(DurableError::WrongIncarnation);
        }
        let stored = snapshot.metadata(&format!("{key}/projection"));
        if stored != table.as_ref().map(|s| s.as_bytes()) {
            return Err(DurableError::ProjectionMismatch);
        }
        if let Some(table) = &table {
            verify_projection(&snapshot, table, &state.rows)?;
        }
        Ok(Self {
            db,
            key,
            state,
            fenced: false,
            table,
        })
    }
    pub fn state(&self) -> &Replica {
        &self.state
    }
    fn persist(&mut self, next: Replica) -> Result<(), DurableError> {
        if self.fenced {
            return Err(DurableError::RecoveryRequired);
        }
        let before = self.state.encode()?;
        let after = next.encode()?;
        self.db.begin()?;
        let staged = (|| -> Result<(), DurableError> {
            let actual = self.db.metadata(&self.key)?;
            if actual.as_deref() != Some(before.as_slice()) {
                return Err(DurableError::Stale);
            }
            if before == after {
                return Ok(());
            }
            if let Some(table) = &self.table {
                project(&mut self.db, table, &self.state.rows, &next.rows)?;
            }
            self.db.set_metadata(&self.key, after)?;
            Ok(())
        })();
        if let Err(e) = staged {
            let _ = self.db.rollback();
            return Err(e);
        }
        match self.db.commit() {
            Ok(_) => {
                self.state = next;
                Ok(())
            }
            Err(e) => {
                if e.kind == ErrorKind::OutcomeUnknown {
                    self.fenced = true;
                }
                let _ = self.db.rollback();
                Err(e.into())
            }
        }
    }
    pub fn local(&mut self, changes: Vec<Change>, now: u64) -> Result<Envelope, DurableError> {
        let mut next = self.state.clone();
        let envelope = next.local(changes, now)?;
        self.persist(next)?;
        Ok(envelope)
    }
    pub fn receive(&mut self, envelope: &Envelope, now: u64) -> Result<Ack, DurableError> {
        let mut next = self.state.clone();
        let outcome = next.receive(envelope, now);
        self.persist(next)?;
        outcome.map_err(Into::into)
    }
    pub fn record_ack(&mut self, peer: Origin, ack: Ack) -> Result<(), DurableError> {
        let mut next = self.state.clone();
        next.record_ack(peer, ack)?;
        self.persist(next)
    }
    pub fn collect_stable(&mut self) -> Result<usize, DurableError> {
        let mut next = self.state.clone();
        let n = next.collect_stable()?;
        self.persist(next)?;
        Ok(n)
    }
    /// The coordinator must authenticate this complete epoch handoff. No old
    /// membership identity may remain authorized after installation.
    pub fn install_resnapshot(
        &mut self,
        snapshot: &Resnapshot,
        new_origin: Origin,
    ) -> Result<(), DurableError> {
        if snapshot.state.database != self.state.database
            || snapshot.state.epoch <= self.state.epoch
            || !snapshot.state.members.is_disjoint(&self.state.members)
        {
            return Err(Error::WrongEpoch.into());
        }
        let next = Replica::resnapshot(snapshot, new_origin, self.state.limits)?;
        self.persist(next)
    }
}

/// Dedicated SQL profile: `(identity TEXT PRIMARY KEY, payload BLOB NOT NULL)`.
/// `identity` aliases immutable global RowId. The table is exclusively owned by
/// this adapter: ordinary SQL writes/DDL against it bypass replication and are
/// outside this profile. Arbitrary SQL tables and constraints are not replicated.
pub struct SqlReplica {
    inner: DurableReplica,
}
impl SqlReplica {
    pub fn initialize(
        db: Database,
        key: impl Into<String>,
        table: &str,
        state: Replica,
    ) -> Result<Self, DurableError> {
        validate_table(table)?;
        Ok(Self {
            inner: DurableReplica::initialize_inner(db, key.into(), state, Some(table.into()))?,
        })
    }
    pub fn open(
        db: Database,
        key: impl Into<String>,
        table: &str,
        expected: Origin,
        limits: Limits,
    ) -> Result<Self, DurableError> {
        validate_table(table)?;
        Ok(Self {
            inner: DurableReplica::open_inner(
                db,
                key.into(),
                expected,
                limits,
                Some(table.into()),
            )?,
        })
    }
    pub fn state(&self) -> &Replica {
        self.inner.state()
    }
    pub fn snapshot(&self) -> Result<Snapshot, DurableError> {
        Ok(self.inner.db.snapshot()?)
    }
    pub fn local(&mut self, changes: Vec<Change>, now: u64) -> Result<Envelope, DurableError> {
        self.inner.local(changes, now)
    }
    pub fn receive(&mut self, e: &Envelope, now: u64) -> Result<Ack, DurableError> {
        self.inner.receive(e, now)
    }
    pub fn record_ack(&mut self, p: Origin, a: Ack) -> Result<(), DurableError> {
        self.inner.record_ack(p, a)
    }
    pub fn collect_stable(&mut self) -> Result<usize, DurableError> {
        self.inner.collect_stable()
    }
    pub fn install_resnapshot(&mut self, s: &Resnapshot, o: Origin) -> Result<(), DurableError> {
        self.inner.install_resnapshot(s, o)
    }
}
fn validate_table(name: &str) -> Result<(), DurableError> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        Err(DurableError::InvalidTable)
    } else {
        Ok(())
    }
}
fn project(
    db: &mut Database,
    table: &str,
    before: &BTreeMap<RowId, RowVersion>,
    after: &BTreeMap<RowId, RowVersion>,
) -> Result<(), DurableError> {
    let ids: BTreeSet<_> = before.keys().chain(after.keys()).copied().collect();
    for id in ids {
        let old = before.get(&id).and_then(|r| r.payload.as_ref());
        let new = after.get(&id).and_then(|r| r.payload.as_ref());
        if old == new {
            continue;
        }
        let identity = Value::Text(id.to_string());
        match (old, new) {
            (Some(_), Some(payload)) => {
                db.execute_params(
                    &format!("UPDATE {table} SET payload = ? WHERE identity = ?"),
                    &[Value::Blob(codec::payload_bytes(payload)), identity],
                )?;
            }
            (Some(_), None) => {
                db.execute_params(
                    &format!("DELETE FROM {table} WHERE identity = ?"),
                    &[identity],
                )?;
            }
            (None, Some(payload)) => {
                db.execute_params(
                    &format!("INSERT INTO {table} (identity,payload) VALUES (?,?)"),
                    &[identity, Value::Blob(codec::payload_bytes(payload))],
                )?;
            }
            (None, None) => {}
        }
    }
    Ok(())
}
fn verify_projection(
    snapshot: &Snapshot,
    table: &str,
    rows: &BTreeMap<RowId, RowVersion>,
) -> Result<(), DurableError> {
    let mut actual = snapshot.query(&format!(
        "SELECT identity,payload FROM {table} ORDER BY identity"
    ))?;
    // RowId's fixed-width hex display has the same order as its BTreeMap key.
    // Compare a single expected payload to a single SQL row; neither side is
    // copied into another relation-sized vector during recovery verification.
    for row in rows.values().filter(|row| row.payload.is_some()) {
        let expected = vec![
            Value::Text(row.id.to_string()),
            Value::Blob(codec::payload_bytes(row.payload.as_ref().unwrap())),
        ];
        let next = actual.next().transpose().map_err(StorageError::from)?;
        if next.as_ref() != Some(&expected) {
            return Err(DurableError::ProjectionMismatch);
        }
    }
    if actual
        .next()
        .transpose()
        .map_err(StorageError::from)?
        .is_some()
    {
        return Err(DurableError::ProjectionMismatch);
    }
    Ok(())
}
