use rusql::Database;
use rusql_replication::*;
fn origin(n: u128) -> Origin {
    Origin::new(n).unwrap()
}
fn initial(n: u128) -> Replica {
    Replica::new(
        [8; 16],
        1,
        Schema::new(
            vec![Column {
                name: "v".into(),
                kind: Kind::Text,
                nullable: false,
            }],
            Constraints::default(),
        )
        .unwrap(),
        origin(n),
        vec![origin(1), origin(2)],
        Limits::default(),
    )
    .unwrap()
}
fn path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "rusql-replication-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}
#[test]
fn durable_row_outbox_clock_and_inbox_ack_recover_together() {
    let a_path = path("a");
    let b_path = path("b");
    let mut a = DurableReplica::initialize(Database::open(&a_path).unwrap(), "replica", initial(1))
        .unwrap();
    let mut b = DurableReplica::initialize(Database::open(&b_path).unwrap(), "replica", initial(2))
        .unwrap();
    let e = a
        .local(
            vec![Change::Insert(vec![Cell::Text("durable".into())])],
            100,
        )
        .unwrap();
    assert_eq!(a.state().outbox(), vec![e.clone()]);
    assert_eq!(b.receive(&e, 100).unwrap().frontier[&origin(1)], 1);
    drop(a);
    drop(b);
    let mut a = DurableReplica::open(
        Database::open(&a_path).unwrap(),
        "replica",
        origin(1),
        Limits::default(),
    )
    .unwrap();
    let mut b = DurableReplica::open(
        Database::open(&b_path).unwrap(),
        "replica",
        origin(2),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(a.state().outbox(), vec![e.clone()]);
    assert_eq!(b.state().rows(), a.state().rows());
    assert_eq!(b.receive(&e, 101).unwrap().frontier[&origin(1)], 1);
    let next = a
        .local(
            vec![Change::Put(
                e.rows[0].id,
                vec![Cell::Text("after restart".into())],
            )],
            90,
        )
        .unwrap();
    assert_eq!(next.dot.seq, 2);
    assert!(next.clock > e.clock);
    drop(a);
    drop(b);
    std::fs::remove_file(&a_path).unwrap();
    let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&a_path, ".lock"));
    std::fs::remove_file(&b_path).unwrap();
    let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&b_path, ".lock"));
}
#[test]
fn durable_adapter_requires_its_own_transaction_and_a_persistent_database() {
    let file = path("active");
    let mut db = Database::open(&file).unwrap();
    assert!(db.is_persistent());
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    db.begin().unwrap();
    assert!(matches!(
        DurableReplica::initialize(db, "replica", initial(1)),
        Err(DurableError::TransactionActive)
    ));
    let root = file.parent().unwrap();
    for suffix in ["", ".pages", ".root", ".lock", ".checkpoint"] {
        let path = if suffix.is_empty() {
            file.clone()
        } else {
            rusql::storage::wal::sidecar(&file, suffix)
        };
        let _ = std::fs::remove_file(path);
    }
    assert!(root.is_dir());
}
