use std::collections::BTreeSet;

use rusql::parser::parse_statements;
use rusql::QueryResult;
use rusql::Value;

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

    fn exec(&mut self, sql: &str) -> Result<QueryResult, String> {
        let mut results = self.execute_sql(sql)?;
        Ok(results.pop().expect("statement result"))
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
            "rusql-collation-{}-{}",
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

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn text_set(rows: Vec<Vec<Value>>) -> BTreeSet<String> {
    rows.into_iter()
        .map(|row| match &row[0] {
            Value::Text(text) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

#[test]
fn parser_collation_and_index_forms() {
    for sql in [
        "CREATE TABLE t(name TEXT COLLATE NOCASE)",
        "CREATE TABLE t(name TEXT COLLATE RTRIM, x INT, UNIQUE(name))",
        "ALTER TABLE t ADD COLUMN code TEXT COLLATE NOCASE",
        "SELECT name COLLATE BINARY FROM t ORDER BY name COLLATE RTRIM",
        "SELECT name FROM t WHERE name = 'a' COLLATE NOCASE",
        "CREATE INDEX i ON t(name COLLATE NOCASE)",
        "CREATE UNIQUE INDEX i ON t(lower(name)) WHERE active = 1",
        "CREATE INDEX i ON t(a + b, name COLLATE RTRIM)",
        "CREATE INDEX i ON t(name) WHERE lower(name) != 'hidden'",
    ] {
        assert!(parse_statements(sql).is_ok(), "{sql}");
    }
    for (sql, needle) in [
        (
            "CREATE TABLE t(name TEXT COLLATE bogus)",
            "unknown collation",
        ),
        (
            "CREATE TABLE t(name TEXT COLLATE NOCASE COLLATE RTRIM)",
            "COLLATE specified more than once",
        ),
        ("SELECT name COLLATE bogus FROM t", "unknown collation"),
        (
            "CREATE INDEX i ON t(name COLLATE bogus)",
            "unknown collation",
        ),
        ("CREATE INDEX i ON t()", "unexpected"),
        ("CREATE INDEX i ON t(a) WHERE", "unexpected"),
        ("CREATE TABLE t(name TEXT COLLATE)", "expected"),
        (
            "INSERT INTO t VALUES ('x') ON CONFLICT (a COLLATE NOCASE) DO NOTHING",
            "COLLATE in ON CONFLICT target is not supported",
        ),
    ] {
        let error = parse_statements(sql).unwrap_err().to_string();
        assert!(error.contains(needle), "{sql}: {error}");
    }
}

#[test]
fn column_collations_apply_to_comparisons_order_and_overrides() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(name TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM,
                             b TEXT);
             INSERT INTO t VALUES
                ('alpha','x','alpha'),
                ('ALPHA','x ','ALPHA'),
                ('Beta','x  ','Beta'),
                ('gamma','y','gamma');
             CREATE TABLE o(name TEXT COLLATE NOCASE);
             INSERT INTO o VALUES ('Beta'),('apple'),('gamma');
             CREATE TABLE m(a TEXT COLLATE NOCASE, b TEXT);
             INSERT INTO m VALUES ('ABC','abc'),('ABC','ABC');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE name = 'ALPHA'"),
            vec![vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name = 'ALPHA'")),
            BTreeSet::from(["ALPHA".to_string(), "alpha".to_string()]),
            "{engine}"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name = 'Alpha'")),
            BTreeSet::from(["ALPHA".to_string(), "alpha".to_string()]),
            "{engine}"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name COLLATE BINARY = 'alpha'")),
            BTreeSet::from(["alpha".to_string()]),
            "{engine}: explicit BINARY on left keeps only binary matches"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name COLLATE BINARY = 'ALPHA'")),
            BTreeSet::from(["ALPHA".to_string()]),
            "{engine}"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name = 'ALPHA' COLLATE BINARY")),
            BTreeSet::from(["ALPHA".to_string()]),
            "{engine}: explicit right COLLATE wins over column collation"
        );
        assert_eq!(
            text_set(db.rows("SELECT name FROM t WHERE name != 'ALPHA'")),
            BTreeSet::from(["Beta".to_string(), "gamma".to_string()]),
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE name < 'beta'"),
            vec![vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE name BETWEEN 'a' AND 'b'"),
            vec![vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT name FROM o WHERE name = 'APPLE'"),
            vec![vec![t("apple")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT name FROM o WHERE name COLLATE BINARY = 'APPLE'"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT name FROM o ORDER BY name"),
            vec![vec![t("apple")], vec![t("Beta")], vec![t("gamma")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT name FROM o ORDER BY name COLLATE BINARY"),
            vec![vec![t("Beta")], vec![t("apple")], vec![t("gamma")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE r = 'x'"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE r = 'x '"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE r BETWEEN 'x' AND 'x '"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE r < 'y'"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM m WHERE a = b"),
            vec![vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM m WHERE a = b COLLATE BINARY"),
            vec![vec![i(1)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM m WHERE a COLLATE BINARY = b"),
            vec![vec![i(1)]],
            "{engine}"
        );
    }
}

#[test]
fn collated_unique_constraints_indexes_and_expressions() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE u(code TEXT COLLATE NOCASE UNIQUE, tag TEXT);
             INSERT INTO u VALUES ('Abc','one');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            db.exec("INSERT INTO u VALUES ('aBC','two')").is_err(),
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM u"),
            vec![vec![i(1)]],
            "{engine}"
        );
        db.execute_sql(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, code TEXT COLLATE RTRIM);
             CREATE TABLE p2(id INTEGER PRIMARY KEY, code TEXT COLLATE RTRIM,
                             CONSTRAINT code_unique UNIQUE(code));
             INSERT INTO p2 VALUES (1,'x  ');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            db.exec("INSERT INTO p2 VALUES (2,'x')").is_err(),
            "{engine}"
        );
        db.execute_sql("CREATE TABLE b(code TEXT COLLATE NOCASE); INSERT INTO b VALUES ('A')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("CREATE UNIQUE INDEX b_bin ON b(code COLLATE BINARY)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("INSERT INTO b VALUES ('a')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(db.exec("INSERT INTO b VALUES ('A')").is_err(), "{engine}");
        db.execute_sql("DROP INDEX b_bin")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.execute_sql("INSERT INTO b VALUES ('A')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM b"),
            vec![vec![i(3)]],
            "{engine}"
        );
    }
}

#[test]
fn expression_indexes_are_used_maintained_and_rolled_back() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score INT);
             INSERT INTO t VALUES
                (1,'Alpha',10),
                (2,'beta',20),
                (3,'ALPHA',30),
                (4,'gamma',40);
             CREATE INDEX ix_lower ON t(lower(name));
             CREATE INDEX ix_sum ON t(score + 1);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) = 'alpha' ORDER BY id"),
            vec![vec![i(1)], vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) >= 'beta' ORDER BY id"),
            vec![vec![i(2)], vec![i(4)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score + 1 > 30 ORDER BY id"),
            vec![vec![i(3)], vec![i(4)]],
            "{engine}: expression range index"
        );
        db.execute_sql("UPDATE t SET name = 'zeta' WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) = 'alpha'"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) = 'zeta'"),
            vec![vec![i(1)]],
            "{engine}"
        );
        db.execute_sql("DELETE FROM t WHERE id = 2")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) = 'beta'"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        db.execute_sql("BEGIN; UPDATE t SET score = 100 WHERE id = 4; ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT score FROM t WHERE id = 4"),
            vec![vec![i(40)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score + 1 > 30 ORDER BY id"),
            vec![vec![i(3)], vec![i(4)]],
            "{engine}"
        );
        db.execute_sql("BEGIN; CREATE INDEX ix_tag ON t(lower(name)) WHERE score > 0; ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let indexes = db.rows("PRAGMA index_list(t)");
        assert!(
            !indexes.iter().any(|row| row[1] == t("ix_tag")),
            "{engine}: {indexes:?}"
        );
    }
}

#[test]
fn expression_and_partial_index_validation_and_empty_tables() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score INT);
             CREATE INDEX empty_expr ON t(lower(name));
             CREATE UNIQUE INDEX empty_part ON t(score) WHERE score > 0;
             CREATE INDEX empty_mix ON t(score + 1) WHERE lower(name) != 'hidden';",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t WHERE lower(name) = 'a'"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score > 0"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        for (sql, needle) in [
            ("CREATE INDEX bad ON t(id + ?)", "parameter"),
            ("CREATE INDEX bad ON t(sum(score))", "aggregate"),
            ("CREATE INDEX bad ON t((SELECT 1))", "subqueries"),
            (
                "CREATE INDEX bad ON t(score) WHERE count(*) > 0",
                "aggregate",
            ),
            ("CREATE INDEX bad ON t(other.score)", "not 't'"),
            ("CREATE INDEX bad ON t(score) WHERE ? > 0", "parameter"),
        ] {
            let error = db.exec(sql).unwrap_err();
            assert!(error.contains(needle), "{engine} {sql}: {error}");
        }
        db.execute_sql("INSERT INTO t VALUES (1,'a',0),(2,'b',0),(3,'hidden',5);")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score > 0 ORDER BY id"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score = 0 ORDER BY id"),
            vec![vec![i(1)], vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE score + 1 > 1 AND lower(name) = 'hidden'"),
            vec![vec![i(3)]],
            "{engine}"
        );
    }
}

#[test]
fn partial_indexes_filter_mutations_and_unique_scope() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, v INT, tag TEXT);
             INSERT INTO p VALUES
                (1,-1,'neg'),(2,0,'zero'),(3,5,'five'),
                (4,10,'ten'),(5,20,'twenty');
             CREATE INDEX ix_pos ON p(v) WHERE v > 0;
             CREATE UNIQUE INDEX ux_pos ON p(v) WHERE v > 0;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v > 0 ORDER BY v"),
            vec![vec![i(3)], vec![i(4)], vec![i(5)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v > 0 AND v <= 10 ORDER BY v"),
            vec![vec![i(3)], vec![i(4)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = -1"),
            vec![vec![i(1)]],
            "{engine}: partial index must not hide excluded rows"
        );
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v >= 0 ORDER BY v"),
            vec![vec![i(2)], vec![i(3)], vec![i(4)], vec![i(5)]],
            "{engine}: partial index must not hide boundary rows"
        );
        db.execute_sql("INSERT INTO p VALUES (6,-1,'neg-two')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            db.exec("INSERT INTO p VALUES (7,5,'dup')").is_err(),
            "{engine}"
        );
        assert!(
            db.exec("UPDATE p SET v = 20 WHERE id = 4").is_err(),
            "{engine}"
        );
        db.execute_sql("UPDATE p SET v = 7 WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = 7"),
            vec![vec![i(1)]],
            "{engine}"
        );
        db.execute_sql("UPDATE p SET v = -5 WHERE id = 3")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = -5"),
            vec![vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = 5"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
        db.execute_sql("INSERT INTO p VALUES (8,5,'reentered')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = 5"),
            vec![vec![i(8)]],
            "{engine}"
        );
        db.execute_sql("DELETE FROM p WHERE id = 8")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id FROM p WHERE v = 5"),
            Vec::<Vec<Value>>::new(),
            "{engine}"
        );
    }
}

#[test]
fn null_empty_and_rollback_cases_for_collated_indexes() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE n(name TEXT COLLATE NOCASE);
             CREATE UNIQUE INDEX n_name ON n(name) WHERE name IS NOT NULL;
             INSERT INTO n VALUES (NULL), (NULL), ('A');",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM n WHERE name = NULL"),
            vec![vec![i(0)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM n WHERE name IS NULL"),
            vec![vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT name FROM n ORDER BY name"),
            vec![vec![Value::Null], vec![Value::Null], vec![t("A")]],
            "{engine}"
        );
        assert!(db.exec("INSERT INTO n VALUES ('a')").is_err(), "{engine}");
        db.execute_sql("BEGIN; INSERT INTO n VALUES ('B'); ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM n WHERE name = 'b'"),
            vec![vec![i(0)]],
            "{engine}"
        );
        db.execute_sql(
            "CREATE TABLE m(name TEXT COLLATE NOCASE, n INT);
             CREATE UNIQUE INDEX m_n ON m(lower(name)) WHERE n > 0;
             INSERT INTO m VALUES ('Alpha',0),('alpha',0),('Alpha',1);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(
            db.exec("INSERT INTO m VALUES ('ALPHA',2)").is_err(),
            "{engine}"
        );
        db.execute_sql("BEGIN; CREATE UNIQUE INDEX bad ON m(name) WHERE n > 0; ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let indexes = db.rows("PRAGMA index_list(m)");
        assert!(
            !indexes.iter().any(|row| row[1] == t("bad")),
            "{engine}: {indexes:?}"
        );
    }
}

#[test]
fn expression_index_pragma_and_schema_changes() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(name TEXT COLLATE NOCASE, v INT);
             CREATE INDEX ix_expr ON t(lower(name)) WHERE v > 0;
             INSERT INTO t VALUES ('A',1);",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let info = db.rows("PRAGMA index_info(ix_expr)");
        assert_eq!(
            info,
            vec![vec![i(0), i(-2), Value::Null]],
            "{engine}: {info:?}"
        );
        let error = db.exec("ALTER TABLE t DROP COLUMN name").unwrap_err();
        assert!(error.contains("indexed column"), "{engine}: {error}");
        db.execute_sql("ALTER TABLE t RENAME COLUMN name TO title")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT v FROM t WHERE v > 0 AND lower(title) = 'a'"),
            vec![vec![i(1)]],
            "{engine}"
        );
    }
}

#[cfg(unix)]
#[test]
fn disk_collated_expression_partial_indexes_persist_and_migrate_layout() {
    use rusql::v2::disk_store::DiskStore;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "rusql-collation-disk-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("db");
    let options = rusql::v2::Options::default();
    {
        let mut db = rusql::v2::disk::Database::open_with_options(&path, options.clone()).unwrap();
        db.execute_sql(
            "CREATE TABLE t(name TEXT COLLATE NOCASE, v INT);
             INSERT INTO t VALUES ('Alpha',1),('beta',2),('Gamma',3),('ALPHA',-2);
             CREATE INDEX ix_pos ON t(v) WHERE v > 0;
             CREATE UNIQUE INDEX ux_lower ON t(lower(name)) WHERE v > 0;
             CREATE INDEX ix_expr ON t(name COLLATE NOCASE) WHERE v > 0;",
        )
        .unwrap();
        assert_eq!(
            db.execute_sql("SELECT v FROM t WHERE name = 'alpha' ORDER BY v")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["v".into()],
                rows: vec![vec![i(-2)], vec![i(1)]],
            }
        );
        assert!(db.execute_sql("INSERT INTO t VALUES ('aLPHA',4)").is_err());
        let mut schema = Vec::new();
        db.schema_sql(&mut schema).unwrap();
        let schema = String::from_utf8(schema).unwrap();
        assert!(schema.contains("COLLATE NOCASE"), "{schema}");
        assert!(schema.contains("WHERE \"v\" > 0"), "{schema}");
        assert!(schema.contains("lower(\"name\")"), "{schema}");
    }
    // Simulate an older ordered-layout file: layout marker "2" remains
    // readable through scans and is upgraded to "3" on the first write.
    {
        let mut store = DiskStore::open(&path, options.pager_options).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(vec![Value::Integer(3)], b"2".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    {
        let mut db = rusql::v2::disk::Database::open_with_options(&path, options.clone()).unwrap();
        assert_eq!(
            db.execute_sql("SELECT v FROM t WHERE name = 'alpha' ORDER BY v")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["v".into()],
                rows: vec![vec![i(-2)], vec![i(1)]],
            }
        );
        let mut schema = Vec::new();
        db.schema_sql(&mut schema).unwrap();
        assert!(String::from_utf8(schema)
            .unwrap()
            .contains("WHERE \"v\" > 0"));
        db.execute_sql("UPDATE t SET v = 5 WHERE name = 'beta'")
            .unwrap();
    }
    {
        let store = DiskStore::open(&path, options.pager_options).unwrap();
        assert_eq!(
            store.snapshot().get(&[Value::Integer(3)]).unwrap().unwrap(),
            b"3"
        );
    }
    {
        let mut reopened =
            rusql::v2::disk::Database::open_with_options(&path, options.clone()).unwrap();
        assert_eq!(
            reopened
                .execute_sql("SELECT name, v FROM t WHERE v > 0 ORDER BY v")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["name".into(), "v".into()],
                rows: vec![
                    vec![t("Alpha"), i(1)],
                    vec![t("Gamma"), i(3)],
                    vec![t("beta"), i(5)],
                ],
            }
        );
        let mut dump = Vec::new();
        reopened.dump_sql(&mut dump).unwrap();
        let dump = String::from_utf8(dump).unwrap();
        assert!(dump.contains("COLLATE NOCASE"), "{dump}");
        assert!(dump.contains("WHERE \"v\" > 0"), "{dump}");
        let restored_path = root.join("restored");
        let mut restored =
            rusql::v2::disk::Database::open_with_options(&restored_path, options.clone()).unwrap();
        restored.restore_sql(dump.as_bytes()).unwrap();
        assert_eq!(
            restored
                .execute_sql("SELECT v FROM t WHERE name = 'ALPHA' ORDER BY v")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["v".into()],
                rows: vec![vec![i(-2)], vec![i(1)]],
            }
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn catalog_plain_format_extends_compatibly_for_collations_and_expression_indexes() {
    use rusql::catalog::Catalog;
    let legacy =
        "RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nIDX\ttix\t0\ttn\nROW\ti1\nENDTABLE\n";
    let old = Catalog::from_storage_string(legacy).unwrap();
    assert_eq!(old.to_storage_string(), legacy);

    let mut catalog = Catalog::default();
    for statement in parse_statements(
        "CREATE TABLE t(name TEXT COLLATE NOCASE, v INT);
         CREATE INDEX ix ON t(lower(name)) WHERE v > 0;
         INSERT INTO t VALUES ('Alpha',1);",
    )
    .unwrap()
    {
        rusql::exec::execute_stmt(&mut catalog, statement).unwrap();
    }
    let storage = catalog.to_storage_string();
    assert!(storage.contains("FORMAT\t2"), "{storage}");
    assert!(storage.contains("IDX2\t"), "{storage}");
    assert!(storage.contains("\t0\tNOCASE\n"), "{storage}");
    let loaded = Catalog::from_storage_string(&storage).unwrap();
    assert_eq!(loaded.to_storage_string(), storage);
    let table = loaded.get_table("t").unwrap();
    assert_eq!(
        table.columns[0].collation,
        Some(rusql::ast::Collation::NoCase)
    );
    let index = &table.indexes["ix"];
    assert!(index.where_clause.is_some());
    assert!(matches!(
        &index.keys[0].expr,
        rusql::ast::Expr::Function { .. }
    ));
}

#[test]
fn collated_and_partial_schema_dump_restore_roundtrip() {
    let mut db = rusql::MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE t(name TEXT COLLATE NOCASE, v INT);
         INSERT INTO t VALUES ('Alpha',1),('beta',2);
         CREATE UNIQUE INDEX ux ON t(lower(name)) WHERE v > 0;",
    )
    .unwrap();
    let schema = db.schema_text();
    assert!(schema.contains("COLLATE NOCASE"), "{schema}");
    assert!(schema.contains("WHERE \"v\" > 0"), "{schema}");
    assert!(schema.contains("lower(\"name\")"), "{schema}");
    let dump = db.dump_sql().unwrap();
    let mut restored = rusql::MemoryDatabase::new();
    restored.restore_sql(&dump).unwrap();
    assert_eq!(
        restored
            .execute_sql("SELECT v FROM t WHERE name = 'ALPHA'")
            .unwrap()
            .pop()
            .unwrap(),
        QueryResult::Select {
            columns: vec!["v".into()],
            rows: vec![vec![i(1)]],
        }
    );
    assert!(restored
        .execute_sql("INSERT INTO t VALUES ('alpha',3)")
        .is_err());
    assert!(restored
        .execute_sql("INSERT INTO t VALUES ('alpha',0)")
        .is_ok());
}

#[test]
fn competing_partial_and_full_indexes_follow_the_selected_predicate_for_reads_and_writes() {
    for (engine, mut db) in engines() {
        db.exec("CREATE TABLE t(id INT PRIMARY KEY, n INT, active INT, msg TEXT); CREATE INDEX a_partial ON t(n) WHERE active=1; CREATE INDEX z_full ON t(n); INSERT INTO t VALUES(1,7,1,'a'),(2,7,0,'b'),(3,8,0,'c'),(4,9,1,'d'); CREATE TABLE u(id INT); INSERT INTO u VALUES(7),(8)").unwrap();
        for sql in [
            "SELECT id FROM t WHERE n=7 ORDER BY id",
            "SELECT id FROM t WHERE n>=7 AND n<8 ORDER BY id",
            "SELECT id FROM t WHERE n=7 OR id=1 ORDER BY id",
        ] {
            assert_eq!(
                db.rows(sql),
                vec![vec![i(1)], vec![i(2)]],
                "{engine}: {sql}"
            );
        }
        assert_eq!(
            db.rows("SELECT t.id FROM u JOIN t ON u.id=t.n ORDER BY t.id"),
            vec![vec![i(1)], vec![i(2)], vec![i(3)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id FROM t WHERE n=7 AND active=1"),
            vec![vec![i(1)]],
            "{engine}"
        );
        db.exec("UPDATE t SET msg='hit' WHERE n=7; DELETE FROM t WHERE n>=8")
            .unwrap();
        assert_eq!(
            db.rows("SELECT id FROM t WHERE msg='hit' ORDER BY id"),
            vec![vec![i(1)], vec![i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT count(*) FROM t"),
            vec![vec![i(2)]],
            "{engine}"
        );
    }
}
