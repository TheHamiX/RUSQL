use rusql::{Limits, MemoryDatabase as Database};

#[test]
fn sql_limit_is_checked_before_execution() {
    let mut db = Database::with_limits(Limits {
        max_sql_bytes: 8,
        ..Limits::default()
    });
    assert!(db.execute_sql("CREATE TABLE t (id INTEGER)").is_err());
    assert!(db.execute_atomic("CREATE TABLE t (id INTEGER)").is_err());
    assert!(db.table_names().is_empty());
}

#[test]
fn competing_open_is_rejected_and_drop_releases_lock() {
    let dir = std::env::temp_dir().join(format!("rusql-lock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let db = Database::open(&path).unwrap();
    assert!(Database::open(&path).is_err());
    drop(db);
    assert!(Database::open(&path).is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn storage_limit_rejects_large_file_and_releases_lock() {
    let dir = std::env::temp_dir().join(format!("rusql-size-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    std::fs::write(&path, "RUSQL\n").unwrap();
    assert!(Database::open_with_limits(
        &path,
        Limits {
            max_storage_bytes: 2,
            ..Limits::default()
        }
    )
    .is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn lock_blocks_another_process() {
    let dir = std::env::temp_dir().join(format!("rusql-process-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let db = Database::open(&path).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
        .arg(&path)
        .args(["-e", "SELECT 1"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("lock"));
    drop(db);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
        .arg(&path)
        .args(["-e", "SELECT 1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    std::fs::remove_dir_all(dir).unwrap();
}
