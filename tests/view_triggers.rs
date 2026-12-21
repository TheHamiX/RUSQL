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

    fn error(&mut self, sql: &str) -> String {
        self.exec(sql)
            .expect_err(&format!("expected error for {sql}"))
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
    fn open() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "rusql-view-trigger-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let inner = rusql::v2::disk::Database::open(directory.join("db")).unwrap();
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
    let memory: Box<dyn Engine> = Box::new(Memory(rusql::MemoryDatabase::new()));
    let v2: Box<dyn Engine> = Box::new(V2(rusql::v2::MemoryDatabase::new()));
    #[cfg(unix)]
    {
        vec![
            ("memory", memory),
            ("v2", v2),
            ("disk", Box::new(Disk::open())),
        ]
    }
    #[cfg(not(unix))]
    {
        vec![("memory", memory), ("v2", v2)]
    }
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn texts(rows: Vec<Vec<Value>>) -> Vec<String> {
    rows.into_iter()
        .map(|row| match &row[0] {
            Value::Text(text) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

#[test]
fn instead_of_triggers_fire_with_old_and_new_scope() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INT);
             CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
             CREATE VIEW active AS SELECT id, name, qty FROM items WHERE qty > 0;
             CREATE TRIGGER active_ins INSTEAD OF INSERT ON active
             BEGIN
               INSERT INTO items(id, name, qty) VALUES (NEW.id, NEW.name, NEW.qty);
               INSERT INTO log(msg) VALUES
                 ('ins:' || NEW.id || ':' || COALESCE(NEW.name, 'null') || ':' || NEW.qty);
             END;
             CREATE TRIGGER active_upd INSTEAD OF UPDATE OF name, qty ON active
             WHEN NEW.qty >= 0
             BEGIN
               UPDATE items SET name = NEW.name, qty = NEW.qty WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES
                 ('upd:' || OLD.id || ':' || COALESCE(OLD.name, 'null') || '->' || COALESCE(NEW.name, 'null') || ':' || NEW.qty);
             END;
             CREATE TRIGGER active_del INSTEAD OF DELETE ON active
             BEGIN
               DELETE FROM items WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES ('del:' || OLD.id || ':' || OLD.name);
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows(
                "INSERT INTO active VALUES (1,'a',5),(2,'b',0),(3,NULL,7) RETURNING id, name, qty"
            ),
            vec![
                vec![i(1), t("a"), i(5)],
                vec![i(2), t("b"), i(0)],
                vec![i(3), Value::Null, i(7)],
            ],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT id, name, qty FROM active ORDER BY id"),
            vec![vec![i(1), t("a"), i(5)], vec![i(3), Value::Null, i(7)]],
            "{engine}"
        );
        db.exec("INSERT INTO active(name, id, qty) VALUES ('c', 4, 8)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id, name, qty FROM items ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(5)],
                vec![i(2), t("b"), i(0)],
                vec![i(3), Value::Null, i(7)],
                vec![i(4), t("c"), i(8)],
            ],
            "{engine}"
        );
        db.exec("UPDATE active SET qty = 10 WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("UPDATE active SET name = 'z' WHERE id = 3")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        // UPDATE OF name, qty does not fire when only id is assigned.
        db.exec("UPDATE active SET id = 99 WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("DELETE FROM active WHERE id = 3")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id, name, qty FROM items ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(10)],
                vec![i(2), t("b"), i(0)],
                vec![i(4), t("c"), i(8)],
            ],
            "{engine}"
        );
        assert_eq!(
            texts(db.rows("SELECT msg FROM log ORDER BY id")),
            vec![
                "ins:1:a:5",
                "ins:2:b:0",
                "ins:3:null:7",
                "ins:4:c:8",
                "upd:1:a->a:10",
                "upd:3:null->z:7",
                "del:3:z",
            ],
            "{engine}"
        );
    }
}

#[test]
fn instead_of_update_delete_filtering_aliases_limits_and_returning() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INT);
             INSERT INTO items VALUES (1,'a',10),(2,'b',20),(3,'c',30);
             CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
             CREATE VIEW v AS SELECT id, name, qty FROM items;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
             BEGIN
               INSERT INTO log(msg) VALUES
                 ('i:' || NEW.id || ':' || COALESCE(NEW.name, 'null'));
             END;
             CREATE TRIGGER v_upd INSTEAD OF UPDATE OF qty ON v
             BEGIN
               INSERT INTO log(msg) VALUES
                 ('u:' || OLD.id || ':' || OLD.qty || '->' || NEW.qty);
             END;
             CREATE TRIGGER v_del INSTEAD OF DELETE ON v
             BEGIN
               INSERT INTO log(msg) VALUES ('d:' || OLD.id || ':' || OLD.name);
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        // Only id and name change; UPDATE OF qty triggers do not fire.
        db.exec("UPDATE v SET id = 99, name = 'x' WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            texts(db.rows("SELECT msg FROM log")),
            Vec::<String>::new(),
            "{engine}"
        );
        db.exec("UPDATE v SET qty = qty + 5 WHERE qty >= 20 ORDER BY id DESC LIMIT 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("UPDATE v AS x SET qty = 7 WHERE x.id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("DELETE FROM v WHERE qty > 10 ORDER BY id DESC LIMIT 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        // Empty inputs fire no trigger body.
        db.exec("UPDATE v SET qty = 1 WHERE id = 999")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("DELETE FROM v WHERE id = 999")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("INSERT INTO v SELECT id, name, qty FROM items WHERE id = 999")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            texts(db.rows("SELECT msg FROM log ORDER BY id")),
            vec!["u:3:30->35", "u:1:10->7", "d:3:c"],
            "{engine}"
        );
        assert_eq!(
            db.rows("INSERT INTO v(id, name, qty) VALUES (4, 'd', 40) RETURNING id, name"),
            vec![vec![i(4), t("d")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("UPDATE v SET qty = 1 WHERE id = 2 RETURNING qty, id"),
            vec![vec![i(1), i(2)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("DELETE FROM v WHERE id = 3 RETURNING name"),
            vec![vec![t("c")]],
            "{engine}"
        );
        assert_eq!(
            db.rows("INSERT INTO v SELECT id + 10, name, qty FROM items WHERE id = 1 RETURNING id"),
            vec![vec![i(11)]],
            "{engine}"
        );
        // Trigger bodies only logged; base rows stay untouched.
        assert_eq!(
            db.rows("SELECT id, name, qty FROM items ORDER BY id"),
            vec![
                vec![i(1), t("a"), i(10)],
                vec![i(2), t("b"), i(20)],
                vec![i(3), t("c"), i(30)],
            ],
            "{engine}"
        );
        assert_eq!(
            texts(db.rows("SELECT msg FROM log ORDER BY id")),
            vec![
                "u:3:30->35",
                "u:1:10->7",
                "d:3:c",
                "i:4:d",
                "u:2:20->1",
                "d:3:c",
                "i:11:a",
            ],
            "{engine}"
        );
    }
}

#[test]
fn instead_of_trigger_forms_and_errors_are_rejected_explicitly() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INT);
             CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
             CREATE VIEW v AS SELECT id, name, qty FROM items;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
             BEGIN
               INSERT INTO log(msg) VALUES ('ok');
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for (sql, needle) in [
            (
                "CREATE TRIGGER bad AFTER INSERT ON v BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "AFTER trigger on view",
            ),
            (
                "CREATE TRIGGER bad BEFORE DELETE ON v BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "BEFORE trigger on view",
            ),
            (
                "CREATE TRIGGER bad INSTEAD OF INSERT ON items BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "INSTEAD OF trigger on table",
            ),
            (
                "CREATE TRIGGER bad INSTEAD OF INSERT ON missing BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "no such view",
            ),
            (
                "CREATE TRIGGER bad AFTER INSERT ON missing BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "no such table",
            ),
            (
                "CREATE TRIGGER bad INSTEAD OF UPDATE OF nope ON v BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "no such column",
            ),
            (
                "CREATE TRIGGER bad INSTEAD OF INSERT ON v WHEN NEW.nope = 1 BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "no such column",
            ),
            (
                "CREATE TRIGGER bad INSTEAD INSERT ON v BEGIN INSERT INTO log(msg) VALUES ('x'); END",
                "expected",
            ),
            (
                "CREATE TRIGGER bad INSTEAD OF INSERT ON v BEGIN SELECT 1; END",
                "trigger body supports",
            ),
        ] {
            let error = db.error(sql);
            assert!(error.contains(needle), "{engine}: {sql}: {error}");
        }
        db.execute_sql(
            "CREATE VIEW badw(x) AS SELECT id, name, qty FROM items;
             CREATE VIEW broken AS SELECT * FROM missing;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = db.error(
            "CREATE TRIGGER bad INSTEAD OF INSERT ON badw BEGIN INSERT INTO log(msg) VALUES ('x'); END",
        );
        assert!(
            error.contains("columns but its query returns"),
            "{engine}: {error}"
        );
        let error = db.error(
            "CREATE TRIGGER bad INSTEAD OF INSERT ON broken BEGIN INSERT INTO log(msg) VALUES ('x'); END",
        );
        assert!(error.contains("no such table"), "{engine}: {error}");
        // DML on views without an INSTEAD OF trigger for that event.
        db.execute_sql("CREATE VIEW plain AS SELECT id, name, qty FROM items")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        for sql in [
            "INSERT INTO plain VALUES (1,'a',1)",
            "UPDATE plain SET qty = 1",
            "DELETE FROM plain",
        ] {
            let error = db.error(sql);
            assert!(
                error.contains("cannot modify view 'plain' because it is a view"),
                "{engine}: {sql}: {error}"
            );
        }
        let error = db.error("UPDATE v SET qty = 1");
        assert!(error.contains("cannot modify view"), "{engine}: {error}");
        let error = db.error("DELETE FROM v");
        assert!(error.contains("cannot modify view"), "{engine}: {error}");
        db.execute_sql(
            "CREATE TRIGGER v_upd INSTEAD OF UPDATE ON v
             BEGIN INSERT INTO log(msg) VALUES ('upd'); END;
             CREATE TRIGGER v_del INSTEAD OF DELETE ON v
             BEGIN INSERT INTO log(msg) VALUES ('del'); END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        // Unsupported conflict clauses and UPDATE FROM.
        for (sql, needle) in [
            (
                "INSERT OR REPLACE INTO v(id, name, qty) VALUES (1,'a',1)",
                "conflict clauses",
            ),
            (
                "INSERT INTO v(id, name, qty) VALUES (1,'a',1) ON CONFLICT DO NOTHING",
                "conflict clauses",
            ),
            (
                "UPDATE v SET qty = 1 FROM items WHERE items.id = v.id",
                "UPDATE ... FROM is not supported on views",
            ),
            ("INSERT INTO v(nope) VALUES (1)", "no such column"),
            ("INSERT INTO v(qty, qty) VALUES (1, 2)", "duplicate column"),
            (
                "INSERT INTO v VALUES (1, 2)",
                "INSERT has 2 values but 3 columns",
            ),
            ("UPDATE v SET nope = 1", "no such column"),
            ("UPDATE v SET qty = 1, qty = 2", "duplicate"),
        ] {
            let error = db.error(sql);
            assert!(error.contains(needle), "{engine}: {sql}: {error}");
        }
        // Dropping the trigger makes the view unmodifiable again.
        db.exec("DROP TRIGGER v_ins")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = db.error("INSERT INTO v(id, name, qty) VALUES (1,'a',1)");
        assert!(error.contains("cannot modify view"), "{engine}: {error}");
        // Dropping a view drops its triggers, so a recreated view has none.
        db.execute_sql(
            "CREATE VIEW tmpv AS SELECT id, qty FROM items;
             CREATE TRIGGER tmpv_t INSTEAD OF INSERT ON tmpv
             BEGIN INSERT INTO log(msg) VALUES ('tmp'); END;
             DROP VIEW tmpv;
             CREATE VIEW tmpv AS SELECT id, qty FROM items;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = db.error("INSERT INTO tmpv VALUES (1, 1)");
        assert!(error.contains("cannot modify view"), "{engine}: {error}");
        db.exec(
            "CREATE TRIGGER tmpv_t INSTEAD OF INSERT ON tmpv
             BEGIN INSERT INTO log(msg) VALUES ('tmp2'); END",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("INSERT INTO tmpv VALUES (1, 1)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            texts(db.rows("SELECT msg FROM log ORDER BY id")),
            vec!["tmp2"],
            "{engine}"
        );
    }
}

#[test]
fn instead_of_trigger_nulls_empty_inputs_and_rollback_roll_back_effects() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a INT, b TEXT);
             CREATE TABLE audit(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
             CREATE TABLE guard(a INT CHECK(a <> 2));
             CREATE VIEW v AS SELECT a, b FROM t;
             CREATE VIEW vf AS SELECT a, b FROM t;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
             WHEN NEW.a IS NULL OR NEW.a > 0
             BEGIN
               INSERT INTO t(a, b) VALUES (NEW.a, NEW.b);
               INSERT INTO audit(msg) VALUES
                 ('ins:' || CASE WHEN NEW.a IS NULL THEN 'null' ELSE NEW.a END
                  || ':' || CASE WHEN NEW.b IS NULL THEN 'null' ELSE NEW.b END
                  || ':' || CASE WHEN OLD.a IS NULL THEN 'old-null' ELSE 'old-set' END);
             END;
             CREATE TRIGGER v_upd INSTEAD OF UPDATE ON v
             BEGIN
               INSERT INTO audit(msg) VALUES
                 ('upd:' || CASE WHEN OLD.b IS NULL THEN 'null' ELSE OLD.b END
                  || ':' || CASE WHEN NEW.b IS NULL THEN 'null' ELSE NEW.b END);
             END;
             CREATE TRIGGER v_del INSTEAD OF DELETE ON v
             BEGIN
               INSERT INTO audit(msg) VALUES
                 ('del:' || CASE WHEN OLD.b IS NULL THEN 'null' ELSE OLD.b END
                  || ':' || CASE WHEN NEW.a IS NULL THEN 'new-null' ELSE 'new-set' END);
             END;
             CREATE TRIGGER vf_ins INSTEAD OF INSERT ON vf
             BEGIN
               INSERT INTO t(a, b) VALUES (NEW.a, NEW.b);
               INSERT INTO audit(msg) VALUES ('vf:' || NEW.a);
               INSERT INTO guard VALUES (NEW.a);
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("INSERT INTO v VALUES (1, NULL)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        // WHEN false skips the trigger body entirely.
        db.exec("INSERT INTO v VALUES (0, 'zero')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("INSERT INTO v VALUES (NULL, 'null-a')")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT a, b FROM t ORDER BY id"),
            vec![vec![i(1), Value::Null], vec![Value::Null, t("null-a")]],
            "{engine}"
        );
        // Multi-row trigger failure rolls back every row and trigger effect.
        let error = db.error("INSERT INTO vf VALUES (1, 'one'), (2, 'two')");
        assert!(
            error.contains("CHECK constraint failed"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT a, b FROM t ORDER BY id"),
            vec![vec![i(1), Value::Null], vec![Value::Null, t("null-a")]],
            "{engine}"
        );
        assert_eq!(
            texts(db.rows("SELECT msg FROM audit ORDER BY id")),
            vec!["ins:1:null:old-null", "ins:null:null-a:old-null"],
            "{engine}"
        );
        // Explicit transaction rollback also removes trigger effects.
        db.execute_sql("BEGIN; INSERT INTO vf VALUES (8, 'eight'); ROLLBACK")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM t WHERE a = 8"),
            vec![vec![i(0)]],
            "{engine}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM guard"),
            vec![vec![i(0)]],
            "{engine}"
        );
        // NULL OLD/NEW scope values and empty inputs.
        db.exec("DELETE FROM v WHERE a = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let audit_before: i64 = match &db.rows("SELECT COUNT(*) FROM audit")[0][0] {
            Value::Integer(count) => *count,
            other => panic!("expected integer, got {other:?}"),
        };
        for sql in [
            "INSERT INTO v SELECT a, b FROM t WHERE 1 = 0",
            "UPDATE v SET b = 'z' WHERE a = 999",
            "DELETE FROM v WHERE a = 999",
        ] {
            db.exec(sql)
                .unwrap_or_else(|error| panic!("{engine}: {sql}: {error}"));
        }
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM audit"),
            vec![vec![i(audit_before)]],
            "{engine}"
        );
        db.exec("UPDATE v SET b = NULL WHERE a = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("UPDATE v SET b = 'changed' WHERE a IS NULL")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            texts(db.rows("SELECT msg FROM audit ORDER BY id")),
            vec![
                "ins:1:null:old-null",
                "ins:null:null-a:old-null",
                "del:null:new-null",
                "upd:null:null",
                "upd:null-a:changed",
            ],
            "{engine}"
        );
    }
}

#[test]
fn instead_of_triggers_nest_and_views_over_views() {
    for (engine, mut db) in engines() {
        db.execute_sql(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INT);
             CREATE TABLE log(msg TEXT);
             CREATE TRIGGER items_after AFTER INSERT ON items
             BEGIN INSERT INTO log(msg) VALUES ('after:' || NEW.id); END;
             CREATE VIEW inner_v AS SELECT id, name, qty FROM items;
             CREATE VIEW outer_v AS SELECT id, name, qty FROM inner_v WHERE id > 0;
             CREATE TRIGGER inner_ins INSTEAD OF INSERT ON inner_v
             BEGIN
               INSERT INTO items(id, name, qty) VALUES (NEW.id, NEW.name, NEW.qty);
               INSERT INTO log(msg) VALUES ('inner:' || NEW.id);
             END;
             CREATE TRIGGER outer_ins INSTEAD OF INSERT ON outer_v
             BEGIN
               INSERT INTO inner_v VALUES (NEW.id, NEW.name, NEW.qty);
               INSERT INTO log(msg) VALUES ('outer:' || NEW.id);
             END;
             CREATE TRIGGER inner_upd INSTEAD OF UPDATE ON inner_v
             BEGIN
               UPDATE items SET qty = NEW.qty WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES ('inner-upd:' || OLD.id);
             END;
             CREATE TRIGGER outer_upd INSTEAD OF UPDATE ON outer_v
             BEGIN
               UPDATE inner_v SET qty = NEW.qty WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES
                 ('outer-upd:' || OLD.id || ':' || NEW.qty);
             END;
             CREATE TRIGGER inner_del INSTEAD OF DELETE ON inner_v
             BEGIN
               DELETE FROM items WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES ('inner-del:' || OLD.id);
             END;
             CREATE TRIGGER outer_del INSTEAD OF DELETE ON outer_v
             BEGIN
               DELETE FROM inner_v WHERE id = OLD.id;
               INSERT INTO log(msg) VALUES ('outer-del:' || OLD.id);
             END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        db.exec("INSERT INTO outer_v VALUES (1, 'a', 5)")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT id, name, qty FROM items"),
            vec![vec![i(1), t("a"), i(5)]],
            "{engine}"
        );
        let logged: BTreeSet<String> = texts(db.rows("SELECT msg FROM log")).into_iter().collect();
        assert_eq!(
            logged,
            BTreeSet::from([
                "after:1".to_string(),
                "inner:1".to_string(),
                "outer:1".to_string(),
            ]),
            "{engine}"
        );
        db.exec("UPDATE outer_v SET qty = 9 WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT qty FROM items WHERE id = 1"),
            vec![vec![i(9)]],
            "{engine}"
        );
        let logged: BTreeSet<String> = texts(db.rows("SELECT msg FROM log")).into_iter().collect();
        assert!(logged.contains("inner-upd:1"), "{engine}");
        assert!(logged.contains("outer-upd:1:9"), "{engine}");
        db.exec("DELETE FROM outer_v WHERE id = 1")
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM items"),
            vec![vec![i(0)]],
            "{engine}"
        );
        let logged: BTreeSet<String> = texts(db.rows("SELECT msg FROM log")).into_iter().collect();
        assert!(logged.contains("inner-del:1"), "{engine}");
        assert!(logged.contains("outer-del:1"), "{engine}");
    }
}

#[test]
fn instead_of_view_trigger_recursion_hits_depth_limit_in_memory_engines() {
    for (engine, mut db) in vec![
        (
            "memory",
            Box::new(Memory(rusql::MemoryDatabase::new())) as Box<dyn Engine>,
        ),
        ("v2", Box::new(V2(rusql::v2::MemoryDatabase::new()))),
    ] {
        db.execute_sql(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, qty INT);
             CREATE VIEW rv AS SELECT id, qty FROM items;
             CREATE TRIGGER rv_ins INSTEAD OF INSERT ON rv
             BEGIN INSERT INTO rv VALUES (NEW.id, NEW.qty); END;",
        )
        .unwrap_or_else(|error| panic!("{engine}: {error}"));
        let error = db.error("INSERT INTO rv VALUES (99, 1)");
        assert!(
            error.contains("trigger recursion depth exceeded"),
            "{engine}: {error}"
        );
        assert_eq!(
            db.rows("SELECT COUNT(*) FROM items WHERE id = 99"),
            vec![vec![i(0)]],
            "{engine}"
        );
    }
}

#[cfg(unix)]
#[test]
fn instead_of_view_trigger_recursion_hits_depth_limit_in_disk_engine() {
    let mut db = Disk::open();
    db.execute_sql(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, qty INT);
         CREATE VIEW rv AS SELECT id, qty FROM items;
         CREATE TRIGGER rv_ins INSTEAD OF INSERT ON rv
         BEGIN INSERT INTO rv VALUES (NEW.id, NEW.qty); END;",
    )
    .unwrap_or_else(|error| panic!("disk: {error}"));
    let error = db.error("INSERT INTO rv VALUES (99, 1)");
    assert!(
        error.contains("trigger recursion depth exceeded"),
        "disk: {error}"
    );
    assert_eq!(
        db.rows("SELECT COUNT(*) FROM items WHERE id = 99"),
        vec![vec![i(0)]],
        "disk"
    );
}

#[test]
fn instead_of_trigger_parser_forms() {
    for sql in [
        "CREATE TRIGGER t INSTEAD OF INSERT ON v BEGIN INSERT INTO x VALUES (NEW.a); END",
        "CREATE TRIGGER IF NOT EXISTS t INSTEAD OF UPDATE OF a, b ON v BEGIN UPDATE x SET a = NEW.a WHERE a = OLD.a; END",
        "CREATE TRIGGER t INSTEAD OF DELETE ON v FOR EACH ROW WHEN OLD.a > 0 BEGIN DELETE FROM x WHERE a = OLD.a; END",
    ] {
        let parsed = parse_statements(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let rusql::ast::Statement::CreateTrigger {
            timing, table, body, ..
        } = &parsed[0]
        else {
            panic!("expected CREATE TRIGGER: {sql}");
        };
        assert_eq!(*timing, rusql::ast::TriggerTiming::InsteadOf, "{sql}");
        assert_eq!(table, "v", "{sql}");
        assert!(!body.is_empty(), "{sql}");
    }
    let error = parse_statements(
        "CREATE TRIGGER t INSTEAD INSERT ON v BEGIN INSERT INTO x VALUES (1); END",
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected"), "{error}");
}

#[test]
fn instead_of_triggers_persist_in_catalog_storage_and_dumps() {
    let directory =
        std::env::temp_dir().join(format!("rusql-view-trigger-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("resident.db");
    let seed = "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
         CREATE VIEW v AS SELECT id, name FROM items;
         CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
         BEGIN
           INSERT INTO items VALUES (NEW.id, NEW.name);
           INSERT INTO log(msg) VALUES ('v:' || NEW.id);
         END;";
    let schema;
    let dump;
    {
        let mut db = Memory(rusql::MemoryDatabase::new());
        db.0.execute_sql(seed).unwrap();
        schema = db.0.schema_text();
        dump = db.0.dump_sql().unwrap();
        assert!(schema.contains("INSTEAD OF INSERT"), "{schema}");
        assert!(schema.contains("ON \"v\""), "{schema}");
        assert!(dump.contains("INSTEAD OF INSERT"), "{dump}");
        db.exec("INSERT INTO v VALUES (1, 'a')").unwrap();
        db.0.save_as(&path).unwrap();
    }
    {
        let mut reopened = Memory(rusql::MemoryDatabase::open(&path).unwrap());
        reopened.exec("INSERT INTO v VALUES (2, 'b')").unwrap();
        assert_eq!(
            reopened.rows("SELECT id, name FROM items ORDER BY id"),
            vec![vec![i(1), t("a")], vec![i(2), t("b")]]
        );
        assert_eq!(
            texts(reopened.rows("SELECT msg FROM log ORDER BY id")),
            vec!["v:1", "v:2"]
        );
    }
    // Schema and dump restore the view trigger.
    let mut from_schema = Memory(rusql::MemoryDatabase::new());
    from_schema.0.execute_sql(&schema).unwrap();
    from_schema.exec("INSERT INTO v VALUES (3, 'c')").unwrap();
    assert_eq!(
        from_schema.rows("SELECT name FROM items WHERE id = 3"),
        vec![vec![t("c")]]
    );
    let mut from_dump = Memory(rusql::MemoryDatabase::new());
    from_dump.0.restore_sql(&dump).unwrap();
    from_dump.exec("INSERT INTO v VALUES (4, 'd')").unwrap();
    assert_eq!(
        from_dump.rows("SELECT id, name FROM items ORDER BY id"),
        vec![vec![i(4), t("d")]]
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[cfg(unix)]
#[test]
fn instead_of_triggers_persist_in_disk_wal_and_disk_dumps() {
    let directory =
        std::env::temp_dir().join(format!("rusql-view-trigger-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("disk.db");
    let seed = "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
         CREATE VIEW v AS SELECT id, name FROM items;
         CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
         BEGIN
           INSERT INTO items VALUES (NEW.id, NEW.name);
           INSERT INTO log(msg) VALUES ('v:' || NEW.id);
         END;
         CREATE TRIGGER v_del INSTEAD OF DELETE ON v
         BEGIN
           DELETE FROM items WHERE id = OLD.id;
           INSERT INTO log(msg) VALUES ('d:' || OLD.id);
         END;";
    let dump;
    {
        let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
        disk.execute_sql(seed).unwrap();
        disk.execute_sql("INSERT INTO v VALUES (1, 'a')").unwrap();
        let mut schema = Vec::new();
        disk.schema_sql(&mut schema).unwrap();
        let schema = String::from_utf8(schema).unwrap();
        assert!(schema.contains("INSTEAD OF INSERT"), "{schema}");
        let mut buffer = Vec::new();
        disk.dump_sql(&mut buffer).unwrap();
        dump = String::from_utf8(buffer).unwrap();
        assert!(dump.contains("INSTEAD OF DELETE"), "{dump}");
    }
    {
        let mut reopened = rusql::v2::disk::Database::open(&path).unwrap();
        reopened
            .execute_sql("INSERT INTO v VALUES (2, 'b')")
            .unwrap();
        reopened.execute_sql("DELETE FROM v WHERE id = 1").unwrap();
        assert_eq!(
            reopened
                .execute_sql("SELECT id, name FROM items ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![i(2), t("b")]],
            }
        );
        assert_eq!(
            reopened
                .execute_sql("SELECT msg FROM log ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["msg".into()],
                rows: vec![vec![t("v:1")], vec![t("v:2")], vec![t("d:1")]],
            }
        );
    }
    // Dump restore keeps the INSTEAD OF triggers.
    {
        let restored_path = directory.join("restored.db");
        let mut restored = rusql::v2::disk::Database::open(&restored_path).unwrap();
        restored.restore_sql(dump.as_bytes()).unwrap();
        restored
            .execute_sql("INSERT INTO v VALUES (5, 'e')")
            .unwrap();
        assert_eq!(
            restored
                .execute_sql("SELECT name FROM items WHERE id = 5")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["name".into()],
                rows: vec![vec![t("e")]],
            }
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn instead_of_triggers_recover_in_v2_wal_engine() {
    let directory =
        std::env::temp_dir().join(format!("rusql-view-trigger-v2wal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("v2.wal");
    let seed = "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
         CREATE VIEW v AS SELECT id, name FROM items;
         CREATE TRIGGER v_ins INSTEAD OF INSERT ON v
         BEGIN
           INSERT INTO items VALUES (NEW.id, NEW.name);
           INSERT INTO log(msg) VALUES ('v:' || NEW.id);
         END;
         CREATE TRIGGER v_del INSTEAD OF DELETE ON v
         BEGIN
           DELETE FROM items WHERE id = OLD.id;
           INSERT INTO log(msg) VALUES ('d:' || OLD.id);
         END;";
    {
        let mut db = rusql::v2::MemoryDatabase::open(&path).unwrap();
        db.execute_sql(seed).unwrap();
        db.execute_sql("INSERT INTO v VALUES (1, 'a')").unwrap();
        db.execute_sql("INSERT INTO v VALUES (2, 'b')").unwrap();
    }
    {
        let mut db = rusql::v2::MemoryDatabase::open(&path).unwrap();
        db.execute_sql("DELETE FROM v WHERE id = 1").unwrap();
        db.execute_sql("INSERT INTO v VALUES (3, 'c')").unwrap();
        assert_eq!(
            db.execute_sql("SELECT id, name FROM items ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![i(2), t("b")], vec![i(3), t("c")]],
            }
        );
        assert_eq!(
            db.execute_sql("SELECT msg FROM log ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["msg".into()],
                rows: vec![
                    vec![t("v:1")],
                    vec![t("v:2")],
                    vec![t("d:1")],
                    vec![t("v:3")],
                ],
            }
        );
    }
    {
        let mut db = rusql::v2::MemoryDatabase::open(&path).unwrap();
        assert_eq!(
            db.execute_sql("SELECT id, name FROM items ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![i(2), t("b")], vec![i(3), t("c")]],
            }
        );
        assert_eq!(
            db.execute_sql("SELECT msg FROM log ORDER BY id")
                .unwrap()
                .pop()
                .unwrap(),
            QueryResult::Select {
                columns: vec!["msg".into()],
                rows: vec![
                    vec![t("v:1")],
                    vec![t("v:2")],
                    vec![t("d:1")],
                    vec![t("v:3")],
                ],
            }
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}
