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

    fn connect(&self) -> Option<Box<dyn Engine>> {
        None
    }

    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        self.try_rows(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn try_rows(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let mut results = self.execute_sql(sql)?;
        match results.pop() {
            Some(QueryResult::Select { rows, .. }) => Ok(rows),
            other => Err(format!("expected SELECT for {sql}, got {other:?}")),
        }
    }

    fn columns(&mut self, sql: &str) -> Vec<String> {
        let mut results = self
            .execute_sql(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        match results.pop() {
            Some(QueryResult::Select { columns, .. }) => columns,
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

    fn connect(&self) -> Option<Box<dyn Engine>> {
        Some(Box::new(V2(self.0.connect())))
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
            "rusql-ctas-temp-{}-{}",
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
        if !self.directory.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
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

    fn connect(&self) -> Option<Box<dyn Engine>> {
        let inner = self.inner.as_ref().unwrap().connect().unwrap();
        Some(Box::new(Disk {
            inner: Some(inner),
            directory: std::path::PathBuf::new(),
        }))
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

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

#[test]
fn parser_accepts_ctas_temp_and_update_from_forms() {
    for sql in [
        "CREATE TABLE dst AS SELECT * FROM src",
        "CREATE TABLE IF NOT EXISTS dst AS SELECT 1 AS a",
        "CREATE TEMP TABLE t AS SELECT 1 AS a",
        "CREATE TEMPORARY TABLE temp.t AS SELECT 1 AS a",
        "CREATE TABLE temp.t(a INT)",
        "CREATE TEMP TABLE t(a INT)",
        "CREATE TABLE IF NOT EXISTS main.t(a INT)",
        "CREATE TABLE t AS WITH c AS (SELECT 1 AS a) SELECT a FROM c",
        "UPDATE t SET a = 1",
        "UPDATE t AS x SET a = s.a FROM s WHERE x.id = s.id",
        "UPDATE t SET a = 1 FROM s JOIN u ON s.id = u.id WHERE t.id = s.id",
        "UPDATE t SET a = 1 FROM s WHERE t.id = s.id ORDER BY t.id LIMIT 1 OFFSET 0",
        "SELECT temp.t.* FROM temp.t",
        "SELECT main.t.* FROM main.t",
        "DROP TABLE main.t",
        "DROP TABLE temp.t",
        "ALTER TABLE main.t ADD COLUMN b INT",
        "CREATE INDEX ix ON main.t(a)",
        "CREATE INDEX ix ON temp.t(a)",
        "DROP INDEX ix ON temp.t",
    ] {
        assert!(parse_statements(sql).is_ok(), "{sql}");
    }
    for (sql, needle) in [
        ("CREATE TEMP VIEW v AS SELECT 1", "expected 'table'"),
        (
            "CREATE TABLE other.t(a INT)",
            "cannot create a table in database 'other'",
        ),
        (
            "CREATE TABLE other.t AS SELECT 1 AS a",
            "cannot create a table in database 'other'",
        ),
        (
            "CREATE TEMP TABLE main.t(a INT)",
            "TEMP table cannot be created in main",
        ),
        (
            "CREATE TEMPORARY TABLE other.t AS SELECT 1 AS a",
            "cannot create a table in database 'other'",
        ),
        ("CREATE TABLE t AS", "expected"),
        ("UPDATE t SET a = 1 FROM", "expected"),
    ] {
        let error = parse_statements(sql).unwrap_err().to_string();
        assert!(error.contains(needle), "{sql}: {error}");
    }
}

#[test]
fn ctas_creates_typed_tables_rows_and_empty_results() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE src(id INTEGER PRIMARY KEY, name TEXT, score REAL);
             INSERT INTO src VALUES (1,'one',1.5),(2,'two',2.5),(3,NULL,NULL);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "CREATE TABLE dst AS
             SELECT id, name, score, id * 2 AS doubled
             FROM src ORDER BY id",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(result, QueryResult::command("CREATE TABLE"), "{engine}");
        assert_eq!(
            db.columns("SELECT * FROM dst ORDER BY id"),
            vec!["id", "name", "score", "doubled"],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT * FROM dst ORDER BY id"),
            vec![
                vec![i(1), t("one"), Value::Real(1.5), i(2)],
                vec![i(2), t("two"), Value::Real(2.5), i(4)],
                vec![i(3), Value::Null, Value::Null, i(6)],
            ],
            "{engine}"
        );
        let info = db.rows("PRAGMA table_info(dst)");
        assert_eq!(
            info.iter().map(|row| row[1].clone()).collect::<Vec<_>>(),
            vec![t("id"), t("name"), t("score"), t("doubled")],
            "{engine}"
        );
        assert_eq!(
            info.iter().map(|row| row[2].clone()).collect::<Vec<_>>(),
            vec![t("INTEGER"), t("TEXT"), t("REAL"), t("INTEGER")],
            "{engine}"
        );
        exec(&mut *db, "CREATE TABLE IF NOT EXISTS dst AS SELECT 9 AS x")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM dst"),
            vec![vec![i(3)]],
            "{engine} IF NOT EXISTS must not replace dst"
        );
        exec(
            &mut *db,
            "CREATE TABLE empty AS SELECT id, name, score FROM src WHERE 0",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT * FROM empty"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        let info = db.rows("PRAGMA table_info(empty)");
        assert_eq!(
            info.iter().map(|row| row[1].clone()).collect::<Vec<_>>(),
            vec![t("id"), t("name"), t("score")],
            "{engine}"
        );
        assert_eq!(
            info.iter().map(|row| row[2].clone()).collect::<Vec<_>>(),
            vec![t("INTEGER"), t("TEXT"), t("REAL")],
            "{engine}"
        );
        exec(&mut *db, "CREATE TABLE nulls AS SELECT NULL AS n, 1 AS one")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT n, one FROM nulls"),
            vec![vec![Value::Null, i(1)]],
            "{engine}"
        );
    }
}

#[test]
fn ctas_rejects_duplicate_names_and_rolls_back_on_errors_and_limits() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE src(a INT, b TEXT); INSERT INTO src VALUES (1,'x')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(&mut *db, "CREATE TABLE dup AS SELECT a, b AS a FROM src").unwrap_err();
        assert!(error.contains("duplicate column name"), "{engine}: {error}");
        assert!(
            db.execute_sql("SELECT * FROM dup").is_err(),
            "{engine} dup should not exist"
        );
        let error = exec(&mut *db, "CREATE TABLE bad AS SELECT missing FROM src").unwrap_err();
        assert!(error.contains("no such column"), "{engine}: {error}");
        assert!(
            db.execute_sql("SELECT * FROM bad").is_err(),
            "{engine} bad should not exist"
        );
        let error = exec(&mut *db, "CREATE TABLE src AS SELECT 1 AS a").unwrap_err();
        assert!(error.contains("already exists"), "{engine}: {error}");
    }

    let row_limits = ExecutionLimits {
        max_output_rows: 1,
        ..Default::default()
    };
    for (engine, mut db) in limited_engines(row_limits) {
        db.execute_sql("CREATE TABLE src(n INT); INSERT INTO src VALUES (1),(2)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(&mut *db, "CREATE TABLE out AS SELECT n FROM src").unwrap_err();
        assert!(
            error.contains("output row limit exceeded"),
            "{engine}: {error}"
        );
        assert!(
            db.execute_sql("SELECT * FROM out").is_err(),
            "{engine} output row limit rollback"
        );
        let error = exec(&mut *db, "CREATE TEMP TABLE local AS SELECT n FROM src").unwrap_err();
        assert!(
            error.contains("output row limit exceeded"),
            "{engine}: {error}"
        );
        assert!(
            db.execute_sql("SELECT * FROM temp.local").is_err(),
            "{engine} temp output row limit rollback"
        );
    }

    let long = "x".repeat(100);
    let byte_limits = ExecutionLimits {
        max_output_bytes: 10,
        ..Default::default()
    };
    for (engine, mut db) in limited_engines(byte_limits) {
        db.execute_sql(&format!(
            "CREATE TABLE src(s TEXT); INSERT INTO src VALUES ('{long}')"
        ))
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(&mut *db, "CREATE TABLE out AS SELECT s FROM src").unwrap_err();
        assert!(
            error.contains("output byte limit exceeded"),
            "{engine}: {error}"
        );
        assert!(
            db.execute_sql("SELECT * FROM out").is_err(),
            "{engine} output byte limit rollback"
        );
    }
}

#[test]
fn temporary_tables_shadow_main_and_honor_qualified_names() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE shared(a INTEGER);
             INSERT INTO shared VALUES (1),(2);
             CREATE TEMP TABLE shared(b TEXT);
             INSERT INTO temp.shared VALUES ('temp-row');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(db.columns("SELECT * FROM shared"), vec!["b"], "{engine}");
        assert_eq!(
            db.rows("SELECT * FROM shared"),
            vec![vec![t("temp-row")]],
            "{engine}"
        );
        assert_eq!(
            db.columns("SELECT * FROM temp.shared"),
            vec!["b"],
            "{engine}"
        );
        assert_eq!(
            db.columns("SELECT * FROM main.shared"),
            vec!["a"],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT a FROM main.shared ORDER BY a"),
            vec![vec![i(1)], vec![i(2)]],
            "{engine}"
        );
        db.execute_sql("INSERT INTO shared VALUES ('unqualified')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("INSERT INTO main.shared VALUES (3)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT b FROM temp.shared ORDER BY b"),
            vec![vec![t("temp-row")], vec![t("unqualified")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT a FROM main.shared ORDER BY a"),
            vec![vec![i(1)], vec![i(2)], vec![i(3)]],
            "{engine}"
        );
        db.execute_sql("UPDATE shared SET b = 'changed'")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT a FROM main.shared ORDER BY a"),
            vec![vec![i(1)], vec![i(2)], vec![i(3)]],
            "{engine}"
        );
        db.execute_sql("DELETE FROM main.shared WHERE a = 2")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT b FROM shared ORDER BY b"),
            vec![vec![t("changed")], vec![t("changed")]],
            "{engine}"
        );
        exec(
            &mut *db,
            "CREATE TABLE main.shadow_created AS SELECT 4 AS v",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT v FROM main.shadow_created"),
            vec![vec![i(4)]],
            "{engine}"
        );
        db.execute_sql("CREATE TEMP TABLE shadow_created(w INT)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.columns("SELECT * FROM shadow_created"),
            vec!["w"],
            "{engine}"
        );
        db.execute_sql("DROP TABLE temp.shadow_created")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.columns("SELECT * FROM shadow_created"),
            vec!["v"],
            "{engine}"
        );
        db.execute_sql("DROP TABLE shared")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(db.columns("SELECT * FROM shared"), vec!["a"], "{engine}");
        assert_eq!(
            db.rows("SELECT a FROM shared ORDER BY a"),
            vec![vec![i(1)], vec![i(3)]],
            "{engine}"
        );
    }
}

#[test]
fn temporary_tables_are_connection_local_for_shared_engines() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE main_table(v TEXT); INSERT INTO main_table VALUES ('main')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql(
            "CREATE TEMP TABLE local(v TEXT);
             INSERT INTO local VALUES ('one');
             CREATE TEMP TABLE local_ctas AS SELECT 'ctas' AS v;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let Some(mut other) = db.connect() else {
            assert_eq!(
                engine, "memory",
                "shared engine {engine} must support connect"
            );
            continue;
        };
        assert_eq!(
            other.rows("SELECT v FROM main_table"),
            vec![vec![t("main")]],
            "{engine}: main table must be visible to another connection"
        );
        for sql in ["SELECT * FROM local", "SELECT * FROM temp.local"] {
            let error = other.try_rows(sql).unwrap_err();
            assert!(error.contains("no such table"), "{engine} {sql}: {error}");
        }
        let error = other.try_rows("SELECT * FROM local_ctas").unwrap_err();
        assert!(error.contains("no such table"), "{engine}: {error}");
        other
            .execute_sql("CREATE TEMP TABLE local(v TEXT); INSERT INTO local VALUES ('two')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT v FROM local"),
            vec![vec![t("one")]],
            "{engine}"
        );
        assert_eq!(
            other.rows("SELECT v FROM local"),
            vec![vec![t("two")]],
            "{engine}"
        );
        other
            .execute_sql("INSERT INTO main_table VALUES ('second')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT v FROM main_table ORDER BY v"),
            vec![vec![t("main")], vec![t("second")]],
            "{engine}"
        );
    }
}

#[test]
fn temporary_ddl_dml_and_ctas_roll_back_with_transactions() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE main_t(v INT); INSERT INTO main_t VALUES (1)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("BEGIN; CREATE TEMP TABLE local(v INT); INSERT INTO local VALUES (2)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(db.rows("SELECT v FROM local"), vec![vec![i(2)]], "{engine}");
        db.execute_sql("ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(db.execute_sql("SELECT * FROM local").is_err(), "{engine}");
        db.execute_sql(
            "BEGIN; CREATE TEMP TABLE local(v INT); INSERT INTO local VALUES (3); COMMIT",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(db.rows("SELECT v FROM local"), vec![vec![i(3)]], "{engine}");
        db.execute_sql("BEGIN; INSERT INTO local VALUES (4); ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(db.rows("SELECT v FROM local"), vec![vec![i(3)]], "{engine}");
        db.execute_sql("BEGIN; CREATE TEMP TABLE rolled AS SELECT * FROM main_t; ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            db.execute_sql("SELECT * FROM temp.rolled").is_err(),
            "{engine}"
        );
        db.execute_sql("SAVEPOINT s; CREATE TEMP TABLE sp(v INT); ROLLBACK TO s; RELEASE s")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(db.execute_sql("SELECT * FROM sp").is_err(), "{engine}");
    }
}

#[test]
fn temporary_constraints_indexes_alter_and_autoincrement_are_isolated() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE main_t(id INTEGER PRIMARY KEY, n INT UNIQUE);
             INSERT INTO main_t VALUES (1, 10);
             CREATE TEMP TABLE local(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 n INT UNIQUE CHECK(n > 0),
                 label TEXT
             );
             INSERT INTO local(n,label) VALUES (1,'a'),(2,'b');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id, label FROM local ORDER BY id"),
            vec![vec![i(1), t("a")], vec![i(2), t("b")]],
            "{engine}"
        );
        assert!(
            exec(&mut *db, "INSERT INTO local(n) VALUES (1)").is_err(),
            "{engine}"
        );
        assert!(
            exec(&mut *db, "INSERT INTO local(n) VALUES (-1)").is_err(),
            "{engine}"
        );
        db.execute_sql("CREATE UNIQUE INDEX local_label ON local(label)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            exec(&mut *db, "INSERT INTO local(n,label) VALUES (3,'a')").is_err(),
            "{engine}"
        );
        db.execute_sql("DROP INDEX local_label ON temp.local")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("ALTER TABLE temp.local ADD COLUMN extra TEXT DEFAULT 'd'")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT extra FROM local ORDER BY id"),
            vec![vec![t("d")], vec![t("d")]],
            "{engine}"
        );
        db.execute_sql("ALTER TABLE local RENAME COLUMN label TO name")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.columns("SELECT * FROM local"),
            vec!["id", "n", "name", "extra"],
            "{engine}"
        );
        db.execute_sql("ALTER TABLE temp.local DROP COLUMN extra")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.columns("SELECT * FROM local"),
            vec!["id", "n", "name"],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, n FROM main_t"),
            vec![vec![i(1), i(10)]],
            "{engine}"
        );
        let list = db.rows("PRAGMA table_list");
        assert!(
            list.iter()
                .any(|row| row[0] == t("temp") && row[1] == t("local") && row[2] == t("table")),
            "{engine}: {list:?}"
        );
        let error = db
            .execute_sql("CREATE TRIGGER tr AFTER INSERT ON local BEGIN SELECT 1; END")
            .unwrap_err();
        assert!(error.contains("temporary tables"), "{engine}: {error}");
    }
}

#[test]
fn update_from_updates_once_with_nulls_unmatched_and_empty_sources() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, v INT, note TEXT);
             INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c');
             CREATE TABLE s(id INT, v INT, note TEXT);
             INSERT INTO s VALUES (1, 100, 'x'), (3, NULL, 'z'), (4, 400, 'q');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "UPDATE t SET v = s.v, note = COALESCE(s.note, 'missing')
             FROM s WHERE t.id = s.id",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, v, note FROM t ORDER BY id"),
            vec![
                vec![i(1), i(100), t("x")],
                vec![i(2), i(20), t("b")],
                vec![i(3), Value::Null, t("z")],
            ],
            "{engine}"
        );
        let result = exec(&mut *db, "UPDATE t SET v = 99 FROM s WHERE s.id = -1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 0
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, v, note FROM t ORDER BY id"),
            vec![
                vec![i(1), i(100), t("x")],
                vec![i(2), i(20), t("b")],
                vec![i(3), Value::Null, t("z")],
            ],
            "{engine}"
        );
        let result = exec(
            &mut *db,
            "UPDATE t AS target SET v = q.total
             FROM (SELECT id, SUM(v) AS total FROM s GROUP BY id) AS q
             WHERE target.id = q.id",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, v FROM t ORDER BY id"),
            vec![
                vec![i(1), i(100)],
                vec![i(2), i(20)],
                vec![i(3), Value::Null],
            ],
            "{engine}"
        );
        db.execute_sql("UPDATE t SET v = 0 FROM s WHERE s.id = 2 AND 0")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 2"),
            vec![vec![i(20)]],
            "{engine}"
        );
        db.execute_sql(
            "CREATE TABLE u(id INT, v INT);
             INSERT INTO u VALUES (1, 7), (1, 8);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(&mut *db, "UPDATE t SET v = u.v FROM u WHERE t.id = u.id")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 1
            },
            "{engine}"
        );
        let rows = db.rows("SELECT v FROM t WHERE id = 1");
        assert!(
            rows == vec![vec![i(7)]] || rows == vec![vec![i(8)]],
            "{engine}: {rows:?}"
        );
    }
}

#[test]
fn update_from_aliases_self_joins_returning_triggers_and_rollback() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, v INT);
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);
             CREATE TABLE s(id INT, v INT);
             INSERT INTO s VALUES (1, 100), (2, 200), (3, 300);
             CREATE TABLE log(id INT, old_v INT, new_v INT);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql(
            "CREATE TRIGGER t_after AFTER UPDATE OF v ON t
             BEGIN INSERT INTO log VALUES (NEW.id, OLD.v, NEW.v); END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "UPDATE t AS target SET v = src.v FROM s AS src
             WHERE target.id = src.id AND target.id = 1
             RETURNING id, v",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        match result {
            QueryResult::Select { columns, rows } => {
                assert_eq!(columns, vec!["id", "v"], "{engine}");
                assert_eq!(rows, vec![vec![i(1), i(100)]], "{engine}");
            }
            other => panic!("{engine}: expected rows, got {other:?}"),
        }
        assert_eq!(
            db.rows("SELECT id, old_v, new_v FROM log"),
            vec![vec![i(1), i(10), i(100)]],
            "{engine}"
        );
        let result = exec(
            &mut *db,
            "UPDATE t AS a SET v = b.v FROM t AS b
             WHERE a.id = b.id AND a.id = 2 AND b.id = 2",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 2"),
            vec![vec![i(20)]],
            "{engine}"
        );
        for sql in [
            "UPDATE t SET v = 1 FROM t",
            "UPDATE t AS x SET v = 1 FROM s AS x WHERE x.id = 1",
            "UPDATE t AS x SET v = 1 FROM s JOIN s AS x ON 1 WHERE x.id = 1",
        ] {
            let error = exec(&mut *db, sql).unwrap_err();
            assert!(error.contains("duplicate"), "{engine} {sql}: {error}");
        }
        db.execute_sql(
            "CREATE TABLE limited(v INT UNIQUE);
             INSERT INTO limited VALUES (10),(20);
             INSERT INTO s VALUES (1, 10);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            exec(&mut *db, "UPDATE limited SET v = s.v FROM s WHERE s.id = 1").is_err(),
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT v FROM limited ORDER BY v"),
            vec![vec![i(10)], vec![i(20)]],
            "{engine}"
        );
        let before = db.rows("SELECT id, v FROM t ORDER BY id");
        db.execute_sql("BEGIN; UPDATE t SET v = 999 FROM s WHERE t.id = s.id; ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id, v FROM t ORDER BY id"),
            before,
            "{engine}"
        );
    }
}

#[test]
fn update_from_order_limit_parameters_and_validation() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, v INT, note TEXT);
             INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c');
             CREATE TABLE s(id INT, v INT);
             INSERT INTO s VALUES (1, 100), (2, 200), (3, 300);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "UPDATE t SET note = 'limited' FROM s
             WHERE t.id = s.id ORDER BY t.id DESC LIMIT 1",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, note FROM t ORDER BY id"),
            vec![
                vec![i(1), t("a")],
                vec![i(2), t("b")],
                vec![i(3), t("limited")],
            ],
            "{engine}"
        );
        let prepared = db
            .prepare(
                "UPDATE t SET v = ?1 FROM s
                 WHERE t.id = s.id AND s.v >= ?2",
            )
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = db
            .execute_prepared(&prepared, &[i(500), i(200)])
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, v FROM t ORDER BY id"),
            vec![vec![i(1), i(10)], vec![i(2), i(500)], vec![i(3), i(500)],],
            "{engine}"
        );
        let error = db.execute_prepared(&prepared, &[i(1)]).unwrap_err();
        assert!(error.contains("expected 2 parameters"), "{engine}: {error}");
        let error = exec(&mut *db, "UPDATE t SET note = s.missing FROM s WHERE 0").unwrap_err();
        assert!(error.contains("no such column"), "{engine}: {error}");
        let error = exec(
            &mut *db,
            "UPDATE t SET note = s.id FROM s WHERE missing = 1",
        )
        .unwrap_err();
        assert!(error.contains("no such column"), "{engine}: {error}");
    }
}

#[test]
fn update_from_output_limits_roll_back_statement() {
    let limits = ExecutionLimits {
        max_output_rows: 1,
        ..Default::default()
    };
    for (engine, mut db) in limited_engines(limits) {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, v INT);
             INSERT INTO t VALUES (1, 10), (2, 20);
             CREATE TABLE s(id INT, v INT);
             INSERT INTO s VALUES (1, 100), (2, 200);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(
            &mut *db,
            "UPDATE t SET v = s.v FROM s WHERE t.id = s.id RETURNING id",
        )
        .unwrap_err();
        assert!(
            error.contains("output row limit exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 1"),
            vec![vec![i(10)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 2"),
            vec![vec![i(20)]],
            "{engine}"
        );
        let error = exec(
            &mut *db,
            "UPDATE t SET v = s.v FROM s WHERE t.id = s.id ORDER BY t.id LIMIT 2 RETURNING v",
        )
        .unwrap_err();
        assert!(
            error.contains("output row limit exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 1"),
            vec![vec![i(10)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT v FROM t WHERE id = 2"),
            vec![vec![i(20)]],
            "{engine}"
        );
    }
}

#[cfg(unix)]
#[test]
fn disk_ctas_and_temp_schema_dump_restore_and_reopen() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "rusql-ctas-persist-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("main.db");
    let reopen_path = path.clone();
    {
        let mut db =
            rusql::v2::disk::Database::open_with_options(&path, rusql::v2::Options::default())
                .unwrap();
        db.execute_sql(
            "CREATE TABLE src(id INT, name TEXT);
             INSERT INTO src VALUES (1,'one'),(2,'two');
             CREATE TABLE dst AS SELECT id, name FROM src WHERE id = 1;
             CREATE TEMP TABLE local_secret(v INT);
             INSERT INTO local_secret VALUES (7);",
        )
        .unwrap();
        let mut dump = Vec::new();
        db.dump_sql(&mut dump).unwrap();
        let dump = String::from_utf8(dump).unwrap();
        assert!(dump.contains("CREATE TABLE \"dst\""), "{dump}");
        assert!(dump.contains("INSERT INTO \"dst\""), "{dump}");
        assert!(dump.contains("INSERT INTO \"src\""), "{dump}");
        assert!(!dump.contains("local_secret"), "{dump}");
        let mut schema = Vec::new();
        db.schema_sql(&mut schema).unwrap();
        let schema = String::from_utf8(schema).unwrap();
        assert!(schema.contains("CREATE TABLE \"dst\""), "{schema}");
        assert!(!schema.contains("local_secret"), "{schema}");
        db.execute_sql("INSERT INTO dst VALUES (3,'three')")
            .unwrap();
    }
    {
        let mut reopened = rusql::v2::disk::Database::open_with_options(
            reopen_path,
            rusql::v2::Options::default(),
        )
        .unwrap();
        assert_eq!(
            reopened
                .execute_sql("SELECT id, name FROM dst ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![i(1), t("one")], vec![i(3), t("three")]],
            }
        );
        assert!(reopened.execute_sql("SELECT * FROM local_secret").is_err());
    }
    {
        let destination = root.join("restored.db");
        let mut restored = rusql::v2::disk::Database::open_with_options(
            &destination,
            rusql::v2::Options::default(),
        )
        .unwrap();
        let mut original = rusql::v2::disk::Database::open_with_options(
            root.join("dump.db"),
            rusql::v2::Options::default(),
        )
        .unwrap();
        original
            .execute_sql(
                "CREATE TABLE src(id INT, name TEXT);
                 INSERT INTO src VALUES (1,'one'),(2,'two');
                 CREATE TABLE dst AS SELECT id, name FROM src WHERE id = 1;",
            )
            .unwrap();
        let mut dump = Vec::new();
        original.dump_sql(&mut dump).unwrap();
        restored.restore_sql(dump.as_slice()).unwrap();
        let result = restored
            .execute_sql("SELECT id, name FROM dst")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            result,
            QueryResult::Select {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![i(1), t("one")]],
            }
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn schema_text_and_dump_include_ctas_but_exclude_temp_tables() {
    let mut db = rusql::MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE src(id INT, name TEXT);
         INSERT INTO src VALUES (1,'one');
         CREATE TABLE dst AS SELECT id, name FROM src;
         CREATE TEMP TABLE local_secret(v INT);
         INSERT INTO local_secret VALUES (9);",
    )
    .unwrap();
    let schema = db.schema_text();
    assert!(schema.contains("CREATE TABLE \"dst\""), "{schema}");
    assert!(!schema.contains("local_secret"), "{schema}");
    let dump = db.dump_sql().unwrap();
    assert!(dump.contains("INSERT INTO \"dst\""), "{dump}");
    assert!(!dump.contains("local_secret"), "{dump}");
    let mut restored = rusql::MemoryDatabase::new();
    restored.restore_sql(&dump).unwrap();
    assert_eq!(
        restored
            .execute_sql("SELECT id, name FROM dst")
            .unwrap()
            .pop()
            .unwrap(),
        QueryResult::Select {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![i(1), t("one")]],
        }
    );
    assert!(restored.execute_sql("SELECT * FROM local_secret").is_err());
}

#[test]
fn temp_mutations_read_statement_snapshot_including_ctes_and_main_under_shadowing() {
    for (engine, mut db) in engines() {
        db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, v INT);
            INSERT INTO t VALUES(1,10),(2,20),(3,30);
            CREATE TEMP TABLE t(id INTEGER PRIMARY KEY, v INT);
            WITH src AS (SELECT * FROM main.t WHERE id<3) INSERT INTO temp.t SELECT id,v FROM src;
            CREATE TEMP TABLE summary AS SELECT max(v) AS maxval FROM main.t;
            WITH src AS (SELECT id,v FROM main.t) UPDATE temp.t SET v=src.v+1 FROM src WHERE t.id=src.id;
            UPDATE temp.t SET v = (SELECT max(v) FROM temp.t) + (SELECT maxval FROM summary);
            INSERT INTO temp.t SELECT 3, (SELECT sum(v) FROM temp.t);
            DELETE FROM temp.t WHERE id IN (SELECT id FROM main.t WHERE v=20)")
            .unwrap_or_else(|e|panic!("{engine}: {e}"));
        assert_eq!(
            db.rows("SELECT id,v FROM temp.t ORDER BY id"),
            vec![vec![i(1), i(51)], vec![i(3), i(102)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT sum(v) FROM main.t"),
            vec![vec![i(60)]],
            "{engine}"
        );
        assert!(db
            .execute_sql("INSERT INTO temp.t SELECT * FROM main.t")
            .is_err());
        assert_eq!(
            db.rows("SELECT count(*) FROM temp.t"),
            vec![vec![i(2)]],
            "{engine}"
        );
    }
}
