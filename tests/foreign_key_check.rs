use rusql::{Database, MemoryDatabase, QueryResult, Value};
use std::sync::atomic::{AtomicU32, Ordering};

fn disk(tag: &str) -> (std::path::PathBuf, Database) {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rusql-fk-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).unwrap();
    let db = Database::open(dir.join("db")).unwrap();
    (dir, db)
}

fn result(results: Vec<QueryResult>) -> Vec<Vec<Value>> {
    let QueryResult::Select { columns, rows } = results.into_iter().last().unwrap() else {
        panic!("expected rows")
    };
    assert_eq!(columns, ["table", "rowid", "parent", "fkid"]);
    rows
}

fn violation(child: &str, id: i64, parent: &str, fk: i64) -> Vec<Value> {
    vec![
        Value::Text(child.into()),
        Value::Integer(id),
        Value::Text(parent.into()),
        Value::Integer(fk),
    ]
}

const SETUP: &str = "CREATE TABLE p(a TEXT COLLATE NOCASE, b INT, PRIMARY KEY(a,b));
    CREATE TABLE q(k INT PRIMARY KEY);
    CREATE TABLE c(id INTEGER PRIMARY KEY,x TEXT, y INT, z INT REFERENCES q(k),
        CONSTRAINT composite FOREIGN KEY(x,y) REFERENCES p ON UPDATE CASCADE ON DELETE CASCADE);
    CREATE INDEX c_binary ON c(x,y);
    INSERT INTO p VALUES('Alice',1);
    INSERT INTO q VALUES(2);";

macro_rules! verify_check {
    ($db:expr) => {{
        let db=&mut $db;
        db.execute_sql(SETUP).unwrap();
        db.execute_sql("PRAGMA foreign_keys=OFF; INSERT INTO c VALUES(10,'alice',1,2),(12,NULL,9,2),(17,'bob',1,3),(22,'Alice',2,NULL);
            CREATE TABLE f(id INTEGER PRIMARY KEY, n INTEGER REFERENCES absent(id)); INSERT INTO f VALUES (88,NULL),(89,7)").unwrap();
        let expected=vec![violation("c",17,"p",0),violation("c",17,"q",1),violation("c",22,"p",0)];
        assert_eq!(result(db.execute_sql("PRAGMA foreign_key_check('C')").unwrap()),expected);
        let mut all=expected.clone();
        all.push(violation("f",89,"absent",0));
        assert_eq!(result(db.execute_sql("PRAGMA foreign_key_check").unwrap()),all);
        db.execute_sql("PRAGMA foreign_keys=ON").unwrap();
        assert_eq!(result(db.execute_sql("PRAGMA foreign_key_check(c)").unwrap()),expected);
        assert!(result(db.execute_sql("PRAGMA foreign_key_check(q)").unwrap()).is_empty());
        assert!(db.execute_sql("PRAGMA foreign_key_check(no_such_table)").is_err());
        assert!(db.execute_sql("PRAGMA foreign_key_check(1)").is_err());
        let QueryResult::Select{rows: list,..}=db.execute_sql("PRAGMA foreign_key_list(c)").unwrap().remove(0) else{panic!()};
        assert_eq!(list.len(),3);
        for row in &expected {
            assert!(list.iter().any(|key| key[0]==row[3] && key[2]==row[2]));
        }
        db.execute_sql("PRAGMA foreign_keys=OFF; BEGIN; DELETE FROM c WHERE id>12; DELETE FROM f").unwrap();
        assert!(result(db.execute_sql("PRAGMA foreign_key_check").unwrap()).is_empty());
        db.execute_sql("ROLLBACK").unwrap();
        assert_eq!(result(db.execute_sql("PRAGMA foreign_key_check").unwrap()),all);
    }};
}

macro_rules! verify_actions {
    ($db:expr) => {{
        let db=&mut $db;
        db.execute_sql(SETUP).unwrap();
        db.execute_sql("INSERT INTO c VALUES(10,'ALICE',1,2),(11,'alice',NULL,2)").unwrap();
        assert!(db.execute_sql("INSERT INTO c VALUES(12,'wrong',1,2)").is_err());
        db.execute_sql("UPDATE p SET a='ALICE'").unwrap();
        db.execute_sql("UPDATE p SET a='Beta' WHERE b=1").unwrap();
        let QueryResult::Select{rows,..}=db.execute_sql("SELECT x FROM c ORDER BY id").unwrap().remove(0) else{panic!()};
        assert_eq!(rows,vec![vec![Value::Text("Beta".into())],vec![Value::Text("alice".into())]]);
        db.execute_sql("DELETE FROM p").unwrap();
        let QueryResult::Select{rows,..}=db.execute_sql("SELECT id FROM c").unwrap().remove(0) else{panic!()};
        assert_eq!(rows,vec![vec![Value::Integer(11)]]);
        db.execute_sql("CREATE TABLE a(k TEXT COLLATE RTRIM UNIQUE); CREATE TABLE b(s TEXT REFERENCES a(k) ON DELETE RESTRICT);
                       INSERT INTO a VALUES('x  '); INSERT INTO b VALUES('x')").unwrap();
        assert!(db.execute_sql("DELETE FROM a").is_err());
    }};
}

#[test]
fn memory_check() {
    verify_check!(MemoryDatabase::new());
}
#[test]
fn v2_check() {
    verify_check!(rusql::v2::MemoryDatabase::new());
}
#[test]
fn disk_check_and_reopen() {
    let (dir, mut db) = disk("report");
    verify_check!(db);
    drop(db);
    let db = Database::open(dir.join("db")).unwrap();
    assert_eq!(db.query("PRAGMA foreign_key_check").unwrap().count(), 4);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn memory_collated_parent() {
    verify_actions!(MemoryDatabase::new());
}
#[test]
fn v2_collated_parent() {
    verify_actions!(rusql::v2::MemoryDatabase::new());
}
#[test]
fn disk_collated_parent() {
    let (dir, mut db) = disk("collation");
    verify_actions!(db);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn staged_references_and_transaction_boundaries_never_hide_an_orphan() {
    let (dir, mut db) = disk("stage");
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,p INT REFERENCES t(id));
        BEGIN; INSERT INTO t VALUES(1,NULL); INSERT INTO t VALUES(2,2); INSERT INTO t VALUES(3,2)",
    )
    .unwrap();
    let before = db.snapshot().unwrap();
    db.savepoint("s").unwrap();
    db.execute_batch("INSERT INTO t VALUES(4,3); INSERT INTO t VALUES(5,4)")
        .unwrap();
    db.rollback_to_savepoint("s").unwrap();
    assert!(db.execute_batch("INSERT INTO t VALUES(6,4)").is_err());
    db.release_savepoint("s").unwrap();
    db.execute_atomic("INSERT INTO t VALUES(7,6); INSERT INTO t VALUES(6,3)")
        .unwrap();
    assert!(db.execute_atomic("INSERT INTO t VALUES(8,9)").is_err());
    db.restore_sql("INSERT INTO t VALUES(10,11); INSERT INTO t VALUES(11,6);".as_bytes())
        .unwrap();
    assert!(db
        .restore_sql("INSERT INTO t VALUES(12,13);".as_bytes())
        .is_err());
    db.execute_sql("INSERT INTO t VALUES(14,7); PRAGMA foreign_keys=OFF; INSERT INTO t VALUES(15,16); PRAGMA foreign_keys=ON").unwrap();
    assert!(db.commit().is_err());
    assert_eq!(
        result(db.execute_sql("PRAGMA foreign_key_check").unwrap()),
        [violation("t", 15, "t", 0)]
    );
    assert!(before
        .query("PRAGMA foreign_key_check")
        .unwrap()
        .next()
        .is_none());
    db.execute_sql("INSERT INTO t VALUES(16,14)").unwrap();
    db.commit().unwrap();
    assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 10);
    assert!(result(db.execute_sql("PRAGMA foreign_key_check").unwrap()).is_empty());
    drop((before, db));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reporting_honors_output_work_and_cancellation_limits() {
    let (dir, mut db) = disk("limits");
    db.execute_batch("CREATE TABLE p(k INT PRIMARY KEY); CREATE TABLE c(id INTEGER PRIMARY KEY, k INT REFERENCES p); PRAGMA foreign_keys=OFF; INSERT INTO c VALUES(8,1),(11,1),(55,1)").unwrap();
    drop(db);
    for (rows, bytes, steps, message) in [
        (2, 1024, 100, "row limit"),
        (10, 8, 100, "byte limit"),
        (10, 1024, 2, "work limit"),
    ] {
        let mut options = rusql::v2::Options::default();
        options.execution_limits.max_output_rows = rows;
        options.execution_limits.max_output_bytes = bytes;
        options.execution_limits.max_work_steps = steps;
        let db = Database::open_with_options(dir.join("db"), options).unwrap();
        let Err(err) = db.query("PRAGMA foreign_key_check") else {
            panic!("expected {message}")
        };
        assert!(err.message.contains(message), "{err}");
        db.cancellation_token().cancel();
        assert!(db.query("PRAGMA foreign_key_check").is_err());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn long_parent_keys_never_validate_from_a_digest_alone() {
    let (dir, mut db) = disk("long");
    db.execute_batch("CREATE TABLE parent(k TEXT COLLATE NOCASE PRIMARY KEY); CREATE TABLE child(id INTEGER PRIMARY KEY, v TEXT REFERENCES parent(k)); BEGIN").unwrap();
    let text = "Key".repeat(150);
    db.execute_params(
        "INSERT INTO parent VALUES(?1)",
        &[Value::Text(text.clone())],
    )
    .unwrap();
    db.execute_params(
        "INSERT INTO child VALUES(500,?1)",
        &[Value::Text(text.to_lowercase())],
    )
    .unwrap();
    assert!(db
        .execute_params(
            "INSERT INTO child VALUES(501,?1)",
            &[Value::Text(format!("{text}!"))]
        )
        .is_err());
    db.commit().unwrap();
    assert!(result(db.execute_sql("PRAGMA foreign_key_check").unwrap()).is_empty());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parent_requires_an_unconditional_unique_key_with_declared_collations() {
    let (dir, mut db) = disk("schema");
    db.execute_batch(
        "CREATE TABLE p(x TEXT, y INT); CREATE UNIQUE INDEX filtered ON p(x) WHERE y=1",
    )
    .unwrap();
    let create = "CREATE TABLE c(v TEXT REFERENCES p(x))";
    assert!(
        db.execute_sql(create).is_err(),
        "partial index does not cover all parents"
    );
    db.execute_batch("DROP INDEX filtered; CREATE UNIQUE INDEX folded ON p(x COLLATE NOCASE)")
        .unwrap();
    assert!(
        db.execute_sql(create).is_err(),
        "wrong collation changes uniqueness"
    );
    db.execute_batch("DROP INDEX folded; CREATE UNIQUE INDEX expression ON p(x,abs(y))")
        .unwrap();
    assert!(db.execute_sql(create).is_err(), "a prefix is not unique");
    db.execute_batch("CREATE UNIQUE INDEX exact ON p(x)")
        .unwrap();
    db.execute_batch(create).unwrap();
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
