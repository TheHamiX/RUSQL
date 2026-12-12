use rusql::{Limits, MemoryDatabase as Database, QueryResult, Value};
fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!(),
    }
}
#[test]
fn handles_rebind_current_schema_and_survive_database_cache_and_rollback() {
    let mut db = Database::new();
    let p = db.prepare_cached("SELECT n + ? FROM t").unwrap(); // syntax only
    assert!(db.execute_prepared(&p, &[Value::Integer(1)]).is_err());
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(5)")
        .unwrap();
    assert_eq!(
        rows(db.execute_prepared(&p, &[Value::Integer(2)]).unwrap()),
        vec![vec![Value::Integer(7)]]
    );
    db.execute_sql("BEGIN; ALTER TABLE t RENAME COLUMN n TO changed")
        .unwrap();
    assert!(db.execute_prepared(&p, &[Value::Integer(2)]).is_err());
    db.rollback().unwrap();
    db.clear_statement_cache();
    db.set_statement_cache_capacity(0);
    assert!(db.execute_prepared(&p, &[Value::Integer(2)]).is_ok());
    db.execute_sql("DROP TABLE t; CREATE TABLE t(other TEXT)")
        .unwrap();
    assert!(db.execute_prepared(&p, &[Value::Integer(2)]).is_err());
    drop(db);
    let mut other = Database::new();
    other
        .execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(20)")
        .unwrap();
    assert_eq!(
        rows(other.execute_prepared(&p, &[Value::Integer(3)]).unwrap()),
        vec![vec![Value::Integer(23)]]
    );
    let mut limited = Database::with_limits(Limits {
        max_sql_bytes: 3,
        ..Default::default()
    });
    assert!(limited.execute_prepared(&p, &[Value::Integer(1)]).is_err());
    assert!(limited.prepare("SELECT 1").is_err());
    assert!(limited.prepare_cached("SELECT 1").is_err());
}
#[test]
fn single_statement_requirement_and_fresh_values() {
    let mut db = Database::new();
    for sql in ["", "--comment", ";;", "SELECT 1;SELECT 2"] {
        assert!(db.prepare(sql).is_err());
        assert!(db.execute_params(sql, &[]).is_err());
    }
    let p = db.prepare(";; SELECT ? ;; -- ?").unwrap();
    for value in [
        Value::Null,
        Value::Blob(vec![0, 255]),
        Value::Text("hello".into()),
    ] {
        assert_eq!(
            rows(
                db.execute_prepared(&p, std::slice::from_ref(&value))
                    .unwrap()
            ),
            vec![vec![value]]
        );
    }
    for n in [2, 9] {
        assert_eq!(
            rows(db.execute_params("SELECT ?", &[Value::Integer(n)]).unwrap()),
            vec![vec![Value::Integer(n)]]
        );
    }
}
#[test]
fn binding_failure_does_not_mutate_transaction() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INTEGER); BEGIN").unwrap();
    db.execute_params("INSERT INTO t VALUES(?)", &[Value::Integer(1)])
        .unwrap();
    assert!(db
        .execute_params("INSERT INTO t VALUES(?),(?)", &[Value::Integer(2)])
        .is_err());
    assert!(db.in_transaction());
    assert_eq!(
        rows(db.execute_sql("SELECT * FROM t").unwrap().pop().unwrap()),
        vec![vec![Value::Integer(1)]]
    );
    db.rollback().unwrap();
    assert_eq!(
        rows(db.execute_sql("SELECT * FROM t").unwrap().pop().unwrap()),
        Vec::<Vec<Value>>::new()
    );
}

#[cfg(unix)]
#[test]
fn bound_file_save_failure_preserves_autocommit_and_active_commit() {
    let dir = std::env::temp_dir().join(format!("rusql_prepared_save_{}", std::process::id()));
    let offline = dir.with_extension("offline");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
    let insert = db.prepare("INSERT INTO t VALUES(?)").unwrap();
    let original = std::fs::read(&path).unwrap();
    std::fs::rename(&dir, &offline).unwrap();
    assert!(db.execute_prepared(&insert, &[Value::Integer(1)]).is_err());
    assert!(rows(db.execute_sql("SELECT * FROM t").unwrap().pop().unwrap()).is_empty());
    db.begin().unwrap();
    db.execute_prepared(&insert, &[Value::Integer(2)]).unwrap();
    assert!(db.commit().is_err());
    assert!(db.in_transaction());
    assert_eq!(
        rows(db.execute_sql("SELECT * FROM t").unwrap().pop().unwrap()),
        vec![vec![Value::Integer(2)]]
    );
    std::fs::rename(&offline, &dir).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    db.commit().unwrap();
    assert!(!db.in_transaction());
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        rows(db.execute_sql("SELECT * FROM t").unwrap().pop().unwrap()),
        vec![vec![Value::Integer(2)]]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
