use rusql::sdk::{open, query_one, query_rows, with_transaction, ConnectOptions, Migration};
use rusql::{Database, Value};

#[test]
fn sdk_helpers_cover_typed_rows_transactions_and_migrations() {
    let directory = std::env::temp_dir().join(format!("rusql-sdk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("sdk.db");
    let mut db = open(&path).unwrap();
    Migration::new(
        "001-init",
        "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    )
    .apply(&mut db)
    .unwrap();
    Migration::new("001-init", "SELECT 1")
        .apply(&mut db)
        .unwrap();
    with_transaction(&mut db, |db| {
        db.execute_params(
            "INSERT INTO items VALUES(?, ?)",
            &[Value::Integer(1), Value::Text("one".into())],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        query_one(
            &db,
            "SELECT name FROM items WHERE id = ?",
            &[Value::Integer(1)]
        )
        .unwrap(),
        Some(vec![Value::Text("one".into())])
    );
    assert!(with_transaction(&mut db, |db| {
        db.execute_sql("INSERT INTO items VALUES(2, 'two')")?;
        Err::<(), _>(rusql::DatabaseError::new(
            rusql::v2::ErrorKind::Sql,
            "abort",
        ))
    })
    .is_err());
    assert_eq!(
        query_rows(&db, "SELECT id FROM items", &[]).unwrap().len(),
        1
    );
    drop(db);
    let mut db = Database::open_with_options(
        &path,
        ConnectOptions {
            options: Default::default(),
            read_only: false,
        }
        .options,
    )
    .unwrap();
    assert_eq!(
        query_one(&db, "SELECT COUNT(*) FROM items", &[])
            .unwrap()
            .unwrap()[0],
        Value::Integer(1)
    );
    assert_eq!(db.query("PRAGMA format_version").unwrap().count(), 1);
    drop(db);
    let _ = std::fs::remove_dir_all(&directory);
}
