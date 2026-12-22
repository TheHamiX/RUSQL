use rusql::{MemoryDatabase, QueryResult, Value};

fn rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    rows
}

fn columns(db: &mut MemoryDatabase, sql: &str) -> Vec<String> {
    let QueryResult::Select { columns, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    columns
}

fn v2_rows(db: &mut rusql::v2::MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    rows
}

#[cfg(unix)]
fn disk_rows(db: &rusql::v2::disk::Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .map(|row| row.unwrap())
        .collect()
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

const VIEW_SEED: &str = "CREATE TABLE items(id INT PRIMARY KEY, name TEXT, price INT);
    INSERT INTO items VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30);
    CREATE VIEW cheap AS SELECT id, name FROM items WHERE price < 25;";

#[test]
fn views_query_drop_and_nest_in_all_memory_engines() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(VIEW_SEED).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, name FROM cheap ORDER BY id"),
        vec![vec![i(1), t("a")], vec![i(2), t("b")]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT cheap.name FROM cheap ORDER BY cheap.id DESC LIMIT 1"
        ),
        vec![vec![t("b")]]
    );
    assert_eq!(columns(&mut db, "SELECT * FROM cheap"), vec!["id", "name"]);
    // Column list renames outputs.
    db.execute_sql("CREATE VIEW priced(x, y) AS SELECT id, price FROM items")
        .unwrap();
    assert_eq!(columns(&mut db, "SELECT * FROM priced"), vec!["x", "y"]);
    // A view over another view, a join, and an aggregate.
    db.execute_sql(
        "CREATE VIEW doubled AS SELECT x AS id, y * 2 AS cost FROM priced;
         CREATE VIEW totals AS SELECT SUM(cost) AS total FROM doubled",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT total FROM totals"),
        vec![vec![i(120)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT d.id, c.name FROM doubled d JOIN cheap c ON d.id = c.id ORDER BY d.id"
        ),
        vec![vec![i(1), t("a")], vec![i(2), t("b")]]
    );
    // Views inside subqueries and DML.
    assert_eq!(
        rows(
            &mut db,
            "SELECT id FROM items WHERE id IN (SELECT id FROM cheap) ORDER BY id"
        ),
        vec![vec![i(1)], vec![i(2)]]
    );
    db.execute_sql("DELETE FROM items WHERE id IN (SELECT id FROM cheap)")
        .unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM items"), vec![vec![i(3)]]);
    assert_eq!(
        rows(&mut db, "SELECT id FROM cheap"),
        Vec::<Vec<Value>>::new()
    );
    db.execute_sql("INSERT INTO items VALUES (4, 'd', 5)")
        .unwrap();
    db.execute_sql("INSERT INTO items(id, name, price) SELECT id + 10, name, 1 FROM cheap")
        .unwrap();
    // Errors and lifecycle.
    assert!(db.execute_sql("CREATE VIEW cheap AS SELECT 1").is_err());
    assert!(db.execute_sql("CREATE VIEW cheap AS SELECT 1").is_err());
    db.execute_sql("CREATE VIEW IF NOT EXISTS cheap AS SELECT 1")
        .unwrap();
    assert!(db.execute_sql("CREATE VIEW items AS SELECT 1").is_err());
    assert!(db.execute_sql("CREATE TABLE cheap(n INT)").is_err());
    db.execute_sql("CREATE VIEW loop AS SELECT * FROM loop")
        .unwrap();
    assert!(db.execute_sql("SELECT * FROM loop").is_err());
    db.execute_sql("DROP VIEW loop").unwrap();
    assert!(db.execute_sql("DROP VIEW loop").is_err());
    db.execute_sql("DROP VIEW IF EXISTS loop").unwrap();
    db.execute_sql("CREATE VIEW IF NOT EXISTS cheap AS SELECT 1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM cheap ORDER BY id"),
        vec![vec![i(4)], vec![i(14)]]
    );

    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(VIEW_SEED).unwrap();
    assert_eq!(
        v2_rows(&mut v2, "SELECT id, name FROM cheap ORDER BY id"),
        vec![vec![i(1), t("a")], vec![i(2), t("b")]]
    );
    v2.execute_sql("DROP VIEW cheap").unwrap();
    assert!(v2.execute_sql("SELECT * FROM cheap").is_err());
}

#[test]
fn views_persist_in_catalog_and_disk_engines() {
    // File-backed resident engine keeps views across reopen.
    let dir = std::env::temp_dir().join(format!("rusql-step3-mem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    {
        let mut db = rusql::Database::open(&path).unwrap();
        db.execute_sql(VIEW_SEED).unwrap();
        db.execute_sql("CREATE VIEW named AS SELECT name FROM cheap WHERE id = 2")
            .unwrap();
    }
    {
        let db = rusql::Database::open(&path).unwrap();
        assert_eq!(
            db.query("SELECT name FROM named")
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>(),
            vec![vec![t("b")]]
        );
    }
    // Schema dump and restore keep view definitions.
    let dump = {
        let db = rusql::Database::open(&path).unwrap();
        let mut buffer = Vec::new();
        db.dump_sql(&mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    };
    let mut restored = MemoryDatabase::new();
    restored.restore_sql(&dump).unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT name FROM named"),
        vec![vec![t("b")]]
    );
    std::fs::remove_dir_all(&dir).unwrap();

    // v2 resident engine keeps views in its WAL state.
    {
        let mut v2 = rusql::v2::MemoryDatabase::new();
        v2.execute_sql("CREATE TABLE t(a INT, b TEXT); INSERT INTO t VALUES (1, 'x'), (2, 'y'); CREATE VIEW v AS SELECT a * 10 AS n FROM t WHERE b = 'x'").unwrap();
        assert_eq!(v2_rows(&mut v2, "SELECT n FROM v"), vec![vec![i(10)]]);
        v2.execute_sql("CREATE VIEW w AS SELECT a FROM t").unwrap();
        assert_eq!(v2_rows(&mut v2, "SELECT a FROM w ORDER BY 1").len(), 2);
    }

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step3-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("db.db");
        {
            let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
            disk.execute_sql(VIEW_SEED).unwrap();
            disk.execute_sql("CREATE VIEW named AS SELECT name FROM cheap WHERE id = 2")
                .unwrap();
            assert_eq!(
                disk_rows(&disk, "SELECT name FROM named"),
                vec![vec![t("b")]]
            );
            assert_eq!(
                disk_rows(
                    &disk,
                    "SELECT id FROM items WHERE id IN (SELECT id FROM cheap) ORDER BY id"
                ),
                vec![vec![i(1)], vec![i(2)]]
            );
            assert!(disk.execute_sql("SELECT * FROM loop").is_err());
            assert!(disk.execute_sql("CREATE VIEW cheap AS SELECT 1").is_err());
        }
        {
            let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
            assert_eq!(
                disk_rows(&disk, "SELECT name FROM named"),
                vec![vec![t("b")]]
            );
            assert_eq!(
                disk_rows(&disk, "SELECT id FROM cheap ORDER BY id"),
                vec![vec![i(1)], vec![i(2)]]
            );
            disk.execute_sql("DELETE FROM items WHERE id IN (SELECT id FROM cheap)")
                .unwrap();
            assert_eq!(disk_rows(&disk, "SELECT id FROM items"), vec![vec![i(3)]]);
            disk.execute_sql("DROP VIEW named").unwrap();
        }
        {
            let disk = rusql::v2::disk::Database::open(&path).unwrap();
            assert!(disk.query("SELECT * FROM named").is_err());
            assert_eq!(
                disk_rows(&disk, "SELECT name FROM cheap ORDER BY id"),
                Vec::<Vec<Value>>::new()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn pragmas_report_schema_in_introspection_engines() {
    let seed = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL DEFAULT 'x', c REAL);
        CREATE UNIQUE INDEX t_b ON t(b);
        CREATE VIEW v AS SELECT a FROM t;";
    let mut db = MemoryDatabase::new();
    db.execute_sql(seed).unwrap();
    let QueryResult::Select {
        columns,
        rows: info,
    } = db
        .execute_sql("PRAGMA table_info(t)")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(
        columns,
        vec!["cid", "name", "type", "notnull", "dflt_value", "pk"]
    );
    assert_eq!(info.len(), 3);
    assert_eq!(info[0][0], i(0));
    assert_eq!(info[0][1], t("a"));
    assert_eq!(info[0][2], t("INTEGER"));
    assert_eq!(info[0][3], i(1));
    assert_eq!(info[0][5], i(1));
    assert_eq!(info[1][3], i(1));
    assert_eq!(info[1][4], t("'x'"));
    assert_eq!(info[2][4], Value::Null);
    // Unknown tables give no rows, like SQLite.
    assert_eq!(
        rows(&mut db, "PRAGMA table_info(missing)"),
        Vec::<Vec<Value>>::new()
    );
    // table_list includes tables and views.
    let list = rows(&mut db, "PRAGMA table_list");
    assert_eq!(list.len(), 2);
    assert!(list
        .iter()
        .any(|r| r[1] == t("t") && r[2] == t("table") && r[3] == i(3)));
    assert!(list.iter().any(|r| r[1] == t("v") && r[2] == t("view")));
    // index_list.
    assert_eq!(
        rows(&mut db, "PRAGMA index_list(t)"),
        vec![
            vec![i(0), t("t_a_uniq"), i(1), t("c"), i(0)],
            vec![i(1), t("t_b"), i(1), t("c"), i(0)]
        ]
    );
    assert_eq!(rows(&mut db, "PRAGMA integrity_check"), vec![vec![t("ok")]]);
    assert_eq!(rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(1)]]);
    assert_eq!(
        rows(&mut db, "PRAGMA database_list"),
        vec![vec![i(0), t("main"), t("")]]
    );
    assert!(db.execute_sql("PRAGMA unsupported_thing").is_err());
    assert!(db.execute_sql("PRAGMA table_info").is_err());
    assert!(db.execute_sql("PRAGMA table_info(1)").is_err());
    assert!(db.execute_sql("PRAGMA foreign_keys = OFF").is_ok());
    assert_eq!(rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(0)]]);
    assert!(db.execute_sql("PRAGMA foreign_keys = ON").is_ok());
    assert_eq!(rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(1)]]);
    assert!(db.execute_sql("PRAGMA database_list(1)").is_err());

    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(seed).unwrap();
    let QueryResult::Select { rows: v2_info, .. } = v2
        .execute_sql("PRAGMA table_info(t)")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(v2_info.len(), 3);

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step3-pragma-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut disk = rusql::v2::disk::Database::open(dir.join("db.db")).unwrap();
        disk.execute_sql(seed).unwrap();
        assert_eq!(disk_rows(&disk, "PRAGMA table_info(t)"), info);
        assert_eq!(
            disk_rows(&disk, "PRAGMA integrity_check"),
            vec![vec![t("ok")]]
        );
        assert_eq!(disk_rows(&disk, "PRAGMA table_list").len(), 2);
        assert!(disk.execute_sql("PRAGMA unsupported_thing").is_err());
        // Snapshot readers also answer pragmas.
        let snapshot = disk.snapshot().unwrap();
        let QueryResult::Select {
            rows: snap_rows, ..
        } = snapshot
            .execute_sql("PRAGMA table_info(t)")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(snap_rows.len(), 3);
        drop(snapshot);
        drop(disk);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
