use rusql::agent::{Access, ColumnPolicy, Policy, RowFilter, Session};
use rusql::{Database, Value};
use std::time::Duration;

fn setup(path: &std::path::Path) {
    let mut db = Database::open(path).unwrap();
    db.execute_atomic(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, owner TEXT NOT NULL, secret TEXT, score INTEGER);
         INSERT INTO items VALUES(1, 'alice', 's1', 10), (2, 'bob', 's2', 20);",
    )
    .unwrap();
}

fn reply_code(reply: &str) -> String {
    let marker = "\"code\":\"";
    reply
        .split(marker)
        .nth(1)
        .unwrap_or("")
        .split('"')
        .next()
        .unwrap_or("")
        .to_string()
}

#[test]
fn row_filters_column_masking_hiding_and_audit_are_enforced_on_reads() {
    let directory = std::env::temp_dir().join(format!("rusql-policy-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("db");
    setup(&path);
    let policy = Policy {
        row_filters: vec![RowFilter {
            table: "items".into(),
            predicate: "owner = 'alice'".into(),
        }],
        column_policies: vec![
            ColumnPolicy {
                table: "items".into(),
                column: "secret".into(),
                mask: None,
            },
            ColumnPolicy {
                table: "items".into(),
                column: "score".into(),
                mask: Some(Value::Integer(0)),
            },
        ],
        ..Policy::default()
    };
    let mut session = Session::open(&path, policy).unwrap();
    let reply = session.handle(r#"{"op":"query","sql":"SELECT * FROM items ORDER BY id"}"#);
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    assert!(
        reply.contains(r#""columns":["id","owner","score"]"#),
        "{reply}"
    );
    assert!(reply.contains(r#""rows":[[1,"alice",0]]"#), "{reply}");
    let count = session.handle(r#"{"op":"query","sql":"SELECT COUNT(*) FROM items"}"#);
    assert!(count.contains(r#""rows":[[1]]"#), "{count}");
    let schema = session.handle(r#"{"op":"schema"}"#);
    assert!(!schema.contains("\"secret\""), "{schema}");
    assert!(schema.contains("\"score\""), "{schema}");
    let filtered =
        session.handle(r#"{"op":"query","sql":"SELECT id FROM items WHERE owner = 'bob'"}"#);
    assert!(filtered.contains(r#""rows":[]"#), "{filtered}");
    assert_eq!(session.audit_log().len(), 4);
    assert!(session.audit_log().iter().all(|entry| entry.ok));
    assert_eq!(session.audit_log()[0].operation, "query");
    drop(session);
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn write_quotas_row_checks_hidden_writes_and_rate_limits_apply_per_session() {
    let directory = std::env::temp_dir().join(format!("rusql-policy-write-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("db");
    setup(&path);
    let policy = Policy {
        access: Access::Write,
        row_filters: vec![RowFilter {
            table: "items".into(),
            predicate: "owner = 'alice'".into(),
        }],
        column_policies: vec![ColumnPolicy {
            table: "items".into(),
            column: "secret".into(),
            mask: None,
        }],
        max_write_rows: Some(1),
        ..Policy::default()
    };
    let mut session = Session::open(&path, policy).unwrap();
    let denied_hidden = session.handle(
        r#"{"op":"preview","statements":[{"sql":"UPDATE items SET secret = 'x' WHERE id = 1","expect_rows":1}]}"#,
    );
    assert_eq!(reply_code(&denied_hidden), "not_allowed", "{denied_hidden}");
    let bob = session.handle(
        r#"{"op":"preview","statements":[{"sql":"INSERT INTO items(id, owner, score) VALUES(3, 'bob', 5)"}]}"#,
    );
    assert_eq!(reply_code(&bob), "policy_violation", "{bob}");
    let alice = session.handle(
        r#"{"op":"preview","statements":[{"sql":"INSERT INTO items(id, owner, score) VALUES(3, 'alice', 5)"}]}"#,
    );
    assert!(alice.contains(r#""ok":true"#), "{alice}");
    let id = alice
        .split(r#""preview_id":""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let commit = session.handle(&format!(r#"{{"op":"commit","preview_id":"{id}"}}"#));
    assert!(commit.contains("\"commit_seq\""), "{commit}");
    let over = session.handle(
        r#"{"op":"preview","statements":[{"sql":"INSERT INTO items(id, owner, score) VALUES(4, 'alice', 6)"}]}"#,
    );
    assert_eq!(reply_code(&over), "limit_exceeded", "{over}");
    assert!(session
        .audit_log()
        .iter()
        .any(|entry| !entry.ok && entry.operation == "preview"));
    drop(session);

    let rate_policy = Policy {
        access: Access::Write,
        max_commits_per_minute: Some(1),
        ..Policy::default()
    };
    let mut session = Session::open(&path, rate_policy).unwrap();
    let first = session.handle(
        r#"{"op":"preview","statements":[{"sql":"UPDATE items SET score = 11 WHERE id = 1","expect_rows":1}]}"#,
    );
    let id = first
        .split(r#""preview_id":""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let commit = session.handle(&format!(r#"{{"op":"commit","preview_id":"{id}"}}"#));
    assert!(commit.contains("\"commit_seq\""), "{commit}");
    let second = session.handle(
        r#"{"op":"preview","statements":[{"sql":"UPDATE items SET score = 12 WHERE id = 1","expect_rows":1}]}"#,
    );
    let id = second
        .split(r#""preview_id":""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let limited = session.handle(&format!(r#"{{"op":"commit","preview_id":"{id}"}}"#));
    assert_eq!(reply_code(&limited), "rate_limited", "{limited}");
    drop(session);
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn session_wall_clock_deadline_rejects_late_requests() {
    let directory = std::env::temp_dir().join(format!("rusql-policy-time-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("db");
    setup(&path);
    let policy = Policy {
        session_timeout: Some(Duration::from_millis(5)),
        ..Policy::default()
    };
    let mut session = Session::open(&path, policy).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let reply = session.handle(r#"{"op":"query","sql":"SELECT 1"}"#);
    assert_eq!(reply_code(&reply), "deadline_exceeded", "{reply}");
    drop(session);
    std::fs::remove_dir_all(&directory).unwrap();
}
