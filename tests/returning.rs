use rusql::parser::parse_statements;
use rusql::{ExecutionLimits, PreparedStatement, QueryResult, Value};

trait Engine {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String>;

    fn prepare(&self, sql: &str) -> Result<PreparedStatement, String>;

    fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult, String>;

    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        let mut results = self
            .execute_sql(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        match results.pop() {
            Some(QueryResult::Select { rows, .. }) => rows,
            other => panic!("expected SELECT for {sql}, got {other:?}"),
        }
    }
}

struct Memory(rusql::MemoryDatabase);

impl Engine for Memory {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String> {
        self.0.execute_sql(sql).map_err(|error| error.to_string())
    }

    fn prepare(&self, sql: &str) -> Result<PreparedStatement, String> {
        self.0.prepare(sql).map_err(|error| error.to_string())
    }

    fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult, String> {
        self.0
            .execute_prepared(prepared, values)
            .map_err(|error| error.to_string())
    }
}

struct V2(rusql::v2::MemoryDatabase);

impl Engine for V2 {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String> {
        self.0.execute_sql(sql).map_err(|error| error.to_string())
    }

    fn prepare(&self, sql: &str) -> Result<PreparedStatement, String> {
        self.0.prepare(sql).map_err(|error| error.to_string())
    }

    fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult, String> {
        self.0
            .execute_prepared(prepared, values)
            .map_err(|error| error.to_string())
    }
}

#[cfg(unix)]
struct Disk {
    inner: Option<rusql::v2::disk::Database>,
    directory: std::path::PathBuf,
}

#[cfg(unix)]
impl Disk {
    fn open(options: rusql::v2::Options) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "rusql-returning-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let inner =
            rusql::v2::disk::Database::open_with_options(directory.join("db"), options).unwrap();
        Self {
            inner: Some(inner),
            directory,
        }
    }
}

#[cfg(unix)]
impl Drop for Disk {
    fn drop(&mut self) {
        drop(self.inner.take());
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[cfg(unix)]
impl Engine for Disk {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String> {
        self.inner
            .as_mut()
            .unwrap()
            .execute_sql(sql)
            .map_err(|error| error.to_string())
    }

    fn prepare(&self, sql: &str) -> Result<PreparedStatement, String> {
        self.inner
            .as_ref()
            .unwrap()
            .prepare(sql)
            .map_err(|error| error.to_string())
    }

    fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult, String> {
        self.inner
            .as_mut()
            .unwrap()
            .execute_prepared(prepared, values)
            .map_err(|error| error.to_string())
    }
}

fn engines() -> Vec<(&'static str, Box<dyn Engine>)> {
    #[cfg(unix)]
    let mut engines: Vec<(&'static str, Box<dyn Engine>)> = vec![
        ("memory", Box::new(Memory(rusql::MemoryDatabase::new()))),
        ("v2", Box::new(V2(rusql::v2::MemoryDatabase::new()))),
    ];
    #[cfg(not(unix))]
    let engines: Vec<(&'static str, Box<dyn Engine>)> = vec![
        ("memory", Box::new(Memory(rusql::MemoryDatabase::new()))),
        ("v2", Box::new(V2(rusql::v2::MemoryDatabase::new()))),
    ];
    #[cfg(unix)]
    engines.push(("disk", Box::new(Disk::open(rusql::v2::Options::default()))));
    engines
}

fn limited_engines(limits: ExecutionLimits) -> Vec<(&'static str, Box<dyn Engine>)> {
    let mut memory = rusql::MemoryDatabase::new();
    memory.set_execution_limits(limits);
    let options = rusql::v2::Options {
        execution_limits: limits,
        ..Default::default()
    };
    #[cfg(unix)]
    let mut engines: Vec<(&'static str, Box<dyn Engine>)> = vec![
        ("memory", Box::new(Memory(memory))),
        (
            "v2",
            Box::new(V2(rusql::v2::MemoryDatabase::with_options(options.clone()))),
        ),
    ];
    #[cfg(not(unix))]
    let engines: Vec<(&'static str, Box<dyn Engine>)> = vec![
        ("memory", Box::new(Memory(memory))),
        (
            "v2",
            Box::new(V2(rusql::v2::MemoryDatabase::with_options(options.clone()))),
        ),
    ];
    #[cfg(unix)]
    engines.push(("disk", Box::new(Disk::open(options))));
    engines
}

fn exec(db: &mut dyn Engine, sql: &str) -> Result<QueryResult, String> {
    let mut results = db.execute_sql(sql)?;
    Ok(results.pop().expect("statement result"))
}

fn returning(
    db: &mut dyn Engine,
    sql: &str,
    engine: &str,
) -> (Vec<String>, Vec<Vec<Value>>) {
    match exec(db, sql).unwrap_or_else(|error| panic!("{engine}: {sql}: {error}")) {
        QueryResult::Select { columns, rows } => (columns, rows),
        other => panic!("{engine}: expected RETURNING rows for {sql}, got {other:?}"),
    }
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

#[test]
fn parser_accepts_returning_and_rejects_unsupported_contexts() {
    for sql in [
        "INSERT INTO t(a) VALUES (1) RETURNING *",
        "INSERT INTO t(a) VALUES (1) RETURNING a, a + 1 AS b",
        "INSERT INTO t SELECT a FROM s RETURNING t.*",
        "INSERT INTO t(a) VALUES (1) ON CONFLICT DO NOTHING RETURNING a",
        "INSERT INTO t(a) SELECT a FROM s ON CONFLICT(a) DO UPDATE SET a=excluded.a RETURNING a",
        "UPDATE t SET a = 1 WHERE a = 2 ORDER BY a LIMIT 1 OFFSET 0 RETURNING a",
        "DELETE FROM t WHERE a = 1 ORDER BY a LIMIT 1 RETURNING a, *",
        "WITH x AS (SELECT 1) UPDATE t SET a = 1 RETURNING a",
        "INSERT INTO t(a) VALUES (?) RETURNING ?",
    ] {
        assert!(parse_statements(sql).is_ok(), "{sql}");
    }
    for (sql, needle) in [
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES (1) RETURNING *; END",
            "RETURNING is not supported in triggers",
        ),
        (
            "CREATE TRIGGER tr AFTER UPDATE ON t BEGIN UPDATE t SET a = 1 RETURNING a; END",
            "RETURNING is not supported in triggers",
        ),
        (
            "CREATE TRIGGER tr AFTER DELETE ON t BEGIN DELETE FROM t RETURNING a; END",
            "RETURNING is not supported in triggers",
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN WITH x AS (SELECT 1) DELETE FROM t RETURNING *; END",
            "RETURNING is not supported in triggers",
        ),
        (
            "INSERT INTO t VALUES (1) RETURNING",
            "RETURNING requires at least one result column",
        ),
        (
            "UPDATE t SET a = 1 RETURNING",
            "RETURNING requires at least one result column",
        ),
        (
            "DELETE FROM t RETURNING;",
            "RETURNING requires at least one result column",
        ),
    ] {
        let error = parse_statements(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
    assert!(parse_statements("CREATE TABLE t(a INT) RETURNING *").is_err());
    assert!(parse_statements("SELECT a FROM t RETURNING a").is_err());
}

#[test]
fn returning_insert_update_delete_defaults_and_nulls() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT,
             name TEXT NOT NULL, n INT DEFAULT 5, note TEXT DEFAULT 'd');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(name, note) VALUES ('a', NULL), ('b', 'bee') RETURNING *",
            engine,
        );
        assert_eq!(
            columns,
            vec!["id", "name", "n", "note"],
            "{engine} insert columns"
        );
        assert_eq!(
            rows,
            vec![
                vec![i(1), t("a"), i(5), Value::Null],
                vec![i(2), t("b"), i(5), t("bee")]
            ],
            "{engine} insert rows"
        );

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, name, n, note)
             VALUES (10, 'c', 7, 'see')
             RETURNING id, name AS who, n * 2 AS doubled, note",
            engine,
        );
        assert_eq!(columns, vec!["id", "who", "doubled", "note"], "{engine}");
        assert_eq!(rows, vec![vec![i(10), t("c"), i(14), t("see")]], "{engine}");

        let (columns, rows) = returning(
            &mut *db,
            "UPDATE t SET n = n + 1 WHERE id <= 2 RETURNING id, n, name",
            engine,
        );
        assert_eq!(columns, vec!["id", "n", "name"], "{engine}");
        assert_eq!(
            rows,
            vec![
                vec![i(1), i(6), t("a")],
                vec![i(2), i(6), t("b")]
            ],
            "{engine} update rows"
        );

        let (columns, rows) = returning(
            &mut *db,
            "UPDATE t SET note = NULL WHERE name = 'a' RETURNING note, COALESCE(note, 'none') AS fallback",
            engine,
        );
        assert_eq!(columns, vec!["note", "fallback"], "{engine}");
        assert_eq!(rows, vec![vec![Value::Null, t("none")]], "{engine}");

        let (columns, rows) = returning(
            &mut *db,
            "DELETE FROM t WHERE id = 10 RETURNING id, name, note",
            engine,
        );
        assert_eq!(columns, vec!["id", "name", "note"], "{engine}");
        assert_eq!(rows, vec![vec![i(10), t("c"), t("see")]], "{engine}");

        let (columns, rows) = returning(
            &mut *db,
            "DELETE FROM t WHERE id = 999 RETURNING id, name",
            engine,
        );
        assert_eq!(columns, vec!["id", "name"], "{engine}");
        assert!(rows.is_empty(), "{engine} empty delete");

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(name) VALUES ('q') RETURNING t.*",
            engine,
        );
        assert_eq!(columns, vec!["id", "name", "n", "note"], "{engine}");
        assert_eq!(
            rows,
            vec![vec![i(11), t("q"), i(5), t("d")]],
            "{engine} qualified star"
        );
        assert_eq!(
            db.rows("SELECT id, name, n, note FROM t ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(6), Value::Null],
                vec![i(2), t("b"), i(6), t("bee")],
                vec![i(11), t("q"), i(5), t("d")]
            ],
            "{engine} stored rows"
        );
    }
}

#[test]
fn returning_qualified_star_and_validation_errors() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE t(id INT, n INT); INSERT INTO t VALUES (1, 10);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for (sql, needle) in [
            (
                "UPDATE t SET n = 1 RETURNING other.*",
                "no such table: other",
            ),
            ("UPDATE t SET n = 1 RETURNING missing", "no such column"),
            (
                "INSERT INTO t VALUES (2, 20) RETURNING other.id",
                "no such column",
            ),
            (
                "UPDATE t SET n = 1 RETURNING COUNT(*)",
                "aggregate function",
            ),
            (
                "DELETE FROM t RETURNING row_number() OVER ()",
                "window functions are not allowed here",
            ),
        ] {
            let error = exec(&mut *db, sql).unwrap_err();
            assert!(
                error.contains(needle),
                "{engine}: {sql}: expected {needle}, got {error}"
            );
            assert_eq!(
                db.rows("SELECT id, n FROM t ORDER BY id"),
                vec![vec![i(1), i(10)]],
                "{engine} unchanged after invalid RETURNING: {sql}"
            );
        }
    }
}

#[test]
fn returning_empty_inputs_and_conflict_skips() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE, n INT);
             CREATE TABLE s(id INT, n INT);
             INSERT INTO t VALUES (1, 'a', 10);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) SELECT id, 'x', n FROM s RETURNING id, k, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "k", "n"], "{engine}");
        assert!(rows.is_empty(), "{engine} empty INSERT SELECT");

        let (columns, rows) = returning(
            &mut *db,
            "UPDATE t SET n = 99 WHERE id = 42 RETURNING id, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "n"], "{engine}");
        assert!(rows.is_empty(), "{engine} empty UPDATE");

        let (columns, rows) = returning(
            &mut *db,
            "DELETE FROM t WHERE id = 42 RETURNING id",
            engine,
        );
        assert_eq!(columns, vec!["id"], "{engine}");
        assert!(rows.is_empty(), "{engine} empty DELETE");

        let (columns, rows) = returning(
            &mut *db,
            "INSERT OR IGNORE INTO t VALUES (1, 'dup', 5) RETURNING id, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "n"], "{engine}");
        assert!(rows.is_empty(), "{engine} ignored row");

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (2, 'a', 20)
             ON CONFLICT(k) DO NOTHING RETURNING id",
            engine,
        );
        assert_eq!(columns, vec!["id"], "{engine}");
        assert!(rows.is_empty(), "{engine} upsert skipped row");

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (1, 'a', 25)
             ON CONFLICT(id) DO UPDATE SET n = excluded.n
             WHERE excluded.n > n RETURNING id, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "n"], "{engine}");
        assert_eq!(rows, vec![vec![i(1), i(25)]], "{engine} upsert updated row");

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (1, 'a', 25)
             ON CONFLICT(id) DO UPDATE SET n = excluded.n
             WHERE excluded.n > n RETURNING id, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "n"], "{engine}");
        assert!(rows.is_empty(), "{engine} upsert WHERE false");

        assert_eq!(
            db.rows("SELECT id, k, n FROM t ORDER BY id"),
            vec![vec![i(1), t("a"), i(25)]],
            "{engine}"
        );
    }
}

#[test]
fn upsert_and_replace_returning_report_affected_rows() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE, n INT);
             INSERT INTO t VALUES (1, 'a', 1);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (columns, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (2, 'b', 2) RETURNING id, k, n",
            engine,
        );
        assert_eq!(columns, vec!["id", "k", "n"], "{engine}");
        assert_eq!(rows, vec![vec![i(2), t("b"), i(2)]], "{engine}");

        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (1, 'a', 5)
             ON CONFLICT(id) DO UPDATE SET n = excluded.n RETURNING id, n",
            engine,
        );
        assert_eq!(rows, vec![vec![i(1), i(5)]], "{engine} DO UPDATE");

        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, k, n) VALUES (3, 'b', 7)
             ON CONFLICT(k) DO UPDATE SET n = excluded.n RETURNING id, k, n",
            engine,
        );
        assert_eq!(
            rows,
            vec![vec![i(2), t("b"), i(7)]],
            "{engine} DO UPDATE by unique key"
        );

        let (_, rows) = returning(
            &mut *db,
            "INSERT OR REPLACE INTO t(id, k, n) VALUES (1, 'a', 11) RETURNING id, k, n",
            engine,
        );
        assert_eq!(
            rows,
            vec![vec![i(1), t("a"), i(11)]],
            "{engine} OR REPLACE"
        );

        let (columns, rows) = returning(
            &mut *db,
            "INSERT OR REPLACE INTO t(id, k, n) SELECT 2, 'c', 12 FROM t WHERE 0 RETURNING id",
            engine,
        );
        assert_eq!(columns, vec!["id"], "{engine}");
        assert!(rows.is_empty(), "{engine} empty OR REPLACE");

        assert_eq!(
            db.rows("SELECT id, k, n FROM t ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(11)],
                vec![i(2), t("b"), i(7)]
            ],
            "{engine}"
        );
    }
}

#[test]
fn returning_snapshot_visibility_for_subqueries() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, n INT);
             INSERT INTO t VALUES (1, 10), (2, 20);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (columns, rows) = returning(
            &mut *db,
            "UPDATE t SET n = n + 1
             RETURNING id, n, (SELECT SUM(n) FROM t) AS before_sum,
             (SELECT MAX(n) FROM t) AS before_max",
            engine,
        );
        assert_eq!(
            columns,
            vec!["id", "n", "before_sum", "before_max"],
            "{engine}"
        );
        assert_eq!(
            rows,
            vec![
                vec![i(1), i(11), i(30), i(20)],
                vec![i(2), i(21), i(30), i(20)]
            ],
            "{engine} update snapshot"
        );

        let (_, rows) = returning(
            &mut *db,
            "DELETE FROM t WHERE id = 1
             RETURNING id, (SELECT SUM(n) FROM t) AS before_sum",
            engine,
        );
        assert_eq!(rows, vec![vec![i(1), i(32)]], "{engine} delete snapshot");

        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (3, 5)
             RETURNING id, (SELECT SUM(n) FROM t) AS before_sum",
            engine,
        );
        assert_eq!(rows, vec![vec![i(3), i(21)]], "{engine} insert snapshot");

        db.execute_sql("DELETE FROM t; INSERT INTO t VALUES (1, 1), (2, 2);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, n) SELECT id + 2, n + 10 FROM t
             RETURNING id, n, (SELECT COUNT(*) FROM t) AS before_count",
            engine,
        );
        assert_eq!(
            rows,
            vec![
                vec![i(3), i(11), i(2)],
                vec![i(4), i(12), i(2)]
            ],
            "{engine} INSERT SELECT snapshot"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t"),
            vec![vec![i(4)]],
            "{engine}"
        );
    }
}

#[test]
fn returning_with_triggers_and_trigger_failure_rollback() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, note TEXT);
             CREATE TABLE audit(a TEXT);
             CREATE TABLE u(k INT UNIQUE);
             INSERT INTO u VALUES (1);
             CREATE TRIGGER t_after_ins AFTER INSERT ON t BEGIN
               UPDATE t SET note = 'after' WHERE id = NEW.id;
               INSERT INTO audit VALUES ('ins');
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (1, 1) RETURNING id, n, note",
            engine,
        );
        assert_eq!(
            rows,
            vec![vec![i(1), i(1), Value::Null]],
            "{engine} AFTER INSERT value"
        );
        assert_eq!(
            db.rows("SELECT note FROM t WHERE id = 1"),
            vec![vec![t("after")]],
            "{engine} AFTER INSERT stored change"
        );
        assert_eq!(
            db.rows("SELECT a FROM audit ORDER BY a"),
            vec![vec![t("ins")]],
            "{engine} AFTER INSERT side effect"
        );

        db.execute_sql(
            "CREATE TRIGGER t_after_upd AFTER UPDATE ON t BEGIN
               INSERT INTO audit VALUES ('upd');
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let (_, rows) = returning(
            &mut *db,
            "UPDATE t SET n = 9 WHERE id = 1 RETURNING n, note",
            engine,
        );
        assert_eq!(
            rows,
            vec![vec![i(9), t("after")]],
            "{engine} AFTER UPDATE value"
        );
        assert_eq!(
            db.rows("SELECT a FROM audit ORDER BY a"),
            vec![vec![t("ins")], vec![t("upd")]],
            "{engine} AFTER UPDATE side effect"
        );

        db.execute_sql(
            "CREATE TRIGGER t_bad_before BEFORE INSERT ON t WHEN NEW.n < 0 BEGIN
               INSERT INTO u VALUES (1);
             END;
             CREATE TRIGGER t_bad_after AFTER INSERT ON t WHEN NEW.n > 100 BEGIN
               INSERT INTO u VALUES (1);
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let audit_before = db.rows("SELECT COUNT(*) FROM audit");

        assert!(exec(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (2, 5), (3, -1), (4, 6) RETURNING id"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)]],
            "{engine} BEFORE trigger failure rollback"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM audit"),
            audit_before,
            "{engine} BEFORE trigger failure side effects rolled back"
        );

        assert!(exec(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (5, 200) RETURNING id"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)]],
            "{engine} AFTER trigger failure rollback"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM audit"),
            audit_before,
            "{engine} AFTER trigger failure side effects rolled back"
        );
    }
}

#[test]
fn returning_constraint_failure_and_statement_rollback() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, k TEXT UNIQUE, n INT CHECK (n > 0));
             CREATE TABLE req(id INT, value TEXT NOT NULL);
             CREATE TABLE p(id INT PRIMARY KEY);
             CREATE TABLE c(id INT PRIMARY KEY, pid INT REFERENCES p(id));
             INSERT INTO t VALUES (1, 'a', 1);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        assert!(exec(
            &mut *db,
            "INSERT INTO t VALUES (2, 'b', 5), (3, 'a', 6) RETURNING id"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)]],
            "{engine} unique rollback"
        );

        assert!(exec(&mut *db, "UPDATE t SET n = -1 WHERE id = 1 RETURNING n").is_err());
        assert_eq!(
            db.rows("SELECT n FROM t WHERE id = 1"),
            vec![vec![i(1)]],
            "{engine} check rollback"
        );

        assert!(exec(
            &mut *db,
            "INSERT INTO req VALUES (1, NULL) RETURNING id"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM req"),
            vec![vec![i(0)]],
            "{engine} NOT NULL rollback"
        );

        assert!(exec(&mut *db, "INSERT INTO c VALUES (1, 99) RETURNING id").is_err());
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM c"),
            vec![vec![i(0)]],
            "{engine} foreign key rollback"
        );

        assert!(exec(
            &mut *db,
            "INSERT OR FAIL INTO t VALUES (2, 'b', 5), (3, 'a', 6) RETURNING id"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(2)]],
            "{engine} FAIL keeps earlier row"
        );
    }
}

#[test]
fn returning_transaction_and_savepoint_rollback() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, n INT);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("BEGIN")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let (_, rows) = returning(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (10, 10) RETURNING id, n",
            engine,
        );
        assert_eq!(rows, vec![vec![i(10), i(10)]], "{engine} insert in tx");
        db.execute_sql("SAVEPOINT s")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let (_, rows) = returning(&mut *db, "UPDATE t SET n = 99 WHERE id = 10 RETURNING n", engine);
        assert_eq!(rows, vec![vec![i(99)]], "{engine} update in savepoint");
        db.execute_sql("ROLLBACK TO s;")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("RELEASE s")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT n FROM t WHERE id = 10"),
            vec![vec![i(10)]],
            "{engine} savepoint rollback"
        );
        db.execute_sql("ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE id = 10"),
            vec![vec![i(0)]],
            "{engine} transaction rollback"
        );
    }
}

#[test]
fn returning_ordered_update_delete_limits() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, n INT);
             INSERT INTO t VALUES (1, 30), (2, 10), (3, 20);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let (_, rows) = returning(
            &mut *db,
            "UPDATE t SET n = n + 1 ORDER BY n LIMIT 1 RETURNING id, n",
            engine,
        );
        assert_eq!(rows, vec![vec![i(2), i(11)]], "{engine} ordered update");

        let (_, rows) = returning(
            &mut *db,
            "DELETE FROM t ORDER BY id DESC LIMIT 1 RETURNING id, n",
            engine,
        );
        assert_eq!(rows, vec![vec![i(3), i(20)]], "{engine} ordered delete");

        assert_eq!(
            db.rows("SELECT id, n FROM t ORDER BY id"),
            vec![vec![i(1), i(30)], vec![i(2), i(11)]],
            "{engine}"
        );
    }
}

#[test]
fn returning_prepared_parameters_and_reuse() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, n INT);
             INSERT INTO t VALUES (1, 10), (2, 20);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));

        let insert = db
            .prepare("INSERT INTO t(id, n) VALUES (?, ?) RETURNING id, n, n + ? AS total")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for (id, n, extra) in [(3, 30, 5), (4, 40, 7)] {
            let result = db
                .execute_prepared(&insert, &[i(id), i(n), i(extra)])
                .unwrap_or_else(|error| panic!("{engine}: {error}"));
            assert_eq!(
                result,
                QueryResult::Select {
                    columns: vec!["id".into(), "n".into(), "total".into()],
                    rows: vec![vec![i(id), i(n), i(n + extra)]],
                },
                "{engine} prepared insert"
            );
        }
        let error = db
            .execute_prepared(&insert, &[i(5), i(50)])
            .unwrap_err();
        assert!(error.contains("expected 3 parameters"), "{engine}: {error}");

        let update = db
            .prepare("UPDATE t SET n = n + ? WHERE id = ? RETURNING id, n")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.execute_prepared(&update, &[i(1), i(1)])
                .unwrap_or_else(|error| panic!("{engine}: {error}")),
            QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(1), i(11)]],
            },
            "{engine} prepared update"
        );

        let error = exec(
            &mut *db,
            "INSERT INTO t(id, n) VALUES (6, 60) RETURNING ?",
        )
        .unwrap_err();
        assert!(error.contains("unbound parameter"), "{engine}: {error}");
    }
}

#[test]
fn returning_output_limits_roll_back_statement() {
    let rows_limits = ExecutionLimits {
        max_output_rows: 1,
        ..Default::default()
    };
    for (engine, mut db) in limited_engines(rows_limits) {
        db.execute_sql("CREATE TABLE t(n INT);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(
            &mut *db,
            "INSERT INTO t(n) VALUES (1), (2) RETURNING n",
        )
        .unwrap_err();
        assert!(
            error.contains("output row limit exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t"),
            vec![vec![i(0)]],
            "{engine} output row limit rollback"
        );
    }

    let long = "x".repeat(101);
    let long_insert = format!("INSERT INTO t(s) VALUES ('{long}') RETURNING s");
    let bytes_limits = ExecutionLimits {
        max_output_bytes: 100,
        ..Default::default()
    };
    for (engine, mut db) in limited_engines(bytes_limits) {
        db.execute_sql("CREATE TABLE t(s TEXT);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(&mut *db, &long_insert).unwrap_err();
        assert!(
            error.contains("output byte limit exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t"),
            vec![vec![i(0)]],
            "{engine} output byte limit rollback"
        );
    }
}

#[cfg(unix)]
#[test]
fn disk_returning_persists_across_reopen() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "rusql-returning-reopen-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("db");
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        let results = db
            .execute_sql(
                "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, n INT);
                 INSERT INTO t(n) VALUES (1) RETURNING id, n;
                 INSERT INTO t(n) VALUES (2) RETURNING id, n;
                 UPDATE t SET n = 5 WHERE id = 1 RETURNING id, n;
                 DELETE FROM t WHERE id = 2 RETURNING id, n;",
            )
            .unwrap();
        assert_eq!(
            results[1],
            QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(1), i(1)]],
            }
        );
        assert_eq!(
            results[2],
            QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(2), i(2)]],
            }
        );
        assert_eq!(
            results[3],
            QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(1), i(5)]],
            }
        );
        assert_eq!(
            results[4],
            QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(2), i(2)]],
            }
        );
        assert_eq!(db.changes(), 1);
        assert_eq!(db.last_insert_rowid(), 2);
    }
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        let rows: Vec<Vec<Value>> = db
            .query("SELECT id, n FROM t ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(rows, vec![vec![i(1), i(5)]]);
        let next = db
            .execute_sql("INSERT INTO t(n) VALUES (9) RETURNING id, n")
            .unwrap();
        assert_eq!(
            next.last(),
            Some(&QueryResult::Select {
                columns: vec!["id".into(), "n".into()],
                rows: vec![vec![i(3), i(9)]],
            })
        );
    }
    drop(std::fs::remove_dir_all(directory));
}
