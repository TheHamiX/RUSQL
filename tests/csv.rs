use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!("expected rows"),
    }
}

#[test]
fn csv_roundtrip_preserves_unicode_quotes_null_and_empty() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, note TEXT)")
        .unwrap();
    assert_eq!(
        db.import_csv(
            "t",
            "id,name,note\r\n1,\"علی, رضا\",\"a\"\"b\nline\"\r\n2,\\N,\"\"\r\n3,\"\\N\",text\r\n"
        )
        .unwrap(),
        3
    );
    let csv = db.export_csv("t").unwrap();
    assert!(csv.contains("\r\n"));
    let before = rows(&mut db, "SELECT * FROM t ORDER BY id");
    assert_eq!(before[1][1], Value::Null);
    assert_eq!(before[1][2], Value::Text(String::new()));
    assert_eq!(before[2][1], Value::Text("\\N".into()));
    db.execute_sql("DELETE FROM t").unwrap();
    db.import_csv("t", &csv).unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY id"), before);
}

#[test]
fn csv_headers_reorder_subset_and_apply_defaults() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT DEFAULT 'default', ok BOOL DEFAULT TRUE)",
    )
    .unwrap();
    db.import_csv("T", "OK,ID\nfalse,1\ntrue,2").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT name, ok FROM t ORDER BY id"),
        vec![
            vec![Value::Text("default".into()), Value::Boolean(false)],
            vec![Value::Text("default".into()), Value::Boolean(true)]
        ]
    );
    for bad in [
        "",
        "\n",
        "id,ID\n3,4",
        "missing\n3",
        "id\n",
        "id\n3,4",
        "id\n3\n\"unfinished",
        "id\n3\nno",
        "id\n3\n1",
    ] {
        let before = db.export_csv("t").unwrap();
        if bad == "id\n" {
            assert_eq!(db.import_csv("t", bad).unwrap(), 0);
        } else {
            assert!(db.import_csv("t", bad).is_err(), "accepted {bad:?}");
        }
        assert_eq!(db.export_csv("t").unwrap(), before);
    }
}

#[test]
fn csv_transaction_failure_preserves_prior_work_and_export_sees_pending_rows() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY); BEGIN; INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(db.import_csv("t", "id\n2\n1").is_err());
    assert_eq!(
        rows(&mut db, "SELECT id FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    db.import_csv("t", "id\n2").unwrap();
    assert!(db.export_csv("t").unwrap().contains("2\r\n"));
    assert!(db.in_transaction());
    db.rollback().unwrap();
    assert!(rows(&mut db, "SELECT id FROM t").is_empty());
    assert_eq!(db.export_csv("t").unwrap(), "id\r\n");
}

#[test]
fn csv_failed_save_preserves_memory_and_header_only_skips_persistence() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "rusql_csv_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("data.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY)")
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(db.import_csv("t", "id\n").unwrap(), 0);
    assert!(db.import_csv("t", "id\n1").is_err());
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    assert!(path.is_dir());
    db.begin().unwrap();
    db.import_csv("t", "id\n2").unwrap();
    assert!(db.commit().is_err());
    assert!(db.in_transaction());
    assert_eq!(
        rows(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    db.rollback().unwrap();
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, &before).unwrap();
    drop(db);
    assert!(rows(&mut Database::open(&path).unwrap(), "SELECT * FROM t").is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn csv_binary_is_explicit_and_all_byte_values_roundtrip() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, b BLOB, text TEXT)")
        .unwrap();
    let bytes: Vec<u8> = (0..=255).collect();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    db.import_csv(
        "t",
        &format!("id,b,text\n1,X'{hex}',X'00'\n2,X'',\\N\n3,\\N,\"\\N\"\n"),
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT b, text FROM t ORDER BY id"),
        vec![
            vec![Value::Blob(bytes), Value::Text("X'00'".into())],
            vec![Value::Blob(vec![]), Value::Null],
            vec![Value::Null, Value::Text("\\N".into())],
        ]
    );
    let csv = db.export_csv("t").unwrap();
    let before = rows(&mut db, "SELECT * FROM t ORDER BY id");
    db.execute_sql("DELETE FROM t").unwrap();
    db.import_csv("t", &csv).unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY id"), before);
    for field in [
        "X'0'",
        "X'GG'",
        "X'é'",
        "00FF",
        "",
        "\\N'",
        "X'00' trailing",
        " X'00'",
    ] {
        assert!(
            db.import_csv("t", &format!("id,b\n4,X'00'\n5,{field}"))
                .is_err(),
            "{field:?}"
        );
        assert_eq!(db.export_csv("t").unwrap(), csv);
    }
}

#[test]
fn csv_reals_roundtrip_finite_extremes_negative_zero_and_nonfinite_values() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n REAL)").unwrap();
    db.import_csv(
        "t",
        "n\n1.0000000000000002\n-0.0\n5e-324\n1.7976931348623157e308\nNaN\ninf\n-inf",
    )
    .unwrap();
    let before = rows(&mut db, "SELECT n FROM t");
    let encoded: Vec<_> = before.iter().map(|row| row[0].encode()).collect();
    let csv = db.export_csv("t").unwrap();
    db.execute_sql("DELETE FROM t").unwrap();
    db.import_csv("t", &csv).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t")
            .iter()
            .map(|row| row[0].encode())
            .collect::<Vec<_>>(),
        encoded
    );
}

#[test]
fn csv_values_are_data_and_malformed_quoting_is_atomic() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE \"semi;table\" (id INT PRIMARY KEY, note TEXT NOT NULL)")
        .unwrap();
    db.import_csv("semi;table", "note,id\n'); DROP TABLE t; --,1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT note FROM \"semi;table\""),
        vec![vec![Value::Text("'); DROP TABLE t; --".into())]]
    );
    for bad in [
        "id,note\n2,ok\n3,a\"b",
        "id,note\n2,ok\n3,\"closed\" text",
        "id,note\n2,ok\n3,bare\r",
        "id,note\n2,ok\n3,\\N",
        "id,note\n2,ok\n2,duplicate",
    ] {
        let before = db.export_csv("semi;table").unwrap();
        assert!(db.import_csv("semi;table", bad).is_err(), "{bad:?}");
        assert_eq!(db.export_csv("semi;table").unwrap(), before);
    }
}

#[test]
fn csv_import_commits_and_reopens_and_respects_input_limits() {
    let root = std::env::temp_dir().join(format!("rusql_csv_reopen_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("data.db");
    let csv;
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, b BLOB DEFAULT X'AB')")
            .unwrap();
        db.import_csv("t", "id\n1\n2").unwrap();
        csv = db.export_csv("t").unwrap();
    }
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.export_csv("t").unwrap(), csv);
    assert!(db.import_csv("t", "id\n3\n2").is_err());
    drop(db);
    assert_eq!(Database::open(&path).unwrap().export_csv("t").unwrap(), csv);
    std::fs::remove_dir_all(root).unwrap();

    let mut db = Database::with_limits(rusql::Limits {
        max_sql_bytes: 40,
        ..Default::default()
    });
    db.execute_sql("CREATE TABLE t (note TEXT)").unwrap();
    let before = db.export_csv("t").unwrap();
    assert!(db
        .import_csv("t", &format!("note\n{}", "x".repeat(41)))
        .is_err());
    assert_eq!(db.export_csv("t").unwrap(), before);
}
