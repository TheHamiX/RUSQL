//! Read-only recovery report API and CLI contract tests.
#![cfg(unix)]

use rusql::storage::wal::sidecar;
use rusql::{Database, QueryResult, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Temp(PathBuf);
impl Temp {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-report-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!("expected SELECT"),
    }
}

fn remove_locks(path: &Path) {
    for lock in [
        sidecar(path, ".lock"),
        sidecar(&sidecar(path, ".pages"), ".lock"),
    ] {
        let _ = fs::remove_file(lock);
    }
}

fn directory_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = fs::read(entry.path()).unwrap_or_default();
            (name, bytes)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn clean_checkpointed_report_is_read_only_and_cli_matches() {
    let temp = Temp::new("clean");
    let path = temp.path();
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO t VALUES (1, 'one');",
        )
        .unwrap();
        db.checkpoint().unwrap();
    }
    remove_locks(&path);
    let before = directory_snapshot(&temp.0);
    let report = Database::recovery_report_file(&path).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    assert_eq!(report.checkpoint_seq, Some(1));
    assert_eq!(report.journal_frames, 0);
    assert!(report.replayed.is_empty());
    assert_eq!(report.truncated_journal_bytes, 0);
    assert_eq!(report.truncated_page_bytes, 0);
    assert_eq!(report.manifest_action, "up to date");
    assert_eq!(report.root_generation, Some(1));
    assert!(!report.needs_recovery());
    let rendered = report.render();
    assert!(rendered.starts_with("recovery report: clean"), "{rendered}");
    assert!(rendered.contains("checkpoint: sequence 1"), "{rendered}");
    assert!(rendered.contains("replay: none"), "{rendered}");
    assert!(rendered.contains("truncate: none"), "{rendered}");
    assert!(rendered.contains("manifest: up to date"), "{rendered}");
    assert_eq!(before, directory_snapshot(&temp.0));

    let output = cli()
        .arg(&path)
        .arg("--recovery-report")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        rendered,
        "CLI output differs from API render"
    );
    assert_eq!(before, directory_snapshot(&temp.0));
}

#[test]
fn pending_report_lists_replayed_frames_and_planned_truncations_without_repair() {
    let temp = Temp::new("pending");
    let path = temp.path();
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO t VALUES (1, 'one');",
        )
        .unwrap();
        db.checkpoint().unwrap();
        db.execute_sql("INSERT INTO t VALUES (2, 'two')").unwrap();
    }
    remove_locks(&path);
    let journal_end = fs::metadata(&path).unwrap().len();
    append_bytes(&path, &[0xAA; 9]);
    append_bytes(&sidecar(&path, ".pages"), &[0x55; 123]);
    fs::remove_file(sidecar(&path, ".pages.root")).unwrap();
    let before = directory_snapshot(&temp.0);

    let report = Database::recovery_report_file(&path).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    assert!(report.needs_recovery());
    assert_eq!(report.checkpoint_seq, Some(1));
    assert_eq!(report.journal_base_seq, 1);
    assert_eq!(report.journal_frames, 1);
    assert_eq!(report.skipped_frames, 0);
    assert_eq!(report.replayed.len(), 1);
    assert_eq!(report.replayed[0].commit_seq, 2);
    assert_eq!(report.replayed[0].offset, 64);
    assert!(report.replayed[0].lsn > 0);
    assert_eq!(report.truncate_offset, Some(journal_end));
    assert_eq!(report.truncated_journal_bytes, 9);
    assert_eq!(report.truncated_page_bytes, 123);
    assert_eq!(report.manifest_action, "needs re-pin");
    assert_eq!(report.root_generation, Some(2));
    let rendered = report.render();
    assert!(
        rendered.starts_with("recovery report: pending recovery"),
        "{rendered}"
    );
    assert!(
        rendered.contains("replayed=1, journal_truncated=9 bytes, page_truncated=123 bytes"),
        "{rendered}"
    );
    assert!(rendered.contains("replay: seq=2"), "{rendered}");
    let truncate_line = format!("truncate: journal 9 byte(s) at offset {journal_end}");
    assert!(rendered.contains(truncate_line.as_str()), "{rendered}");
    assert!(
        rendered.contains("truncate: page file 123 byte(s)"),
        "{rendered}"
    );
    assert!(rendered.contains("manifest: needs re-pin"), "{rendered}");
    assert_eq!(before, directory_snapshot(&temp.0));

    let output = cli()
        .arg(&path)
        .arg("--recovery-report")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        rendered
    );
    assert_eq!(before, directory_snapshot(&temp.0));

    let mut db = Database::open(&path).unwrap();
    assert!(db.verify_storage().unwrap().is_ok());
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    let live = db.recovery_report().unwrap();
    assert!(live.is_ok(), "{}", live.render());
    assert_eq!(live.truncated_journal_bytes, 0);
    assert_eq!(live.truncated_page_bytes, 0);
    assert_eq!(live.manifest_action, "up to date");
    assert_eq!(live.live_generation, Some(2));
    assert!(live.live_page.is_some());
    assert!(live.live_lsn.is_some());
    assert!(!live.live_poisoned);
    assert!(live.render().starts_with("recovery report: clean"));
    assert!(
        live.render().contains("  live: generation=2"),
        "{}",
        live.render()
    );
    drop(db);
    let after = Database::recovery_report_file(&path).unwrap();
    assert!(after.is_ok(), "{}", after.render());
    assert_eq!(after.truncated_journal_bytes, 0);
    assert_eq!(after.truncated_page_bytes, 0);
    assert_eq!(after.manifest_action, "up to date");
}

#[test]
fn open_handle_report_names_poisoned_live_state() {
    use rusql::storage::wal::WalBarrier;
    let temp = Temp::new("poison");
    let path = temp.path();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    db.set_storage_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::AfterSync {
            Err(std::io::Error::other("interrupted after sync"))
        } else {
            Ok(())
        }
    })))
    .unwrap();
    assert!(db.execute_sql("INSERT INTO t VALUES (2)").is_err());
    let report = db.recovery_report().unwrap();
    assert!(report.live_poisoned);
    assert!(report
        .violations
        .iter()
        .any(|violation| violation.invariant == "owner.poisoned"));
    let rendered = report.render();
    assert!(rendered.contains("poisoned=true"), "{rendered}");
    assert!(rendered.contains("violation [owner.poisoned]"), "{rendered}");
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    let reopened = db.recovery_report().unwrap();
    assert!(reopened.is_ok(), "{}", reopened.render());
    assert!(!reopened.live_poisoned);
}

#[test]
fn missing_and_malformed_files_render_without_panicking_or_creating_files() {
    let temp = Temp::new("malformed");
    let missing = temp.path();
    let report = Database::recovery_report_file(&missing).unwrap();
    assert!(!report.is_ok());
    let rendered = report.render();
    assert!(rendered.starts_with("recovery report: 2 violation(s)"), "{rendered}");
    assert!(rendered.contains("violation [wal.missing]"), "{rendered}");
    assert!(rendered.contains("violation [pages.missing]"), "{rendered}");
    assert!(!missing.exists());

    fs::write(&missing, b"RUSQLW2\0short").unwrap();
    fs::write(sidecar(&missing, ".pages"), b"junk").unwrap();
    fs::write(sidecar(&missing, ".checkpoint"), b"tiny").unwrap();
    fs::write(sidecar(&missing, ".pages.root"), b"junk").unwrap();
    let report = Database::recovery_report_file(&missing).unwrap();
    assert!(!report.is_ok());
    let rendered = report.render();
    assert!(rendered.contains("violation [wal.header]"), "{rendered}");
    assert!(rendered.contains("violation [pages.header]"), "{rendered}");
    assert!(
        rendered.contains("violation [checkpoint.header]"),
        "{rendered}"
    );
    assert_eq!(report.manifest_action, "needs re-pin");

    // Random bytes in every file still produce a report and never panic.
    let random = Temp::new("random");
    let random_path = random.path();
    let bytes: Vec<u8> = (0..4096).map(|i| (i * 37 % 251) as u8).collect();
    fs::write(&random_path, &bytes).unwrap();
    for suffix in [".pages", ".checkpoint", ".pages.root"] {
        fs::write(sidecar(&random_path, suffix), &bytes[..1536]).unwrap();
    }
    let report = Database::recovery_report_file(&random_path).unwrap();
    assert!(!report.is_ok());
    assert!(report.render().contains("recovery report:"));

    // Corrupt manifest over an otherwise valid family is named.
    let manifest = Temp::new("manifest");
    let manifest_path = manifest.path();
    {
        let mut db = Database::open(&manifest_path).unwrap();
        db.execute_atomic("CREATE TABLE t(id INTEGER)").unwrap();
        db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    }
    fs::write(sidecar(&manifest_path, ".pages.root"), b"bad").unwrap();
    let report = Database::recovery_report_file(&manifest_path).unwrap();
    assert!(report
        .violations
        .iter()
        .any(|violation| violation.invariant == "manifest.header"));
    assert_eq!(report.manifest_action, "needs re-pin");
}

#[test]
fn cli_recovery_report_excludes_other_modes_and_fails_on_missing_files() {
    let temp = Temp::new("cli");
    let path = temp.path();
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic("CREATE TABLE t(id INTEGER)").unwrap();
    }
    for args in [
        vec!["--recovery-report", "--verify-storage"],
        vec!["--recovery-report", "--checkpoint"],
        vec!["--recovery-report", "--atomic"],
        vec!["--recovery-report", "-e", "SELECT 1"],
        vec!["--recovery-report", "-cmd", ".tables"],
    ] {
        let output = cli().arg(&path).args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    let help = cli().arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("--recovery-report"));
    let missing = temp.0.join("absent");
    let output = cli()
        .arg(&missing)
        .arg("--recovery-report")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("violation [wal.missing]"), "{stdout}");
    assert!(stdout.contains("violation [pages.missing]"), "{stdout}");
    assert!(!missing.exists());
}
