#![cfg(unix)]

use rusql::v2::disk::Database;
use rusql::{QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-disk-facade-review-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn failed_autocommit_encoding_discards_private_schema_and_releases_writer() {
    for atomic in [false, true] {
        let temp = Temp::new();
        let mut options = Database::default_options();
        options.max_wal_payload_bytes = 1;
        let mut db = Database::open_with_options(temp.file(), options).unwrap();
        let mut other = db.connect().unwrap();
        let sequence = db.snapshot().unwrap().commit_seq();
        let result = if atomic {
            db.execute_atomic("CREATE TABLE hidden(n INT)")
        } else {
            db.execute_sql("CREATE TABLE hidden(n INT)")
        };
        assert!(result.is_err());
        assert!(!db.in_transaction(), "atomic={atomic}");
        assert!(db.query("SELECT * FROM hidden").is_err());
        assert_eq!(db.snapshot().unwrap().commit_seq(), sequence);
        other.begin().unwrap();
        other.rollback().unwrap();
    }
}

#[test]
fn failed_bulk_autocommit_encoding_discards_private_rows_and_releases_writer() {
    let temp = Temp::new();
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_sql("CREATE TABLE t(n INT)").unwrap();
    }
    let mut options = Database::default_options();
    options.max_wal_payload_bytes = 1;
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    let mut other = db.connect().unwrap();
    assert!(db
        .bulk_insert("t", &[], [Ok(vec![Value::Integer(7)])])
        .is_err());
    assert!(!db.in_transaction());
    assert!(db.query("SELECT * FROM t").unwrap().next().is_none());
    other.begin().unwrap();
    other.rollback().unwrap();
}

#[test]
fn explicit_commit_encoding_error_keeps_transaction_available_for_rollback() {
    let temp = Temp::new();
    let mut options = Database::default_options();
    options.max_wal_payload_bytes = 1;
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    db.begin().unwrap();
    db.execute_sql("CREATE TABLE pending(n INT)").unwrap();
    assert!(db.commit().is_err());
    assert!(db.in_transaction());
    assert!(db.query("SELECT * FROM pending").is_ok());
    db.rollback().unwrap();
    assert!(db.query("SELECT * FROM pending").is_err());
}

#[test]
fn parameter_and_cross_connection_prepared_routes_obey_sql_size_limit() {
    let temp = Temp::new();
    let mut options = Database::default_options();
    options.limits.max_sql_bytes = 8;
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    let sql = "SELECT 123456789 AS result";
    assert!(db.prepare(sql).is_err());
    assert!(db.execute_sql(sql).is_err());
    assert!(db.execute_params(sql, &[]).is_err());
    let prepared = rusql::MemoryDatabase::new().prepare(sql).unwrap();
    assert!(db.execute_prepared(&prepared, &[]).is_err());
    assert_eq!(
        db.execute_params("SELECT 1", &[]).unwrap(),
        QueryResult::Select {
            columns: vec!["1".into()],
            rows: vec![vec![Value::Integer(1)]]
        }
    );
}

#[test]
fn cancellation_rejects_empty_mutations_without_opening_a_transaction() {
    let temp = Temp::new();
    let options = Database::default_options();
    let cancellation = options.cancellation.clone();
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    db.execute_sql("CREATE TABLE empty(n INT)").unwrap();
    let sequence = db.snapshot().unwrap().commit_seq();
    cancellation.cancel();
    for sql in ["DELETE FROM empty", "UPDATE empty SET n=1"] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
        assert!(!db.in_transaction());
        assert_eq!(db.snapshot().unwrap().commit_seq(), sequence);
    }
    assert!(db.bulk_insert("empty", &[], []).is_err());
    assert!(!db.in_transaction());
    assert_eq!(db.snapshot().unwrap().commit_seq(), sequence);
    cancellation.reset();
    db.execute_sql("INSERT INTO empty VALUES(7)").unwrap();
}

#[test]
fn cancelled_explicit_commit_can_be_rolled_back_and_empty_reads_obey_control() {
    let temp = Temp::new();
    let options = Database::default_options();
    let cancellation = options.cancellation.clone();
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    db.begin().unwrap();
    db.execute_sql("CREATE TABLE pending(n INT)").unwrap();
    cancellation.cancel();
    assert!(db.commit().is_err());
    assert!(db.in_transaction());
    assert!(db.query("SELECT * FROM pending").is_err());
    db.rollback().unwrap();
    assert!(!db.in_transaction());
    cancellation.reset();
    assert!(db.query("SELECT * FROM pending").is_err());
    db.execute_sql("CREATE TABLE empty(n INT)").unwrap();
    cancellation.cancel();
    assert!(db.execute_sql("SELECT * FROM empty").is_err());
    assert!(db.query("SELECT * FROM empty").is_err());
    cancellation.reset();
    assert!(db.query("SELECT * FROM empty").unwrap().next().is_none());
}

#[test]
fn read_only_atomic_and_pinned_snapshot_do_not_admit_writer_or_revalidate_rows() {
    let temp = Temp::new();
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_sql("CREATE TABLE t(n INT PRIMARY KEY)").unwrap();
        db.bulk_insert("t", &[], (0..100).map(|n| Ok(vec![Value::Integer(n)])))
            .unwrap();
    }
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 20;
    let mut reader = Database::open_with_options(temp.file(), options).unwrap();
    let pinned = reader.snapshot().unwrap();
    let sequence = pinned.commit_seq();
    let mut writer = reader.connect().unwrap();
    writer.begin().unwrap();
    assert!(reader.execute_atomic("SELECT 1; SELECT 2").is_ok());
    assert!(!reader.in_transaction());
    assert!(writer.in_transaction());
    assert_eq!(reader.snapshot().unwrap().commit_seq(), sequence);
    assert_eq!(pinned.commit_seq(), sequence);
    writer.rollback().unwrap();
}

#[test]
fn cached_syntax_rebinds_on_schema_change_and_does_not_capture_values_or_temps() {
    let temp = Temp::new();
    let mut db = Database::open(temp.file()).unwrap();
    db.set_statement_cache_capacity(2);
    let mut peer = db.connect().unwrap();
    let prepared = db.prepare_cached("SELECT * FROM t WHERE id=?").unwrap();
    assert!(db.query_prepared(&prepared, &[Value::Integer(1)]).is_err());
    peer.execute_sql("CREATE TABLE t(id INT); INSERT INTO t VALUES (1),(2)")
        .unwrap();
    let read = |conn: &Database, id| {
        conn.query_prepared(&prepared, &[Value::Integer(id)])
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
    };
    assert_eq!(read(&db, 1), vec![Value::Integer(1)]);
    db.execute_sql("CREATE TEMP TABLE t(id INT, label TEXT); INSERT INTO t VALUES(2, 'local')")
        .unwrap();
    assert_eq!(
        read(&db, 2),
        vec![Value::Integer(2), Value::Text("local".into())]
    );
    assert_eq!(read(&peer, 2), vec![Value::Integer(2)]);
    db.clear_statement_cache();
    db.set_statement_cache_capacity(0);
    peer.execute_sql("ALTER TABLE t ADD COLUMN extra INT DEFAULT 42")
        .unwrap();
    assert_eq!(read(&peer, 1), vec![Value::Integer(1), Value::Integer(42)]);
}

#[test]
fn indexed_writes_validate_only_changes_under_a_small_work_budget() {
    let temp = Temp::new();
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_atomic("CREATE TABLE t(id INT PRIMARY KEY, n INT UNIQUE, note TEXT NOT NULL, CHECK(n > 0)); CREATE TABLE unrelated(v INT)").unwrap();
        db.bulk_insert(
            "unrelated",
            &[],
            (0..250).map(|n| Ok(vec![Value::Integer(n)])),
        )
        .unwrap();
    }
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 80;
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    db.execute_atomic("INSERT INTO t VALUES(1,3,'A'),(2,4,'B'); UPDATE t SET n=7-n")
        .unwrap();
    db.begin().unwrap();
    for bad in [
        "UPDATE t SET n=0 WHERE id=1",
        "UPDATE t SET n=3 WHERE id=1",
        "UPDATE t SET note=NULL WHERE id=1",
        "UPDATE t SET n=5",
        "INSERT INTO t VALUES(3,3,'C')",
    ] {
        assert!(db.execute_sql(bad).is_err(), "{bad}");
    }
    db.execute_sql("UPDATE t SET note='C' WHERE id=1; DELETE FROM t WHERE id=2")
        .unwrap();
    db.commit().unwrap();
    drop(db);
    let db = Database::open(temp.file()).unwrap();
    assert_eq!(
        db.query("SELECT * FROM t")
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        vec![vec![
            Value::Integer(1),
            Value::Integer(4),
            Value::Text("C".into())
        ]]
    );
}

#[test]
fn redundant_nonunique_index_cannot_disable_a_composite_unique_constraint() {
    let temp = Temp::new();
    let mut db = Database::open(temp.file()).unwrap();
    db.execute_atomic("CREATE TABLE t(a INT,b INT,UNIQUE(a,b)); CREATE INDEX ix ON t(a,b); INSERT INTO t VALUES (1,2),(1,3)").unwrap();
    assert!(db.execute_sql("UPDATE t SET b=2").is_err());
    assert!(db
        .bulk_insert("t", &[], [Ok(vec![Value::Integer(1), Value::Integer(3)])])
        .is_err());
}

#[test]
fn primary_lookup_projects_once_with_current_bindings_schema_and_limits() {
    let temp = Temp::new();
    let sql = "SELECT a.label AS name, a.v FROM t a WHERE a.id=:id";
    let prepared;
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, label TEXT, v INT); INSERT INTO t VALUES(1,'first',10),(2,'second',20)").unwrap();
        prepared = db.prepare(sql).unwrap();
    }
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 4;
    let db = Database::open_with_options(temp.file(), options).unwrap();
    for (id, label) in [(2, "second"), (1, "first")] {
        let mut cursor = db
            .query_prepared_named(&prepared, &[(":id", Value::Integer(id))])
            .unwrap();
        assert_eq!(cursor.columns(), ["name", "a.v"]);
        assert_eq!(
            cursor.next().unwrap().unwrap(),
            vec![Value::Text(label.into()), Value::Integer(10 * id)]
        );
        assert!(cursor.next().is_none());
    }
    assert_eq!(
        db.query_prepared(&prepared, &[Value::Integer(3)])
            .unwrap()
            .count(),
        0
    );
    assert!(db.query_prepared(&prepared, &[]).is_err());
    assert!(db.query("SELECT bad FROM t WHERE id=666").is_err());
    let token = db.cancellation_token();
    let mut cursor = db.query_prepared(&prepared, &[Value::Integer(1)]).unwrap();
    token.cancel();
    assert!(cursor.next().unwrap().is_err());
    assert!(cursor.next().is_none());
    drop(db);
    let mut options = Database::default_options();
    options.query_limits.max_intermediate_bytes = 2;
    let db = Database::open_with_options(temp.file(), options).unwrap();
    assert!(db.query_prepared(&prepared, &[Value::Integer(1)]).is_err());
    drop(db);
    let mut db = Database::open(temp.file()).unwrap();
    db.execute_sql("DROP TABLE t; CREATE TABLE t(v INT, label TEXT, id INT PRIMARY KEY); INSERT INTO t VALUES(9,'new',1)").unwrap();
    assert_eq!(
        db.query_prepared(&prepared, &[Value::Integer(1)])
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Text("new".into()), Value::Integer(9)]
    );
}

#[test]
fn indexed_foreign_key_checks_and_cascades_fit_a_linear_work_budget() {
    let temp = Temp::new();
    let n = 512i64;
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_atomic("CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(id INTEGER PRIMARY KEY, parent INT REFERENCES p(id) ON DELETE CASCADE); CREATE INDEX partial_c ON c(parent) WHERE id<0; CREATE INDEX parent_id ON c(parent)").unwrap();
        db.bulk_insert("p", &[], (0..n).map(|i| Ok(vec![Value::Integer(i)])))
            .unwrap();
    }
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 16_000;
    let mut db = Database::open_with_options(temp.file(), options).unwrap();
    db.bulk_insert(
        "c",
        &[],
        (0..n).map(|i| Ok(vec![Value::Integer(i), Value::Integer(n - 1 - i)])),
    )
    .unwrap();
    let failure = db
        .execute_sql("INSERT INTO c VALUES(700,9000)")
        .unwrap_err();
    assert!(failure.message.contains("foreign key"), "{failure}");
    db.execute_sql("DELETE FROM p WHERE id>=256").unwrap();
    assert_eq!(db.query("SELECT * FROM c").unwrap().count(), 256);
    assert_eq!(
        db.query("SELECT * FROM c WHERE parent>=256")
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn large_unique_values_use_bounded_scratch_and_recheck_full_keys() {
    let temp = Temp::new();
    let mut db = Database::open(temp.file()).unwrap();
    db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB, s TEXT, n INTEGER); CREATE UNIQUE INDEX ub ON t(b, s COLLATE NOCASE) WHERE n>0").unwrap();
    db.set_spill_config(rusql::v2::spill::Config {
        run_bytes: 512,
        max_row_bytes: 256,
        merge_fan_in: 3,
    });
    let row = |n: i64, b: u8, s: &str, active| {
        Ok(vec![
            Value::Integer(n),
            Value::Blob(vec![b; 8192]),
            Value::Text(s.into()),
            Value::Integer(active),
        ])
    };
    db.bulk_insert("t", &[], (0..96).map(|i| row(i, i as u8, "test", 1)))
        .unwrap();
    db.bulk_insert("t", &[], [row(97, 1, "TEST", 0), row(98, 1, "other", 1)])
        .unwrap();
    let error = db
        .bulk_insert("t", &[], [row(99, 1, "tEsT", 1)])
        .unwrap_err();
    assert!(error.message.contains("unique"), "{error}");
    db.bulk_insert("t", &[], [row(99, 1, "another", 1)])
        .unwrap();
    assert_eq!(db.snapshot().unwrap().scan_table("t").unwrap().count(), 99);
}

#[test]
fn keyset_pages_use_bounded_work_and_skip_unprojected_overflow_values() {
    let temp = Temp::new();
    {
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_sql(
            "CREATE TABLE docs(payload BLOB, id INTEGER PRIMARY KEY, flag INT);
            CREATE INDEX aaa ON docs(id) WHERE id<0",
        )
        .unwrap();
        db.bulk_insert(
            "docs",
            &[],
            (-512..512).rev().map(|n| {
                Ok(vec![
                    Value::Blob(vec![42; 1024]),
                    Value::Integer(n),
                    Value::Integer(n % 2),
                ])
            }),
        )
        .unwrap();
        db.execute_sql("DELETE FROM docs WHERE id=-103").unwrap();
    }
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 80;
    options.query_limits.max_intermediate_bytes = 256;
    let db = Database::open_with_options(temp.file(), options).unwrap();
    let prepared = db
        .prepare("SELECT id FROM docs WHERE id < ? ORDER BY id DESC LIMIT 3")
        .unwrap();
    for (bound, expected) in [
        (-101, vec![-102, -104, -105]),
        (1, vec![0, -1, -2]),
        (-512, vec![]),
        (i64::MAX, vec![511, 510, 509]),
    ] {
        let rows = db
            .query_prepared(&prepared, &[Value::Integer(bound)])
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            expected
                .into_iter()
                .map(|v| vec![Value::Integer(v)])
                .collect::<Vec<_>>()
        );
    }
    let plan = db
        .query("EXPLAIN QUERY PLAN SELECT id FROM docs ORDER BY id DESC LIMIT 3")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(
        matches!(&plan[3],Value::Text(s) if s.contains("COVERING INDEX") && s.contains("DESC")),
        "{plan:?}"
    );
    assert!(db
        .query("SELECT payload FROM docs ORDER BY id LIMIT 3")
        .is_err());
    assert!(db
        .query("SELECT flag AS id FROM docs ORDER BY id LIMIT 3")
        .is_err());
}
