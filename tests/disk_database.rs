#![cfg(unix)]

use rusql::v2::disk::Database;
use rusql::{QueryResult, Value};

#[test]
fn disk_sql_reopens_and_keeps_snapshots_without_catalog_rows() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY,p INT REFERENCES p(id) ON UPDATE CASCADE ON DELETE CASCADE); INSERT INTO p VALUES(1); INSERT INTO c VALUES(2,1)").unwrap();
    let before = db.snapshot().unwrap();
    assert_eq!(before.resident_row_count(), 0);
    db.execute_sql("UPDATE p SET id=3").unwrap();
    let expected = vec![QueryResult::Select {
        columns: vec!["p".into()],
        rows: vec![vec![Value::Integer(3)]],
    }];
    assert_eq!(db.execute_sql("SELECT p FROM c").unwrap(), expected);
    assert_ne!(before.execute_sql("SELECT p FROM c").unwrap(), expected);
    db.checkpoint().unwrap();
    drop(before);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.execute_sql("SELECT p FROM c").unwrap(), expected);
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    assert!(db.execute_sql("INSERT INTO c VALUES(3,999)").is_err());
    db.execute_sql("DELETE FROM p").unwrap();
    let QueryResult::Select { rows, .. } = db.execute_sql("SELECT * FROM c").unwrap().remove(0)
    else {
        panic!()
    };
    assert!(rows.is_empty());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().remove(0) else {
        panic!()
    };
    rows
}

#[test]
fn disk_integrity_ddl_composition_and_atomic_rollback_match_memory() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-integrity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON UPDATE CASCADE,label TEXT); INSERT INTO t VALUES(1,1,'a'),(2,2,'b')").unwrap();
    db.execute_sql("UPDATE t SET id=3-id,parent=3-parent")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,parent FROM t ORDER BY label"),
        vec![
            vec![Value::Integer(2), Value::Integer(2)],
            vec![Value::Integer(1), Value::Integer(1)]
        ]
    );
    assert!(db
        .execute_atomic("INSERT INTO t VALUES(3,3,'c'); INSERT INTO t VALUES(3,3,'duplicate')")
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    db.execute_sql("ALTER TABLE t ADD COLUMN n INT DEFAULT 7 CHECK(n>0); ALTER TABLE t RENAME COLUMN label TO title; ALTER TABLE t RENAME TO renamed").unwrap();
    assert!(db.execute_sql("UPDATE renamed SET n=0").is_err());
    db.execute_sql("WITH a AS(SELECT id FROM renamed) INSERT INTO renamed(id,parent,title,n) SELECT id+10,id,'new',8 FROM a").unwrap();
    assert_eq!(
        rows(
            &mut db,
            "WITH a AS(SELECT n FROM renamed) SELECT n FROM a UNION SELECT 99 ORDER BY n"
        ),
        vec![
            vec![Value::Integer(7)],
            vec![Value::Integer(8)],
            vec![Value::Integer(99)]
        ]
    );
    db.begin().unwrap();
    db.execute_sql("DELETE FROM renamed WHERE id>10").unwrap();
    db.rollback().unwrap();
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM renamed"),
        vec![vec![Value::Integer(4)]]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bulk_insert_failure_restores_private_root_and_stable_ids() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-bulk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_sql("CREATE TABLE t(n INT PRIMARY KEY,v BLOB)")
        .unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..100).map(|i| Ok(vec![Value::Integer(i), Value::Blob(vec![i as u8; 1024])])),
    )
    .unwrap();
    let ids = db.snapshot().unwrap().row_ids("t").unwrap();
    db.begin().unwrap();
    assert!(db
        .bulk_insert(
            "t",
            &[],
            (90..110).map(|i| Ok(vec![Value::Integer(i), Value::Blob(Vec::new())]))
        )
        .is_err());
    db.commit().unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn disk_metadata_is_transactional_bounded_and_snapshot_consistent() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-metadata-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db");
    let mut options = Database::default_options();
    options.max_metadata_bytes = 32;
    let mut db = Database::open_with_options(&path, options).unwrap();
    assert!(db.set_metadata("", vec![1]).is_err());
    db.set_metadata("position", vec![0, 1, 255]).unwrap();
    let before = db.snapshot().unwrap();
    db.begin().unwrap();
    db.set_metadata("position", vec![2]).unwrap();
    assert_eq!(db.metadata("position").unwrap(), Some(vec![2]));
    assert_eq!(before.metadata("position"), Some(&[0, 1, 255][..]));
    assert!(db.set_metadata("big", vec![0; 64]).is_err());
    assert_eq!(db.metadata("position").unwrap(), Some(vec![2]));
    db.rollback().unwrap();
    assert_eq!(db.metadata("position").unwrap(), Some(vec![0, 1, 255]));
    db.remove_metadata("position").unwrap();
    assert_eq!(db.metadata("position").unwrap(), None);
    db.set_metadata("position", vec![3]).unwrap();
    db.checkpoint().unwrap();
    drop(before);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.metadata("position").unwrap(), Some(vec![3]));
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn prepared_named_and_parameterized_cursors_are_owned_and_keep_disk_snapshot() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-bindings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,v BLOB)")
        .unwrap();
    db.execute_named(
        "INSERT INTO t VALUES(:id,:v)",
        &[
            (":id", Value::Integer(1)),
            (":v", Value::Blob(vec![0, 255])),
        ],
    )
    .unwrap();
    let statement = db.prepare("SELECT v FROM t WHERE id=:id").unwrap();
    let snapshot = db.snapshot().unwrap();
    let mut named = db
        .query_prepared_named(&statement, &[(":id", Value::Integer(1))])
        .unwrap();
    let mut positional = db
        .query_params("SELECT v FROM t WHERE id=?", &[Value::Integer(1)])
        .unwrap();
    db.execute_sql("UPDATE t SET v=X'07'").unwrap();
    assert_eq!(
        named.next().unwrap().unwrap(),
        vec![Value::Blob(vec![0, 255])]
    );
    assert_eq!(
        positional.next().unwrap().unwrap(),
        vec![Value::Blob(vec![0, 255])]
    );
    assert!(named.next().is_none());
    assert!(db.query_params("SELECT ?", &[]).is_err());
    assert!(db.query_params("DELETE FROM t", &[]).is_err());
    assert_eq!(
        snapshot
            .execute_prepared(&statement, &[Value::Integer(1)])
            .unwrap(),
        QueryResult::Select {
            columns: vec!["v".into()],
            rows: vec![vec![Value::Blob(vec![0, 255])]]
        }
    );
    drop(named);
    drop(positional);
    drop(snapshot);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn owned_disk_and_batch_cursors_observe_connection_cancellation() {
    let dir =
        std::env::temp_dir().join(format!("rusql-disk-cursor-control-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    let mut rows = db.query("SELECT n FROM t").unwrap();
    let mut batches = snapshot
        .query_cursor(
            "SELECT n FROM t",
            rusql::query::CursorLimits {
                batch_rows: 1,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(batches.schema_version(), snapshot.schema_version());
    assert_eq!(rows.next().unwrap().unwrap(), vec![Value::Integer(1)]);
    assert!(batches.next().unwrap().is_ok());
    db.cancellation_token().cancel();
    assert!(rows
        .next()
        .unwrap()
        .unwrap_err()
        .message
        .contains("cancelled"));
    assert!(rows.next().is_none());
    assert!(batches
        .next()
        .unwrap()
        .unwrap_err()
        .message
        .contains("cancelled"));
    assert!(batches.next().is_none());
    db.cancellation_token().reset();
    assert!(db.query("SELECT n FROM t").is_ok());
    drop(snapshot);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
