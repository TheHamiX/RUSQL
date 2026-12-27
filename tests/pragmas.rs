use rusql::{MemoryDatabase, QueryResult, Value};

fn empty_result(result: QueryResult) {
    match result {
        QueryResult::Select { columns, rows } => {
            assert!(columns.is_empty(), "expected no columns, got {columns:?}");
            assert!(rows.is_empty(), "expected no rows, got {rows:?}");
        }
        other => panic!("expected empty select, got {other:?}"),
    }
}

fn legacy_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected rows: {sql}");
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
        panic!("expected rows: {sql}");
    };
    rows
}

fn i(value: i64) -> Value {
    Value::Integer(value)
}

fn t(value: &str) -> Value {
    Value::Text(value.into())
}

#[test]
fn pragma_setters_are_validated_and_transactional_in_memory() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE p(id INT PRIMARY KEY); \
         CREATE TABLE c(id INT REFERENCES p(id)); \
         INSERT INTO p VALUES(1);",
    )
    .unwrap();

    assert_eq!(
        legacy_rows(&mut db, "PRAGMA foreign_keys"),
        vec![vec![i(1)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA case_sensitive_like"),
        vec![vec![i(0)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA busy_timeout"),
        vec![vec![i(0)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(0)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA journal_mode"),
        vec![vec![t("wal")]]
    );

    empty_result(
        db.execute_sql("PRAGMA foreign_keys = OFF")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA foreign_keys"),
        vec![vec![i(0)]]
    );
    db.execute_sql("INSERT INTO c VALUES(99)").unwrap();
    assert_eq!(
        legacy_rows(&mut db, "SELECT COUNT(*) FROM c"),
        vec![vec![i(1)]]
    );
    empty_result(
        db.execute_sql("PRAGMA foreign_keys(ON)")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert!(db.execute_sql("INSERT INTO c VALUES(100)").is_err());
    db.execute_sql("DELETE FROM c WHERE id = 99").unwrap();

    empty_result(
        db.execute_sql("PRAGMA case_sensitive_like = ON")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA case_sensitive_like"),
        vec![vec![i(1)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "SELECT 'A' LIKE 'a', like('a%', 'ABC')"),
        vec![vec![Value::Boolean(false), Value::Boolean(false)]]
    );
    empty_result(
        db.execute_sql("PRAGMA case_sensitive_like = NULL")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA case_sensitive_like"),
        vec![vec![i(0)]]
    );
    assert_eq!(
        legacy_rows(&mut db, "SELECT 'A' LIKE 'a', like('a%', 'ABC')"),
        vec![vec![Value::Boolean(true), Value::Boolean(true)]]
    );

    let QueryResult::Select { columns, rows } = db
        .execute_sql("PRAGMA busy_timeout = 250")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("busy_timeout setter returns a row");
    };
    assert_eq!(columns, vec!["timeout"]);
    assert_eq!(rows, vec![vec![i(250)]]);
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA busy_timeout"),
        vec![vec![i(250)]]
    );
    let QueryResult::Select { rows, .. } = db
        .execute_sql("PRAGMA busy_timeout = NULL")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("busy_timeout setter returns a row");
    };
    assert_eq!(rows, vec![vec![i(250)]]);
    assert!(db.execute_sql("PRAGMA busy_timeout = -1").is_err());

    empty_result(
        db.execute_sql("PRAGMA user_version = 9")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(9)]]
    );
    db.execute_sql("BEGIN").unwrap();
    empty_result(
        db.execute_sql("PRAGMA user_version = 10")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(10)]]
    );
    db.execute_sql("ROLLBACK").unwrap();
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(9)]]
    );

    db.execute_sql("CREATE TABLE uniq(n INT UNIQUE); INSERT INTO uniq VALUES(1)")
        .unwrap();
    assert!(db
        .execute_atomic("PRAGMA user_version = 12; INSERT INTO uniq VALUES(1)")
        .is_err());
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(9)]]
    );

    empty_result(
        db.execute_sql("PRAGMA user_version = NULL")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(
        legacy_rows(&mut db, "PRAGMA user_version"),
        vec![vec![i(0)]]
    );

    let QueryResult::Select { columns, rows } = db
        .execute_sql("PRAGMA journal_mode = WAL")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("journal_mode setter reports the mode");
    };
    assert_eq!(columns, vec!["journal_mode"]);
    assert_eq!(rows, vec![vec![t("wal")]]);
    let QueryResult::Select { rows, .. } = db
        .execute_sql("PRAGMA journal_mode = NULL")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("journal_mode NULL reports the mode");
    };
    assert_eq!(rows, vec![vec![t("wal")]]);

    for sql in [
        "PRAGMA foreign_keys = 2",
        "PRAGMA foreign_keys = 'maybe'",
        "PRAGMA case_sensitive_like = 'maybe'",
        "PRAGMA busy_timeout = 'later'",
        "PRAGMA user_version = 2147483648",
        "PRAGMA journal_mode = delete",
        "PRAGMA no_such_pragma = 1",
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(
            error.message.to_lowercase().contains("pragma")
                || error.message.contains("ON or OFF")
                || error.message.contains("signed integer")
                || error.message.contains("journal_mode"),
            "{sql}: {error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn legacy_file_pragmas_persist_user_version_and_reset_connection_settings() {
    use rusql::OpenOptions;

    let dir = std::env::temp_dir().join(format!("rusql-pragma-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    {
        let mut db = MemoryDatabase::open(&path).unwrap();
        db.execute_sql(
            "CREATE TABLE p(id INT PRIMARY KEY); \
             CREATE TABLE c(id INT REFERENCES p(id));",
        )
        .unwrap();
        empty_result(
            db.execute_sql("PRAGMA user_version = 42")
                .unwrap()
                .pop()
                .unwrap(),
        );
        empty_result(
            db.execute_sql("PRAGMA foreign_keys = OFF")
                .unwrap()
                .pop()
                .unwrap(),
        );
        empty_result(
            db.execute_sql("PRAGMA case_sensitive_like = ON")
                .unwrap()
                .pop()
                .unwrap(),
        );
        db.execute_sql("PRAGMA busy_timeout = 125").unwrap();
    }
    {
        let mut db = MemoryDatabase::open(&path).unwrap();
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA user_version"),
            vec![vec![i(42)]]
        );
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA foreign_keys"),
            vec![vec![i(1)]]
        );
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA case_sensitive_like"),
            vec![vec![i(0)]]
        );
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA busy_timeout"),
            vec![vec![i(0)]]
        );
        db.execute_sql("PRAGMA foreign_keys = OFF").unwrap();
        db.execute_sql("INSERT INTO c VALUES(7)").unwrap();
    }
    {
        let mut db = MemoryDatabase::open(&path).unwrap();
        assert_eq!(
            legacy_rows(&mut db, "SELECT COUNT(*) FROM c"),
            vec![vec![i(1)]]
        );
        db.execute_sql("DELETE FROM c").unwrap();
    }
    {
        let mut db = MemoryDatabase::open_with_options(
            &path,
            OpenOptions {
                read_only: true,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA user_version"),
            vec![vec![i(42)]]
        );
        db.execute_sql("PRAGMA foreign_keys = OFF").unwrap();
        assert_eq!(
            legacy_rows(&mut db, "PRAGMA foreign_keys"),
            vec![vec![i(0)]]
        );
        assert!(db.execute_sql("PRAGMA user_version = 43").is_err());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn pragma_setters_work_in_v2_memory_and_are_connection_local() {
    let mut db = rusql::v2::MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE p(id INTEGER PRIMARY KEY); \
         CREATE TABLE c(id INTEGER REFERENCES p(id));",
    )
    .unwrap();
    assert_eq!(v2_rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(1)]]);
    assert_eq!(
        v2_rows(&mut db, "PRAGMA case_sensitive_like"),
        vec![vec![i(0)]]
    );
    assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(0)]]);

    empty_result(
        db.execute_sql("PRAGMA foreign_keys = OFF")
            .unwrap()
            .pop()
            .unwrap(),
    );
    empty_result(
        db.execute_sql("PRAGMA case_sensitive_like = ON")
            .unwrap()
            .pop()
            .unwrap(),
    );
    db.execute_sql("PRAGMA busy_timeout = 77").unwrap();
    empty_result(
        db.execute_sql("PRAGMA user_version = 17")
            .unwrap()
            .pop()
            .unwrap(),
    );
    db.execute_sql("INSERT INTO c VALUES(1)").unwrap();

    assert_eq!(v2_rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(0)]]);
    assert_eq!(
        v2_rows(&mut db, "PRAGMA case_sensitive_like"),
        vec![vec![i(1)]]
    );
    assert_eq!(v2_rows(&mut db, "PRAGMA busy_timeout"), vec![vec![i(77)]]);
    assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(17)]]);
    assert_eq!(
        v2_rows(&mut db, "SELECT 'A' LIKE 'a'"),
        vec![vec![Value::Boolean(false)]]
    );

    let mut other = db.connect();
    assert_eq!(v2_rows(&mut other, "PRAGMA foreign_keys"), vec![vec![i(1)]]);
    assert_eq!(
        v2_rows(&mut other, "PRAGMA case_sensitive_like"),
        vec![vec![i(0)]]
    );
    assert_eq!(v2_rows(&mut other, "PRAGMA busy_timeout"), vec![vec![i(0)]]);
    assert_eq!(
        v2_rows(&mut other, "PRAGMA user_version"),
        vec![vec![i(17)]]
    );

    db.execute_sql("BEGIN").unwrap();
    empty_result(
        db.execute_sql("PRAGMA user_version = 18")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(18)]]);
    db.execute_sql("ROLLBACK").unwrap();
    assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(17)]]);
    empty_result(
        db.execute_sql("PRAGMA user_version = NULL")
            .unwrap()
            .pop()
            .unwrap(),
    );
    assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(0)]]);
}

#[cfg(unix)]
#[test]
fn pragma_setters_persist_and_reopen_on_v2_and_disk_engines() {
    use rusql::v2::disk::Database as DiskDatabase;

    let dir = std::env::temp_dir().join(format!("rusql-pragma-persistent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();

    let v2_path = dir.join("v2.wal");
    {
        let mut db = rusql::v2::MemoryDatabase::open(&v2_path).unwrap();
        db.execute_sql(
            "CREATE TABLE p(id INTEGER PRIMARY KEY); \
             CREATE TABLE c(id INTEGER REFERENCES p(id));",
        )
        .unwrap();
        db.execute_sql("PRAGMA user_version = 33").unwrap();
        db.execute_sql("PRAGMA foreign_keys = OFF").unwrap();
        db.execute_sql("INSERT INTO c VALUES(9)").unwrap();
    }
    {
        let mut db = rusql::v2::MemoryDatabase::open(&v2_path).unwrap();
        assert_eq!(v2_rows(&mut db, "PRAGMA user_version"), vec![vec![i(33)]]);
        assert_eq!(v2_rows(&mut db, "PRAGMA foreign_keys"), vec![vec![i(1)]]);
        assert_eq!(v2_rows(&mut db, "SELECT COUNT(*) FROM c"), vec![vec![i(1)]]);
        db.execute_sql("DELETE FROM c").unwrap();
    }

    let disk_path = dir.join("disk");
    {
        let mut db = DiskDatabase::open(&disk_path).unwrap();
        db.execute_sql(
            "CREATE TABLE p(id INTEGER PRIMARY KEY); \
             CREATE TABLE c(id INTEGER REFERENCES p(id));",
        )
        .unwrap();
        db.execute_sql("PRAGMA user_version = 55").unwrap();
        db.execute_sql("PRAGMA foreign_keys = OFF").unwrap();
        db.execute_sql("PRAGMA case_sensitive_like = ON").unwrap();
        db.execute_sql("PRAGMA busy_timeout = 300").unwrap();
        db.execute_sql("INSERT INTO c VALUES(5)").unwrap();
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA user_version")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(55)]]);
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA foreign_keys")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(0)]]);
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA case_sensitive_like")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(1)]]);
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA busy_timeout")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(300)]]);

        let snapshot = db.snapshot().unwrap();
        let QueryResult::Select { rows, .. } = snapshot
            .execute_sql("PRAGMA user_version")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(55)]]);
        let QueryResult::Select { rows, .. } = snapshot
            .execute_sql("SELECT 'A' LIKE 'a'")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![Value::Boolean(false)]]);
        assert!(snapshot.execute_sql("PRAGMA foreign_keys = ON").is_err());
        drop(snapshot);

        let mut other = db.connect().unwrap();
        let QueryResult::Select { rows, .. } = other
            .execute_sql("PRAGMA foreign_keys")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(1)]]);
        let QueryResult::Select { rows, .. } = other
            .execute_sql("PRAGMA case_sensitive_like")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(0)]]);
        let QueryResult::Select { rows, .. } = other
            .execute_sql("PRAGMA busy_timeout")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(0)]]);
        let QueryResult::Select { rows, .. } = other
            .execute_sql("PRAGMA user_version")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(55)]]);

        db.execute_sql("BEGIN").unwrap();
        db.execute_sql("PRAGMA user_version = 56").unwrap();
        db.execute_sql("ROLLBACK").unwrap();
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA user_version")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(55)]]);
    }
    {
        let mut db = DiskDatabase::open(&disk_path).unwrap();
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA user_version")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(55)]]);
        let QueryResult::Select { rows, .. } = db
            .execute_sql("PRAGMA foreign_keys")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(1)]]);
        let QueryResult::Select { rows, .. } = db
            .execute_sql("SELECT COUNT(*) FROM c")
            .unwrap()
            .pop()
            .unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(rows, vec![vec![i(1)]]);
        db.execute_sql("DELETE FROM c").unwrap();
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn synchronous_wal_checkpoint_and_format_version_follow_connection_policy() {
    use rusql::v2::disk::Database as DiskDatabase;

    let dir = std::env::temp_dir().join(format!("rusql-pragma-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("disk");
    {
        let mut db = DiskDatabase::open(&path).unwrap();
        let select = |db: &mut DiskDatabase, sql: &str| -> Vec<Vec<Value>> {
            let QueryResult::Select { rows, .. } =
                db.execute_sql(sql).unwrap().pop().unwrap()
            else {
                panic!("expected rows for {sql}");
            };
            rows
        };
        assert_eq!(select(&mut db, "PRAGMA synchronous"), vec![vec![i(2)]]);
        assert_eq!(select(&mut db, "PRAGMA format_version"), vec![vec![i(5)]]);
        assert_eq!(
            select(&mut db, "PRAGMA wal_checkpoint(PASSIVE)"),
            vec![vec![i(0), i(0), i(0)]]
        );
        db.execute_sql("PRAGMA synchronous = NORMAL").unwrap();
        assert_eq!(select(&mut db, "PRAGMA synchronous"), vec![vec![i(1)]]);
        db.execute_sql("PRAGMA synchronous = OFF").unwrap();
        assert_eq!(select(&mut db, "PRAGMA synchronous"), vec![vec![i(0)]]);
        for (sql, message) in [
            ("PRAGMA synchronous = STRICT", "FULL, NORMAL or OFF"),
            ("PRAGMA synchronous = 7", "FULL, NORMAL or OFF"),
            ("PRAGMA wal_checkpoint(SIDEWAYS)", "PASSIVE"),
        ] {
            let error = db.execute_sql(sql).unwrap_err();
            assert!(error.message.contains(message), "{sql}: {error}");
        }
        db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        db.execute_sql("INSERT INTO t VALUES(1, 'durable-enough')")
            .unwrap();
        db.execute_sql("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    }
    let mut reopened = DiskDatabase::open(&path).unwrap();
    let QueryResult::Select { rows, .. } = reopened
        .execute_sql("SELECT body FROM t WHERE id = 1")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(rows, vec![vec![Value::Text("durable-enough".into())]]);
    let QueryResult::Select { rows, .. } = reopened
        .execute_sql("PRAGMA synchronous")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(rows, vec![vec![i(2)]]);
    drop(reopened);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn cli_pragma_setters_work_and_report_errors() {
    use std::process::Command;

    let dir = std::env::temp_dir().join(format!("rusql-pragma-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let disk = dir.join("disk");
    let legacy = dir.join("legacy");

    let output = Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
        .arg(&disk)
        .args(["-e", "PRAGMA user_version = 77"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let output = Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
        .arg(&disk)
        .args(["-e", "PRAGMA user_version"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.lines().any(|line| line.trim() == "77"), "{stdout}");

    let output = Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
        .arg(&disk)
        .args([
            "-cmd",
            "PRAGMA case_sensitive_like = ON",
            "-e",
            "SELECT 'A' LIKE 'a'",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.lines().any(|line| line.trim() == "false"),
        "{stdout}"
    );

    let output = Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
        .arg(&disk)
        .args(["-e", "PRAGMA foreign_keys = 2"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("ON or OFF"), "{stderr}");

    let output = Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
        .arg(&legacy)
        .args(["-e", "PRAGMA user_version = 88"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let output = Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
        .arg(&legacy)
        .args([
            "--busy-timeout",
            "42",
            "-e",
            "PRAGMA user_version; PRAGMA busy_timeout",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.lines().any(|line| line.trim() == "88"), "{stdout}");
    assert!(stdout.lines().any(|line| line.trim() == "42"), "{stdout}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn catalog_user_version_roundtrips_and_rejects_malformed_records() {
    let mut catalog = rusql::catalog::Catalog::default();
    rusql::exec::execute_stmt(
        &mut catalog,
        rusql::parser::parse_statements("PRAGMA user_version = -7")
            .unwrap()
            .remove(0),
    )
    .unwrap();
    assert_eq!(catalog.user_version, -7);
    let raw = catalog.to_storage_string();
    assert!(raw.contains("USER_VERSION\t-7\n"), "{raw}");
    let loaded = rusql::catalog::Catalog::from_storage_string(&raw).unwrap();
    assert_eq!(loaded.user_version, -7);
    for bad in [
        "RUSQL\nUSER_VERSION\tnot-int\n",
        "RUSQL\nUSER_VERSION\t1\t2\n",
        "RUSQL\nUSER_VERSION\t1\nUSER_VERSION\t2\n",
        "RUSQL\nTABLE\tt\nUSER_VERSION\t1\nENDTABLE\n",
    ] {
        assert!(
            rusql::catalog::Catalog::from_storage_string(bad).is_err(),
            "accepted {bad:?}"
        );
    }
}
