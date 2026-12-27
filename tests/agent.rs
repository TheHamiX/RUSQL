use rusql::agent::{Policy, Session};
use rusql::Database;
use std::fs;
use std::io::{BufRead, BufReader, Write};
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

#[test]
fn ending_a_transport_discards_its_preview_even_if_the_session_is_reused() {
    let db = TestDb::new("disconnect");
    let mut s = Session::open(
        db.path(),
        Policy {
            access: rusql::agent::Access::Write,
            ..Default::default()
        },
    )
    .unwrap();
    let request =
        r#"{"op":"preview","statements":[{"sql":"INSERT INTO items VALUES(3,'staged')"}]}"#;
    let mut reply = Vec::new();
    s.serve(request.as_bytes(), &mut reply).unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let id = reply
        .split(r#""preview_id":""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let retry = s.handle(&format!(r#"{{"op":"commit","preview_id":"{id}"}}"#));
    assert!(retry.contains("invalid_preview"), "{retry}");
    assert!(s.handle(request).contains("preview_id"));
    drop(s);
    let snapshot = Database::open_read_only(db.path()).unwrap();
    assert_eq!(snapshot.query("SELECT id FROM items").unwrap().count(), 2);
}

#[test]
fn response_limit_aborts_preview_and_scope_cannot_change_over_the_wire() {
    let db = TestDb::new("budget");
    let mut s = Session::open(
        db.path(),
        Policy {
            access: rusql::agent::Access::Write,
            max_result_bytes: 256,
            tables: vec!["items".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let big = r#"{"op":"preview","statements":[{"sql":"INSERT INTO items VALUES(3,'A')"},{"sql":"INSERT INTO items VALUES(4,'B')"},{"sql":"INSERT INTO items VALUES(5,'C')"},{"sql":"INSERT INTO items VALUES(6,'D')"}]}"#;
    let reply = s.handle(big);
    assert!(reply.contains("limit_exceeded"), "{reply}");
    let response = s.handle(
        r#"{"op":"preview","statements":[{"sql":"DELETE FROM extra WHERE n=5","expect_rows":1}]}"#,
    );
    assert!(response.contains("not_allowed"), "{response}");
    let response = s.handle(r#"{"op":"query","sql":"SELECT count(*) FROM items"}"#);
    assert!(response.contains(r#""rows":[[2]]"#), "{response}");
}

fn preview_id(reply: &str) -> &str {
    reply
        .split(r#""preview_id":""#)
        .nth(1)
        .unwrap_or_else(|| panic!("{reply}"))
        .split('"')
        .next()
        .unwrap()
}

#[test]
fn trusted_host_approves_the_exact_preview_once_after_inspecting_scoped_rows() {
    use rusql::Value;
    use std::sync::{Arc, Mutex};
    let db = TestDb::new("review");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::clone(&seen);
    let mut s = Session::open_reviewed(
        db.path(),
        Policy {
            access: rusql::agent::Access::Write,
            write_tables: vec!["items".into()],
            ..Default::default()
        },
        move |review| {
            assert_eq!(review.affected, 1);
            assert_eq!(review.changes.len(), 1);
            let effect = &review.changes[0];
            assert_eq!(
                (effect.kind, effect.table.as_str(), effect.affected),
                ("update", "items", 1)
            );
            assert_eq!(review.commit_seq, review.before.commit_seq());
            assert!(review.expires_at > std::time::Instant::now());
            assert!(review.before.query("SELECT * FROM extra").is_err());
            assert!(review.after.query("SELECT * FROM extra").is_err());
            let q = "SELECT name FROM items WHERE id=1";
            assert_eq!(
                review.before.query(q).unwrap().next().unwrap().unwrap(),
                vec![Value::Text("one".into())]
            );
            let approved = review.after.query(q).unwrap().next().unwrap().unwrap()
                == vec![Value::Text("allow".into())];
            calls.lock().unwrap().push((
                review.preview_id.to_string(),
                review.statements_json.to_string(),
            ));
            approved
        },
    )
    .unwrap();
    let schema = s.handle(r#"{"op":"schema"}"#);
    assert!(schema.contains(r#""approval_required":true"#), "{schema}");
    let propose = r#"{"op":"preview","statements":[{"sql":"UPDATE items SET name=? WHERE id=?","params":["deny",1],"expect_rows":1}]}"#;
    let commit = |id: &str| format!(r#"{{"op":"commit","preview_id":"{id}"}}"#);
    let first = s.handle(propose);
    let id1 = preview_id(&first);
    assert!(s.handle(&commit("wrong")).contains("invalid_preview"));
    let forged = format!(r#"{{"op":"commit","preview_id":"{id1}","approved":true}}"#);
    assert!(s.handle(&forged).contains("invalid_request"));
    assert!(seen.lock().unwrap().is_empty());
    assert!(s.handle(&commit(id1)).contains("approval_denied"));
    assert!(s.handle(&commit(id1)).contains("invalid_preview"));
    let second = s.handle(&propose.replace("deny", "allow"));
    let id2 = preview_id(&second);
    assert!(s.handle(&commit(id1)).contains("invalid_preview"));
    assert!(s.handle(&commit(id2)).contains(r#""affected":1"#));
    assert!(s.handle(&commit(id2)).contains("invalid_preview"));
    let records = seen.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].0, id1);
    assert_eq!(records[1].0, id2);
    assert!(records[0].1.contains(r#""params":["deny",1]"#));
    assert!(records[1].1.contains(r#""params":["allow",1]"#));
    drop(s);
    let snap = Database::open_read_only(db.path()).unwrap();
    assert_eq!(
        snap.query("SELECT name FROM items WHERE id=1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Text("allow".into())]
    );
}

#[test]
fn mcp_commit_obeys_the_same_host_approval_and_discard_does_not_prompt() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let db = TestDb::new("review-mcp");
    for access in [
        rusql::agent::Access::ReadOnly,
        rusql::agent::Access::PreviewOnly,
    ] {
        assert!(Session::open_reviewed(
            db.path(),
            Policy {
                access,
                ..Default::default()
            },
            |_| true
        )
        .is_err());
    }
    let decisions = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&decisions);
    let mut s = Session::open_reviewed(
        db.path(),
        Policy {
            access: rusql::agent::Access::Write,
            ..Default::default()
        },
        move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            false
        },
    )
    .unwrap();
    let proposal =
        r#"{"op":"preview","statements":[{"sql":"DELETE FROM items WHERE id=2","expect_rows":1}]}"#;
    let first = s.handle(proposal);
    let id = preview_id(&first);
    assert!(s
        .handle(&format!(r#"{{"op":"discard","preview_id":"{id}"}}"#))
        .contains("discarded"));
    assert_eq!(decisions.load(Ordering::SeqCst), 0);
    let second = s.handle(proposal);
    let input = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}},"name":"rusql_commit","arguments":{"preview_id":"PREVIEW"}}}
"#.replace("PREVIEW", preview_id(&second));
    let mut out = Vec::new();
    s.serve_mcp(input.as_bytes(), &mut out).unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(
        output.lines().next().unwrap().contains("host approval"),
        "{output}"
    );
    assert!(
        output.lines().nth(1).unwrap().contains("approval_denied"),
        "{output}"
    );
    assert_eq!(decisions.load(Ordering::SeqCst), 1);
    assert!(s
        .handle(r#"{"op":"query","sql":"SELECT count(*) FROM items"}"#)
        .contains(r#""rows":[[2]]"#));
}

fn mcp_exchange(input: &mut impl Write, output: &mut impl BufRead, line: &str) -> String {
    writeln!(input, "{line}").unwrap();
    input.flush().unwrap();
    let mut response = String::new();
    output.read_line(&mut response).unwrap();
    assert!(!response.is_empty(), "MCP server closed the transport");
    response
}

#[test]
fn mcp_client_elicitation_approves_or_declines_commits() {
    let db = TestDb::new("mcp-elicit");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rusql"))
        .arg("--mcp")
        .arg(db.path())
        .arg("--allow-write")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = std::io::BufWriter::new(child.stdin.take().unwrap());
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    let init = mcp_exchange(
        &mut input,
        &mut output,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"test","version":"1"},"capabilities":{"elicitation":{}}}}"#,
    );
    assert!(
        init.contains("\"protocolVersion\":\"2025-06-18\""),
        "{init}"
    );
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    input.flush().unwrap();

    let preview = mcp_exchange(
        &mut input,
        &mut output,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rusql_preview","arguments":{"statements":[{"sql":"DELETE FROM items WHERE id=2","expect_rows":1}]}}}"#,
    );
    let preview_id = preview
        .split("\"preview_id\":\"")
        .nth(1)
        .unwrap_or_else(|| panic!("{preview}"))
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let commit = format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"rusql_commit","arguments":{{"preview_id":"{preview_id}"}}}}}}"#
    );
    writeln!(input, "{commit}").unwrap();
    input.flush().unwrap();
    let mut elicit = String::new();
    output.read_line(&mut elicit).unwrap();
    assert!(
        elicit.contains("\"method\":\"elicitation/create\"") && elicit.contains("\"approve\""),
        "{elicit}"
    );
    let server_id = elicit
        .split("\"id\":\"")
        .nth(1)
        .unwrap_or_else(|| panic!("{elicit}"))
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let accepted = mcp_exchange(
        &mut input,
        &mut output,
        &format!(
            r#"{{"jsonrpc":"2.0","id":"{server_id}","result":{{"action":"accept","content":{{"approve":true}}}}}}"#
        ),
    );
    assert!(accepted.contains("\"id\":3"), "{accepted}");
    assert!(!accepted.contains("\"isError\":true"), "{accepted}");
    assert!(accepted.contains("\"commit_seq\""), "{accepted}");

    let preview = mcp_exchange(
        &mut input,
        &mut output,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rusql_preview","arguments":{"statements":[{"sql":"DELETE FROM items WHERE id=1","expect_rows":1}]}}}"#,
    );
    let preview_id = preview
        .split("\"preview_id\":\"")
        .nth(1)
        .unwrap_or_else(|| panic!("{preview}"))
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let commit = format!(
        r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"rusql_commit","arguments":{{"preview_id":"{preview_id}"}}}}}}"#
    );
    writeln!(input, "{commit}").unwrap();
    input.flush().unwrap();
    let mut elicit = String::new();
    output.read_line(&mut elicit).unwrap();
    let server_id = elicit
        .split("\"id\":\"")
        .nth(1)
        .unwrap_or_else(|| panic!("{elicit}"))
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let declined = mcp_exchange(
        &mut input,
        &mut output,
        &format!(
            r#"{{"jsonrpc":"2.0","id":"{server_id}","result":{{"action":"decline"}}}}"#
        ),
    );
    assert!(declined.contains("\"id\":5"), "{declined}");
    assert!(declined.contains("\"isError\":true"), "{declined}");
    assert!(declined.contains("approval_denied"), "{declined}");
    drop(input);
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "MCP server exited unsuccessfully: {status}"
    );
    let snapshot = Database::open_read_only(db.path()).unwrap();
    assert_eq!(
        snapshot
            .query("SELECT id FROM items ORDER BY id")
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        vec![vec![rusql::Value::Integer(1)]]
    );
}
