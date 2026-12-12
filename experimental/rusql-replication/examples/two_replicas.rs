use rusql::Database;
use rusql_replication::{
    Cell, Change, Column, Constraints, Envelope, Kind, Limits, Origin, Replica, Schema, SqlReplica,
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "rusql-replication-example-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir(&root)?;
    let left = Origin::new(1)?;
    let right = Origin::new(2)?;
    let schema = Schema::new(
        vec![Column {
            name: "message".into(),
            kind: Kind::Text,
            nullable: false,
        }],
        Constraints::default(),
    )?;
    let make_state = |origin| {
        Replica::new(
            [7; 16],
            1,
            schema.clone(),
            origin,
            vec![left, right],
            Limits::default(),
        )
    };
    let mut sender = SqlReplica::initialize(
        Database::open(root.join("left"))?,
        "replica",
        "messages",
        make_state(left)?,
    )?;
    let mut receiver = SqlReplica::initialize(
        Database::open(root.join("right"))?,
        "replica",
        "messages",
        make_state(right)?,
    )?;
    let envelope = sender.local(vec![Change::Insert(vec![Cell::Text("hello".into())])], 100)?;
    // Authenticate sender identity and epoch in the application's transport.
    let wire = envelope.encode(Limits::default())?;
    let incoming = Envelope::decode(&wire, Limits::default())?;
    // This ACK is returned only after SQL rows and inbox state are synced.
    let ack = receiver.receive(&incoming, 100)?;
    sender.record_ack(right, ack)?;
    let snapshot = receiver.snapshot()?;
    let mut count = 0;
    for row in snapshot.query("SELECT identity,payload FROM messages")? {
        let row = row?;
        println!("durable SQL identity = {}", row[0].to_display());
        count += 1;
    }
    assert_eq!(count, 1);
    assert_eq!(snapshot.resident_row_count(), 0);
    drop(snapshot);
    drop(sender);
    drop(receiver);
    let recovered = SqlReplica::open(
        Database::open(root.join("right"))?,
        "replica",
        "messages",
        right,
        Limits::default(),
    )?;
    assert_eq!(recovered.state().rows().len(), 1);
    drop(recovered);
    std::fs::remove_dir_all(root)?;
    Ok(())
}
