use rusql::ast::Statement;
use rusql::catalog::Catalog;
use rusql::{MemoryDatabase as Database, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

// Mixed-case names are valid persisted metadata. Duplicate b values make a
// requested UNIQUE index on b observably different from the existing index.
const FIXTURE: &str = "RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nCOL\ttb\tINTEGER\t0\t0\t0\t-\nIDX\ttMiXeD\t0\ttn\nROW\ti1\ti10\nROW\ti2\ti10\nENDTABLE\n";

struct TempDatabase {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDatabase {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql_index_names_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.db");
        std::fs::write(&path, FIXTURE).unwrap();
        Self { dir, path }
    }
}

impl Drop for TempDatabase {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rows(db: &mut Database) -> Vec<Vec<Value>> {
    match db
        .execute_sql("SELECT n, b FROM t ORDER BY n")
        .unwrap()
        .remove(0)
    {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn assert_original_index(catalog: &Catalog) {
    let indexes = &catalog.get_table("t").unwrap().indexes;
    assert_eq!(indexes.len(), 1);
    let index = &indexes["MiXeD"];
    assert_eq!(index.name, "MiXeD");
    assert_eq!(index.columns, vec!["n"]);
    assert!(!index.unique);
}

#[test]
fn colliding_create_index_preserves_file_and_reopen() {
    let file = TempDatabase::new();
    let mut db = Database::open(&file.path).unwrap();

    let error = db.execute_sql("CREATE INDEX mixed ON t (b)").unwrap_err();
    assert!(error.message.contains("already exists"));
    assert_eq!(std::fs::read(&file.path).unwrap(), FIXTURE.as_bytes());
    assert_eq!(
        rows(&mut db),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(10)],
        ]
    );
    drop(db);

    let mut reopened = Database::open(&file.path).unwrap();
    assert_eq!(rows(&mut reopened).len(), 2);
    assert_original_index(&Catalog::load_from(&file.path).unwrap());
}

#[test]
fn existing_index_if_not_exists_ignores_a_conflicting_unique_definition() {
    let file = TempDatabase::new();
    let mut db = Database::open(&file.path).unwrap();

    assert_eq!(
        db.execute_sql("CREATE UNIQUE INDEX IF NOT EXISTS MIXED ON t (b)")
            .unwrap(),
        vec![QueryResult::command("CREATE INDEX")]
    );
    assert_eq!(std::fs::read(&file.path).unwrap(), FIXTURE.as_bytes());
    drop(db);

    let mut reopened = Database::open(&file.path).unwrap();
    assert_eq!(rows(&mut reopened).len(), 2);
    assert_original_index(&Catalog::load_from(&file.path).unwrap());
}

#[test]
fn direct_ast_resolves_loaded_index_names_case_insensitively() {
    for if_not_exists in [false, true] {
        let mut catalog = Catalog::from_storage_string(FIXTURE).unwrap();
        let result = rusql::exec::execute_stmt(
            &mut catalog,
            Statement::CreateIndex {
                name: "mIxEd".into(),
                table: "T".into(),
                columns: vec!["b".into()],
                keys: Vec::new(),
                where_clause: None,
                unique: true,
                if_not_exists,
            },
        );
        if if_not_exists {
            assert_eq!(result.unwrap(), QueryResult::command("CREATE INDEX"));
        } else {
            assert!(result.unwrap_err().message.contains("already exists"));
        }
        assert_eq!(catalog.to_storage_string(), FIXTURE);
        assert_original_index(&catalog);
        // The existing non-unique index remains usable after either result.
        catalog
            .get_table_mut("t")
            .unwrap()
            .append_rows(vec![vec![Value::Integer(1), Value::Integer(10)]])
            .unwrap();
    }
}

#[test]
fn index_name_collision_keeps_a_transaction_usable_for_rollback() {
    let file = TempDatabase::new();
    let mut db = Database::open(&file.path).unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (3, 10)").unwrap();

    assert!(db.execute_sql("CREATE INDEX MIXED ON t (b)").is_err());
    assert!(db.in_transaction());
    assert_eq!(rows(&mut db).len(), 3);
    db.execute_sql("CREATE UNIQUE INDEX IF NOT EXISTS mixed ON t (b)")
        .unwrap();
    db.rollback().unwrap();
    assert_eq!(rows(&mut db).len(), 2);
    assert_eq!(std::fs::read(&file.path).unwrap(), FIXTURE.as_bytes());
    drop(db);

    let mut reopened = Database::open(&file.path).unwrap();
    assert_eq!(rows(&mut reopened).len(), 2);
    assert_original_index(&Catalog::load_from(&file.path).unwrap());
}

#[test]
fn existing_index_noop_commits_transaction_changes_without_replacing_metadata() {
    let file = TempDatabase::new();
    let mut db = Database::open(&file.path).unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (3, 10)").unwrap();
    db.execute_sql("CREATE UNIQUE INDEX IF NOT EXISTS mixed ON t (b)")
        .unwrap();
    db.commit().unwrap();
    drop(db);

    let mut reopened = Database::open(&file.path).unwrap();
    assert_eq!(rows(&mut reopened).len(), 3);
    assert_original_index(&Catalog::load_from(&file.path).unwrap());
}

#[test]
fn atomic_batches_roll_back_collisions_and_persist_existing_index_noops() {
    let file = TempDatabase::new();
    let mut db = Database::open(&file.path).unwrap();

    assert!(db
        .execute_atomic("INSERT INTO t VALUES (3, 10); CREATE INDEX mixed ON t (b)")
        .is_err());
    assert_eq!(rows(&mut db).len(), 2);
    assert_eq!(std::fs::read(&file.path).unwrap(), FIXTURE.as_bytes());

    db.execute_atomic(
        "INSERT INTO t VALUES (3, 10); CREATE UNIQUE INDEX IF NOT EXISTS mixed ON t (b)",
    )
    .unwrap();
    drop(db);

    let mut reopened = Database::open(&file.path).unwrap();
    assert_eq!(
        rows(&mut reopened),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(10)],
            vec![Value::Integer(3), Value::Integer(10)],
        ]
    );
    assert_original_index(&Catalog::load_from(&file.path).unwrap());
}
