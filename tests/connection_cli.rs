use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusql::{MemoryDatabase as Database, OpenOptions};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Fixture(std::path::PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rusql_connection_cli_{}_{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.db");
        Database::open(&path)
            .unwrap()
            .execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(7)")
            .unwrap();
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusql-memory"));
        command.arg(&self.0);
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn cli_read_only_allows_reads_and_exports_but_rejects_writes_and_missing_files() {
    let fixture = Fixture::new();
    let original = std::fs::read(&fixture.0).unwrap();
    for args in [
        vec!["--read-only", "-e", "BEGIN; SELECT * FROM t; COMMIT"],
        vec!["--read-only", "--dump", "-"],
        vec!["--read-only", "--export-csv", "t", "-"],
    ] {
        let output = fixture.command().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    for args in [
        vec!["--read-only", "-e", "INSERT INTO t VALUES(8)"],
        vec!["--read-only", "--import-csv", "t", "-"],
        vec!["--read-only", "--restore", "-"],
    ] {
        let output = fixture.command().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("read-only"));
    }
    assert_eq!(std::fs::read(&fixture.0).unwrap(), original);
    let missing = fixture.0.with_file_name("missing.db");
    let output = Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
        .arg(&missing)
        .args(["--read-only", "-e", "SELECT 1"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!missing.exists());
}

#[test]
fn cli_reader_coexists_with_reader_and_busy_timeout_waits_for_writer() {
    let fixture = Fixture::new();
    let reader = Database::open_with_options(
        &fixture.0,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["--read-only", "-e", "SELECT * FROM t"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let start = Instant::now();
    let output = fixture
        .command()
        .args(["--busy-timeout", "40", "-e", "SELECT * FROM t"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy timeout"));
    assert!(start.elapsed() >= Duration::from_millis(35));
    let waiter = fixture
        .command()
        .args(["--busy-timeout", "2000", "-e", "INSERT INTO t VALUES(8)"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(25));
    drop(reader);
    assert!(waiter.wait_with_output().unwrap().status.success());
}

#[test]
fn cli_connection_flags_reject_duplicates_missing_values_and_invalid_integers() {
    let fixture = Fixture::new();
    for args in [
        vec!["--read-only", "--read-only", "-e", "SELECT 1"],
        vec![
            "--busy-timeout",
            "0",
            "--busy-timeout",
            "1",
            "-e",
            "SELECT 1",
        ],
        vec!["--busy-timeout"],
        vec!["--busy-timeout", "-1"],
        vec!["--busy-timeout", "+1"],
        vec!["--busy-timeout", "1.5"],
        vec!["--busy-timeout", "18446744073709551616"],
    ] {
        let output = fixture.command().args(args).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
    }
    for args in [
        vec!["--read-only", "-e", "SELECT 1"],
        vec!["--busy-timeout", "1", "-e", "SELECT 1"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("database file"));
    }
}
