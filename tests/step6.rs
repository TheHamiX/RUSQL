use rusql::v2::disk::Database;
use rusql::{MemoryDatabase, QueryResult, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusql-step6-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn disk_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .map(|row| row.unwrap())
        .collect()
}

fn disk_error(db: &Database, sql: &str) -> String {
    match db.query(sql) {
        Ok(rows) => panic!("expected an error for {sql}, got {}", rows.count()),
        Err(e) => e.to_string(),
    }
}

fn mem_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    rows
}

fn mem_error(db: &mut MemoryDatabase, sql: &str) -> String {
    match db.execute_sql(sql) {
        Ok(_) => panic!("expected an error for {sql}"),
        Err(e) => e.to_string(),
    }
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
fn bitwise_operators_and_shifts() {
    let sql = "SELECT 5 & 3, 5 | 2, ~5, 1 << 4, -8 >> 64, 8 << -1, 8 >> -1, \
               5.9 & 3, 1 << 63, NULL & 1, ~NULL, 1 + 2 & 3, 2 & 3 = 2, ~-1";
    let expected = vec![vec![
        i(1),
        i(7),
        i(-6),
        i(16),
        i(-1),
        i(4),
        i(16),
        i(1),
        i(i64::MIN),
        Value::Null,
        Value::Null,
        i(3),
        b(true),
        i(0),
    ]];
    let dir = temp_dir("bitwise");
    let db = Database::open(dir.join("app.db")).unwrap();
    assert_eq!(disk_rows(&db, sql), expected);

    let mut mem = MemoryDatabase::new();
    assert_eq!(mem_rows(&mut mem, sql), expected);

    // Bitwise operators are strict about operand types, like the rest of the
    // dialect's arithmetic.
    let message = disk_error(&db, "SELECT 'a' & 1");
    assert!(message.contains("bitwise"), "{message}");
    let message = mem_error(&mut mem, "SELECT ~'a'");
    assert!(message.contains("bitwise"), "{message}");
    assert!(disk_error(&db, "SELECT x'01' | 2").contains("bitwise"));
    assert!(disk_error(&db, "SELECT 1 << 1.5e30").contains("outside the INTEGER range"));
}

#[test]
fn is_operator_and_glob_matching() {
    let dir = temp_dir("isglob");
    let mut db = Database::open(dir.join("app.db")).unwrap();
    let mut mem = MemoryDatabase::new();
    let select = "SELECT 1 IS 1, 1 IS NOT 2, NULL IS NULL, NULL IS 1, 1 IS NOT NULL, \
                  'a' IS 'a', 'a' IS 'b', 1 IS '1'";
    let expected = vec![vec![
        b(true),
        b(true),
        b(true),
        b(false),
        b(true),
        b(true),
        b(false),
        b(false),
    ]];
    assert_eq!(disk_rows(&db, select), expected);
    assert_eq!(mem_rows(&mut mem, select), expected);

    let values = "SELECT 'abc' GLOB 'a*', 'ABC' GLOB 'a*', 'b' GLOB '[a-c]', \
                  'd' GLOB '[^a-c]', 'a]' GLOB 'a]', 'ab' GLOB 'a?', NULL GLOB 'a*', \
                  'abc' NOT GLOB 'b*', 'abc' GLOB '[a-c]*'";
    let expected = vec![vec![
        b(true),
        b(false),
        b(true),
        b(true),
        b(true),
        b(true),
        Value::Null,
        b(true),
        b(true),
    ]];
    assert_eq!(disk_rows(&db, values), expected);
    assert_eq!(mem_rows(&mut mem, values), expected);

    db.execute_batch(
        "CREATE TABLE items(id INT, name TEXT); \
         INSERT INTO items VALUES (1,'apple'),(2,'Apricot'),(3,NULL),(4,'banana');",
    )
    .unwrap();
    mem.execute_sql(
        "CREATE TABLE items(id INT, name TEXT); \
         INSERT INTO items VALUES (1,'apple'),(2,'Apricot'),(3,NULL),(4,'banana')",
    )
    .unwrap();
    let filtered = "SELECT id FROM items WHERE name GLOB 'a*' ORDER BY id";
    let expected = vec![vec![i(1)]];
    assert_eq!(disk_rows(&db, filtered), expected);
    assert_eq!(mem_rows(&mut mem, filtered), expected);
    let not_glob = "SELECT id FROM items WHERE name NOT GLOB 'a*' ORDER BY id";
    let expected = vec![vec![i(2)], vec![i(4)]];
    assert_eq!(disk_rows(&db, not_glob), expected);
    assert_eq!(mem_rows(&mut mem, not_glob), expected);
    let is_match = "SELECT id FROM items WHERE name IS 'banana'";
    assert_eq!(disk_rows(&db, is_match), vec![vec![i(4)]]);
    let is_null = "SELECT id FROM items WHERE name IS NULL";
    assert_eq!(disk_rows(&db, is_null), vec![vec![i(3)]]);
    let message = disk_error(&db, "SELECT x'01' GLOB 'a*'");
    assert!(message.contains("BLOB"), "{message}");
}

#[test]
fn sqlite_scalar_functions() {
    let dir = temp_dir("functions");
    let db = Database::open(dir.join("app.db")).unwrap();
    let mut mem = MemoryDatabase::new();
    let sql = "SELECT min(3,1,2), max(3,1,2), min(1,NULL,2), mod(10,3), mod(10,0), \
               mod(-10,3), sign(-2), sign(0), sign('abc'), sign(NULL), \
               instr('hello','l'), instr('hello','x'), instr('hello',''), \
               instr(x'010203', x'02'), \
               hex(NULL), hex('abc'), hex(255), unhex('4142'), unhex('4g'), \
               quote(NULL), quote(1.5), quote('a''b'), quote(x'01ff'), \
               unicode('A'), unicode(''), char(65,66), \
               iif(1,'y','n'), iif(NULL,'y','n'), if(0,'y','n'), \
               iif(1,'ok',1/0), if(0,1/0,'ok'), likely(1), unlikely(0), likelihood(1,'ignored'), \
               trim('xxhellox','x'), ltrim('xxabc','x'), rtrim('abcxx','x'), \
               ln(1), ln(0), log(100), log(2,8), log2(8), log10(1000), exp(0), \
               concat_ws('-', 'a', NULL, 'b'), concat_ws(NULL,'a','b'), \
               like('a%','abc'), glob('a*','ABC'), glob('a*','abc'), \
               printf('%d|%5d|%-5d|%05d|%+d', 42,42,42,42,42), \
               printf('%s|%5s|%.2s', 'abc','abc','abcdef'), \
               printf('%x|%X|%o|%u', 255,255,8,-1), \
               printf('%.2f|%.0f|%e|%g|%g|%g', 3.14159, 2.5, 12345.678, 0.00001234, 12345.0, 100.0), \
               printf('%q|%Q|%Q|%s|%d', 'a''b', 'a''b', NULL, NULL, '12x'), \
               printf('%c|%%|%*d', 'abc', 5, 42), format('%d-%s',3,'x')";
    let expected = vec![vec![
        i(1),
        i(3),
        Value::Null,
        r(1.0),
        Value::Null,
        r(-1.0),
        i(-1),
        i(0),
        Value::Null,
        Value::Null,
        i(3),
        i(0),
        i(1),
        i(2),
        t(""),
        t("616263"),
        t("323535"),
        blob(b"AB"),
        Value::Null,
        t("NULL"),
        t("1.5"),
        t("'a''b'"),
        t("X'01FF'"),
        i(65),
        Value::Null,
        t("AB"),
        t("y"),
        t("n"),
        t("n"),
        t("ok"),
        t("ok"),
        i(1),
        i(0),
        i(1),
        t("hello"),
        t("abc"),
        t("abc"),
        r(0.0),
        Value::Null,
        r(2.0),
        r(3.0),
        r(3.0),
        r(3.0),
        r(1.0),
        t("a-b"),
        Value::Null,
        b(true),
        b(false),
        b(true),
        t("42|   42|42   |00042|+42"),
        t("abc|  abc|ab"),
        t("ff|FF|10|18446744073709551615"),
        t("3.14|2|1.234568e+04|1.234e-05|12345|100"),
        t("a''b|'a''b'|NULL||12"),
        t("a|%|   42"),
        t("3-x"),
    ]];
    assert_eq!(disk_rows(&db, sql), expected);
    assert_eq!(mem_rows(&mut mem, sql), expected);

    for bad in [
        "SELECT instr('a')",
        "SELECT iif(1,2)",
        "SELECT if(1,2)",
        "SELECT concat_ws('-')",
        "SELECT printf()",
        "SELECT min(DISTINCT 1, 2)",
        "SELECT mod(1)",
        "SELECT unhex('41', 'x', 'y')",
        "SELECT instr('a', x'01')",
        "SELECT printf('%999999d', 1)",
    ] {
        assert!(db.query(bad).is_err(), "expected an error for {bad}");
        assert!(mem.execute_sql(bad).is_err(), "expected an error for {bad}");
    }
}

#[test]
fn scalar_min_max_and_aggregate_min_max_coexist() {
    let dir = temp_dir("minmax");
    let mut db = Database::open(dir.join("app.db")).unwrap();
    db.execute_batch("CREATE TABLE nums(x INT); INSERT INTO nums VALUES (4),(1),(9),(NULL);")
        .unwrap();
    let mut mem = MemoryDatabase::new();
    mem.execute_sql("CREATE TABLE nums(x INT); INSERT INTO nums VALUES (4),(1),(9),(NULL)")
        .unwrap();

    let sql = "SELECT min(x), max(x), count(x) FROM nums";
    assert_eq!(disk_rows(&db, sql), vec![vec![i(1), i(9), i(3)]]);
    assert_eq!(mem_rows(&mut mem, sql), vec![vec![i(1), i(9), i(3)]]);

    let sql = "SELECT x, min(x, 5), max(x, 5) FROM nums ORDER BY x";
    let expected = vec![
        vec![Value::Null, Value::Null, Value::Null],
        vec![i(1), i(1), i(5)],
        vec![i(4), i(4), i(5)],
        vec![i(9), i(5), i(9)],
    ];
    assert_eq!(disk_rows(&db, sql), expected);
    assert_eq!(mem_rows(&mut mem, sql), expected);

    let sql = "SELECT x FROM nums WHERE max(x, 5) = 5 ORDER BY x";
    let expected = vec![vec![i(1)], vec![i(4)]];
    assert_eq!(disk_rows(&db, sql), expected);
    assert_eq!(mem_rows(&mut mem, sql), expected);

    let sql = "SELECT x, min(x, 5), max(x, 5) FROM nums WHERE x IS NOT NULL ORDER BY x";
    let expected = vec![
        vec![i(1), i(1), i(5)],
        vec![i(4), i(4), i(5)],
        vec![i(9), i(5), i(9)],
    ];
    assert_eq!(disk_rows(&db, sql), expected);
    assert_eq!(mem_rows(&mut mem, sql), expected);
}

#[test]
fn check_constraints_with_new_expressions_survive_reopen() {
    let dir = temp_dir("check");
    let path = dir.join("app.db");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE codes(code TEXT CHECK (code GLOB '[A-Z][A-Z]-[0-9][0-9]'), \
             bits INT CHECK ((bits & 3) = bits AND bits IS NOT NULL)); \
             INSERT INTO codes VALUES ('AB-12', 2), ('CD-34', 3);",
        )
        .unwrap();
        assert!(db
            .execute_sql("INSERT INTO codes VALUES ('ab-12', 1)")
            .is_err());
        assert!(db
            .execute_sql("INSERT INTO codes VALUES ('EF-56', 4)")
            .is_err());
        assert!(db
            .execute_sql("INSERT INTO codes VALUES ('EF-56', NULL)")
            .is_err());
    }
    {
        let mut db = Database::open(&path).unwrap();
        assert_eq!(
            disk_rows(&db, "SELECT code, bits FROM codes ORDER BY code"),
            vec![vec![t("AB-12"), i(2)], vec![t("CD-34"), i(3)]]
        );
        assert!(db
            .execute_sql("INSERT INTO codes VALUES ('ZZ-99', 4)")
            .is_err());
        db.execute_sql("INSERT INTO codes VALUES ('ZZ-99', 0)")
            .unwrap();
        let mut schema = Vec::new();
        db.schema_sql(&mut schema).unwrap();
        let schema = String::from_utf8(schema).unwrap();
        assert!(schema.contains("GLOB"), "{schema}");
        assert!(schema.contains("IS NOT NULL"), "{schema}");
        assert!(schema.contains('&'), "{schema}");
    }
}

#[test]
fn new_pragmas_report_schema_metadata() {
    let dir = temp_dir("pragma");
    let mut db = Database::open(dir.join("app.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT DEFAULT 'x', parent INT REFERENCES t(id) ON DELETE CASCADE); \
         CREATE TABLE pair(a INT, b INT, PRIMARY KEY(a, b)); \
         CREATE TABLE child(x INT, y INT, PRIMARY KEY(x), \
             FOREIGN KEY(y, x) REFERENCES pair(a, b) ON UPDATE SET NULL ON DELETE CASCADE); \
         CREATE INDEX child_xy ON child(x, y);",
    )
    .unwrap();

    assert_eq!(
        disk_rows(&db, "PRAGMA table_xinfo(t)"),
        vec![
            vec![i(0), t("id"), t("INTEGER"), i(1), Value::Null, i(1), i(0)],
            vec![i(1), t("name"), t("TEXT"), i(0), t("'x'"), i(0), i(0)],
            vec![
                i(2),
                t("parent"),
                t("INTEGER"),
                i(0),
                Value::Null,
                i(0),
                i(0)
            ],
        ]
    );
    assert_eq!(
        disk_rows(&db, "PRAGMA index_info(child_xy)"),
        vec![vec![i(0), i(0), t("x")], vec![i(1), i(1), t("y")]]
    );
    assert!(disk_rows(&db, "PRAGMA index_info(missing)").is_empty());
    assert_eq!(
        disk_rows(&db, "PRAGMA foreign_key_list(t)"),
        vec![vec![
            i(0),
            i(0),
            t("t"),
            t("parent"),
            t("id"),
            t("NO ACTION"),
            t("CASCADE"),
            t("NONE"),
        ]]
    );
    assert_eq!(
        disk_rows(&db, "PRAGMA foreign_key_list(child)"),
        vec![
            vec![
                i(0),
                i(0),
                t("pair"),
                t("y"),
                t("a"),
                t("SET NULL"),
                t("CASCADE"),
                t("NONE"),
            ],
            vec![
                i(0),
                i(1),
                t("pair"),
                t("x"),
                t("b"),
                t("SET NULL"),
                t("CASCADE"),
                t("NONE"),
            ],
        ]
    );
    assert!(disk_rows(&db, "PRAGMA foreign_key_list(pair)").is_empty());
    assert_eq!(disk_rows(&db, "PRAGMA encoding"), vec![vec![t("UTF-8")]]);
    assert_eq!(disk_rows(&db, "PRAGMA journal_mode"), vec![vec![t("wal")]]);
    assert_eq!(disk_rows(&db, "PRAGMA page_size"), vec![vec![i(4096)]]);
    assert_eq!(
        disk_rows(&db, "PRAGMA collation_list"),
        vec![vec![i(0), t("BINARY")]]
    );
    assert!(disk_error(&db, "PRAGMA table_xinfo").contains("requires a table name"));
    assert!(disk_error(&db, "PRAGMA index_info(1)").contains("requires an index name"));
    assert!(disk_error(&db, "PRAGMA encoding(1)").contains("does not accept an argument"));
    assert!(disk_error(&db, "PRAGMA no_such_pragma").contains("unsupported pragma"));

    let mut mem = MemoryDatabase::new();
    mem.execute_sql(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); CREATE INDEX t_name ON t(name)",
    )
    .unwrap();
    assert_eq!(
        mem_rows(&mut mem, "PRAGMA table_xinfo(t)").len(),
        2,
        "table_xinfo works in the resident engine"
    );
    assert_eq!(
        mem_rows(&mut mem, "PRAGMA index_info(t_name)"),
        vec![vec![i(0), i(1), t("name")]]
    );
}

#[test]
fn cli_column_mode_renders_aligned_table() {
    let dir = temp_dir("cli");
    let path = dir.join("app.db");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_batch("CREATE TABLE people(id INT, name TEXT); INSERT INTO people VALUES (1,'Ada'),(20,'Linus');")
            .unwrap();
    }
    let path_text = path.to_str().unwrap();

    let output = run_cli(
        &[
            path_text,
            "-cmd",
            ".mode column",
            "-e",
            "SELECT id, name FROM people ORDER BY id",
        ],
        None,
    );
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().map(|line| line.trim_end()).collect();
    assert_eq!(lines, vec!["id  name", "--  -----", " 1  Ada", "20  Linus"]);

    let output = run_cli(
        &[
            path_text,
            "-cmd",
            ".mode column",
            "-cmd",
            ".header off",
            "-e",
            "SELECT id, name FROM people ORDER BY id",
        ],
        None,
    );
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().map(|line| line.trim_end()).collect();
    assert_eq!(lines, vec![" 1  Ada", "20  Linus"]);

    let output = run_cli(
        &[path_text],
        Some(".mode column\n.footer on\nSELECT NULL AS a, 3 AS b;\n"),
    );
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().map(|line| line.trim_end()).collect();
    assert_eq!(lines, vec!["a     b", "----  -", "NULL  3", "(1 rows)"]);

    let output = run_cli(&[path_text], Some(".help\n"));
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("list|tabs|csv|column|insert"), "{stdout}");
}
