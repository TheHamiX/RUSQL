use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT")
    };
    rows
}

#[test]
fn derived_sources_reject_outer_correlation_even_inside_scalar_queries() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    let result = db.execute_sql("SELECT (SELECT d.n FROM (SELECT t.n AS n) d) FROM t");
    assert!(
        result.is_err(),
        "nonlateral derived source accepted: {result:?}"
    );
}

#[test]
fn self_referential_cascade_does_not_reapply_update_to_new_keys() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, label TEXT, FOREIGN KEY(id) REFERENCES t(id) ON UPDATE CASCADE); INSERT INTO t VALUES(1,'a'),(2,'b')").unwrap();
    db.execute_sql("UPDATE t SET id=3-id").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,label FROM t ORDER BY label"),
        vec![
            vec![Value::Integer(2), Value::Text("a".into())],
            vec![Value::Integer(1), Value::Text("b".into())],
        ]
    );
}

#[test]
fn self_referential_cascade_preserves_explicitly_updated_self_links() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, parent INT REFERENCES t(id) ON UPDATE CASCADE, label TEXT); INSERT INTO t VALUES(1,1,'a'),(2,2,'b')").unwrap();
    db.execute_sql("UPDATE t SET id=3-id,parent=3-parent")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,parent,label FROM t ORDER BY label"),
        vec![
            vec![
                Value::Integer(2),
                Value::Integer(2),
                Value::Text("a".into())
            ],
            vec![
                Value::Integer(1),
                Value::Integer(1),
                Value::Text("b".into())
            ],
        ]
    );
}

#[test]
fn exists_compound_projection_elision_keeps_arm_widths_compatible() {
    let mut db = Database::new();
    assert_eq!(
        rows(&mut db, "SELECT EXISTS(SELECT 1,2 UNION ALL SELECT 3,4)"),
        vec![vec![Value::Boolean(true)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT EXISTS(SELECT 1,2 UNION SELECT 3,4 LIMIT 0)"
        ),
        vec![vec![Value::Boolean(false)]]
    );
}

#[test]
fn prepared_nested_compounds_share_slots_and_preserve_blobs_and_nulls() {
    let mut db = Database::new();
    let p = db.prepare("WITH c(n) AS (SELECT :blob UNION ALL SELECT ?3) SELECT (SELECT n FROM c WHERE n IS NOT NULL) AS n UNION ALL SELECT :blob UNION SELECT ?4 ORDER BY n").unwrap();
    assert_eq!(p.parameter_count(), 4);
    assert_eq!(p.parameter_name(1), Some(":blob"));
    let result = db
        .execute_prepared(
            &p,
            &[
                Value::Blob(vec![0, 255]),
                Value::Null,
                Value::Null,
                Value::Null,
            ],
        )
        .unwrap();
    assert_eq!(
        result,
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Null], vec![Value::Blob(vec![0, 255])]]
        }
    );
}
