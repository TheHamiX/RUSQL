use std::io::Write;
use std::process::{Command, Stdio};

fn command() -> Command {
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_rusql-memory-v2") {
        return Command::new(path);
    }
    let mut path = std::env::current_exe().expect("test executable path");
    path.pop();
    path.pop();
    path.push(if cfg!(windows) {
        "rusql-memory-v2.exe"
    } else {
        "rusql-memory-v2"
    });
    Command::new(path)
}

#[test]
fn stdin_atomic_failure_and_open_transaction_are_reported() {
    let mut child = command()
        .args(["--atomic", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"SELECT 7 AS value")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains("7"));
    let failed = command()
        .args(["-e", "BEGIN; CREATE TABLE pending (id INT)"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8(failed.stderr)
        .unwrap()
        .contains("open transaction"));
}

#[test]
fn rejects_conflicting_or_unknown_options() {
    for args in [
        vec!["-e", "SELECT 1", "-f", "a.sql"],
        vec!["--unknown"],
        vec!["--checkpoint"],
    ] {
        assert!(!command().args(args).output().unwrap().status.success());
    }
}

#[cfg(unix)]
#[test]
fn migration_checkpoint_and_reopen_preserve_data_and_source() {
    let dir = std::env::temp_dir().join(format!("rusql_v2_cli_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let source = dir.join("legacy.db");
    let destination = dir.join("next.wal");
    let export = dir.join("export.db");
    {
        let mut old = rusql::MemoryDatabase::open(&source).unwrap();
        old.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, v BLOB); INSERT INTO t VALUES (9007199254740993, X'00FF')").unwrap();
    }
    let bytes = std::fs::read(&source).unwrap();
    let output = command()
        .arg(&destination)
        .arg("--import-legacy")
        .arg(&source)
        .args(["--checkpoint", "-e", "SELECT id FROM t"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("9007199254740993"));
    let output = command()
        .arg(&destination)
        .arg("--export-legacy")
        .arg(&export)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(std::fs::read(&source).unwrap(), bytes);
    let mut db = rusql::MemoryDatabase::open(&export).unwrap();
    assert!(matches!(
        db.execute_sql("SELECT v FROM t").unwrap()[0],
        rusql::QueryResult::Select { .. }
    ));
    drop(db);
    let output = command()
        .arg(&destination)
        .arg("--import-legacy")
        .arg(&source)
        .output()
        .unwrap();
    assert!(!output.status.success());
    std::fs::remove_dir_all(dir).unwrap();
}
