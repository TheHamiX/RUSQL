#[cfg(unix)]
use rusql::ExecutionLimits;
use rusql::{v2, QueryResult, Value};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
static SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
struct Temp(PathBuf);
#[cfg(unix)]
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql-orchestration-v2-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("db")
    }
}
#[cfg(unix)]
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rows(db: &mut v2::MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT")
    };
    rows
}

#[test]
#[cfg(unix)]
fn constrained_schema_only_alterations_and_renames_recover_with_ids() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE p(a INT,b INT,PRIMARY KEY(a,b)); CREATE TABLE c(a INT,b INT,n INT,FOREIGN KEY(a,b) REFERENCES p(a,b)); INSERT INTO p VALUES(1,2); INSERT INTO c VALUES(1,2,7)").unwrap();
    let before = db.snapshot().unwrap();
    let ids = before.row_ids("c").unwrap();
    let table = before.table_id("p").unwrap();
    let column = before.column_id("p", "a").unwrap();
    db.execute_atomic("ALTER TABLE c ADD CONSTRAINT positive CHECK(n>0); ALTER TABLE p RENAME TO parent; ALTER TABLE parent RENAME COLUMN a TO key_a; ALTER TABLE c ADD COLUMN extra INT DEFAULT 3 CHECK(extra>0)").unwrap();
    drop(db);
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert_eq!(db.snapshot().unwrap().table_id("parent").unwrap(), table);
    assert_eq!(
        db.snapshot().unwrap().column_id("parent", "key_a").unwrap(),
        column
    );
    assert!(db.execute_sql("INSERT INTO c VALUES(1,2,0,3)").is_err());
    assert!(db.execute_sql("INSERT INTO c VALUES(9,2,1,3)").is_err());
    assert!(db.execute_sql("UPDATE c SET extra=0").is_err());
    db.execute_sql("ALTER TABLE c DROP CONSTRAINT positive; ALTER TABLE c DROP COLUMN n")
        .unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c"),
        vec![vec![
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(3)
        ]]
    );
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert!(db.execute_sql("DELETE FROM parent").is_err());
}

#[test]
fn with_cascade_receipts_keep_duplicate_survivor_ids_and_failed_statement_is_private() {
    let mut db = v2::MemoryDatabase::new();
    db.execute_atomic("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id) ON DELETE CASCADE); CREATE TABLE g(id INT REFERENCES p(id) ON DELETE CASCADE); INSERT INTO p VALUES(1),(2),(3); INSERT INTO c VALUES(1),(1),(2),(2),(3); INSERT INTO g VALUES(1),(2),(2),(3)").unwrap();
    let before = db.snapshot().unwrap();
    let c = before.row_ids("c").unwrap();
    let g = before.row_ids("g").unwrap();
    db.begin().unwrap();
    db.execute_sql("WITH doomed(n) AS (SELECT 1) DELETE FROM p WHERE id IN (SELECT n FROM doomed)")
        .unwrap();
    assert!(db.execute_atomic("WITH doomed(n) AS (SELECT 2) DELETE FROM p WHERE id IN (SELECT n FROM doomed); INSERT INTO c VALUES(99)").is_err());
    db.commit().unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), c[2..]);
    assert_eq!(db.snapshot().unwrap().row_ids("g").unwrap(), g[1..]);
    db.execute_sql("WITH doomed(n) AS (SELECT 2) DELETE FROM p WHERE id IN (SELECT n FROM doomed)")
        .unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), c[4..]);
    assert_eq!(db.snapshot().unwrap().row_ids("g").unwrap(), g[3..]);
    assert_eq!(before.row_ids("c").unwrap(), c);
}

#[test]
fn atomic_savepoint_checks_final_foreign_keys_before_returning_success() {
    let mut db = v2::MemoryDatabase::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id))")
        .unwrap();
    db.begin().unwrap();
    assert!(db
        .execute_atomic("WITH v(n) AS (SELECT 1) INSERT INTO c SELECT n FROM v")
        .is_err());
    assert!(rows(&mut db, "SELECT * FROM c").is_empty());
    db.execute_atomic(
        "WITH v(n) AS (SELECT 1) INSERT INTO c SELECT n FROM v; INSERT INTO p VALUES(1)",
    )
    .unwrap();
    db.commit().unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
#[cfg(unix)]
fn read_only_atomic_batch_uses_query_work_without_revalidating_unrelated_rows() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut db = v2::MemoryDatabase::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id))",
        )
        .unwrap();
        for id in 0..30 {
            db.execute_atomic(&format!(
                "INSERT INTO p VALUES({id}); INSERT INTO c VALUES({id})"
            ))
            .unwrap();
        }
    }
    let mut db = v2::MemoryDatabase::open_with_options(
        &path,
        v2::Options {
            execution_limits: ExecutionLimits {
                max_work_steps: 20,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let expected = vec![QueryResult::Select {
        columns: vec!["1".into()],
        rows: vec![vec![Value::Integer(1)]],
    }];
    assert_eq!(db.execute_sql("SELECT 1").unwrap(), expected);
    assert_eq!(db.execute_atomic("SELECT 1").unwrap(), expected);
    assert!(!db.in_transaction());
    db.begin().unwrap();
    assert!(db.execute_atomic("SELECT 1").is_ok());
    assert!(db.in_transaction());
    db.rollback().unwrap();
}

#[test]
#[cfg(unix)]
fn final_atomic_write_validation_obeys_work_bounds_and_restores_savepoint() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut db = v2::MemoryDatabase::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id))",
        )
        .unwrap();
        for id in 0..30 {
            db.execute_atomic(&format!(
                "INSERT INTO p VALUES({id}); INSERT INTO c VALUES({id})"
            ))
            .unwrap();
        }
    }
    let mut db = v2::MemoryDatabase::open_with_options(
        &path,
        v2::Options {
            execution_limits: ExecutionLimits {
                max_work_steps: 20,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let old_schema = db.snapshot().unwrap().schema_version();
    for explicit in [false, true] {
        if explicit {
            db.begin().unwrap();
        }
        let error = db.execute_atomic("CREATE TABLE extra(n INT)").unwrap_err();
        assert!(error.message.contains("work limit"), "{error}");
        assert_eq!(db.snapshot().unwrap().schema_version(), old_schema);
        assert!(db.execute_sql("SELECT * FROM extra").is_err());
        if explicit {
            db.rollback().unwrap();
        }
    }
}

#[test]
fn repeated_self_cascade_rounds_and_failed_nested_statements_keep_survivor_ids() {
    let mut db = v2::MemoryDatabase::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON DELETE CASCADE); INSERT INTO t VALUES(1,NULL),(2,1),(3,2),(4,NULL),(5,4)").unwrap();
    let ids = db.snapshot().unwrap().row_ids("t").unwrap();
    db.begin().unwrap();
    assert!(db.execute_atomic("WITH doomed(n) AS (SELECT 1) DELETE FROM t WHERE id IN (SELECT n FROM doomed); INSERT INTO t VALUES(9,99)").is_err());
    db.execute_sql("WITH doomed(n) AS (SELECT 1) DELETE FROM t WHERE id IN (SELECT n FROM doomed)")
        .unwrap();
    db.commit().unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids[3..]);
    db.execute_sql(
        "UPDATE t SET id=id+10,parent=CASE WHEN parent IS NULL THEN NULL ELSE parent+10 END",
    )
    .unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids[3..]);
}

#[test]
#[cfg(unix)]
fn mixed_real_bit_and_row_changes_survive_wal_and_constraint_schema_changes() {
    fn bits(db: &mut v2::MemoryDatabase) -> Vec<u64> {
        rows(db, "SELECT n FROM t ORDER BY id")
            .into_iter()
            .map(|r| match r[0] {
                Value::Real(value) => value.to_bits(),
                _ => panic!("REAL expected"),
            })
            .collect()
    }
    let temp = Temp::new();
    let path = temp.file();
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,n REAL,CONSTRAINT valid CHECK(id>0)); INSERT INTO t VALUES(1,-0.0),(2,1.0)").unwrap();
    let nan = 0x7ff8_0000_0000_0011;
    db.begin().unwrap();
    db.execute_sql("UPDATE t SET n=0.0 WHERE id=1").unwrap();
    db.execute_params(
        "UPDATE t SET n=? WHERE id=2",
        &[Value::Real(f64::from_bits(nan))],
    )
    .unwrap();
    db.commit().unwrap();
    drop(db);
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    assert_eq!(bits(&mut db), vec![0, nan]);
    db.execute_sql("ALTER TABLE t RENAME COLUMN n TO r; ALTER TABLE t RENAME COLUMN r TO n")
        .unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let mut db = v2::MemoryDatabase::open(&path).unwrap();
    assert_eq!(bits(&mut db), vec![0, nan]);
}
