//! `cargo run --example embedded`: constraints, composition, cursors and interchange.
use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn main() -> rusql::Result<()> {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE tasks (
             project INTEGER, number INTEGER, title TEXT NOT NULL,
             PRIMARY KEY (project, number), CHECK (number > 0),
             FOREIGN KEY (project) REFERENCES projects(id) ON DELETE CASCADE
         );
         INSERT INTO projects VALUES (1, 'RUSQL');",
    )?;
    db.import_csv(
        "tasks",
        "project,number,title\n1,1,Test recovery\n1,2,Review queries\n",
    )?;
    let expected = vec![
        vec![Value::Integer(1), Value::Text("Test recovery".into())],
        vec![Value::Integer(2), Value::Text("Review queries".into())],
    ];
    let cursor = db.query_params(
        "SELECT number, title FROM tasks WHERE project = ?1",
        &[Value::Integer(1)],
    )?;
    assert!(cursor.is_streaming());
    assert_eq!(cursor.collect::<rusql::Result<Vec<_>>>()?, expected);

    let results = db.execute_sql(
        "WITH counts AS (SELECT project, COUNT(*) AS n FROM tasks GROUP BY project)
         SELECT name, (SELECT n FROM counts WHERE project=projects.id) AS tasks FROM projects",
    )?;
    assert!(matches!(&results[0], QueryResult::Select { rows, .. }
        if rows == &vec![vec![Value::Text("RUSQL".into()), Value::Integer(2)]]));

    let backup = db.dump_sql()?;
    let mut restored = Database::new();
    restored.restore_sql(&backup)?;
    assert_eq!(restored.export_csv("tasks")?, db.export_csv("tasks")?);
    restored.execute_sql("DELETE FROM projects WHERE id=1")?;
    assert!(matches!(&restored.execute_sql("SELECT * FROM tasks")?[0],
        QueryResult::Select { rows, .. } if rows.is_empty()));
    println!("Composite keys, CHECK, references, CTE/subquery, streaming and dump/restore passed.");
    Ok(())
}
