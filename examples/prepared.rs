//! Reusable statements with typed positional/named values and exact binary data.
#![forbid(unsafe_code)]

use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn main() -> rusql::Result<()> {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, payload BLOB);")?;
    let insert = db.prepare("INSERT INTO files VALUES (?1, ?2, ?3)")?;
    let find = db.prepare_cached("SELECT name, payload FROM files WHERE id = :id")?;
    assert_eq!(insert.parameter_count(), 3);
    assert_eq!(find.parameter_name(1), Some(":id"));
    assert_eq!(find.parameter_index(":id"), Some(1));
    let files = [
        (1, "binary", vec![0, 255, 128]),
        (2, "Unicode: سلام", vec![]),
        (3, "quotes: ' ; --", (0..=255).collect()),
    ];
    db.begin()?;
    for (id, name, payload) in &files {
        db.execute_prepared(
            &insert,
            &[
                Value::Integer(*id),
                Value::Text((*name).into()),
                Value::Blob(payload.clone()),
            ],
        )?;
    }
    db.commit()?;
    // Cached handles survive eviction; no values are retained from earlier runs.
    db.clear_statement_cache();
    for (id, name, payload) in &files {
        let QueryResult::Select { rows, .. } =
            db.execute_prepared_named(&find, &[(":id", Value::Integer(*id))])?
        else {
            panic!("expected SELECT");
        };
        assert_eq!(
            rows,
            vec![vec![
                Value::Text((*name).into()),
                Value::Blob(payload.clone())
            ]]
        );
    }
    let QueryResult::Select { rows, .. } = db.execute_params(
        "SELECT payload FROM files WHERE id = ?",
        &[Value::Integer(1)],
    )?
    else {
        panic!("expected SELECT");
    };
    assert_eq!(rows, vec![vec![Value::Blob(vec![0, 255, 128])]]);
    let QueryResult::Select { rows, .. } = db.execute_named(
        "SELECT LENGTH(payload) FROM files WHERE id = $id",
        &[("$id", Value::Integer(3))],
    )?
    else {
        panic!("expected SELECT");
    };
    assert_eq!(rows, vec![vec![Value::Integer(256)]]);
    println!("Verified 3 binary payloads through reusable positional/named statements.");
    Ok(())
}
