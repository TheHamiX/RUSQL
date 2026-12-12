#![cfg(unix)]

use rusql::{QueryResult, Value};

struct Database {
    inner: Option<rusql::v2::disk::Database>,
    directory: std::path::PathBuf,
}

impl Database {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "rusql-disk-constraint-review-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let inner = rusql::v2::disk::Database::open(directory.join("db")).unwrap();
        Self {
            inner: Some(inner),
            directory,
        }
    }

    fn reopen(&mut self) {
        drop(self.inner.take());
        self.inner = Some(rusql::v2::disk::Database::open(self.directory.join("db")).unwrap());
    }
}

impl std::ops::Deref for Database {
    type Target = rusql::v2::disk::Database;

    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Database {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner.as_mut().unwrap()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        drop(self.inner.take());
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().remove(0) else {
        panic!("expected SELECT");
    };
    rows
}

#[test]
fn integer_parent_update_cascades_into_real_child_column() {
    let sql = "CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id REAL REFERENCES p(id) ON UPDATE CASCADE); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1)";
    let mut memory = rusql::MemoryDatabase::new();
    memory.execute_sql(sql).unwrap();
    memory.execute_sql("UPDATE p SET id=2").unwrap();
    let mut db = Database::new();
    db.execute_sql(sql).unwrap();
    let before = db.snapshot().unwrap();
    let ids = before.row_ids("c").unwrap();
    db.execute_sql("UPDATE p SET id=2").unwrap();
    let result = rows(&mut db, "SELECT id FROM c");
    assert!(
        matches!(&result[..], [row] if matches!(&row[..], [Value::Real(value)] if *value == 2.0))
    );
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    db.checkpoint().unwrap();
    drop(before);
    db.reopen();
    assert_eq!(rows(&mut db, "SELECT id FROM c"), result);
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
}

#[test]
fn immediate_restrict_cannot_be_bypassed_by_another_cascade_route() {
    for actions in [["CASCADE", "RESTRICT"], ["RESTRICT", "CASCADE"]] {
        let constraints = actions
            .map(|action| format!("FOREIGN KEY(n) REFERENCES p(id) ON DELETE {action}"))
            .join(",");
        let sql = format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT,{constraints}); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1)");
        let mut memory = rusql::MemoryDatabase::new();
        memory.execute_sql(&sql).unwrap();
        assert!(memory.execute_sql("DELETE FROM p").is_err());
        let mut db = Database::new();
        db.execute_sql(&sql).unwrap();
        let ids = db.snapshot().unwrap().row_ids("c").unwrap();
        assert!(db.execute_sql("DELETE FROM p").is_err(), "{actions:?}");
        assert_eq!(
            rows(&mut db, "SELECT * FROM p"),
            vec![vec![Value::Integer(1)]]
        );
        assert_eq!(
            rows(&mut db, "SELECT * FROM c"),
            vec![vec![Value::Integer(1)]]
        );
        assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    }
}

#[test]
fn empty_forward_reference_does_not_block_unrelated_mutation() {
    let sql = "CREATE TABLE later(n INT REFERENCES absent(id)); CREATE TABLE other(n INT); INSERT INTO other VALUES(1); UPDATE other SET n=2; DELETE FROM other";
    let mut memory = rusql::MemoryDatabase::new();
    memory.execute_sql(sql).unwrap();
    let mut db = Database::new();
    db.execute_sql(sql).unwrap();
    assert!(rows(&mut db, "SELECT * FROM other").is_empty());
    db.execute_sql("INSERT INTO later VALUES(NULL)").unwrap();
    assert!(db.execute_sql("INSERT INTO later VALUES(1)").is_err());
    db.execute_sql("CREATE TABLE absent(id INT PRIMARY KEY); INSERT INTO absent VALUES(1); INSERT INTO later VALUES(1)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM later ORDER BY n"),
        vec![vec![Value::Null], vec![Value::Integer(1)]]
    );
}

#[test]
fn direct_child_delete_and_reassignment_do_not_trigger_restrict() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON UPDATE RESTRICT ON DELETE RESTRICT); INSERT INTO t VALUES(1,1),(2,2)").unwrap();
    db.execute_sql("UPDATE t SET id=3-id,parent=3-parent")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)]
        ]
    );
    db.execute_sql("DELETE FROM t").unwrap();
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
}

#[test]
fn failed_cascade_savepoint_preserves_prior_work_ids_and_snapshot() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY,n INT CHECK(n<3) REFERENCES p(id) ON UPDATE CASCADE); CREATE INDEX lookup ON c(n); INSERT INTO p VALUES(1); INSERT INTO c VALUES(10,1)").unwrap();
    let pinned = db.snapshot().unwrap();
    let ids = pinned.row_ids("c").unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO p VALUES(2)").unwrap();
    assert!(db.execute_sql("UPDATE p SET id=3 WHERE id=1").is_err());
    assert!(db.in_transaction());
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert_eq!(
        rows(&mut db, "SELECT id FROM p ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM c WHERE n=1"),
        vec![vec![Value::Integer(10)]]
    );
    assert!(rows(&mut db, "SELECT id FROM c WHERE n=3").is_empty());
    db.commit().unwrap();
    assert_eq!(pinned.row_ids("c").unwrap(), ids);
    let QueryResult::Select { rows: old_rows, .. } =
        pinned.execute_sql("SELECT id FROM p").unwrap().remove(0)
    else {
        panic!("expected SELECT");
    };
    assert_eq!(old_rows, vec![vec![Value::Integer(1)]]);
    drop(pinned);
    db.reopen();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert_eq!(
        rows(&mut db, "SELECT id FROM p ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM c WHERE n=1"),
        vec![vec![Value::Integer(10)]]
    );
}

#[test]
fn cascade_delete_and_set_default_preserve_surviving_row_ids() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY,remove INT REFERENCES p(id) ON DELETE CASCADE,reset INT DEFAULT 0 REFERENCES p(id) ON DELETE SET DEFAULT); CREATE INDEX lookup ON c(reset); INSERT INTO p VALUES(0),(1),(2); INSERT INTO c VALUES(10,1,2),(11,2,1),(12,2,2)").unwrap();
    let before = db.snapshot().unwrap();
    let ids = before.row_ids("c").unwrap();
    db.execute_sql("DELETE FROM p WHERE id=1").unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids[1..]);
    assert_eq!(
        rows(&mut db, "SELECT id,reset FROM c ORDER BY id"),
        vec![
            vec![Value::Integer(11), Value::Integer(0)],
            vec![Value::Integer(12), Value::Integer(2)]
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM c WHERE reset=0"),
        vec![vec![Value::Integer(11)]]
    );
    assert!(rows(&mut db, "SELECT id FROM c WHERE reset=1").is_empty());
    drop(before);
    db.reopen();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids[1..]);
    assert_eq!(
        rows(&mut db, "SELECT id FROM c WHERE reset=0"),
        vec![vec![Value::Integer(11)]]
    );
}

#[test]
fn cascade_depth_boundary_and_rejected_chain_preserve_identity() {
    for count in [64, 70] {
        let mut db = Database::new();
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON DELETE CASCADE)",
        )
        .unwrap();
        let mut insert = "INSERT INTO t VALUES(0,NULL)".to_owned();
        for n in 1..count {
            insert.push_str(&format!(",({n},{})", n - 1));
        }
        db.execute_sql(&insert).unwrap();
        let ids = db.snapshot().unwrap().row_ids("t").unwrap();
        let result = db.execute_sql("DELETE FROM t WHERE id=0");
        if count == 64 {
            result.unwrap();
            assert!(rows(&mut db, "SELECT * FROM t").is_empty());
        } else {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("cascade") && error.contains("limit"),
                "{error}"
            );
            assert_eq!(
                rows(&mut db, "SELECT COUNT(*) FROM t"),
                vec![vec![Value::Integer(70)]]
            );
            assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids);
            db.reopen();
            assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids);
            assert_eq!(
                rows(&mut db, "SELECT COUNT(*) FROM t"),
                vec![vec![Value::Integer(70)]]
            );
        }
    }
}
