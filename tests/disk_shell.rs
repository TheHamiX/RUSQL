//! Exercise the primary CLI with pipes so interactive behavior is portable
//! and separate from the host terminal settings.
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-shell-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn run(&self, flags: &[&str], input: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rusql"))
            .current_dir(&self.0)
            .arg("test.db")
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }
    fn ok(&self, flags: &[&str], input: &str) -> String {
        let out = self.run(flags, input);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn interactive_prompts_recover_and_do_not_leak_into_results() {
    let temp = Scratch::new();
    let output=temp.run(&["--interactive","-noheader","-cmd",".footer off"],
        "-- a comment\n.mode list\nSELECT\n 'a;''b';\n.invalid\nSELECT unknown;\nSELECT 2; SELECT 3;\n.quit\nSELECT 4;\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("rusql> ")
            && stderr.contains("...> ")
            && stderr.contains("unknown dot command")
            && stderr.contains("unknown"),
        "{stderr}"
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "a;'b\n2\n3\n");
    let out = temp.run(
        &["--batch", "-noheader", "-cmd", ".footer off"],
        "SELECT 19;\nSELECT nope;\nSELECT 27;\n",
    );
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"19\n");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("rusql>"));
    assert_eq!(
        temp.ok(&["-cmd", ".footer off", "-noheader"], "SELECT 21;"),
        "21\n"
    );
}

#[test]
fn interactive_eof_and_atomic_error_do_not_commit_unfinished_work() {
    let temp = Scratch::new();
    temp.ok(&["-e", "CREATE TABLE t(i INT UNIQUE)"], "");
    let out = temp.run(&["-interactive"], "BEGIN; INSERT INTO t VALUES(1);\n");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("rolled back"));
    let out = temp.run(
        &["--interactive", "--atomic"],
        "INSERT INTO t VALUES(1); SELECT 1; INSERT INTO t VALUES(1);\n",
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(
        temp.ok(
            &[
                "-noheader",
                "-cmd",
                ".footer off",
                "-e",
                "SELECT count(*) FROM t"
            ],
            ""
        ),
        "0\n"
    );
}

#[test]
fn scripts_and_restore_keep_trigger_bodies_quoted_text_and_nested_comments_intact() {
    let temp = Scratch::new();
    let script = r#"CREATE TABLE t(i INT);
CREATE TABLE log(v TEXT);
CREATE /* a /*nested*/ block */ TRIGGER tr AFTER INSERT ON t BEGIN
 INSERT INTO log VALUES(CASE WHEN NEW.i > 0 THEN 'yes; END' ELSE 'no' END);
 INSERT INTO log VALUES('a
.quit
b'); -- END
END /* outer END */ ;
-- now a dot command
  .headers off
.footer off
INSERT INTO t VALUES(1);
SELECT v FROM log;
"#;
    let out = temp.ok(&["-f", "-"], script);
    assert!(out.ends_with("yes; END\na\n.quit\nb\n"), "{out}");
    let dump = temp.ok(&["--dump", "-"], "");
    let copy = Scratch::new();
    copy.ok(&["--restore", "-"], &dump);
    let out = copy.ok(
        &[
            "-noheader",
            "-cmd",
            ".footer off",
            "-cmd",
            "INSERT INTO t VALUES(0); SELECT count(*) FROM log; SELECT 5;",
            "-e",
            "SELECT 6",
        ],
        "",
    );
    assert_eq!(out, "INSERT 1\n4\n5\n6\n");
}

#[test]
fn schema_and_dump_filter_owners_with_like_patterns_and_restore_selected_rows() {
    let temp = Scratch::new();
    temp.ok(&["-e",r#"CREATE TABLE "Team A"(i INT, name TEXT); CREATE INDEX names ON "Team A"(name);
        CREATE TABLE other(k INT); CREATE VIEW display AS SELECT name FROM "Team A";
        INSERT INTO "Team A" VALUES(1,'a;1'), (2,'O''Brien'); INSERT INTO other VALUES(45);
        CREATE TRIGGER named AFTER INSERT ON "Team A" BEGIN UPDATE "Team A" SET name='triggered' WHERE i=NEW.i; END;"#],"");
    let schema = temp.ok(&[], ".schema 'te_m %'\n");
    for name in ["team a", "names", "named"] {
        assert!(schema.contains(name), "{schema}");
    }
    for name in ["other", "display", "INSERT INTO"] {
        assert!(!schema.contains(name), "{schema}");
    }
    assert!(temp.ok(&[], ".schema DiSp%\n").contains("CREATE VIEW"));
    assert_eq!(temp.ok(&[], ".dump absent\n.schema absent\n"), "");
    let dump = temp.ok(&[], ".dump 'Team A'\n");
    assert!(
        dump.contains("O''Brien") && !dump.contains("other"),
        "{dump}"
    );
    let copy = Scratch::new();
    copy.ok(&["--restore", "-"], &dump);
    let out = copy.ok(
        &[
            "-noheader",
            "-cmd",
            ".footer off",
            "-e",
            r#"SELECT name FROM "Team A" ORDER BY i"#,
        ],
        "",
    );
    assert_eq!(out, "a;1\nO'Brien\n");
    assert_eq!(temp.ok(&[], ".tables 'team _'\n"), "team a\n");
    assert!(temp.ok(&[], ".indexes 'Team A'\n").contains("names"));
    assert!(!temp.run(&[], ".schema 'unclosed\n").status.success());
}

#[test]
fn nested_reads_enforce_depth_and_restore_it_after_errors() {
    let temp = Scratch::new();
    for level in 0..9 {
        std::fs::write(
            temp.0.join(format!("{level}.sql")),
            if level == 8 {
                "SELECT 41;".to_owned()
            } else {
                format!(".read {}.sql\n", level + 1)
            },
        )
        .unwrap();
    }
    let out = temp.run(&[], ".read 0.sql\n");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("depth"));
    let out = temp.ok(
        &["--interactive", "-noheader", "-cmd", ".footer off"],
        ".read 0.sql\n.read 1.sql\n.quit\n",
    );
    assert_eq!(out, "41\n");
}

#[test]
fn consecutive_triggers_from_older_dumps_accept_end_on_its_own_line() {
    let temp = Scratch::new();
    let legacy="CREATE TABLE t(i INT);\nCREATE TABLE log(i INT);\nCREATE TRIGGER first AFTER INSERT ON t BEGIN INSERT INTO log VALUES(1); END\nCREATE TRIGGER second AFTER INSERT ON t BEGIN INSERT INTO log VALUES(2); END\n";
    temp.ok(&["--restore", "-"], legacy);
    let sql = temp.ok(&["--dump", "-"], "");
    assert_eq!(sql.matches(" END;\n").count(), 2, "{sql}");
    let copy = Scratch::new();
    copy.ok(&[], &sql);
    let out = copy.ok(
        &["-noheader", "-cmd", ".footer off"],
        "INSERT INTO t VALUES(3); SELECT i FROM log ORDER BY i;",
    );
    assert_eq!(out, "INSERT 1\n1\n2\n");
}
