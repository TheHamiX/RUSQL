use rusql::agent::{Policy, Session};
use rusql::Database;
use std::fs;
use std::io::BufReader;
use std::path::PathBuf;

struct TestDb(PathBuf);
impl TestDb {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rusql-agent-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let test = Self(dir);
        let mut db = Database::open(test.path()).unwrap();
        db.execute_atomic("CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO items VALUES(1,'one'),(2,'two'); CREATE TABLE extra(n INT); INSERT INTO extra VALUES(5)").unwrap();
        test
    }
    fn path(&self) -> PathBuf {
        self.0.join("data")
    }
}
impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn immutable_session_binds_values_and_never_runs_scripts() {
    let db = TestDb::new("read");
    let mut s = Session::open(db.path(), Policy::default()).unwrap();
    for request in [
        r#"{"op":"query","sql":"SELECT 1; DELETE FROM items"}"#,
        r#"{"op":"query","sql":"PRAGMA user_version = 42"}"#,
        r#"{"op":"query","sql":"BEGIN"}"#,
        r#"{"op":"query","sql":"SELECT 1","id":42,"id":43}"#,
        r#"{"op":"query","sql":"SELECT 1","params":{"x":1,"x":1}}"#,
    ] {
        assert!(s.handle(request).contains(r#""ok":false"#), "{request}");
    }
    let response =
        s.handle(r#"{"op":"query","sql":"SELECT name FROM items WHERE id = ?","params":[2]}"#);
    assert!(response.contains(r#""rows":[["two"]]"#), "{response}");
    let response =
        s.handle(r#"{"op":"query","sql":"SELECT name FROM items WHERE id = ?","params":[1]}"#);
    assert!(response.contains(r#""rows":[["one"]]"#), "{response}");
}

#[test]
fn frame_limit_utf8_and_eof_do_not_desynchronize_input() {
    let db = TestDb::new("frame");
    let mut s = Session::open(db.path(), Policy::default()).unwrap();
    let mut input = vec![b' '; 256 * 1024 + 1];
    input.extend_from_slice(b"\n\xff\n{\"id\":1,\"op\":\"query\",\"sql\":\"SELECT 7\"}\r\n{\"op\":\"query\",\"sql\":\"SELECT 8\"}");
    let mut bytes = Vec::new();
    s.serve(BufReader::with_capacity(13, input.as_slice()), &mut bytes)
        .unwrap();
    let responses = String::from_utf8(bytes).unwrap();
    let lines = responses.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("limit_exceeded"));
    assert!(lines[1].contains("invalid_json"));
    assert!(lines[2].contains(r#""rows":[[7]]"#));
    assert!(lines[3].contains(r#""rows":[[8]]"#));
}

#[test]
fn restricted_sessions_do_not_share_schema_or_cached_plans() {
    let db = TestDb::new("scope");
    let mut full = Session::open(db.path(), Policy::default()).unwrap();
    let mut scoped = Session::open(
        db.path(),
        Policy {
            tables: vec!["items".into()],
            ..Policy::default()
        },
    )
    .unwrap();
    for request in [
        r#"{"op":"query","sql":"SELECT n FROM extra"}"#,
        r#"{"op":"query","sql":"SELECT n FROM main.extra"}"#,
        r#"{"op":"query","sql":"WITH q AS (SELECT n FROM extra) SELECT * FROM q"}"#,
        r#"{"op":"query","sql":"SELECT name FROM items WHERE EXISTS (SELECT n FROM extra)"}"#,
    ] {
        let yes = full.handle(request);
        let no = scoped.handle(request);
        assert!(yes.contains(r#""ok":true"#), "{yes}");
        assert!(no.contains(r#""ok":false"#), "{no}");
    }
}
