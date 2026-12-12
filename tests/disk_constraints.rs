#![cfg(unix)]
// Run the existing independently reviewed cascade acceptance unchanged against
// the disk facade, using a tiny test adapter for ephemeral database ownership.
mod support {
    use std::ops::{Deref, DerefMut};
    pub struct Database {
        inner: Option<rusql::v2::disk::Database>,
        path: std::path::PathBuf,
    }
    impl Database {
        pub fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rusql-disk-cascade-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self {
                inner: Some(rusql::v2::disk::Database::open(path.join("db")).unwrap()),
                path,
            }
        }
    }
    impl Deref for Database {
        type Target = rusql::v2::disk::Database;
        fn deref(&self) -> &Self::Target {
            self.inner.as_ref().unwrap()
        }
    }
    impl DerefMut for Database {
        fn deref_mut(&mut self) -> &mut Self::Target {
            self.inner.as_mut().unwrap()
        }
    }
    impl Drop for Database {
        fn drop(&mut self) {
            drop(self.inner.take());
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
use rusql::{QueryResult, Value};
use support::Database;

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT")
    };
    rows
}

#[test]
fn swapped_parent_keys_update_untouched_self_links_and_preserve_payload() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON UPDATE CASCADE,label TEXT); INSERT INTO t VALUES(1,1,'a'),(2,2,'b')").unwrap();
    db.execute_sql("UPDATE t SET id=3-id,label=label || '!'")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,parent,label FROM t ORDER BY label"),
        vec![
            vec![
                Value::Integer(2),
                Value::Integer(2),
                Value::Text("a!".into())
            ],
            vec![
                Value::Integer(1),
                Value::Integer(1),
                Value::Text("b!".into())
            ],
        ]
    );
}

#[test]
fn explicit_child_reassignment_during_key_swap_is_not_recascaded() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON UPDATE CASCADE,label TEXT); INSERT INTO t VALUES(1,1,'a'),(2,2,'b'),(3,3,'c')").unwrap();
    db.execute_sql("UPDATE t SET id=4-id,parent=CASE WHEN id=1 THEN 2 ELSE 4-parent END")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,parent FROM t ORDER BY label"),
        vec![
            vec![Value::Integer(3), Value::Integer(2)],
            vec![Value::Integer(2), Value::Integer(2)],
            vec![Value::Integer(1), Value::Integer(1)],
        ]
    );
}

#[test]
fn key_swaps_follow_original_children_through_a_three_table_cycle() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a(id INT PRIMARY KEY REFERENCES c(id) ON UPDATE CASCADE,label TEXT); CREATE TABLE b(id INT PRIMARY KEY REFERENCES a(id) ON UPDATE CASCADE,label TEXT); CREATE TABLE c(id INT PRIMARY KEY REFERENCES b(id) ON UPDATE CASCADE,label TEXT); CREATE TABLE leaf(parent INT REFERENCES c(id) ON UPDATE CASCADE,label TEXT)").unwrap();
    db.execute_atomic("INSERT INTO a VALUES(1,'first'),(2,'second'); INSERT INTO b VALUES(1,'first'),(2,'second'); INSERT INTO c VALUES(1,'first'),(2,'second'); INSERT INTO leaf VALUES(1,'first'),(2,'second')").unwrap();
    db.execute_sql("UPDATE a SET id=3-id").unwrap();
    for table in ["a", "b", "c"] {
        assert_eq!(
            rows(&mut db, &format!("SELECT id FROM {table} ORDER BY label")),
            vec![vec![Value::Integer(2)], vec![Value::Integer(1)]],
            "{table}"
        );
    }
    assert_eq!(
        rows(&mut db, "SELECT parent FROM leaf ORDER BY label"),
        vec![vec![Value::Integer(2)], vec![Value::Integer(1)]]
    );
}

#[test]
fn cascade_deletions_keep_surviving_child_identity_after_compaction() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON DELETE CASCADE); INSERT INTO t VALUES(1,NULL),(2,1),(3,3),(4,2),(5,4); DELETE FROM t WHERE id=1").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(3), Value::Integer(3)]]
    );
}

#[test]
fn conflicting_cascade_assignments_roll_back_parent_and_child() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(a INT UNIQUE,b INT UNIQUE); CREATE TABLE c(n INT REFERENCES p(a) ON UPDATE CASCADE,FOREIGN KEY(n) REFERENCES p(b) ON UPDATE SET NULL); INSERT INTO p VALUES(1,1); INSERT INTO c VALUES(1)").unwrap();
    let error = db.execute_sql("UPDATE p SET a=2,b=3").unwrap_err();
    assert!(error.to_string().contains("conflicting"), "{error}");
    assert_eq!(
        rows(&mut db, "SELECT * FROM p"),
        vec![vec![Value::Integer(1), Value::Integer(1)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT * FROM c"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn conflicting_actions_at_different_depths_roll_back_every_table() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE mid(id INT PRIMARY KEY REFERENCES p(id) ON UPDATE CASCADE); CREATE TABLE c(n INT REFERENCES p(id) ON UPDATE CASCADE,FOREIGN KEY(n) REFERENCES mid(id) ON UPDATE SET NULL); INSERT INTO p VALUES(1); INSERT INTO mid VALUES(1); INSERT INTO c VALUES(1)").unwrap();
    let error = db.execute_sql("UPDATE p SET id=2").unwrap_err();
    assert!(error.to_string().contains("conflicting"), "{error}");
    assert_eq!(
        rows(
            &mut db,
            "SELECT id FROM p UNION ALL SELECT id FROM mid UNION ALL SELECT n FROM c"
        ),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(1)],
            vec![Value::Integer(1)]
        ]
    );
}

#[test]
fn composite_cascade_target_can_finish_changing_in_later_rounds() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE bridge(n INT PRIMARY KEY REFERENCES p(id) ON UPDATE CASCADE); CREATE TABLE pair(a INT REFERENCES p(id) ON UPDATE CASCADE,b INT REFERENCES bridge(n) ON UPDATE CASCADE,PRIMARY KEY(a,b)); CREATE TABLE leaf(x INT,y INT,FOREIGN KEY(x,y) REFERENCES pair(a,b) ON UPDATE CASCADE); INSERT INTO p VALUES(1); INSERT INTO bridge VALUES(1); INSERT INTO pair VALUES(1,1); INSERT INTO leaf VALUES(1,1); UPDATE p SET id=2").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM leaf"),
        vec![vec![Value::Integer(2), Value::Integer(2)]]
    );
}

#[test]
fn converging_scalar_and_composite_paths_allow_transient_different_demands() {
    for constraints in [
        "FOREIGN KEY(y) REFERENCES bridge(n) ON UPDATE CASCADE,FOREIGN KEY(x,y) REFERENCES pair(a,b) ON UPDATE CASCADE",
        "FOREIGN KEY(x,y) REFERENCES pair(a,b) ON UPDATE CASCADE,FOREIGN KEY(y) REFERENCES bridge(n) ON UPDATE CASCADE",
    ] {
        let mut db = Database::new();
        db.execute_sql(&format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE bridge(n INT PRIMARY KEY REFERENCES p(id) ON UPDATE CASCADE); CREATE TABLE pair(a INT REFERENCES p(id) ON UPDATE CASCADE,b INT REFERENCES bridge(n) ON UPDATE CASCADE,PRIMARY KEY(a,b)); CREATE TABLE leaf(x INT,y INT,{constraints}); INSERT INTO p VALUES(1); INSERT INTO bridge VALUES(1); INSERT INTO pair VALUES(1,1); INSERT INTO leaf VALUES(1,1)")).unwrap();
        db.execute_sql("UPDATE p SET id=2").unwrap();
        assert_eq!(
            rows(&mut db, "SELECT * FROM leaf"),
            vec![vec![Value::Integer(2), Value::Integer(2)]],
            "{constraints}"
        );
    }
}

#[test]
fn cascade_delete_dominates_column_actions_in_every_constraint_order() {
    for actions in [
        ["CASCADE", "SET NULL", "SET DEFAULT"],
        ["CASCADE", "SET DEFAULT", "SET NULL"],
        ["SET NULL", "CASCADE", "SET DEFAULT"],
        ["SET NULL", "SET DEFAULT", "CASCADE"],
        ["SET DEFAULT", "CASCADE", "SET NULL"],
        ["SET DEFAULT", "SET NULL", "CASCADE"],
    ] {
        let mut db = Database::new();
        let constraints = actions
            .map(|action| format!("FOREIGN KEY(n) REFERENCES p(id) ON DELETE {action}"))
            .join(",");
        db.execute_sql(&format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT DEFAULT 0,{constraints}); INSERT INTO p VALUES(0),(1); INSERT INTO c VALUES(1)")).unwrap();
        db.execute_sql("DELETE FROM p WHERE id=1").unwrap();
        assert!(rows(&mut db, "SELECT * FROM c").is_empty(), "{actions:?}");
        assert_eq!(
            rows(&mut db, "SELECT * FROM p"),
            vec![vec![Value::Integer(0)]]
        );
    }
}

#[test]
fn later_cascade_delete_discards_transient_column_conflicts() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE mid(id INT PRIMARY KEY REFERENCES p(id) ON DELETE CASCADE); CREATE TABLE c(n INT DEFAULT 0,FOREIGN KEY(n) REFERENCES p(id) ON DELETE SET NULL,FOREIGN KEY(n) REFERENCES p(id) ON DELETE SET DEFAULT,FOREIGN KEY(n) REFERENCES mid(id) ON DELETE CASCADE); INSERT INTO p VALUES(0),(1); INSERT INTO mid VALUES(0),(1); INSERT INTO c VALUES(1)").unwrap();
    db.execute_sql("DELETE FROM p WHERE id=1").unwrap();
    assert!(rows(&mut db, "SELECT * FROM c").is_empty());
    assert_eq!(
        rows(&mut db, "SELECT * FROM mid"),
        vec![vec![Value::Integer(0)]]
    );
}

#[test]
fn later_cascade_delete_discards_transient_not_null_violation() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE mid(id INT PRIMARY KEY REFERENCES p(id) ON DELETE CASCADE); CREATE TABLE c(n INT NOT NULL,FOREIGN KEY(n) REFERENCES p(id) ON DELETE SET NULL,FOREIGN KEY(n) REFERENCES mid(id) ON DELETE CASCADE); INSERT INTO p VALUES(1); INSERT INTO mid VALUES(1); INSERT INTO c VALUES(1)").unwrap();
    db.execute_sql("DELETE FROM p WHERE id=1").unwrap();
    assert!(rows(&mut db, "SELECT * FROM c").is_empty());
    assert!(rows(&mut db, "SELECT * FROM mid").is_empty());
    assert!(rows(&mut db, "SELECT * FROM p").is_empty());
}

#[test]
fn later_cascade_delete_discards_transient_unique_violation_and_rebuilds_indexes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE mid(id INT PRIMARY KEY REFERENCES p(id) ON DELETE CASCADE); CREATE TABLE c(id INT PRIMARY KEY,n INT DEFAULT 0 UNIQUE,FOREIGN KEY(n) REFERENCES p(id) ON DELETE SET DEFAULT,FOREIGN KEY(n) REFERENCES mid(id) ON DELETE CASCADE); INSERT INTO p VALUES(0),(1); INSERT INTO mid VALUES(0),(1); INSERT INTO c VALUES(0,0),(1,1)").unwrap();
    db.execute_sql("DELETE FROM p WHERE id=1").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c WHERE n=0"),
        vec![vec![Value::Integer(0), Value::Integer(0)]]
    );
    assert!(rows(&mut db, "SELECT * FROM c WHERE n=1").is_empty());
    db.execute_sql("INSERT INTO p VALUES(1); INSERT INTO mid VALUES(1); INSERT INTO c VALUES(1,1)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c WHERE n=1"),
        vec![vec![Value::Integer(1), Value::Integer(1)]]
    );
}

#[test]
fn surviving_not_null_and_unique_violations_still_roll_back_cascades() {
    for (definition, child_rows) in [
        ("n INT NOT NULL REFERENCES p(id) ON DELETE SET NULL", "(1)"),
        (
            "n INT DEFAULT 0 UNIQUE REFERENCES p(id) ON DELETE SET DEFAULT",
            "(0),(1)",
        ),
    ] {
        let mut db = Database::new();
        db.execute_sql(&format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c({definition}); INSERT INTO p VALUES(0),(1); INSERT INTO c VALUES{child_rows}")).unwrap();
        let before = rows(&mut db, "SELECT * FROM c ORDER BY n");
        assert!(db.execute_sql("DELETE FROM p WHERE id=1").is_err());
        assert_eq!(rows(&mut db, "SELECT * FROM c ORDER BY n"), before);
        assert_eq!(
            rows(&mut db, "SELECT * FROM p WHERE id=1"),
            vec![vec![Value::Integer(1)]]
        );
    }
}

#[test]
fn surviving_child_rejects_disagreeing_delete_actions_in_both_orders() {
    for actions in [["SET NULL", "SET DEFAULT"], ["SET DEFAULT", "SET NULL"]] {
        let mut db = Database::new();
        let constraints = actions
            .map(|action| format!("FOREIGN KEY(n) REFERENCES p(id) ON DELETE {action}"))
            .join(",");
        db.execute_sql(&format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT DEFAULT 0,{constraints}); INSERT INTO p VALUES(0),(1); INSERT INTO c VALUES(1)")).unwrap();
        let error = db.execute_sql("DELETE FROM p WHERE id=1").unwrap_err();
        assert!(error.to_string().contains("conflicting"), "{error}");
        assert_eq!(
            rows(&mut db, "SELECT * FROM c"),
            vec![vec![Value::Integer(1)]]
        );
        assert_eq!(
            rows(&mut db, "SELECT * FROM p ORDER BY id"),
            vec![vec![Value::Integer(0)], vec![Value::Integer(1)]]
        );
    }
}

#[test]
fn mixed_cascade_delete_and_set_null_remap_update_positions() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY,remove INT REFERENCES p(id) ON DELETE CASCADE,clear INT REFERENCES p(id) ON DELETE SET NULL); INSERT INTO p VALUES(1),(2); INSERT INTO c VALUES(10,1,2),(11,2,1),(12,2,2); DELETE FROM p WHERE id=1").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c ORDER BY id"),
        vec![
            vec![Value::Integer(11), Value::Integer(2), Value::Null],
            vec![Value::Integer(12), Value::Integer(2), Value::Integer(2)],
        ]
    );
}

#[test]
fn invalid_explicit_child_reassignment_still_rolls_back_statement() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON UPDATE CASCADE); INSERT INTO t VALUES(1,1),(2,2)").unwrap();
    assert!(db.execute_sql("UPDATE t SET id=3-id,parent=99").is_err());
    assert_eq!(
        rows(&mut db, "SELECT * FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)],
        ]
    );
}
