use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rusql-memory"))
}

fn stdin_sql(sql: &str) -> Output {
    let mut child = command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql_cli_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn execute_option_runs_sql_without_interactive_output() {
    let output = command()
        .args(["-e", "SELECT 'hello' AS message"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("message"));
    assert!(stdout.contains("hello"));
    assert!(stdout.contains("(1 row)"));
    assert!(!stdout.contains("rusql>"));
    assert!(!stdout.contains("Type \\help"));
}

#[test]
fn piped_sql_keeps_quoted_semicolons_comments_and_eof_statement() {
    let output = stdin_sql(
        "CREATE TABLE t (v TEXT);\nINSERT INTO t VALUES ('first;''quoted'), ('second'); -- ;\n/* ; */ SELECT v FROM t ORDER BY v",
    );
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("first;'quoted"));
    assert!(stdout.contains("second"));
    assert!(stdout.contains("(2 rows)"));
    assert!(!stdout.contains("rusql>"));
}

#[test]
fn file_option_and_positional_database_path_persist_results() {
    let scratch = Scratch::new();
    let sql_path = scratch.0.join("input.sql");
    let db_path = scratch.0.join("data.db");
    std::fs::write(
        &sql_path,
        "CREATE TABLE t (id INT); INSERT INTO t VALUES (7);",
    )
    .unwrap();
    let output = command()
        .arg(&db_path)
        .arg("--file")
        .arg(&sql_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let output = command()
        .args(["--execute", "SELECT id FROM t"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8(output.stdout).unwrap().contains("7"));
}

#[test]
fn malformed_or_incomplete_scripts_return_failure() {
    for sql in [
        "SELECT 'unfinished",
        "SELECT 1; /* unfinished",
        "SELECT 1 SELECT 2",
    ] {
        let output = stdin_sql(sql);
        assert!(!output.status.success(), "accepted {sql}");
        assert!(!output.stderr.is_empty());
    }
    let output = command()
        .args(["--execute", "SELECT 1 / 0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("division by zero"));
}

#[test]
fn invalid_arguments_and_unreadable_files_return_failure() {
    for args in [
        vec!["--execute"],
        vec!["--unknown"],
        vec!["--execute", "SELECT 1", "--file", "x.sql"],
        vec!["one.db", "two.db"],
        vec!["--file", "/path/that/does/not/exist/rusql.sql"],
    ] {
        let output = command().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn help_and_version_exit_successfully() {
    let output = command().arg("--help").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("--execute"));
    let output = command().arg("--version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("rusql {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn scripts_report_uncommitted_transactions_instead_of_silent_success() {
    let output = command()
        .args([
            "--execute",
            "BEGIN; CREATE TABLE t (v INT); INSERT INTO t VALUES (1)",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("open transaction"));
}

#[test]
fn adversarial_expression_depth_is_an_error_not_a_process_abort() {
    for expr in [
        format!("{}1{}", "(".repeat(2000), ")".repeat(2000)),
        vec!["1"; 3000].join("+"),
    ] {
        let output = command()
            .arg("-e")
            .arg(format!("SELECT {expr}"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8(output.stderr).unwrap().contains("limit"));
    }
}
