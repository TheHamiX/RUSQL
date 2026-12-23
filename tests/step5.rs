use rusql::v2::disk::Database;
use rusql::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusql-step5-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sqlite")
        .join(name)
}

/// Migration locks its source, so each test imports a private copy.
fn source(name: &str, dir: &Path) -> PathBuf {
    let target = dir.join(name);
    std::fs::copy(fixture(name), &target).unwrap();
    target
}

fn disk_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .map(|row| row.unwrap())
        .collect()
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn r(n: f64) -> Value {
    Value::Real(n)
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn b(flag: bool) -> Value {
    Value::Boolean(flag)
}

fn blob(bytes: &[u8]) -> Value {
    Value::Blob(bytes.to_vec())
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rusql"))
}

fn run_cli(args: &[&str], stdin: Option<&str>) -> std::process::Output {
    let mut command = cli();
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

#[test]
fn sqlite_basic_import_reads_schema_rows_indexes_views_and_triggers() {
    let dir = temp_dir("basic");
    let dest = dir.join("app.disk");
    let mut db = Database::import(source("basic.sqlite", &dir), &dest).unwrap();
    assert_eq!(
        disk_rows(
            &db,
            "SELECT id, name, score, active, data FROM users ORDER BY id"
        ),
        vec![
            vec![i(1), t("Ada"), r(100.5), b(true), blob(&[0x00, 0xff, 0x10])],
            vec![i(2), t("Bob"), Value::Null, b(false), Value::Null],
            vec![i(3), t("مهسا"), r(-0.0), b(true), blob(&[])],
            vec![i(4), t("Cara"), r(6.0), b(true), blob(&[0x7f])],
        ]
    );
    assert_eq!(
        disk_rows(
            &db,
            "SELECT id, user_id, body, created FROM notes ORDER BY id"
        ),
        vec![
            vec![i(1), i(1), t("first"), t("2026-01-01")],
            vec![i(2), i(2), t("second"), Value::Null],
            vec![i(3), i(4), t("third"), t("2026-01-03")],
        ]
    );
    // The internal sqlite_sequence table is not imported.
    assert!(db.query("SELECT * FROM sqlite_sequence").is_err());
    // Explicit view.
    assert_eq!(
        disk_rows(&db, "SELECT name, body FROM user_notes ORDER BY body"),
        vec![
            vec![t("Ada"), t("first")],
            vec![t("Bob"), t("second")],
            vec![t("Cara"), t("third")],
        ]
    );
    // Explicit indexes were rebuilt from sqlite_schema.
    let indexes: Vec<String> = disk_rows(&db, "PRAGMA index_list(users)")
        .into_iter()
        .filter_map(|row| match row.get(1) {
            Some(Value::Text(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert!(
        indexes.iter().any(|name| name == "idx_users_name"),
        "{indexes:?}"
    );
    assert!(disk_rows(&db, "SELECT id FROM users WHERE name = 'Ada'")
        .iter()
        .any(|row| row == &vec![i(1)]));
    // Imported triggers fire on later statements.
    db.execute_sql("INSERT INTO notes VALUES (10, 1, 'later', NULL)")
        .unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT score FROM users WHERE id = 1"),
        vec![vec![r(101.5)]]
    );
    // AUTOINCREMENT continues after the imported maximum.
    let result = db
        .execute_sql("INSERT INTO users(name) VALUES ('Zoe')")
        .unwrap()
        .pop()
        .unwrap();
    let rusql::QueryResult::Command { affected, .. } = result else {
        panic!("expected command");
    };
    assert_eq!(affected, 1);
    assert_eq!(
        disk_rows(&db, "SELECT id, name FROM users WHERE name = 'Zoe'"),
        vec![vec![i(5), t("Zoe")]]
    );
    assert_eq!(db.last_insert_rowid(), 5);

    // Reopen to confirm the migration was durably committed.
    drop(db);
    let db = Database::open(&dest).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT COUNT(*) FROM users"),
        vec![vec![i(5)]]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sqlite_overflow_interior_pages_and_declared_types_import() {
    let dir = temp_dir("overflow");
    let dest = dir.join("app.disk");
    let db = Database::import(source("overflow.sqlite", &dir), &dest).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT COUNT(*), MIN(id), MAX(id) FROM big"),
        vec![vec![i(215), i(1), i(250)]]
    );
    // Row 11 has a long UTF-8 label stored through overflow pages.
    let long = disk_rows(&db, "SELECT label FROM big WHERE id = 11")
        .remove(0)
        .remove(0);
    let Value::Text(long) = long else {
        panic!("expected text");
    };
    assert!(long.starts_with("متن طولانی abcde"));
    assert!(long.ends_with(" end 11"));
    assert_eq!(long.len(), "متن طولانی ".len() + 2000 + " end 11".len());
    // Row 13 has a 1500-byte blob in an overflow chain.
    let stored = disk_rows(&db, "SELECT payload FROM big WHERE id = 13")
        .remove(0)
        .remove(0);
    let expected: Vec<u8> = (0..1500usize).map(|j| ((13 + j) % 256) as u8).collect();
    assert_eq!(stored, blob(&expected));
    assert_eq!(
        disk_rows(&db, "SELECT label FROM big WHERE id = 3"),
        vec![vec![t("row-3-quote's \"double\"\nline")]]
    );
    assert_eq!(
        disk_rows(&db, "SELECT MIN(n), MAX(n) FROM big"),
        vec![vec![i(i64::MIN), i(i64::MAX)]]
    );
    assert_eq!(
        disk_rows(&db, "SELECT id, x, y, z, w, q FROM nums ORDER BY id"),
        vec![
            vec![i(1), r(12.5), t("hello"), b(true), i(7), r(2.25)],
            vec![i(2), r(3.0), t("42"), b(false), i(-8), r(1e-5)],
            vec![
                i(3),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null
            ],
        ]
    );
    assert_eq!(
        disk_rows(&db, "SELECT a, b, c FROM pairs ORDER BY a, b"),
        vec![
            vec![i(1), t("a"), t("x")],
            vec![i(1), t("b"), t("y")],
            vec![i(2), t("a"), Value::Null],
            vec![i(2), t("b"), t("")],
        ]
    );
    assert_eq!(
        disk_rows(&db, "SELECT a, b FROM pairs WHERE c = 'x'"),
        vec![vec![i(1), t("a")]]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sqlite_utf16_empty_wal_and_unsupported_files() {
    let dir = temp_dir("encodings");
    for name in ["utf16le.sqlite", "utf16be.sqlite"] {
        let dest = dir.join(name.replace('.', "-"));
        let db = Database::import(source(name, &dir), &dest).unwrap();
        assert_eq!(
            disk_rows(&db, "SELECT id, txt FROM t ORDER BY id"),
            vec![
                vec![i(1), t("سلام")],
                vec![i(2), t("你好")],
                vec![i(3), t("emoji 😀")],
                vec![i(4), t("ascii")],
                vec![i(5), t("")],
            ],
            "{name}"
        );
    }

    // An empty SQLite database imports as an empty writable database.
    let dest = dir.join("empty.disk");
    let mut db = Database::import(source("empty.sqlite", &dir), &dest).unwrap();
    assert!(disk_rows(&db, "PRAGMA table_list").is_empty());
    db.execute_sql("CREATE TABLE fresh(x INT); INSERT INTO fresh VALUES (1)")
        .unwrap();
    assert_eq!(disk_rows(&db, "SELECT x FROM fresh"), vec![vec![i(1)]]);
    drop(db);

    // A cleanly closed WAL-mode database has no pending WAL sidecar.
    let dest = dir.join("wal.disk");
    let db = Database::import(source("wal.sqlite", &dir), &dest).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM w"),
        vec![vec![i(1), t("wal")]]
    );
    drop(db);

    // A pending -wal sidecar is refused instead of reading stale pages.
    let stale = dir.join("stale.sqlite");
    std::fs::copy(fixture("wal.sqlite"), &stale).unwrap();
    std::fs::write(dir.join("stale.sqlite-wal"), b"pending").unwrap();
    fn import_error(source: &Path, dest: PathBuf) -> String {
        match Database::import(source, dest) {
            Ok(_) => panic!("import unexpectedly succeeded"),
            Err(error) => error.message,
        }
    }
    let message = import_error(&stale, dir.join("stale.disk"));
    assert!(message.contains("sidecar"), "{message}");

    // WITHOUT ROWID source records become writable, constrained rows.
    let wr = source("without_rowid.sqlite", &dir);
    let bytes = std::fs::read(&wr).unwrap();
    let dest = dir.join("wr.disk");
    let mut db = Database::import(&wr, &dest).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT k,v FROM kv"),
        vec![vec![t("a"), t("b")]]
    );
    assert!(db.execute_sql("INSERT INTO kv VALUES('a','c')").is_err());
    db.execute_sql("INSERT INTO kv VALUES('c','d')").unwrap();
    drop(db);
    let db = Database::open(&dest).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT k,v FROM kv ORDER BY k"),
        vec![vec![t("a"), t("b")], vec![t("c"), t("d")]]
    );
    drop(db);
    assert_eq!(std::fs::read(&wr).unwrap(), bytes);
    // A schema marked WITHOUT ROWID cannot point to a rowid leaf.
    let page_size = u16::from_be_bytes([bytes[16], bytes[17]]) as usize;
    let mut bad = bytes;
    assert_eq!(bad[page_size], 0x0a);
    bad[page_size] = 0x0d;
    std::fs::write(&wr, &bad).unwrap();
    let message = import_error(&wr, dir.join("forged-wr.disk"));
    assert!(message.contains("b-tree"), "{message}");

    // A truncated or forged header fails cleanly.
    let junk = dir.join("junk.sqlite");
    std::fs::write(&junk, b"SQLite format 3\0short").unwrap();
    let message = import_error(&junk, dir.join("junk.disk"));
    assert!(message.contains("truncated"), "{message}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sqlite_api_execute_batch_changes_and_last_insert_rowid() {
    let dir = temp_dir("api");
    let mut db = Database::open(dir.join("app.disk")).unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);
         INSERT INTO t(name) VALUES ('a'), ('b');",
    )
    .unwrap();
    assert_eq!(db.changes(), 2);
    assert_eq!(db.last_insert_rowid(), 2);
    db.execute_batch("UPDATE t SET name = 'x' WHERE id = 1")
        .unwrap();
    assert_eq!(db.changes(), 1);
    assert_eq!(db.last_insert_rowid(), 2);
    db.execute_batch("INSERT INTO t(name) VALUES ('c')")
        .unwrap();
    assert_eq!(db.changes(), 1);
    assert_eq!(db.last_insert_rowid(), 3);
    // A later error stops the batch; earlier statements stay committed.
    let error = db
        .execute_batch(
            "INSERT INTO t(name) VALUES ('d');
             INSERT INTO t(no_such_column) VALUES (1);",
        )
        .unwrap_err();
    assert!(
        error.message.contains("no_such_column"),
        "{}",
        error.message
    );
    assert_eq!(db.changes(), 1);
    db.execute_batch("DELETE FROM t WHERE id >= 3").unwrap();
    assert_eq!(db.changes(), 2);
    assert_eq!(
        disk_rows(&db, "SELECT id, name FROM t ORDER BY id"),
        vec![vec![i(1), t("x")], vec![i(2), t("b")]]
    );
    // Transaction control inside a batch behaves like SQLite scripts.
    db.execute_batch("BEGIN; INSERT INTO t(name) VALUES ('rolled'); ROLLBACK;")
        .unwrap();
    assert_eq!(disk_rows(&db, "SELECT COUNT(*) FROM t"), vec![vec![i(2)]]);
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cli_imports_sqlite_and_runs_dot_commands() {
    let dir = temp_dir("cli");
    let dest = dir.join("app.disk");
    let fixture = source("basic.sqlite", &dir);
    let output = run_cli(
        &[
            dest.to_str().unwrap(),
            "--import",
            fixture.to_str().unwrap(),
        ],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    let output = run_cli(
        &[dest.to_str().unwrap(), "-e", "SELECT COUNT(*) FROM users"],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("4"), "{stdout}");

    // Dot commands: output modes, schema listing, indexes and tables.
    let output = run_cli(
        &[
            dest.to_str().unwrap(),
            "-e",
            ".headers off\n.mode csv\nSELECT id, name FROM users ORDER BY id LIMIT 2;\n.tables\n.indexes users\n.schema",
        ],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("1,Ada\n2,Bob\n"), "{stdout}");
    assert!(stdout.contains("notes user_notes users"), "{stdout}");
    assert!(stdout.contains("idx_users_name"), "{stdout}");
    assert!(stdout.contains("CREATE TABLE"), "{stdout}");
    assert!(stdout.contains("CREATE TRIGGER"), "{stdout}");

    // Flags configure the initial format and -cmd runs before input.
    let output = run_cli(
        &[
            dest.to_str().unwrap(),
            "-csv",
            "-header",
            "-cmd",
            "CREATE TABLE later(id INT); INSERT INTO later VALUES (7);",
            "-e",
            "SELECT id FROM later;",
        ],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("id\n7\n"), "{stdout}");

    // Separator, nullvalue, footer and insert mode from a piped script.
    let script = ".headers on
.footer off
.separator \" | \"
.nullvalue <null>
SELECT id, created FROM notes ORDER BY id;
.mode insert notes
SELECT * FROM notes WHERE id = 2;
.mode list
.separator \\t
.headers on
.footer on
.databases
";
    let output = run_cli(&[dest.to_str().unwrap(), "-f", "-"], Some(script));
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("id | created\n1 | 2026-01-01\n2 | <null>\n3 | 2026-01-03\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("INSERT INTO \"notes\" VALUES(2,2,'second',NULL);"),
        "{stdout}"
    );
    assert!(stdout.contains("main: "), "{stdout}");

    // .read, .import and .quit work inside scripts.
    let extra = dir.join("extra.sql");
    std::fs::write(
        &extra,
        "INSERT INTO notes VALUES (20, 1, 'from script', NULL);\n",
    )
    .unwrap();
    let csv = dir.join("notes.csv");
    std::fs::write(&csv, "id,user_id,body,created\n21,1,'from csv',\n").unwrap();
    let script = format!(
        ".read {}\n.import {} notes\nSELECT COUNT(*) FROM notes;\n.quit\nSELECT broken syntax;",
        extra.to_str().unwrap(),
        csv.to_str().unwrap()
    );
    let output = run_cli(&[dest.to_str().unwrap(), "-f", "-"], Some(&script));
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("COPY 1"), "{stdout}");
    assert!(stdout.contains("5"), "{stdout}");

    for script in [
        ".unknown_command\n",
        ".mode box\n",
        ".headers maybe\n",
        ".schema too many\n",
    ] {
        let output = run_cli(&[dest.to_str().unwrap(), "-f", "-"], Some(script));
        assert!(!output.status.success(), "accepted {script}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
