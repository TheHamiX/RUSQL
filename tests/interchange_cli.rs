use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql_interchange_cli_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusql-memory"));
        command.arg(self.0.join("data.db")).args(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input).unwrap();
        }
        child.wait_with_output().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn success(output: Output) -> Vec<u8> {
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

#[test]
fn csv_streams_and_dump_restore_files_preserve_exact_data() {
    let scratch = Scratch::new();
    success(scratch.run(
        &[
            "-e",
            "CREATE TABLE t (id INT PRIMARY KEY, b BLOB, note TEXT DEFAULT 'default')",
        ],
        None,
    ));
    assert_eq!(
        success(scratch.run(
            &["--import-csv", "t", "-"],
            Some(b"id,b,note\n1,X'00FF',\"a,\"\"b\nline\"\n2,X'',\\N\n")
        )),
        b"IMPORT 2\n"
    );
    let csv = success(scratch.run(&["--export-csv", "t", "-"], None));
    assert!(csv.starts_with(b"id,b,note\r\n"));
    let dump = scratch.0.join("dump.sql");
    success(scratch.run(&["--dump", dump.to_str().unwrap()], None));
    let expected = success(scratch.run(&["--dump", "-"], None));
    assert_eq!(std::fs::read(&dump).unwrap(), expected);
    success(scratch.run(&["-e", "DROP TABLE t"], None));
    success(scratch.run(&["--restore", dump.to_str().unwrap()], None));
    assert_eq!(success(scratch.run(&["--export-csv", "t", "-"], None)), csv);
    success(scratch.run(&["-e", "DROP TABLE t"], None));
    success(scratch.run(&["--restore", "-"], Some(&expected)));
    assert_eq!(success(scratch.run(&["--dump", "-"], None)), expected);
}

#[test]
fn invalid_import_restore_and_conflicting_modes_leave_database_intact() {
    let scratch = Scratch::new();
    success(scratch.run(
        &[
            "-e",
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)",
        ],
        None,
    ));
    let before = std::fs::read(scratch.0.join("data.db")).unwrap();
    for (args, input) in [
        (vec!["--import-csv", "t", "-"], Some(b"id\n2\n1".as_slice())),
        (
            vec!["--import-csv", "t", "-"],
            Some(b"id\n2\n\xff".as_slice()),
        ),
        (
            vec!["--restore", "-"],
            Some(b"INSERT INTO t VALUES (2); INSERT INTO t VALUES (1)".as_slice()),
        ),
        (vec!["--dump", "-", "-e", "SELECT 1"], None),
        (vec!["--restore"], None),
        (vec!["--export-csv", "t"], None),
    ] {
        let output = scratch.run(&args, input);
        assert!(!output.status.success(), "{output:?}");
        assert!(!output.stderr.is_empty());
        assert_eq!(std::fs::read(scratch.0.join("data.db")).unwrap(), before);
    }
}

#[test]
fn export_refuses_database_and_lock_sidecar_destinations() {
    let scratch = Scratch::new();
    success(scratch.run(
        &["-e", "CREATE TABLE t (n INT); INSERT INTO t VALUES (7)"],
        None,
    ));
    let database = scratch.0.join("data.db");
    let before = std::fs::read(&database).unwrap();
    for destination in [
        database.clone(),
        scratch.0.join("data.db.lock"),
        scratch.0.join("data.db.journal"),
        scratch.0.join("data.db.wal"),
    ] {
        for args in [
            vec!["--dump", destination.to_str().unwrap()],
            vec!["--export-csv", "t", destination.to_str().unwrap()],
        ] {
            let output = scratch.run(&args, None);
            assert!(!output.status.success(), "{output:?}");
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }
    }
    success(scratch.run(&["-e", "SELECT n FROM t"], None));
    let empty = Scratch::new();
    let empty_database = empty.0.join("data.db");
    assert!(!empty
        .run(&["--dump", empty_database.to_str().unwrap()], None)
        .status
        .success());
    assert!(!empty_database.exists());
}

#[test]
fn csv_file_import_export_and_output_failures_preserve_existing_paths() {
    let scratch = Scratch::new();
    success(scratch.run(
        &["-e", "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)"],
        None,
    ));
    let input = scratch.0.join("input.csv");
    let output = scratch.0.join("output.csv");
    std::fs::write(&input, "id,name\n1,\"علی,رضا\"\n2,\\N\n").unwrap();
    success(scratch.run(&["--import-csv", "t", input.to_str().unwrap()], None));
    success(scratch.run(&["--export-csv", "t", output.to_str().unwrap()], None));
    assert_eq!(
        std::fs::read(&output).unwrap(),
        "id,name\r\n1,\"علی,رضا\"\r\n2,\\N\r\n".as_bytes()
    );
    std::fs::write(&output, "keep me").unwrap();
    assert!(!scratch
        .run(&["--export-csv", "missing", output.to_str().unwrap()], None)
        .status
        .success());
    assert_eq!(std::fs::read(&output).unwrap(), b"keep me");
    let directory = scratch.0.join("directory");
    std::fs::create_dir(&directory).unwrap();
    assert!(!scratch
        .run(&["--dump", directory.to_str().unwrap()], None)
        .status
        .success());
    assert!(directory.is_dir());
    assert!(std::fs::read_dir(&scratch.0).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".rusql-export-")));
}

#[cfg(unix)]
#[test]
fn exports_refuse_hardlink_and_symlink_aliases_of_database_and_lock() {
    let scratch = Scratch::new();
    success(scratch.run(&["-e", "CREATE TABLE t (n INT)"], None));
    let before = std::fs::read(scratch.0.join("data.db")).unwrap();
    for (index, target) in [scratch.0.join("data.db"), scratch.0.join("data.db.lock")]
        .into_iter()
        .enumerate()
    {
        let hardlink = scratch.0.join(format!("hardlink{index}"));
        let symlink = scratch.0.join(format!("symlink{index}"));
        std::fs::hard_link(&target, &hardlink).unwrap();
        std::os::unix::fs::symlink(&target, &symlink).unwrap();
        for destination in [&hardlink, &symlink] {
            assert!(!scratch
                .run(&["--dump", destination.to_str().unwrap()], None)
                .status
                .success());
            assert!(!scratch
                .run(&["--export-csv", "t", destination.to_str().unwrap()], None)
                .status
                .success());
            assert_eq!(std::fs::read(scratch.0.join("data.db")).unwrap(), before);
        }
    }
}

#[test]
fn oversized_input_files_and_streams_fail_before_publication() {
    let scratch = Scratch::new();
    success(scratch.run(&["-e", "CREATE TABLE t (note TEXT)"], None));
    let path = scratch.0.join("large.csv");
    let file = std::fs::File::create(&path).unwrap();
    let limit = rusql::Limits::default().max_sql_bytes;
    file.set_len(limit as u64 + 1).unwrap();
    let before = std::fs::read(scratch.0.join("data.db")).unwrap();
    for args in [
        vec!["--import-csv", "t", path.to_str().unwrap()],
        vec!["--restore", path.to_str().unwrap()],
        vec!["--file", path.to_str().unwrap()],
    ] {
        let output = scratch.run(&args, None);
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr).unwrap().contains("limit"));
    }
    let input = vec![b'x'; limit + 1];
    let output = scratch.run(&["--import-csv", "t", "-"], Some(&input));
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr).unwrap().contains("limit"));
    assert_eq!(std::fs::read(scratch.0.join("data.db")).unwrap(), before);
}
