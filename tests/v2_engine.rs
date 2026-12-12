use rusql::{
    v2::{ErrorKind, MemoryDatabase as Database, Options},
    QueryResult, Value,
};
use std::time::Duration;

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!("SELECT expected"),
    }
}
fn query(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    rows(db.execute_sql(sql).unwrap().pop().unwrap())
}

#[test]
fn duplicate_rows_and_primary_key_updates_keep_real_identities() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER, value TEXT); INSERT INTO t VALUES (1, 'same'), (2, 'same'), (2, 'same')").unwrap();
    let before = db.snapshot().unwrap();
    let ids = before.row_ids("t").unwrap();
    assert_eq!(ids.len(), 3);
    assert_ne!(ids[1], ids[2]);
    db.execute_sql("DELETE FROM t WHERE id = 1; UPDATE t SET id = 7")
        .unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids[1..]);
    db.execute_sql("INSERT INTO t VALUES (7, 'same')").unwrap();
    let after = db.snapshot().unwrap().row_ids("t").unwrap();
    assert!(after[2] > ids[2]);
    assert_eq!(before.row_ids("t").unwrap(), ids);
}

#[test]
fn table_and_column_identity_survive_rename_and_are_not_reused_after_drop() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT)")
        .unwrap();
    let old = db.snapshot().unwrap();
    db.execute_atomic("ALTER TABLE a RENAME TO b; ALTER TABLE b RENAME COLUMN v TO text; ALTER TABLE b ADD COLUMN more INTEGER").unwrap();
    let renamed = db.snapshot().unwrap();
    assert_eq!(old.table_id("a").unwrap(), renamed.table_id("b").unwrap());
    assert_eq!(
        old.column_id("a", "v").unwrap(),
        renamed.column_id("b", "text").unwrap()
    );
    assert!(renamed.schema_version() > old.schema_version());
    db.execute_sql("DROP TABLE b; CREATE TABLE b (id INTEGER)")
        .unwrap();
    assert_ne!(
        renamed.table_id("b").unwrap(),
        db.snapshot().unwrap().table_id("b").unwrap()
    );
}

#[test]
fn snapshots_and_reader_transactions_are_isolated_and_writer_reads_own_changes() {
    let mut writer = Database::new();
    writer
        .execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let snapshot = writer.snapshot().unwrap();
    let mut reader = writer.connect();
    reader.begin().unwrap();
    writer.begin().unwrap();
    writer.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(
        query(&mut writer, "SELECT COUNT(*) FROM t")[0][0],
        Value::Integer(2)
    );
    assert_eq!(
        query(&mut reader, "SELECT COUNT(*) FROM t")[0][0],
        Value::Integer(1)
    );
    writer.commit().unwrap();
    assert_eq!(
        query(&mut reader, "SELECT COUNT(*) FROM t")[0][0],
        Value::Integer(1)
    );
    assert_eq!(
        rows(
            snapshot
                .execute_sql("SELECT COUNT(*) FROM t")
                .unwrap()
                .pop()
                .unwrap()
        )[0][0],
        Value::Integer(1)
    );
    reader.commit().unwrap();
    assert_eq!(
        query(&mut reader, "SELECT COUNT(*) FROM t")[0][0],
        Value::Integer(2)
    );
}

#[test]
fn writer_lease_and_stale_snapshot_reject_without_effect() {
    let mut first = Database::new();
    first.execute_sql("CREATE TABLE t (id INTEGER)").unwrap();
    let mut other = first.connect();
    other.begin().unwrap();
    first.begin().unwrap();
    first.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(
        other
            .execute_sql("INSERT INTO t VALUES (2)")
            .unwrap_err()
            .kind,
        ErrorKind::Busy
    );
    first.commit().unwrap();
    assert_eq!(
        other
            .execute_sql("INSERT INTO t VALUES (2)")
            .unwrap_err()
            .kind,
        ErrorKind::RetryConflict
    );
    other.rollback().unwrap();
    assert_eq!(
        query(&mut first, "SELECT * FROM t"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn failed_atomic_batch_and_statement_keep_prior_private_writes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES (2); INSERT INTO t VALUES (1)")
        .is_err());
    assert!(db.execute_sql("INSERT INTO t VALUES (3), (1)").is_err());
    assert_eq!(
        query(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    db.commit().unwrap();
    assert_eq!(
        query(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn dropped_writer_releases_lease_and_rolls_back() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER)").unwrap();
    {
        let mut writer = db.connect();
        writer.begin().unwrap();
        writer.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    }
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(
        query(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(2)]]
    );
}

#[test]
fn prepared_handles_rebind_names_and_snapshot_reads_are_thread_safe() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    let p = db.prepare("SELECT id FROM t WHERE id = :id").unwrap();
    assert_eq!(
        rows(
            db.execute_prepared_named(&p, &[(":id", Value::Integer(1))])
                .unwrap()
        )
        .len(),
        1
    );
    let snapshot = db.snapshot().unwrap();
    let thread = std::thread::spawn(move || snapshot.execute_sql("SELECT * FROM t").unwrap());
    assert_eq!(thread.join().unwrap().len(), 1);
    db.execute_sql("ALTER TABLE t RENAME COLUMN id TO other")
        .unwrap();
    assert!(db
        .execute_prepared_named(&p, &[(":id", Value::Integer(1))])
        .is_err());
}

#[test]
fn retention_budget_and_age_block_writes_then_release() {
    let mut db = Database::with_options(Options {
        max_retained_bytes: 0,
        ..Options::default()
    });
    db.execute_sql("CREATE TABLE t (id INTEGER)").unwrap();
    let pinned = db.snapshot().unwrap();
    assert_eq!(
        db.execute_sql("INSERT INTO t VALUES (1)").unwrap_err().kind,
        ErrorKind::ResourceLimit
    );
    drop(pinned);
    db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    let mut aged = Database::with_options(Options {
        max_snapshot_age: Duration::ZERO,
        ..Options::default()
    });
    let pinned = aged.snapshot().unwrap();
    assert_eq!(
        aged.execute_sql("CREATE TABLE t (id INTEGER)")
            .unwrap_err()
            .kind,
        ErrorKind::Busy
    );
    drop(pinned);
    aged.execute_sql("CREATE TABLE t (id INTEGER)").unwrap();
}

#[test]
fn concurrent_readers_observe_whole_commits_and_retention_reclaims() {
    let mut db = Database::new();
    db.execute_atomic("CREATE TABLE t (id INTEGER PRIMARY KEY, version INTEGER); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0), (4, 0)").unwrap();
    let oldest = db.snapshot().unwrap();
    let mut handles = Vec::new();
    for _ in 0..3 {
        let mut connection = db.connect();
        handles.push(std::thread::spawn(move || {
            for _ in 0..100 {
                let row = query(
                    &mut connection,
                    "SELECT MIN(version), MAX(version), COUNT(*) FROM t",
                )
                .remove(0);
                assert_eq!(row[0], row[1]);
                assert_eq!(row[2], Value::Integer(4));
            }
        }));
    }
    for version in 1..30 {
        db.execute_params("UPDATE t SET version = ?", &[Value::Integer(version)])
            .unwrap();
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let metrics = db.snapshot_metrics().unwrap();
    assert_eq!(metrics.oldest_snapshot_seq, Some(oldest.commit_seq()));
    assert!(metrics.retained_bytes > 0);
    drop(oldest);
    assert_eq!(db.snapshot_metrics().unwrap().retained_bytes, 0);
}

#[test]
fn scalar_sql_results_and_errors_match_legacy_reference() {
    let mut v2 = Database::new();
    let mut legacy = rusql::MemoryDatabase::new();
    let setup = "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER UNIQUE, b BLOB); INSERT INTO t VALUES (1, 10, X'00FF'), (2, 20, X'AB'), (3, NULL, NULL); CREATE INDEX ix ON t (v)";
    assert_eq!(
        v2.execute_atomic(setup).unwrap(),
        legacy.execute_atomic(setup).unwrap()
    );
    let cases = [
        "UPDATE t SET v = CASE WHEN id = 1 THEN 20 WHEN id = 2 THEN 10 ELSE NULL END",
        "SELECT id, v, b FROM t ORDER BY v DESC, id",
        "UPDATE t SET v = 10 WHERE id = 2",
        "SELECT missing FROM t WHERE 0",
        "DELETE FROM t WHERE id = 2 AND v = 10",
        "ALTER TABLE t ADD COLUMN extra TEXT DEFAULT 'default'",
        "ALTER TABLE t DROP COLUMN extra",
        "SELECT COUNT(*), SUM(v), MIN(v), MAX(v) FROM t",
        "SELECT v, COUNT(*) FROM t GROUP BY v ORDER BY v",
        "SELECT id FROM t WHERE NULL OR id = 1 LIMIT 0",
    ];
    for sql in cases {
        match (v2.execute_sql(sql), legacy.execute_sql(sql)) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{sql}"),
            (Err(a), Err(b)) => assert_eq!(a.message, b.message, "{sql}"),
            (a, b) => panic!("different outcomes for {sql}: {a:?} / {b:?}"),
        }
    }
}

#[test]
fn snapshot_cursor_retains_original_schema_rows_and_pin() {
    use rusql::query::cursor::CursorLimits;
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (2), (3)")
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    let schema = snapshot.schema_version();
    let mut cursor = snapshot
        .query_cursor(
            "SELECT id FROM t WHERE id > 1",
            CursorLimits {
                batch_rows: 1,
                ..CursorLimits::default()
            },
        )
        .unwrap();
    drop(snapshot);
    db.execute_sql("ALTER TABLE t RENAME COLUMN id TO other; UPDATE t SET other=9")
        .unwrap();
    assert_eq!(cursor.schema_version(), schema);
    let first = cursor.next_batch().unwrap().unwrap();
    assert_eq!(first.to_rows(), vec![vec![Value::Integer(2)]]);
    drop(first);
    let second = cursor.next_batch().unwrap().unwrap();
    assert_eq!(second.to_rows(), vec![vec![Value::Integer(3)]]);
    drop(second);
    assert!(cursor.next_batch().unwrap().is_none());
    drop(cursor);
    assert_eq!(db.snapshot_metrics().unwrap().retained_bytes, 0);
}

#[test]
fn snapshot_created_after_writer_admission_cannot_bypass_retention_limit() {
    let mut db = Database::with_options(Options {
        max_retained_bytes: 0,
        ..Options::default()
    });
    db.execute_sql("CREATE TABLE t (id INTEGER)").unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(db.commit().unwrap_err().kind, ErrorKind::ResourceLimit);
    assert_eq!(
        snapshot.execute_sql("SELECT COUNT(*) FROM t").unwrap()[0],
        QueryResult::Select {
            columns: vec!["count(*)".into()],
            rows: vec![vec![Value::Integer(0)]]
        }
    );
    drop(snapshot);
    db.commit().unwrap();
}

#[test]
fn large_schema_defaults_are_charged_to_snapshot_retention() {
    let mut db = Database::with_options(Options {
        max_retained_bytes: 4096,
        ..Options::default()
    });
    let sql = format!("CREATE TABLE t (v TEXT DEFAULT '{}')", "x".repeat(8192));
    db.execute_sql(&sql).unwrap();
    let _snapshot = db.snapshot().unwrap();
    assert_eq!(
        db.execute_sql("INSERT INTO t VALUES ('small')")
            .unwrap_err()
            .kind,
        ErrorKind::ResourceLimit
    );
}

#[test]
fn current_sql_composition_runs_on_database_and_immutable_snapshot() {
    let mut db = Database::new();
    db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, n INTEGER); WITH q AS (SELECT 1 AS id, 5 AS n UNION ALL SELECT 2, 6) INSERT INTO t SELECT * FROM q").unwrap();
    let snapshot = db.snapshot().unwrap();
    let sql = "WITH q AS (SELECT id, n FROM t) SELECT n FROM (SELECT * FROM q) AS d WHERE EXISTS(SELECT id FROM t AS x WHERE x.id = d.id) UNION ALL SELECT 99 ORDER BY n";
    assert_eq!(
        query(&mut db, sql),
        vec![
            vec![Value::Integer(5)],
            vec![Value::Integer(6)],
            vec![Value::Integer(99)]
        ]
    );
    assert_eq!(
        rows(snapshot.execute_sql(sql).unwrap().pop().unwrap()),
        query(&mut db, sql)
    );
    let prepared = db
        .prepare("WITH q AS (SELECT n FROM t WHERE id = ?) SELECT n FROM q UNION ALL SELECT 10")
        .unwrap();
    assert_eq!(
        rows(
            snapshot
                .execute_prepared(&prepared, &[Value::Integer(2)])
                .unwrap()
        ),
        vec![vec![Value::Integer(6)], vec![Value::Integer(10)]]
    );
    assert_eq!(snapshot.row_ids("t").unwrap().len(), 2);
    assert!(snapshot
        .execute_sql("WITH q AS (SELECT 1) DELETE FROM t")
        .is_err());
}

#[test]
fn constraint_executor_preserves_cascades_and_row_identities() {
    let mut db = Database::new();
    db.execute_atomic("CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE child(p INTEGER REFERENCES parent(id) ON DELETE CASCADE, n INTEGER CHECK(n > 0)); INSERT INTO parent VALUES(1),(2); INSERT INTO child VALUES(1,1),(2,2),(2,2)").unwrap();
    let ids = db.snapshot().unwrap().row_ids("child").unwrap();
    db.execute_sql("WITH q AS (SELECT 1 AS id) DELETE FROM parent WHERE id IN (SELECT id FROM q)")
        .unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("child").unwrap(), ids[1..]);
    assert!(db.execute_sql("INSERT INTO child VALUES(99,1)").is_err());
    assert!(db.execute_sql("UPDATE child SET n = 0").is_err());
    db.execute_sql("INSERT INTO child VALUES(2,2)").unwrap();
    let after = db.snapshot().unwrap().row_ids("child").unwrap();
    assert_eq!(&after[..2], &ids[1..]);
    assert!(after[2] > ids[2]);
}

#[test]
fn atomic_batches_defer_no_action_and_validate_before_publication() {
    let mut db = Database::new();
    db.execute_atomic("CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(p INTEGER REFERENCES p(id)); INSERT INTO c VALUES(1); INSERT INTO p VALUES(1)").unwrap();
    let old = db.snapshot().unwrap();
    assert!(db
        .execute_atomic("INSERT INTO p VALUES(2); INSERT INTO c VALUES(3)")
        .is_err());
    assert_eq!(db.snapshot().unwrap().commit_seq(), old.commit_seq());
    assert_eq!(
        db.snapshot().unwrap().row_ids("p").unwrap(),
        old.row_ids("p").unwrap()
    );
    assert!(db.execute_sql("DELETE FROM p WHERE id = 1").is_err());
    db.execute_atomic("DELETE FROM p WHERE id = 1; DELETE FROM c WHERE p = 1")
        .unwrap();
    assert!(db.snapshot().unwrap().row_ids("p").unwrap().is_empty());
    db.execute_sql("CREATE TABLE r(p INTEGER REFERENCES p(id) ON DELETE RESTRICT); INSERT INTO p VALUES(2); INSERT INTO r VALUES(2)").unwrap();
    assert!(db
        .execute_atomic("DELETE FROM p WHERE id = 2; DELETE FROM r")
        .is_err());
}

#[test]
fn constraint_alter_and_with_insert_select_keep_column_and_row_ids() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INTEGER); INSERT INTO t VALUES(1)")
        .unwrap();
    let old = db.snapshot().unwrap();
    db.execute_sql("ALTER TABLE t ADD COLUMN n INTEGER DEFAULT 7 CHECK(n > 0); ALTER TABLE t ADD CONSTRAINT pk PRIMARY KEY(id)").unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(
        snapshot.column_id("t", "id").unwrap(),
        old.column_id("t", "id").unwrap()
    );
    assert_ne!(
        snapshot.column_id("t", "n").unwrap(),
        snapshot.column_id("t", "id").unwrap()
    );
    db.execute_sql("WITH q AS (SELECT 2 AS id) INSERT INTO t(id) SELECT id FROM q")
        .unwrap();
    let after = db.snapshot().unwrap().row_ids("t").unwrap();
    assert_eq!(after[0], old.row_ids("t").unwrap()[0]);
    assert!(after[1] > after[0]);
    assert!(db.execute_sql("INSERT INTO t(id) VALUES(2)").is_err());
}

#[test]
fn work_cancellation_and_output_limits_apply_to_current_sql_routes() {
    let mut db = Database::with_options(Options {
        execution_limits: rusql::ExecutionLimits {
            max_work_steps: 8,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(db
        .execute_sql("WITH q AS (SELECT 1 AS n UNION ALL SELECT 2) SELECT * FROM q")
        .is_err());
    let mut db = Database::with_options(Options {
        execution_limits: rusql::ExecutionLimits {
            max_output_rows: 1,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(db.execute_sql("SELECT 1 UNION ALL SELECT 2").is_err());
    let token = db.cancellation_token();
    let snapshot = db.snapshot().unwrap();
    token.cancel();
    assert!(db.execute_sql("SELECT 1").is_err());
    assert!(snapshot.execute_sql("SELECT 1").is_err());
    assert!(db.execute_atomic("CREATE TABLE t(n INTEGER)").is_err());
    token.reset();
    db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
}

#[test]
fn large_check_constraints_are_charged_to_snapshot_retention() {
    let mut db = Database::with_options(Options {
        max_retained_bytes: 4096,
        ..Default::default()
    });
    db.execute_sql(&format!(
        "CREATE TABLE t(v TEXT CHECK(v <> '{}'))",
        "x".repeat(16_384)
    ))
    .unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(
        db.execute_sql("INSERT INTO t VALUES('ok')")
            .unwrap_err()
            .kind,
        ErrorKind::ResourceLimit
    );
    drop(snapshot);
    db.execute_sql("INSERT INTO t VALUES('ok')").unwrap();
}
