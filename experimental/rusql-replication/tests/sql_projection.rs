use rusql::{Database, QueryResult, Value};
use rusql_replication::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
fn o(n: u128) -> Origin {
    Origin::new(n).unwrap()
}
fn state(n: u128) -> Replica {
    Replica::new(
        [7; 16],
        1,
        Schema::new(
            vec![Column {
                name: "v".into(),
                kind: Kind::Text,
                nullable: false,
            }],
            Constraints::default(),
        )
        .unwrap(),
        o(n),
        vec![o(1), o(2)],
        Limits::default(),
    )
    .unwrap()
}
struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "replica-sql-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn db(&self) -> Database {
        Database::open(self.0.join("db")).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn count(s: &rusql::v2::disk::Snapshot) -> i64 {
    match &s.execute_sql("SELECT COUNT(*) FROM replicated").unwrap()[0] {
        QueryResult::Select { rows, .. } => rows[0][0].as_i64().unwrap(),
        _ => panic!(),
    }
}
#[test]
fn sql_projection_snapshot_and_reopen_match_metadata_atomically() {
    let temp = Temp::new();
    let mut a = SqlReplica::initialize(temp.db(), "r", "replicated", state(1)).unwrap();
    let e = a
        .local(vec![Change::Insert(vec![Cell::Text("live".into())])], 100)
        .unwrap();
    let snapshot = a.snapshot().unwrap();
    assert_eq!(count(&snapshot), 1);
    assert_eq!(snapshot.resident_row_count(), 0);
    let projected = snapshot
        .execute_sql("SELECT identity,payload FROM replicated")
        .unwrap();
    if let QueryResult::Select { rows, .. } = &projected[0] {
        assert_eq!(rows[0][0], Value::Text(e.rows[0].id.to_string()));
        assert!(matches!(&rows[0][1],Value::Blob(b) if !b.is_empty()));
    } else {
        panic!()
    }
    a.local(vec![Change::Delete(e.rows[0].id)], 101).unwrap();
    let after = a.snapshot().unwrap();
    assert_eq!(count(&after), 0);
    assert_eq!(count(&snapshot), 1);
    let persisted = Replica::decode(after.metadata("r").unwrap(), Limits::default()).unwrap();
    assert!(persisted.row(e.rows[0].id).unwrap().payload.is_none());
    drop(snapshot);
    drop(after);
    drop(a);
    let reopened = SqlReplica::open(temp.db(), "r", "replicated", o(1), Limits::default()).unwrap();
    assert_eq!(count(&reopened.snapshot().unwrap()), 0);
    assert_eq!(reopened.state().outbox().len(), 2);
}
#[test]
fn failed_wal_sync_never_acks_or_publishes_partial_sql_state() {
    let temp = Temp::new();
    let db = temp.db();
    let mut observer_handle = db.connect().unwrap();
    let mut a = SqlReplica::initialize(db, "r", "replicated", state(2)).unwrap();
    let mut sender = state(1);
    let e = sender
        .local(vec![Change::Insert(vec![Cell::Text("atomic".into())])], 100)
        .unwrap();
    let armed = Arc::new(AtomicBool::new(true));
    let flag = armed.clone();
    observer_handle
        .set_storage_observer(Some(Arc::new(move |barrier| {
            if barrier == rusql::storage::wal::WalBarrier::BeforeSync
                && flag.swap(false, Ordering::SeqCst)
            {
                Err(std::io::Error::other("injected sync failure"))
            } else {
                Ok(())
            }
        })))
        .unwrap();
    assert!(a.receive(&e, 100).is_err());
    assert!(a.state().rows().is_empty());
    assert_eq!(count(&a.snapshot().unwrap()), 0);
    assert!(matches!(
        a.receive(&e, 100),
        Err(DurableError::RecoveryRequired)
    ));
    drop(a);
    drop(observer_handle);
    let mut reopened =
        SqlReplica::open(temp.db(), "r", "replicated", o(2), Limits::default()).unwrap();
    // The complete marker may survive an outcome-unknown sync. Recovery must
    // return both SQL+inbox or neither, and retry then returns a durable ACK.
    let recovered_count = count(&reopened.snapshot().unwrap());
    assert!(recovered_count == 0 || recovered_count == 1);
    assert_eq!(reopened.receive(&e, 101).unwrap().frontier[&o(1)], 1);
    assert_eq!(count(&reopened.snapshot().unwrap()), 1);
}

#[test]
fn payload_updates_preserve_sql_engine_row_identity() {
    let temp = Temp::new();
    let mut a = SqlReplica::initialize(temp.db(), "r", "replicated", state(1)).unwrap();
    let e = a
        .local(vec![Change::Insert(vec![Cell::Text("before".into())])], 100)
        .unwrap();
    let before = a.snapshot().unwrap().row_ids("replicated").unwrap();
    a.local(
        vec![Change::Put(e.rows[0].id, vec![Cell::Text("after".into())])],
        101,
    )
    .unwrap();
    assert_eq!(a.snapshot().unwrap().row_ids("replicated").unwrap(), before);
}

#[test]
fn reopening_stream_checks_every_projection_row_and_rejects_extras_or_tampering() {
    for corruption in ["payload", "extra", "missing"] {
        let temp = Temp::new();
        let mut replica = SqlReplica::initialize(temp.db(), "r", "replicated", state(1)).unwrap();
        let envelope = replica
            .local(
                vec![
                    Change::Insert(vec![Cell::Text("first".into())]),
                    Change::Insert(vec![Cell::Text("second".into())]),
                    Change::Insert(vec![Cell::Text("third".into())]),
                ],
                100,
            )
            .unwrap();
        replica
            .local(vec![Change::Delete(envelope.rows[1].id)], 101)
            .unwrap();
        drop(replica);
        drop(SqlReplica::open(temp.db(), "r", "replicated", o(1), Limits::default()).unwrap());
        let mut tamper = temp.db();
        match corruption {
            "payload" => {
                tamper
                    .execute_params(
                        "UPDATE replicated SET payload=? WHERE identity=?",
                        &[
                            Value::Blob(vec![99]),
                            Value::Text(envelope.rows[2].id.to_string()),
                        ],
                    )
                    .unwrap();
            }
            "extra" => {
                tamper
                    .execute_sql("INSERT INTO replicated VALUES('zzzz',X'')")
                    .unwrap();
            }
            "missing" => {
                tamper
                    .execute_params(
                        "DELETE FROM replicated WHERE identity=?",
                        &[Value::Text(envelope.rows[2].id.to_string())],
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        drop(tamper);
        assert!(
            matches!(
                SqlReplica::open(temp.db(), "r", "replicated", o(1), Limits::default()),
                Err(DurableError::ProjectionMismatch)
            ),
            "{corruption}"
        );
    }
}
