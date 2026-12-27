use rusql::v2::ErrorKind;
use rusql::{Database, Value};

fn setup(path: &std::path::Path) -> Database {
    let mut db = Database::open(path).unwrap();
    db.execute_atomic(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         INSERT INTO items VALUES(1, 'one'), (2, 'two');",
    )
    .unwrap();
    db
}

#[test]
fn branch_stages_diff_approves_and_commits_atomically() {
    let directory = std::env::temp_dir().join(format!("rusql-branch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("main.db");
    let mut main = setup(&path);
    let base = main.snapshot().unwrap().commit_seq();
    let mut branch = main.branch("feature").unwrap();
    assert_eq!(branch.base_seq(), base);
    assert_eq!(branch.name(), "feature");
    branch
        .execute_sql(
            "UPDATE items SET name = 'ONE' WHERE id = 1; INSERT INTO items VALUES(3, 'three')",
        )
        .unwrap();
    assert_eq!(
        branch
            .database()
            .query("SELECT name FROM items WHERE id = 1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Text("ONE".into())]
    );
    let diff = branch.diff(&main).unwrap();
    assert_eq!(diff.changes.len(), 2, "{diff:?}");
    assert!(diff.changes.iter().any(|change| change.kind == "update"));
    assert!(diff.changes.iter().any(|change| change.kind == "insert"));
    let unapproved = main.branch("unapproved").unwrap();
    let error = unapproved.commit(&mut main).unwrap_err();
    assert!(error.message.contains("approve"), "{error}");
    branch.approve(false);
    branch.approve(true);
    let audit_before = branch.audit_log().to_vec();
    assert!(audit_before.iter().any(|entry| entry.action == "approval"));
    let receipt = branch.commit(&mut main).unwrap();
    assert!(receipt.commit_seq > base);
    assert_eq!(
        main.query("SELECT name FROM items ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect::<Vec<_>>(),
        vec![
            vec![Value::Text("ONE".into())],
            vec![Value::Text("two".into())],
            vec![Value::Text("three".into())],
        ]
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn branch_conflicts_and_discards_leave_the_main_line_unchanged() {
    let directory = std::env::temp_dir().join(format!("rusql-branch-cf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("main.db");
    let mut main = setup(&path);
    let mut branch = main.branch("stale").unwrap();
    branch
        .execute_sql("DELETE FROM items WHERE id = 2")
        .unwrap();
    branch.approve(true);
    main.execute_sql("INSERT INTO items VALUES(4, 'four')")
        .unwrap();
    let error = branch.commit(&mut main).unwrap_err();
    assert_eq!(error.kind, ErrorKind::RetryConflict);

    let mut discarded = main.branch("scratch").unwrap();
    assert!(discarded
        .audit_log()
        .iter()
        .any(|entry| entry.action == "branch"));
    discarded
        .execute_sql("INSERT INTO items VALUES(9, 'gone')")
        .unwrap();
    let audit = discarded.discard();
    assert!(audit.iter().any(|entry| entry.action == "discard"));
    assert!(audit.iter().any(|entry| entry.action == "statement"));
    assert_eq!(
        main.query("SELECT COUNT(*) FROM items")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Integer(3)]
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn snapshot_branch_forks_at_a_pinned_commit_sequence() {
    let directory = std::env::temp_dir().join(format!("rusql-branch-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("main.db");
    let mut main = setup(&path);
    let pinned = main.snapshot().unwrap();
    let old_seq = pinned.commit_seq();
    main.execute_sql("UPDATE items SET name = 'later' WHERE id = 1")
        .unwrap();
    let branch = pinned.branch("at-old").unwrap();
    assert_eq!(branch.base_seq(), old_seq);
    assert_eq!(
        branch
            .database()
            .query("SELECT name FROM items WHERE id = 1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Text("one".into())]
    );
    let diff = branch.diff(&main).unwrap();
    assert!(diff.changes.iter().any(|change| change.kind == "update"));
    let audit = branch.discard();
    assert!(audit.iter().any(|entry| entry.action == "branch"));
    drop(pinned);
    std::fs::remove_dir_all(&directory).unwrap();
}
