use rusql::parser::parse_statements;
use rusql::{ExecutionLimits, QueryResult, Value};

trait Engine {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String>;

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
}

struct V2(rusql::v2::MemoryDatabase);

impl Engine for V2 {
    fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, String> {
        self.0.execute_sql(sql).map_err(|error| error.to_string())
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
            "rusql-upsert-{}-{}",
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

fn low_work_engines(limit: u64) -> Vec<(&'static str, Box<dyn Engine>)> {
    let limits = ExecutionLimits {
        max_work_steps: limit,
        ..ExecutionLimits::default()
    };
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
fn parser_accepts_conflict_clauses_and_rejects_unsupported_targets() {
    for sql in [
        "INSERT OR REPLACE INTO t VALUES (1)",
        "INSERT OR IGNORE INTO t VALUES (1)",
        "INSERT OR FAIL INTO t VALUES (1)",
        "INSERT OR ABORT INTO t VALUES (1)",
        "INSERT OR ROLLBACK INTO t VALUES (1)",
        "INSERT INTO t(a,b) VALUES (1,2) ON CONFLICT DO NOTHING",
        "INSERT INTO t(a,b) VALUES (1,2) ON CONFLICT(a) DO NOTHING",
        "INSERT INTO t(a,b) VALUES (1,2) ON CONFLICT(a) DO UPDATE SET b = excluded.b WHERE excluded.b IS NOT NULL",
        "INSERT INTO t(a) SELECT a FROM s ON CONFLICT(a) DO UPDATE SET a = excluded.a + 1",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT OR REPLACE INTO t VALUES (NEW.a) ON CONFLICT(a) DO NOTHING; END",
    ] {
        assert!(parse_statements(sql).is_ok(), "{sql}");
    }
    for (sql, needle) in [
        (
            "INSERT OR WHAT INTO t VALUES (1)",
            "unknown INSERT conflict algorithm",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (lower(a)) DO NOTHING",
            "unsupported ON CONFLICT target expression",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (a COLLATE nocase) DO NOTHING",
            "COLLATE",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (a DESC) DO NOTHING",
            "ordered ON CONFLICT targets",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (a) WHERE a > 0 DO NOTHING",
            "partial-index",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1",
            "requires a conflict target",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT () DO NOTHING",
            "at least one column",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (a) DO",
            "expected NOTHING or UPDATE",
        ),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 1, A = 2",
            "duplicate assignment",
        ),
    ] {
        let error = parse_statements(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
}

#[test]
fn insert_or_replace_replaces_all_conflicts_and_keeps_nulls_distinct() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE,
             required TEXT NOT NULL DEFAULT 'fallback', note TEXT);
             INSERT INTO t VALUES (1,'x','r','one'),(2,'y','r','two')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            exec(
                &mut *db,
                "INSERT OR REPLACE INTO t(id,k,required,note)
                 VALUES (1,'y',NULL,'replaced')",
            )
            .unwrap_or_else(|error| panic!("{engine}: {error}")),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id,k,required,note FROM t ORDER BY id"),
            vec![vec![i(1), t("y"), t("fallback"), t("replaced")]],
            "{engine}"
        );
        exec(
            &mut *db,
            "INSERT OR REPLACE INTO t(id,k,required,note)
             VALUES (3,NULL,'r','n3'),(4,NULL,'r','n4')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(3)], vec![i(4)]],
            "{engine}"
        );
    }
}

#[test]
fn insert_or_ignore_skips_local_and_unique_conflicts() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE,
             required TEXT NOT NULL, n INT CHECK(n >= 0));
             INSERT INTO t VALUES (1,'a','r',1)",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "INSERT OR IGNORE INTO t VALUES
             (2,'a',NULL,5),(3,'c','r',-1),(4,'d',NULL,5),
             (5,'e','r',5),(1,'b','r',7),(6,'f','r',NULL)",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(5)], vec![i(6)]],
            "{engine}"
        );
        db.execute_sql(
            "CREATE TABLE u(a INT, b INT, UNIQUE(a,b));
             INSERT INTO u VALUES (1,1)",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let result = exec(
            &mut *db,
            "INSERT OR IGNORE INTO u VALUES (1,1),(1,NULL),(1,2)",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT a,b FROM u ORDER BY b"),
            vec![vec![i(1), Value::Null], vec![i(1), i(1)], vec![i(1), i(2)]],
            "{engine}"
        );
    }
}

#[test]
fn conflict_algorithms_abort_fail_ignore_and_rollback_as_documented() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1,'seed')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for (algorithm, ids) in [
            ("", vec![vec![i(1)], vec![i(2)]]),
            ("OR ABORT ", vec![vec![i(1)], vec![i(2)]]),
        ] {
            db.execute_sql("BEGIN").unwrap();
            exec(&mut *db, "INSERT INTO t VALUES (2,'ok')").unwrap();
            assert!(
                exec(
                    &mut *db,
                    &format!("INSERT {algorithm}INTO t VALUES (3,'a'),(1,'dup'),(4,'b')")
                )
                .is_err(),
                "{engine} {algorithm}"
            );
            assert_eq!(
                db.rows("SELECT id FROM t ORDER BY id"),
                ids,
                "{engine} {algorithm}"
            );
            db.execute_sql("ROLLBACK").unwrap();
        }
        db.execute_sql("BEGIN").unwrap();
        exec(&mut *db, "INSERT INTO t VALUES (2,'ok')").unwrap();
        assert!(exec(
            &mut *db,
            "INSERT OR FAIL INTO t VALUES (3,'a'),(1,'dup'),(4,'b')"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(2)], vec![i(3)]],
            "{engine} fail"
        );
        db.execute_sql("ROLLBACK").unwrap();
        db.execute_sql("BEGIN").unwrap();
        let result = exec(
            &mut *db,
            "INSERT OR IGNORE INTO t VALUES (3,'a'),(1,'dup'),(4,'b')",
        )
        .unwrap();
        assert_eq!(
            result,
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(3)], vec![i(4)]],
            "{engine} ignore"
        );
        db.execute_sql("ROLLBACK").unwrap();
        db.execute_sql("BEGIN").unwrap();
        exec(&mut *db, "INSERT INTO t VALUES (2,'ok')").unwrap();
        assert!(exec(
            &mut *db,
            "INSERT OR ROLLBACK INTO t VALUES (3,'a'),(1,'dup'),(4,'b')"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)]],
            "{engine} rollback"
        );
        db.execute_sql("BEGIN").unwrap();
        db.execute_sql("ROLLBACK").unwrap();
        assert!(exec(
            &mut *db,
            "INSERT OR FAIL INTO t VALUES (10,'a'),(1,'dup'),(11,'b')"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(10)]],
            "{engine} autocommit fail"
        );
        assert!(exec(&mut *db, "INSERT OR ABORT INTO t VALUES (12,'a'),(1,'dup')").is_err());
        assert!(exec(
            &mut *db,
            "INSERT OR ROLLBACK INTO t VALUES (13,'a'),(1,'dup')"
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(10)]],
            "{engine} autocommit abort/rollback"
        );
    }
}

#[test]
fn upsert_do_nothing_and_do_update_cover_targets_nulls_where_and_select() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE, n INT, note TEXT);
             INSERT INTO t VALUES (1,'a',10,'old'),(2,'b',20,'old')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) VALUES (3,'a',30,'new')
                 ON CONFLICT(k) DO NOTHING",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 0
            },
            "{engine}"
        );
        assert!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) VALUES (3,'a',30,'new')
                 ON CONFLICT(id) DO NOTHING",
            )
            .is_err(),
            "{engine} non-target conflict"
        );
        assert_eq!(
            db.rows("SELECT id,k,n,note FROM t ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(10), t("old")],
                vec![i(2), t("b"), i(20), t("old")]
            ],
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) VALUES (4,'c',40,'new')
                 ON CONFLICT DO NOTHING",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note)
                 VALUES (5,'d',50,'x'),(5,'e',60,'y')
                 ON CONFLICT(id) DO NOTHING",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT k,n FROM t WHERE id=5"),
            vec![vec![t("d"), i(50)]],
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) VALUES (3,'a',30,'new')
                 ON CONFLICT(k) DO UPDATE
                 SET n = n + excluded.n, note = t.note || ':' || excluded.note
                 WHERE excluded.n > n",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 1
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id,k,n,note FROM t WHERE k='a'"),
            vec![vec![i(1), t("a"), i(40), t("old:new")]],
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) VALUES (6,'b',5,'skip')
                 ON CONFLICT(k) DO UPDATE SET n = excluded.n
                 WHERE excluded.n > n",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 0
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT n FROM t WHERE k='b'"),
            vec![vec![i(20)]],
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note)
                 VALUES (7,NULL,70,'null'),(8,NULL,80,'null')
                 ON CONFLICT(k) DO UPDATE SET n=excluded.n",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note)
                 VALUES (9,'z',1,'first'),(10,'z',2,'second')
                 ON CONFLICT(k) DO UPDATE SET n=excluded.n, note=excluded.note",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id,k,n,note FROM t WHERE k='z'"),
            vec![vec![i(9), t("z"), i(2), t("second")]],
            "{engine}"
        );
        db.execute_sql(
            "CREATE TABLE src(id INT, k TEXT, n INT, note TEXT);
             INSERT INTO src VALUES (11,'q',5,'src'),(1,'a',50,'fromselect')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            exec(
                &mut *db,
                "INSERT INTO t(id,k,n,note) SELECT id,k,n,note FROM src
                 ON CONFLICT(k) DO UPDATE SET n=excluded.n, note=excluded.note",
            )
            .unwrap(),
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: 2
            },
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT n,note FROM t WHERE k='a'"),
            vec![vec![i(50), t("fromselect")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT n,note FROM t WHERE k='q'"),
            vec![vec![i(5), t("src")]],
            "{engine}"
        );
    }
}

#[test]
fn upsert_rejects_unsupported_targets_and_constraint_failures() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT UNIQUE, b INT, c INT);
             CREATE TABLE v(k TEXT UNIQUE, n INT CHECK(n > 0));
             INSERT INTO v VALUES ('a',1);
             CREATE TABLE w(a INT UNIQUE, b INT UNIQUE);
             INSERT INTO w VALUES (1,1),(2,2)",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for sql in [
            "INSERT INTO t(id,a,b,c) VALUES (1,1,1,1) ON CONFLICT(missing) DO NOTHING",
            "INSERT INTO t(id,a,b,c) VALUES (1,1,1,1) ON CONFLICT(b) DO NOTHING",
            "INSERT INTO t(id,a,b,c) VALUES (1,1,1,1) ON CONFLICT(a) DO UPDATE SET b = excluded.missing",
            "INSERT INTO t(id,a,b,c) VALUES (1,1,1,1) ON CONFLICT(a) DO UPDATE SET missing = 1",
            "INSERT INTO t(id,a,b,c) SELECT 1,1,1,1 FROM t WHERE 0 ON CONFLICT(missing) DO UPDATE SET b=1",
            "INSERT INTO t(id,a,b,c) SELECT 1,1,1,1 FROM t WHERE 0 ON CONFLICT(a) DO UPDATE SET b=excluded.missing",
        ] {
            let error = exec(&mut *db, sql).unwrap_err();
            assert!(!error.is_empty(), "{engine}: {sql}");
        }
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t"),
            vec![vec![i(0)]],
            "{engine}"
        );
        assert!(exec(
            &mut *db,
            "INSERT INTO v(k,n) VALUES ('a',0) ON CONFLICT(k) DO UPDATE SET n=excluded.n",
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT k,n FROM v"),
            vec![vec![t("a"), i(1)]],
            "{engine}"
        );
        assert!(exec(
            &mut *db,
            "INSERT INTO w(a,b) VALUES (1,2) ON CONFLICT(a) DO UPDATE SET b=excluded.b",
        )
        .is_err());
        assert_eq!(
            db.rows("SELECT a,b FROM w ORDER BY a"),
            vec![vec![i(1), i(1)], vec![i(2), i(2)]],
            "{engine}"
        );
    }
}

#[test]
fn upsert_and_conflict_algorithms_preserve_autoincrement_counters() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, k TEXT UNIQUE, v TEXT);
             INSERT INTO t(k,v) VALUES ('a','one'),('b','two')",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)], vec![i(2)]],
            "{engine}"
        );
        exec(
            &mut *db,
            "INSERT INTO t(id,k,v) VALUES (NULL,'a','updated')
             ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        exec(&mut *db, "INSERT INTO t(k,v) VALUES ('c','three')").unwrap();
        exec(
            &mut *db,
            "INSERT OR IGNORE INTO t(k,v) VALUES ('a','ignored')",
        )
        .unwrap();
        exec(&mut *db, "INSERT INTO t(k,v) VALUES ('d','four')").unwrap();
        assert_eq!(
            db.rows("SELECT id,v FROM t WHERE k='a'"),
            vec![vec![i(1), t("updated")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE k='c'"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE k='d'"),
            vec![vec![i(4)]],
            "{engine}"
        );
    }
}

#[test]
fn work_limits_abort_conflict_statements_without_partial_rows() {
    for (engine, mut db) in low_work_engines(12) {
        db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("INSERT INTO t VALUES (1,'a')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = exec(
            &mut *db,
            "INSERT OR IGNORE INTO t VALUES (2,'a'),(3,'b'),(4,'c'),(5,'d'),(6,'e')",
        )
        .unwrap_err();
        assert!(
            error.contains("execution work limit exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t ORDER BY id"),
            vec![vec![i(1)]],
            "{engine}"
        );
    }
}

#[cfg(unix)]
#[test]
fn disk_upsert_persists_across_reopen() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "rusql-upsert-reopen-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("db");
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT UNIQUE, n INT);
             INSERT INTO t VALUES (1,'a',1);
             INSERT INTO t VALUES (1,'a',2) ON CONFLICT(k) DO UPDATE SET n=excluded.n;
             INSERT OR IGNORE INTO t VALUES (2,'a',9)",
        )
        .unwrap();
    }
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        let rows: Vec<Vec<Value>> = db
            .query("SELECT id,k,n FROM t ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(rows, vec![vec![i(1), t("a"), i(2)]]);
        db.execute_sql("INSERT OR REPLACE INTO t VALUES (1,'a',3)")
            .unwrap();
    }
    {
        let db = rusql::v2::disk::Database::open(&path).unwrap();
        let rows: Vec<Vec<Value>> = db
            .query("SELECT id,k,n FROM t ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(rows, vec![vec![i(1), t("a"), i(3)]]);
    }
    drop(std::fs::remove_dir_all(directory));
}

#[test]
fn trigger_generated_ids_are_visible_to_later_candidates() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, flag INT);
            CREATE TRIGGER duplicate AFTER INSERT ON t WHEN new.flag=1 BEGIN
                INSERT INTO t(flag) VALUES(2);
            END;
            INSERT INTO t(flag) VALUES(1),(1)",
        )
        .unwrap_or_else(|e| panic!("{engine}: {e}"));
        assert_eq!(
            db.rows("SELECT id,flag FROM t ORDER BY id"),
            vec![
                vec![i(1), i(1)],
                vec![i(2), i(2)],
                vec![i(3), i(1)],
                vec![i(4), i(2)]
            ],
            "{engine}"
        );
        db.execute_sql("DELETE FROM t; INSERT INTO t(flag) VALUES(0)")
            .unwrap();
        assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(5)]], "{engine}");
    }
}
