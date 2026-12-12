//! WAL-backed constrained SQL, stable identities, snapshot reads and page SQL.
use rusql::v2::{paged::PagedReadLimits, MemoryDatabase as Database};
use rusql::{QueryResult, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("rusql-v2-example-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&directory)?;
    let path = directory.join("example.wal");
    {
        let mut db = Database::open(&path)?;
        db.execute_atomic(
            "CREATE TABLE projects(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE tasks(id INTEGER PRIMARY KEY, project INTEGER
               REFERENCES projects(id) ON UPDATE CASCADE ON DELETE CASCADE);
             INSERT INTO projects VALUES(1, 'RUSQL');
             INSERT INTO tasks VALUES(10, 1);",
        )?;
        let before = db.snapshot()?;
        let identities = before.row_ids("tasks")?;
        let query = "WITH c AS (SELECT project FROM tasks)
                     SELECT project FROM c UNION SELECT 1 ORDER BY project";
        assert_eq!(
            before.execute_paged_sql(query, PagedReadLimits::default())?,
            before.execute_sql(query)?
        );
        let mut writer = db.connect();
        writer.execute_sql("UPDATE projects SET id=2 WHERE id=1")?;
        let after = writer.snapshot()?;
        assert_eq!(after.row_ids("tasks")?, identities);
        let QueryResult::Select { rows, .. } =
            after.execute_sql("SELECT project FROM tasks")?.remove(0)
        else {
            panic!("expected SELECT")
        };
        assert_eq!(rows, vec![vec![Value::Integer(2)]]);
        assert_ne!(before.commit_seq(), after.commit_seq());
        assert_ne!(
            before.execute_sql("SELECT project FROM tasks")?,
            after.execute_sql("SELECT project FROM tasks")?
        );
        writer.checkpoint()?;
    }
    {
        let reopened = Database::open(&path)?;
        let view = reopened.snapshot()?;
        assert_eq!(
            view.execute_paged_sql("SELECT * FROM tasks", PagedReadLimits::default())?,
            view.execute_sql("SELECT * FROM tasks")?
        );
        println!(
            "v2 SQL/page agreement, cascade identities and restart passed at commit {}",
            view.commit_seq()
        );
    }
    std::fs::remove_dir_all(directory)?;
    Ok(())
}
