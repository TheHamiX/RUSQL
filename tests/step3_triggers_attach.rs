use rusql::{MemoryDatabase, QueryResult, Value};

fn mem_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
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

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

const TRIGGER_SEED: &str = "CREATE TABLE items(id INT PRIMARY KEY, qty INT, name TEXT);
    CREATE TABLE log(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
    CREATE TRIGGER ins_log AFTER INSERT ON items
        BEGIN INSERT INTO log(msg) VALUES ('ins:' || NEW.id || ':' || NEW.qty); END;
    CREATE TRIGGER upd_log AFTER UPDATE OF qty ON items WHEN NEW.qty <> OLD.qty
        BEGIN INSERT INTO log(msg) VALUES ('upd:' || OLD.id || ':' || OLD.qty || '->' || NEW.qty); END;
    CREATE TRIGGER del_log BEFORE DELETE ON items
        WHEN OLD.qty > 0
        BEGIN INSERT INTO log(msg) VALUES ('del:' || OLD.id || ':' || OLD.qty); END;";

#[test]
fn triggers_fire_in_both_memory_engines() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(TRIGGER_SEED).unwrap();
    db.execute_sql("INSERT INTO items VALUES (1, 5, 'a'), (2, 10, 'b')")
        .unwrap();
    db.execute_sql("UPDATE items SET qty = 7 WHERE id = 1")
        .unwrap();
    // Same value: UPDATE OF qty fires, but WHEN rejects it.
    db.execute_sql("UPDATE items SET qty = 7 WHERE id = 1")
        .unwrap();
    // Updating another column does not fire an UPDATE OF qty trigger.
    db.execute_sql("UPDATE items SET name = 'z' WHERE id = 1")
        .unwrap();
    db.execute_sql("DELETE FROM items WHERE id = 1").unwrap();
    assert_eq!(
        mem_rows(&mut db, "SELECT msg FROM log ORDER BY id"),
        vec![
            vec![t("ins:1:5")],
            vec![t("ins:2:10")],
            vec![t("upd:1:5->7")],
            vec![t("del:1:7")]
        ]
    );
    // IF NOT EXISTS / DROP TRIGGER / missing trigger errors.
    db.execute_sql(
        "CREATE TRIGGER IF NOT EXISTS ins_log AFTER INSERT ON items BEGIN INSERT INTO log(msg) VALUES ('dup'); END",
    )
    .unwrap();
    assert!(db
        .execute_sql("CREATE TRIGGER ins_log AFTER INSERT ON items BEGIN INSERT INTO log(msg) VALUES ('x'); END")
        .is_err());
    assert!(db
        .execute_sql("CREATE TRIGGER bad AFTER INSERT ON missing BEGIN INSERT INTO log(msg) VALUES ('x'); END")
        .is_err());
    assert!(db
        .execute_sql("CREATE TRIGGER bad AFTER INSERT ON items BEGIN SELECT 1; END")
        .is_err());
    assert!(db
        .execute_sql("CREATE TRIGGER bad INSTEAD OF INSERT ON items BEGIN INSERT INTO log(msg) VALUES ('x'); END")
        .is_err());
    assert!(db
        .execute_sql("CREATE TRIGGER bad AFTER UPDATE OF nope ON items BEGIN INSERT INTO log(msg) VALUES ('x'); END")
        .is_err());
    db.execute_sql("DROP TRIGGER IF EXISTS ins_log").unwrap();
    assert!(db.execute_sql("DROP TRIGGER ins_log").is_err());
    db.execute_sql("INSERT INTO items VALUES (3, 1, 'c')")
        .unwrap();
    let count_after_drop = mem_rows(&mut db, "SELECT COUNT(*) FROM log")[0][0].clone();
    // Dropping a table drops its triggers too.
    db.execute_sql("DROP TABLE items").unwrap();
    assert!(db
        .execute_sql("CREATE TRIGGER ghost AFTER INSERT ON items BEGIN INSERT INTO log(msg) VALUES ('x'); END")
        .is_err());
    let _ = count_after_drop;
    // Recursive trigger fails cleanly.
    db.execute_sql("CREATE TABLE r(x INT)").unwrap();
    db.execute_sql(
        "CREATE TRIGGER recur AFTER INSERT ON r BEGIN INSERT INTO r VALUES (NEW.x + 1); END",
    )
    .unwrap();
    assert!(db.execute_sql("INSERT INTO r VALUES (1)").is_err());
    assert_eq!(
        mem_rows(&mut db, "SELECT COUNT(*) FROM r"),
        vec![vec![Value::Integer(0)]]
    );

    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(TRIGGER_SEED).unwrap();
    v2.execute_sql("INSERT INTO items VALUES (1, 5, 'a'), (2, 10, 'b')")
        .unwrap();
    v2.execute_sql("UPDATE items SET qty = 7 WHERE id = 1")
        .unwrap();
    v2.execute_sql("DELETE FROM items WHERE id = 2").unwrap();
    assert_eq!(
        v2_rows(&mut v2, "SELECT msg FROM log ORDER BY id"),
        vec![
            vec![t("ins:1:5")],
            vec![t("ins:2:10")],
            vec![t("upd:1:5->7")],
            vec![t("del:2:10")]
        ]
    );
    v2.execute_sql("DROP TRIGGER del_log").unwrap();
    v2.execute_sql("DELETE FROM items WHERE id = 1").unwrap();
    assert_eq!(
        v2_rows(&mut v2, "SELECT COUNT(*) FROM log"),
        vec![vec![Value::Integer(4)]]
    );
}

#[cfg(unix)]
#[test]
fn triggers_fire_and_persist_in_disk_engine() {
    let dir = std::env::temp_dir().join(format!("rusql-step3-trig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    {
        let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
        disk.execute_sql(TRIGGER_SEED).unwrap();
        disk.execute_sql("INSERT INTO items VALUES (1, 5, 'a'), (2, 10, 'b')")
            .unwrap();
        disk.execute_sql("UPDATE items SET qty = 7 WHERE id = 1")
            .unwrap();
        disk.execute_sql("DELETE FROM items WHERE id = 1").unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT msg FROM log ORDER BY id"),
            vec![
                vec![t("ins:1:5")],
                vec![t("ins:2:10")],
                vec![t("upd:1:5->7")],
                vec![t("del:1:7")]
            ]
        );
    }
    {
        let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
        // Trigger survived checkpoint recovery.
        disk.execute_sql("INSERT INTO items VALUES (3, 1, 'c')")
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT COUNT(*) FROM log"),
            vec![vec![Value::Integer(5)]]
        );
        disk.execute_sql("DROP TRIGGER ins_log").unwrap();
    }
    {
        let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
        disk.execute_sql("DELETE FROM log").unwrap();
        disk.execute_sql("INSERT INTO items VALUES (4, 2, 'd')")
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT COUNT(*) FROM log"),
            vec![vec![Value::Integer(0)]]
        );
        // Trigger error rolls back the row.
        disk.execute_sql(
            "CREATE TRIGGER fail AFTER INSERT ON items BEGIN INSERT INTO missing VALUES (1); END",
        )
        .unwrap();
        assert!(disk
            .execute_sql("INSERT INTO items VALUES (5, 2, 'e')")
            .is_err());
        assert_eq!(
            disk_rows(&disk, "SELECT COUNT(*) FROM items WHERE id = 5"),
            vec![vec![Value::Integer(0)]]
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn attach_and_detach_work_in_three_engines() {
    let dir = std::env::temp_dir().join(format!("rusql-step3-attach-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let aux_path = dir.join("aux.db");
    {
        let mut aux = MemoryDatabase::new();
        aux.execute_sql(
            "CREATE TABLE items(id INT PRIMARY KEY, name TEXT); INSERT INTO items VALUES (1, 'a');",
        )
        .unwrap();
        aux.save_as(&aux_path).unwrap();
    }
    let aux_literal = format!("'{}'", aux_path.display());

    // Resident memory engine: read, write and persist attached changes.
    {
        let mut db = MemoryDatabase::new();
        db.execute_sql("CREATE TABLE main_t(x INT); INSERT INTO main_t VALUES (9);")
            .unwrap();
        db.execute_sql(&format!("ATTACH DATABASE {aux_literal} AS aux"))
            .unwrap();
        assert_eq!(
            mem_rows(&mut db, "SELECT id, name FROM aux.items"),
            vec![vec![Value::Integer(1), t("a")]]
        );
        assert_eq!(
            mem_rows(
                &mut db,
                "SELECT aux.items.name, main_t.x FROM aux.items JOIN main_t ON main_t.x = 9"
            ),
            vec![vec![t("a"), Value::Integer(9)]]
        );
        let _ = mem_rows(&mut db, "SELECT aux.items.id FROM aux.items");
        db.execute_sql("INSERT INTO aux.items VALUES (2, 'b')")
            .unwrap();
        db.execute_sql("UPDATE aux.items SET name = 'z' WHERE id = 2")
            .unwrap();
        assert_eq!(
            mem_rows(&mut db, "SELECT name FROM aux.items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")]]
        );
        assert!(db
            .execute_sql(&format!("ATTACH {aux_literal} AS aux"))
            .is_err());
        assert!(db.execute_sql("ATTACH 'x.db' AS main").is_err());
        db.execute_sql("DETACH DATABASE aux").unwrap();
        assert!(db.execute_sql("SELECT * FROM aux.items").is_err());
        assert!(db.execute_sql("DETACH aux").is_err());
    }
    {
        let mut aux = MemoryDatabase::open(&aux_path).unwrap();
        assert_eq!(
            mem_rows(&mut aux, "SELECT name FROM items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")]]
        );
    }

    // v2 memory engine.
    {
        let mut v2 = rusql::v2::MemoryDatabase::new();
        v2.execute_sql("CREATE TABLE main_t(x INT);").unwrap();
        v2.execute_sql(&format!("ATTACH {aux_literal} AS aux"))
            .unwrap();
        assert_eq!(
            v2_rows(&mut v2, "SELECT name FROM aux.items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")]]
        );
        v2.execute_sql("INSERT INTO aux.items VALUES (3, 'c')")
            .unwrap();
        v2.execute_sql("DELETE FROM aux.items WHERE id = 3")
            .unwrap();
        assert_eq!(
            v2_rows(&mut v2, "SELECT COUNT(*) FROM aux.items"),
            vec![vec![Value::Integer(2)]]
        );
        v2.execute_sql("DETACH aux").unwrap();
        assert!(v2.execute_sql("SELECT * FROM aux.items").is_err());
    }

    // Paged disk engine: attach a catalog file (read/write) and a paged file (read-only).
    let paged_path = dir.join("paged.db");
    {
        let mut paged = rusql::v2::disk::Database::open(&paged_path).unwrap();
        paged
            .execute_sql("CREATE TABLE p(x INT); INSERT INTO p VALUES (42);")
            .unwrap();
    }
    {
        let mut disk = rusql::v2::disk::Database::open(dir.join("main.db")).unwrap();
        disk.execute_sql("CREATE TABLE m(y INT); INSERT INTO m VALUES (1);")
            .unwrap();
        disk.execute_sql(&format!("ATTACH {aux_literal} AS aux"))
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT name FROM aux.items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")]]
        );
        disk.execute_sql("INSERT INTO aux.items VALUES (4, 'd')")
            .unwrap();
        disk.execute_sql("UPDATE aux.items SET name = 'w' WHERE id = 4")
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT name FROM aux.items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")], vec![t("w")]]
        );
        let paged_literal = format!("'{}'", paged_path.display());
        disk.execute_sql(&format!("ATTACH {paged_literal} AS p"))
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT x FROM p.p"),
            vec![vec![Value::Integer(42)]]
        );
        assert!(disk.execute_sql("INSERT INTO p.p VALUES (1)").is_err());
        disk.execute_sql("DETACH p").unwrap();
        assert!(disk.execute_sql("SELECT * FROM p.p").is_err());
        disk.execute_sql("DETACH aux").unwrap();
        assert!(disk.execute_sql("SELECT * FROM aux.items").is_err());
    }
    {
        let mut aux = MemoryDatabase::open(&aux_path).unwrap();
        assert_eq!(
            mem_rows(&mut aux, "SELECT name FROM items ORDER BY id"),
            vec![vec![t("a")], vec![t("z")], vec![t("w")]]
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
