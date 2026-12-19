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

const JOIN_SEED: &str = "CREATE TABLE j1(a INT, b INT); CREATE TABLE j2(a INT, c TEXT);
    INSERT INTO j1 VALUES (1, 10), (2, 20), (3, 30), (NULL, 40);
    INSERT INTO j2 VALUES (1, 'x'), (3, 'y'), (3, 'z'), (NULL, 'n');";

#[test]
fn having_resolves_output_aliases() {
    let sql = "CREATE TABLE s(team TEXT, score INT);
        INSERT INTO s VALUES ('a', 10), ('a', 20), ('b', 5);
        SELECT team, COUNT(*) AS c, SUM(score) AS total FROM s GROUP BY team
        HAVING c > 1 AND total > 25 ORDER BY team";
    for mut db in [MemoryDatabase::new(), MemoryDatabase::new()] {
        db.execute_sql("CREATE TABLE s(team TEXT, score INT); INSERT INTO s VALUES ('a', 10), ('a', 20), ('b', 5)")
            .unwrap();
        assert_eq!(
            rows(
                &mut db,
                "SELECT team, COUNT(*) AS c, SUM(score) AS total FROM s GROUP BY team HAVING c > 1 AND total > 25 ORDER BY team"
            ),
            vec![vec![t("a"), i(2), i(30)]]
        );
        assert_eq!(
            rows(&mut db, "SELECT COUNT(*) AS c FROM s HAVING c > 2"),
            vec![vec![i(3)]]
        );
        assert_eq!(
            rows(&mut db, "SELECT COUNT(*) AS c FROM s HAVING c < 2"),
            Vec::<Vec<Value>>::new()
        );
        assert_eq!(
            rows(&mut db, "SELECT COUNT(*) AS c FROM s HAVING c = 3"),
            vec![vec![i(3)]]
        );
        assert!(db
            .execute_sql("SELECT team AS t FROM s HAVING t = 'a'")
            .is_err());
    }
    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(sql.split("SELECT").next().unwrap()).unwrap();
    assert_eq!(
        v2_rows(
            &mut v2,
            "SELECT team, COUNT(*) AS c FROM s GROUP BY team HAVING c > 1"
        ),
        vec![vec![t("a"), i(2)]]
    );
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step2-having-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut db = rusql::v2::disk::Database::open(dir.join("db.db")).unwrap();
        db.execute_sql(sql.split("SELECT").next().unwrap()).unwrap();
        assert_eq!(
            disk_rows(
                &db,
                "SELECT team, COUNT(*) AS c FROM s GROUP BY team HAVING c > 1"
            ),
            vec![vec![t("a"), i(2)]]
        );
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn natural_join_and_using_join_conditions() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(JOIN_SEED).unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT j1.a, j1.b, j2.c FROM j1 NATURAL JOIN j2 ORDER BY j1.a, j2.c"
        ),
        vec![
            vec![i(1), i(10), t("x")],
            vec![i(3), i(30), t("y")],
            vec![i(3), i(30), t("z")],
        ]
    );
    db.execute_sql("CREATE TABLE u1(k INT, v INT); CREATE TABLE u2(k INT, w INT); INSERT INTO u1 VALUES (1, 10), (2, 20); INSERT INTO u2 VALUES (2, 5), (3, 7)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT u1.k, u1.v, u2.w FROM u1 JOIN u2 USING (k)"),
        vec![vec![i(2), i(20), i(5)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT u1.k, u2.k FROM u1 LEFT JOIN u2 USING (k) ORDER BY u1.k"
        ),
        vec![vec![i(1), Value::Null], vec![i(2), i(2)],]
    );
    assert!(db
        .execute_sql("SELECT * FROM u1 JOIN u2 USING (missing)")
        .is_err());
    assert!(db
        .execute_sql("SELECT * FROM u1 JOIN u2 USING (k, k)")
        .is_err());

    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(JOIN_SEED).unwrap();
    assert_eq!(
        v2_rows(
            &mut v2,
            "SELECT j1.a, j1.b, j2.c FROM j1 NATURAL JOIN j2 ORDER BY j1.a, j2.c"
        ),
        vec![
            vec![i(1), i(10), t("x")],
            vec![i(3), i(30), t("y")],
            vec![i(3), i(30), t("z")],
        ]
    );

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step2-join-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut disk = rusql::v2::disk::Database::open(dir.join("db.db")).unwrap();
        disk.execute_sql(JOIN_SEED).unwrap();
        assert_eq!(
            disk_rows(
                &disk,
                "SELECT j1.a, j1.b, j2.c FROM j1 NATURAL JOIN j2 ORDER BY j1.a, j2.c"
            ),
            vec![
                vec![i(1), i(10), t("x")],
                vec![i(3), i(30), t("y")],
                vec![i(3), i(30), t("z")],
            ]
        );
        // USING accepts qualified columns in the evaluated condition.
        disk.execute_sql("CREATE TABLE u1(k INT, v INT); CREATE TABLE u2(k INT, w INT); INSERT INTO u1 VALUES (1, 10), (2, 20); INSERT INTO u2 VALUES (2, 5), (3, 7)").unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT u1.k, u2.w FROM u1 JOIN u2 USING (k)"),
            vec![vec![i(2), i(5)]]
        );
        assert!(disk
            .execute_sql("SELECT * FROM u1 JOIN u2 USING (nope)")
            .is_err());
        drop(disk);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn update_and_delete_order_limit_offset() {
    let mut db = MemoryDatabase::new();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0), (4, 0)")
        .unwrap();
    db.execute_sql("UPDATE t SET v = v + 1 ORDER BY id DESC LIMIT 2")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![i(1), i(0)],
            vec![i(2), i(0)],
            vec![i(3), i(1)],
            vec![i(4), i(1)],
        ]
    );
    db.execute_sql("DELETE FROM t ORDER BY id LIMIT 1 OFFSET 1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id"),
        vec![vec![i(1)], vec![i(3)], vec![i(4)]]
    );
    assert!(db
        .execute_sql("UPDATE t SET v = 1 ORDER BY missing")
        .is_err());
    assert!(db.execute_sql("DELETE FROM t ORDER BY COUNT(*)").is_err());

    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(
        "CREATE TABLE t(id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)",
    )
    .unwrap();
    v2.execute_sql("UPDATE t SET v = 9 ORDER BY id DESC LIMIT 1")
        .unwrap();
    v2.execute_sql("DELETE FROM t ORDER BY id LIMIT 1").unwrap();
    assert_eq!(
        v2_rows(&mut v2, "SELECT id, v FROM t ORDER BY id"),
        vec![vec![i(2), i(0)], vec![i(3), i(9)]]
    );

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step2-dml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut disk = rusql::v2::disk::Database::open(dir.join("db.db")).unwrap();
        disk.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0), (4, 0)").unwrap();
        disk.execute_sql("UPDATE t SET v = v + 1 ORDER BY id DESC LIMIT 2")
            .unwrap();
        disk.execute_sql("DELETE FROM t ORDER BY id LIMIT 1 OFFSET 1")
            .unwrap();
        assert_eq!(
            disk_rows(&disk, "SELECT id, v FROM t ORDER BY id"),
            vec![vec![i(1), i(0)], vec![i(3), i(1)], vec![i(4), i(1)],]
        );
        assert!(disk.execute_sql("DELETE FROM t ORDER BY missing").is_err());
        drop(disk);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn values_standalone_and_as_derived_source() {
    let mut db = MemoryDatabase::new();
    let QueryResult::Select { columns, rows: out } = db
        .execute_sql("VALUES (1, 'a'), (2, 'b') ORDER BY column1 DESC")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(columns, vec!["column1", "column2"]);
    assert_eq!(out, vec![vec![i(2), t("b")], vec![i(1), t("a")]]);
    assert_eq!(
        rows(&mut db, "VALUES (1), (2), (3) ORDER BY 1 DESC LIMIT 2"),
        vec![vec![i(3)], vec![i(2)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT v.column2, v.column1 FROM (VALUES (1, 'x'), (2, 'y')) AS v ORDER BY v.column1 DESC"
        ),
        vec![vec![t("y"), i(2)], vec![t("x"), i(1)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "WITH v AS (VALUES (5), (6)) SELECT * FROM v WHERE column1 > 5"
        ),
        vec![vec![i(6)]]
    );
    assert!(db.execute_sql("VALUES (1, 2), (3)").is_err());
    assert!(db.execute_sql("VALUES (1) ORDER BY 2").is_err());
    assert!(db.execute_sql("VALUES (1 + missing)").is_err());

    let mut v2 = rusql::v2::MemoryDatabase::new();
    assert_eq!(
        v2_rows(&mut v2, "VALUES (1), (2), (3) ORDER BY 1 DESC LIMIT 2"),
        vec![vec![i(3)], vec![i(2)]]
    );
    assert_eq!(
        v2_rows(
            &mut v2,
            "SELECT column1 FROM (VALUES (7), (8)) AS v ORDER BY 1"
        ),
        vec![vec![i(7)], vec![i(8)]]
    );

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step2-values-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let disk = rusql::v2::disk::Database::open(dir.join("db.db")).unwrap();
        assert_eq!(
            disk_rows(&disk, "VALUES (1), (2), (3) ORDER BY 1 DESC LIMIT 2"),
            vec![vec![i(3)], vec![i(2)]]
        );
        assert_eq!(
            disk_rows(
                &disk,
                "SELECT column1 + 10 FROM (VALUES (7), (8)) AS v ORDER BY 1 DESC"
            ),
            vec![vec![i(18)], vec![i(17)]]
        );
        drop(disk);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn autoincrement_assigns_monotonic_keys_and_never_reuses_them() {
    let mut db = MemoryDatabase::new();
    db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)")
        .unwrap();
    db.execute_sql("INSERT INTO t(v) VALUES ('a'), ('b')")
        .unwrap();
    db.execute_sql("INSERT INTO t VALUES (NULL, 'c')").unwrap();
    db.execute_sql("INSERT INTO t VALUES (10, 'd')").unwrap();
    db.execute_sql("INSERT INTO t(v) VALUES ('e')").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![i(1), t("a")],
            vec![i(2), t("b")],
            vec![i(3), t("c")],
            vec![i(10), t("d")],
            vec![i(11), t("e")],
        ]
    );
    // Deleting the newest row must not hand its key out again.
    db.execute_sql("DELETE FROM t WHERE id = 11").unwrap();
    db.execute_sql("INSERT INTO t(v) VALUES ('f')").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE v = 'f'"),
        vec![vec![i(12)]]
    );
    // INSERT ... SELECT also assigns omitted keys.
    db.execute_sql("INSERT INTO t(v) SELECT 'g'").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE v = 'g'"),
        vec![vec![i(13)]]
    );
    // Reject AUTOINCREMENT on anything but INTEGER PRIMARY KEY.
    for bad in [
        "CREATE TABLE x(a INT AUTOINCREMENT)",
        "CREATE TABLE x(a TEXT PRIMARY KEY AUTOINCREMENT)",
        "CREATE TABLE x(a INT PRIMARY KEY AUTOINCREMENT AUTOINCREMENT)",
    ] {
        assert!(db.execute_sql(bad).is_err(), "{bad}");
    }
    db.execute_sql("CREATE TABLE ok(a INTEGER PRIMARY KEY AUTOINCREMENT)")
        .unwrap();
    assert!(db
        .execute_sql("ALTER TABLE ok ADD b INTEGER PRIMARY KEY AUTOINCREMENT")
        .is_err());
    // Storage round trip keeps the counter.
    let dir = std::env::temp_dir().join(format!("rusql-step2-mem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    {
        let mut db = rusql::Database::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT); INSERT INTO a(v) VALUES ('x')",
        )
        .unwrap();
    }
    {
        let mut db = rusql::Database::open(&path).unwrap();
        db.execute_sql("DELETE FROM a").unwrap();
        db.execute_sql("INSERT INTO a(v) VALUES ('y')").unwrap();
    }
    {
        let db = rusql::Database::open(&path).unwrap();
        assert_eq!(
            db.query("SELECT id FROM a")
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>(),
            vec![vec![i(2)]]
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT); INSERT INTO t(v) VALUES ('a'); DELETE FROM t; INSERT INTO t(v) VALUES ('b')").unwrap();
    assert_eq!(
        v2_rows(&mut v2, "SELECT id, v FROM t"),
        vec![vec![i(2), t("b")]]
    );

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("rusql-step2-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("db.db");
        {
            let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
            disk.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)")
                .unwrap();
            disk.execute_sql("INSERT INTO t(v) VALUES ('a'), ('b')")
                .unwrap();
            disk.execute_sql("DELETE FROM t WHERE id = 2").unwrap();
            disk.execute_sql("INSERT INTO t(v) VALUES ('c')").unwrap();
        }
        {
            let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
            disk.execute_sql("INSERT INTO t(v) VALUES ('d')").unwrap();
            assert_eq!(
                disk_rows(&disk, "SELECT id, v FROM t ORDER BY id"),
                vec![vec![i(1), t("a")], vec![i(3), t("c")], vec![i(4), t("d")],]
            );
            // The counter survives another reopen.
        }
        {
            let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
            disk.execute_sql("DELETE FROM t").unwrap();
            disk.execute_sql("INSERT INTO t(v) VALUES ('e')").unwrap();
            assert_eq!(disk_rows(&disk, "SELECT id FROM t"), vec![vec![i(5)]]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
