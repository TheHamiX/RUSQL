use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rusql::{MemoryDatabase as Database, QueryResult, Value};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql_schema_changes_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn database(&self) -> PathBuf {
        self.0.join("schema.db")
    }

    #[cfg(unix)]
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(self.0.with_extension("offline"));
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT for {sql}, got {other:?}"),
    }
}

fn int(value: i64) -> Value {
    Value::Integer(value)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn failure_preserves(db: &mut Database, sql: &str, query: &str) {
    let schema = db.schema_text();
    let original = rows(db, query);
    assert!(db.execute_sql(sql).is_err(), "unexpected success: {sql}");
    assert_eq!(db.schema_text(), schema, "schema changed after {sql}");
    assert_eq!(rows(db, query), original, "rows changed after {sql}");
}

#[test]
fn rename_table_and_column_preserves_rows_constraints_and_custom_indexes() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE original (id INTEGER PRIMARY KEY, code TEXT UNIQUE, n INTEGER);
         INSERT INTO original VALUES (1, 'a', 10), (2, 'b', 20);
         CREATE INDEX custom_lookup ON original (n, code);
         ALTER TABLE original RENAME COLUMN code TO label;
         ALTER TABLE original RENAME TO renamed;",
    )
    .unwrap();

    assert_eq!(db.table_names(), vec!["renamed"]);
    assert!(db.execute_sql("SELECT * FROM original").is_err());
    assert!(db.execute_sql("SELECT code FROM renamed").is_err());
    assert_eq!(
        rows(&mut db, "SELECT id, label, n FROM renamed ORDER BY id"),
        vec![
            vec![int(1), text("a"), int(10)],
            vec![int(2), text("b"), int(20)]
        ]
    );
    let schema = db.schema_text();
    assert!(schema.contains("\"custom_lookup\" ON \"renamed\" (\"n\", \"label\")"));
    assert!(schema.contains("\"renamed_label_uniq\""));
    assert!(schema.contains("\"renamed_id_uniq\""));
    assert!(!schema.contains("\"original_code_uniq\""));
    assert!(db
        .execute_sql("INSERT INTO renamed VALUES (3, 'a', 30)")
        .is_err());
    assert!(db
        .execute_sql("INSERT INTO renamed VALUES (1, 'c', 30)")
        .is_err());
    db.execute_sql("UPDATE renamed SET label = 'z' WHERE label = 'a'")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM renamed WHERE label = 'z'"),
        vec![vec![int(1)]]
    );
    db.execute_sql("DROP INDEX custom_lookup ON renamed")
        .unwrap();
    assert!(db
        .execute_sql("DROP INDEX custom_lookup ON renamed")
        .is_err());
}

#[test]
fn rename_failures_and_index_name_collisions_are_atomic() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
         INSERT INTO t VALUES (1, 7);
         CREATE TABLE occupied (id INTEGER);
         CREATE INDEX occupied_id_uniq ON t (n);
         CREATE INDEX t_new_id_uniq ON t (n);",
    )
    .unwrap();

    for sql in [
        "ALTER TABLE missing RENAME TO x",
        "ALTER TABLE t RENAME TO occupied",
        "ALTER TABLE t RENAME COLUMN missing TO x",
        "ALTER TABLE t RENAME id TO n",
        "ALTER TABLE t RENAME id TO new_id",
    ] {
        failure_preserves(&mut db, sql, "SELECT id, n FROM t ORDER BY id");
    }
    // The destination is otherwise free, but its canonical constraint-index
    // name is already used by an unrelated index inside the source table.
    db.execute_sql("DROP TABLE occupied").unwrap();
    failure_preserves(
        &mut db,
        "ALTER TABLE t RENAME TO occupied",
        "SELECT id, n FROM t",
    );
}

#[test]
fn add_column_backfills_typed_defaults_and_future_inserts() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY);
         INSERT INTO t VALUES (1), (2);
         ALTER TABLE t ADD COLUMN score INTEGER NOT NULL DEFAULT '42';
         ALTER TABLE t ADD note TEXT;
         ALTER TABLE t ADD enabled BOOLEAN DEFAULT TRUE;
         INSERT INTO t (id) VALUES (3);",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT id, score, note, enabled FROM t ORDER BY id"
        ),
        vec![
            vec![int(1), int(42), Value::Null, Value::Boolean(true)],
            vec![int(2), int(42), Value::Null, Value::Boolean(true)],
            vec![int(3), int(42), Value::Null, Value::Boolean(true)],
        ]
    );
    failure_preserves(
        &mut db,
        "INSERT INTO t (id, score) VALUES (4, NULL)",
        "SELECT id, score FROM t ORDER BY id",
    );
}

#[test]
fn add_column_validates_backfill_before_publishing_schema_or_rows() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    for sql in [
        "ALTER TABLE t ADD id TEXT",
        "ALTER TABLE t ADD required INTEGER NOT NULL",
        "ALTER TABLE t ADD bad INTEGER DEFAULT 'not an integer'",
        "ALTER TABLE t ADD required INTEGER NOT NULL DEFAULT NULL",
        "ALTER TABLE t ADD repeated INTEGER UNIQUE DEFAULT 9",
        "ALTER TABLE t ADD second INTEGER PRIMARY KEY DEFAULT 9",
    ] {
        failure_preserves(&mut db, sql, "SELECT id FROM t ORDER BY id");
    }
    db.execute_sql("ALTER TABLE t ADD tag TEXT UNIQUE").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, tag FROM t ORDER BY id"),
        vec![vec![int(1), Value::Null], vec![int(2), Value::Null]]
    );
    db.execute_sql("UPDATE t SET tag = 'one' WHERE id = 1")
        .unwrap();
    failure_preserves(
        &mut db,
        "UPDATE t SET tag = 'one' WHERE id = 2",
        "SELECT id, tag FROM t ORDER BY id",
    );
}

#[test]
fn add_not_null_and_primary_key_are_valid_when_existing_rows_allow_them() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE empty (n INTEGER);
         ALTER TABLE empty ADD required TEXT NOT NULL;
         ALTER TABLE empty ADD id INTEGER PRIMARY KEY;
         INSERT INTO empty VALUES (2, 'ready', 7);
         CREATE TABLE single (n INTEGER);
         INSERT INTO single VALUES (1);
         ALTER TABLE single ADD id INTEGER PRIMARY KEY DEFAULT 4;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM single WHERE id = 4"),
        vec![vec![int(4)]]
    );
    assert!(db.execute_sql("INSERT INTO single (n) VALUES (2)").is_err());
    assert!(db.execute_sql("INSERT INTO empty (n) VALUES (3)").is_err());
    assert!(db
        .execute_sql("INSERT INTO empty VALUES (3, 'new', 7)")
        .is_err());
}

#[test]
fn drop_unindexed_column_compacts_rows_and_retains_other_index_positions() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, spare TEXT, code TEXT);
         INSERT INTO t VALUES (1, 'unused', 'a'), (2, 'gone', 'b');
         CREATE INDEX code_lookup ON t (code);
         ALTER TABLE t DROP COLUMN spare;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM t ORDER BY id"),
        vec![vec![int(1), text("a")], vec![int(2), text("b")]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE code = 'b'"),
        vec![vec![int(2)]]
    );
    db.execute_sql("UPDATE t SET code = 'z' WHERE id = 1; DELETE FROM t WHERE code = 'b'")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE code = 'z'"),
        vec![vec![int(1)]]
    );
    assert!(db.execute_sql("SELECT spare FROM t").is_err());
}

#[test]
fn drop_column_rejects_dependencies_and_last_column_without_cascade() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE, n INTEGER, spare TEXT);
         INSERT INTO t VALUES (1, 'a', 2, 'unused');
         CREATE INDEX n_lookup ON t (n);
         CREATE TABLE single (n INTEGER); INSERT INTO single VALUES (7);",
    )
    .unwrap();
    for sql in [
        "ALTER TABLE t DROP id",
        "ALTER TABLE t DROP COLUMN code",
        "ALTER TABLE t DROP n",
        "ALTER TABLE t DROP missing",
    ] {
        failure_preserves(&mut db, sql, "SELECT * FROM t ORDER BY id");
    }
    failure_preserves(&mut db, "ALTER TABLE single DROP n", "SELECT * FROM single");
    db.execute_sql("DROP INDEX n_lookup; ALTER TABLE t DROP n")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, code, spare FROM t"),
        vec![vec![int(1), text("a"), text("unused")]]
    );
}

#[test]
fn drop_index_protects_constraints_but_can_remove_redundant_backing_index() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
         INSERT INTO t VALUES (1, 'a');",
    )
    .unwrap();
    for sql in ["DROP INDEX t_id_uniq", "DROP INDEX t_code_uniq ON t"] {
        failure_preserves(&mut db, sql, "SELECT * FROM t");
    }
    db.execute_sql("CREATE UNIQUE INDEX id_backup ON t (id); DROP INDEX t_id_uniq ON t")
        .unwrap();
    assert!(db.execute_sql("INSERT INTO t VALUES (1, 'b')").is_err());
    failure_preserves(&mut db, "DROP INDEX id_backup", "SELECT * FROM t");
    db.execute_sql("DROP INDEX IF EXISTS absent; DROP INDEX IF EXISTS absent ON t")
        .unwrap();
    assert!(db.execute_sql("DROP INDEX absent").is_err());
}

#[test]
fn duplicate_index_names_require_table_disambiguation() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a (n INTEGER); CREATE TABLE b (n INTEGER);
         INSERT INTO a VALUES (1); INSERT INTO b VALUES (2);
         CREATE INDEX shared ON a (n); CREATE INDEX shared ON b (n);",
    )
    .unwrap();
    for sql in ["DROP INDEX shared", "DROP INDEX IF EXISTS shared"] {
        failure_preserves(&mut db, sql, "SELECT n FROM a");
    }
    db.execute_sql("DROP INDEX shared ON b").unwrap();
    assert!(db.execute_sql("DROP INDEX shared ON b").is_err());
    db.execute_sql("DROP INDEX shared").unwrap();
    assert!(db.execute_sql("DROP INDEX shared ON a").is_err());
    assert_eq!(rows(&mut db, "SELECT n FROM b"), vec![vec![int(2)]]);
}

#[test]
fn schema_changes_are_rolled_back_with_the_transaction() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
         INSERT INTO t VALUES (1, 2); CREATE INDEX n_lookup ON t (n);",
    )
    .unwrap();
    let original = db.schema_text();
    db.execute_sql(
        "BEGIN;
         ALTER TABLE t ADD note TEXT DEFAULT 'pending';
         ALTER TABLE t RENAME COLUMN n TO amount;
         ALTER TABLE t RENAME TO moved;
         DROP INDEX n_lookup ON moved;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, amount, note FROM moved"),
        vec![vec![int(1), int(2), text("pending")]]
    );
    db.rollback().unwrap();
    assert_eq!(db.schema_text(), original);
    assert_eq!(
        rows(&mut db, "SELECT id, n FROM t WHERE n = 2"),
        vec![vec![int(1), int(2)]]
    );
    assert!(db.execute_sql("SELECT * FROM moved").is_err());
    db.execute_sql("DROP INDEX n_lookup").unwrap();
}

#[test]
fn failed_atomic_migration_restores_every_prior_statement() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let original = db.schema_text();
    assert!(db
        .execute_atomic(
            "ALTER TABLE t RENAME TO moved;
             ALTER TABLE moved ADD note TEXT DEFAULT 'pending';
             CREATE INDEX note_lookup ON moved (note);
             ALTER TABLE moved ADD repeated INTEGER UNIQUE DEFAULT 4;"
        )
        .is_err());
    assert_eq!(db.schema_text(), original);
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id"),
        vec![vec![int(1)], vec![int(2)]]
    );
    assert!(db.execute_sql("SELECT * FROM moved").is_err());
    db.execute_atomic("ALTER TABLE t ADD n INTEGER DEFAULT 8; ALTER TABLE t RENAME TO moved")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, n FROM moved ORDER BY id"),
        vec![vec![int(1), int(8)], vec![int(2), int(8)]]
    );
}

#[test]
fn schema_changes_commit_and_reopen_with_exact_rusql_header() {
    let temp = Scratch::new();
    let path = temp.database();
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, obsolete TEXT, code TEXT UNIQUE);
             INSERT INTO t VALUES (1, 'old', 'a'), (2, 'old', 'b');
             BEGIN;
             ALTER TABLE t DROP obsolete;
             ALTER TABLE t ADD n INTEGER NOT NULL DEFAULT 9;
             ALTER TABLE t RENAME code TO label;
             ALTER TABLE t RENAME TO moved;
             CREATE INDEX n_lookup ON moved (n);
             COMMIT;",
        )
        .unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().next(),
        Some("RUSQL")
    );
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.table_names(), vec!["moved"]);
    assert_eq!(
        rows(
            &mut db,
            "SELECT id, label, n FROM moved WHERE n = 9 ORDER BY id"
        ),
        vec![
            vec![int(1), text("a"), int(9)],
            vec![int(2), text("b"), int(9)]
        ]
    );
    assert!(db
        .execute_sql("INSERT INTO moved VALUES (3, 'a', 10)")
        .is_err());
    db.execute_sql("DROP INDEX n_lookup ON moved; ALTER TABLE moved DROP n")
        .unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT * FROM moved ORDER BY id"),
        vec![vec![int(1), text("a")], vec![int(2), text("b")]]
    );
}

#[cfg(unix)]
#[test]
fn failed_migration_persistence_does_not_publish_schema_or_data() {
    let temp = Scratch::new();
    let path = temp.database();
    let offline = temp.path().with_extension("offline");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, spare TEXT); INSERT INTO t VALUES (1, 'a')",
    )
    .unwrap();
    let original_schema = db.schema_text();
    let original_file = std::fs::read(&path).unwrap();
    std::fs::rename(temp.path(), &offline).unwrap();
    for sql in [
        "ALTER TABLE t RENAME TO moved",
        "ALTER TABLE t ADD n INTEGER DEFAULT 8",
        "ALTER TABLE t DROP spare",
    ] {
        failure_preserves(&mut db, sql, "SELECT id, spare FROM t");
    }
    std::fs::rename(&offline, temp.path()).unwrap();
    assert_eq!(db.schema_text(), original_schema);
    assert_eq!(std::fs::read(&path).unwrap(), original_file);
}

#[test]
fn exported_schema_replays_after_renames_and_backing_index_replacement() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE, spare TEXT);
         CREATE UNIQUE INDEX id_backup ON t (id);
         DROP INDEX t_id_uniq ON t;
         ALTER TABLE t RENAME COLUMN code TO label;
         ALTER TABLE t RENAME TO moved;
         ALTER TABLE moved ADD n INTEGER DEFAULT '42';
         CREATE INDEX custom_lookup ON moved (label, n);
         ALTER TABLE moved DROP spare;",
    )
    .unwrap();
    let schema = db.schema_text();
    let mut replay = Database::new();
    replay.execute_sql(&schema).unwrap();
    assert_eq!(replay.schema_text(), schema);
    replay
        .execute_sql("INSERT INTO moved (id, label) VALUES (1, 'a')")
        .unwrap();
    assert_eq!(
        rows(
            &mut replay,
            "SELECT id, label, n FROM moved WHERE label = 'a'"
        ),
        vec![vec![int(1), text("a"), int(42)]]
    );
    assert!(replay
        .execute_sql("INSERT INTO moved (id, label) VALUES (1, 'b')")
        .is_err());
    assert!(replay
        .execute_sql("INSERT INTO moved (id, label) VALUES (2, 'a')")
        .is_err());
}

#[test]
fn quoted_case_insensitive_names_survive_evolution_and_schema_replay() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE \"Table One\" (\"Key\" INTEGER PRIMARY KEY);
         INSERT INTO \"Table One\" VALUES (1);
         ALTER TABLE \"TABLE ONE\" ADD COLUMN \"New Field\" TEXT DEFAULT 'it''s ready';
         ALTER TABLE \"table one\" RENAME COLUMN \"KEY\" TO \"Id Value\";
         ALTER TABLE \"table one\" RENAME TO \"Table Two\";",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT \"ID VALUE\", \"NEW FIELD\" FROM \"TABLE TWO\""
        ),
        vec![vec![int(1), text("it's ready")]]
    );
    let schema = db.schema_text();
    let mut replay = Database::new();
    replay.execute_sql(&schema).unwrap();
    assert_eq!(replay.schema_text(), schema);
}
