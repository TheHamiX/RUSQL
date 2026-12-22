use std::process::Command;

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rusql-disk"))
}

#[test]
fn help_version_and_argument_validation_are_available() {
    for arg in ["--help", "--version"] {
        assert!(command().arg(arg).output().unwrap().status.success());
    }
    for args in [
        vec!["-e", "SELECT 1"],
        vec!["--unknown"],
        vec!["--cache-pages", "0"],
        vec!["db", "--sort-bytes", "bad"],
        vec!["a", "b"],
        vec!["db", "-e", "SELECT 1", "-f", "x"],
    ] {
        let result = command().args(args).output().unwrap();
        assert!(!result.status.success(), "{result:?}");
    }
}

#[cfg(unix)]
mod persistence {
    use super::*;
    use rusql::{v2::disk::Database, Value};
    use std::{
        io::{Read, Write},
        path::PathBuf,
        process::Stdio,
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rusql-disk-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self) -> PathBuf {
            self.0.join("db")
        }
        fn scratch(&self) -> PathBuf {
            let p = self.0.join("scratch");
            std::fs::create_dir(&p).unwrap();
            p
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn small_queries_need_no_scratch_and_overflow_spills_in_order() {
        let temp = Temp::new();
        let mut db = Database::open(temp.file()).unwrap();
        db.execute_sql("CREATE TABLE t(k INT PRIMARY KEY); INSERT INTO t VALUES(3),(1),(2)")
            .unwrap();
        drop(db);
        let query = |budget: &str, scratch: &std::path::Path| {
            command()
                .arg(temp.file())
                .args(["--sort-bytes", budget, "-e", "SELECT k FROM t ORDER BY k"])
                .env("RUSQL_TEMP_DIR", scratch)
                .output()
                .unwrap()
        };
        let missing = temp.0.join("missing");
        let small = query("4096", &missing);
        assert!(small.status.success(), "{small:?}");
        assert!(String::from_utf8_lossy(&small.stdout).contains("1\n2\n3"));
        assert!(!query("128", &missing).status.success());
        let scratch = temp.scratch();
        let spilled = query("128", &scratch);
        assert!(spilled.status.success(), "{spilled:?}");
        assert_eq!(small.stdout, spilled.stdout);
        assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
    }

    #[test]
    fn stdin_atomic_deferred_foreign_keys_and_checkpoint_reopen() {
        let temp = Temp::new();
        let scratch = temp.scratch();
        let mut child = command()
            .arg(temp.file())
            .args([
                "--atomic",
                "--checkpoint",
                "--cache-pages",
                "2",
                "--sort-bytes",
                "1024",
                "-f",
                "-",
            ])
            .env("RUSQL_TEMP_DIR", &scratch)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id)); INSERT INTO c VALUES(7); INSERT INTO p VALUES(7); WITH d AS (SELECT id FROM c) SELECT id FROM d UNION SELECT 8 ORDER BY id").unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let output = String::from_utf8(result.stdout).unwrap();
        assert!(output.ends_with("id\n7\n8\n(2 rows)\n"), "{output}");
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        let db = Database::open(temp.file()).unwrap();
        assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
        assert_eq!(
            db.query("SELECT id FROM c")
                .unwrap()
                .next()
                .unwrap()
                .unwrap(),
            vec![Value::Integer(7)]
        );
    }

    #[test]
    fn failed_atomic_script_publishes_neither_rows_nor_staged_output() {
        let temp = Temp::new();
        let scratch = temp.scratch();
        let result = command().arg(temp.file()).args(["--atomic", "-e", "CREATE TABLE t(n INT UNIQUE); INSERT INTO t VALUES(1); SELECT * FROM t; INSERT INTO t VALUES(1)"])
            .env("RUSQL_TEMP_DIR", &scratch).output().unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty(), "{result:?}");
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        let db = Database::open(temp.file()).unwrap();
        assert!(db.query("SELECT * FROM t").is_err());
    }

    #[test]
    fn unclosed_transaction_rolls_back_and_atomic_rejects_control() {
        let temp = Temp::new();
        let result = command()
            .arg(temp.file())
            .args(["-e", "BEGIN; CREATE TABLE t(n INT)"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8(result.stderr)
            .unwrap()
            .contains("open transaction"));
        let result = command()
            .arg(temp.file())
            .args(["--atomic", "-e", "CREATE TABLE t(n INT); COMMIT"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        let db = Database::open(temp.file()).unwrap();
        assert!(db.query("SELECT * FROM t").is_err());
    }

    #[test]
    fn script_larger_than_sql_limit_is_processed_one_statement_at_a_time() {
        let temp = Temp::new();
        let script = temp.0.join("large.sql");
        let mut file = std::fs::File::create(&script).unwrap();
        let comment = format!("/*{}*/;\n", "x".repeat(1024));
        for _ in 0..17_000 {
            file.write_all(comment.as_bytes()).unwrap();
        }
        file.write_all(b"SELECT 'literal;value' AS text").unwrap();
        drop(file);
        assert!(std::fs::metadata(&script).unwrap().len() > 16 * 1024 * 1024);
        let result = command()
            .arg(temp.file())
            .arg("-f")
            .arg(&script)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            "text\nliteral;value\n(1 rows)\n"
        );
    }

    #[test]
    fn row_output_is_consumed_incrementally_from_child_stdout() {
        let temp = Temp::new();
        {
            let mut db = Database::open(temp.file()).unwrap();
            db.execute_sql("CREATE TABLE t(n INT,payload TEXT)")
                .unwrap();
            db.bulk_insert(
                "t",
                &[],
                (0..20_000).map(|n| Ok(vec![Value::Integer(n), Value::Text("x".repeat(512))])),
            )
            .unwrap();
        }
        let mut child = command()
            .arg(temp.file())
            .args([
                "--cache-pages",
                "2",
                "--sort-bytes",
                "65536",
                "-e",
                "SELECT n,payload FROM t",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut block = [0u8; 8192];
        let mut bytes = 0usize;
        let mut lines = 0usize;
        loop {
            let n = stdout.read(&mut block).unwrap();
            if n == 0 {
                break;
            }
            bytes += n;
            lines += block[..n].iter().filter(|b| **b == b'\n').count();
        }
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(lines, 20_002);
        assert!(bytes > 9 * 1024 * 1024);
    }

    #[test]
    fn file_exports_publish_atomically_and_preserve_existing_destinations() {
        let temp = Temp::new();
        let database = temp.file();
        {
            let mut db = Database::open(&database).unwrap();
            db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
                .unwrap();
        }
        let dump = temp.0.join("dump.sql");
        let csv = temp.0.join("out.csv");
        let cases = [
            (
                vec!["--dump".to_string(), dump.to_str().unwrap().to_string()],
                dump,
            ),
            (
                vec![
                    "--export-csv".to_string(),
                    "t".to_string(),
                    csv.to_str().unwrap().to_string(),
                ],
                csv,
            ),
        ];
        for (args, destination) in cases {
            let result = command().arg(&database).args(&args).output().unwrap();
            assert!(result.status.success(), "{result:?}");
            no_temporary_exports(&temp.0);
            let before = std::fs::read(&destination).unwrap();
            assert!(!before.is_empty());
            let result = command().arg(&database).args(&args).output().unwrap();
            assert!(!result.status.success(), "{result:?}");
            assert_eq!(std::fs::read(&destination).unwrap(), before);
            no_temporary_exports(&temp.0);
        }
    }

    fn no_temporary_exports(dir: &std::path::Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().ends_with(".new"),
                "left temporary export {name:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn primary_cli_defaults_to_authoritative_pages() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "rusql-primary-disk-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&path).unwrap();
    let db = path.join("db");
    let result = Command::new(env!("CARGO_BIN_EXE_rusql"))
        .arg(&db)
        .args([
            "--atomic",
            "--checkpoint",
            "-e",
            "CREATE TABLE t(n INT); INSERT INTO t VALUES(7); SELECT n FROM t",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(db.with_extension("pages").exists());
    let disk = rusql::v2::disk::Database::open(&db).unwrap();
    assert_eq!(disk.snapshot().unwrap().resident_row_count(), 0);
    assert_eq!(
        disk.query("SELECT n FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![rusql::Value::Integer(7)]
    );
    drop(disk);
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(unix)]
#[test]
fn disk_cli_streamed_migration_and_export_roundtrip() {
    let dir = std::env::temp_dir().join(format!("rusql-disk-cli-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("legacy");
    {
        let mut old = rusql::db::Database::open(&source).unwrap();
        old.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(9)")
            .unwrap();
    }
    let result = command()
        .arg(dir.join("new"))
        .arg("--import")
        .arg(&source)
        .args(["-e", "SELECT n FROM t"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        "n\n9\n(1 rows)\n"
    );
    let result = command()
        .arg(dir.join("new"))
        .arg("--export")
        .arg(dir.join("export"))
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let db = rusql::DiskDatabase::import(dir.join("export"), dir.join("round")).unwrap();
    assert_eq!(
        db.query("SELECT n FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![rusql::Value::Integer(9)]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn primary_cli_streams_csv_and_sql_restore_with_late_error_rollback() {
    let dir =
        std::env::temp_dir().join(format!("rusql-primary-interchange-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let original = dir.join("original");
    let restored = dir.join("restored");
    let csv = dir.join("values.csv");
    let dump = dir.join("dump.sql");
    let run = |db: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rusql"))
            .arg(db)
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&original, &["-e", "CREATE TABLE t(id INT PRIMARY KEY,v TEXT,b BLOB); INSERT INTO t VALUES(1,'a,b',X'00FF'),(2,NULL,X'')"]);
    assert!(output.status.success(), "{output:?}");
    let output = run(&original, &["--export-csv", "t", csv.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let csv_bytes = std::fs::read(&csv).unwrap();
    assert!(csv_bytes.windows(4).any(|bytes| bytes == b"\\N,X"));
    let output = run(&original, &["--dump", dump.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    let output = run(&restored, &["--restore", dump.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    let query = "SELECT id,v,b FROM t ORDER BY id";
    assert_eq!(
        run(&original, &["-e", query]).stdout,
        run(&restored, &["-e", query]).stdout
    );
    let output = run(&restored, &["-e", "DELETE FROM t"]);
    assert!(output.status.success(), "{output:?}");
    let output = run(&restored, &["--import-csv", "t", csv.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"COPY 2\n");
    assert_eq!(
        run(&original, &["-e", query]).stdout,
        run(&restored, &["-e", query]).stdout
    );
    let output = run(&original, &["--dump", dump.to_str().unwrap()]);
    assert!(!output.status.success());
    let bad = dir.join("bad.sql");
    std::fs::write(
        &bad,
        "CREATE TABLE broken(n INT UNIQUE); INSERT INTO broken VALUES(1),(1)",
    )
    .unwrap();
    let output = run(&dir.join("failed"), &["--restore", bad.to_str().unwrap()]);
    assert!(!output.status.success());
    let db = rusql::DiskDatabase::open(dir.join("failed")).unwrap();
    assert!(db.query("SELECT * FROM broken").is_err());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
