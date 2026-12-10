use rusql_replication::*;
fn origin(n: u128) -> Origin {
    Origin::new(n).unwrap()
}
fn schema() -> Schema {
    Schema::new(
        vec![Column {
            name: "value".into(),
            kind: Kind::Text,
            nullable: false,
        }],
        Constraints::default(),
    )
    .unwrap()
}
fn replica(n: u128) -> Replica {
    Replica::new(
        [9; 16],
        1,
        schema(),
        origin(n),
        vec![origin(1), origin(2), origin(3)],
        Limits::default(),
    )
    .unwrap()
}
fn payload(s: &str) -> Payload {
    vec![Cell::Text(s.into())]
}

#[test]
fn hlc_exact_receive_cases_rollback_overflow_skew() {
    let mut h = Hlc::new(100, 3);
    assert_eq!(h.tick(90).unwrap(), Hlc::new(100, 4));
    assert_eq!(
        h.observe(Hlc::new(100, 8), 90, 100).unwrap(),
        Hlc::new(100, 9)
    );
    assert_eq!(
        h.observe(Hlc::new(110, 2), 100, 100).unwrap(),
        Hlc::new(110, 3)
    );
    assert_eq!(
        h.observe(Hlc::new(90, 99), 120, 100).unwrap(),
        Hlc::new(120, 0)
    );
    let before = h;
    assert_eq!(h.observe(Hlc::new(1000, 0), 100, 10), Err(Error::ClockSkew));
    assert_eq!(h, before);
    let mut exhausted = Hlc::new(u64::MAX, u32::MAX);
    assert_eq!(exhausted.tick(0), Err(Error::ClockOverflow));
    assert_eq!(exhausted, Hlc::new(u64::MAX, u32::MAX));
}
#[test]
fn permutations_duplicates_and_delete_converge() {
    let mut a = replica(1);
    let mut b = replica(2);
    let create = a
        .local(vec![Change::Insert(payload("original"))], 100)
        .unwrap();
    let row = create.rows[0].id;
    b.receive(&create, 100).unwrap();
    let left = a
        .local(vec![Change::Put(row, payload("left"))], 101)
        .unwrap();
    let right = b.local(vec![Change::Delete(row)], 101).unwrap();
    let messages = [create, left, right];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut c = replica(3);
        for i in order {
            c.receive(&messages[i], 102).unwrap();
            c.receive(&messages[i], 102).unwrap();
        }
        assert_eq!(c.row(row).unwrap().payload, None);
        assert_eq!(c.ack().frontier[&origin(1)], 2);
        assert_eq!(c.ack().frontier[&origin(2)], 1);
    }
}
#[test]
fn gap_ack_conflicting_full_dot_and_atomic_validation() {
    let mut a = replica(1);
    let mut b = replica(2);
    let one = a.local(vec![Change::Insert(payload("one"))], 100).unwrap();
    let two = a.local(vec![Change::Insert(payload("two"))], 101).unwrap();
    b.receive(&two, 101).unwrap();
    assert_eq!(b.ack().frontier[&origin(1)], 0);
    b.receive(&one, 101).unwrap();
    assert_eq!(b.ack().frontier[&origin(1)], 2);
    let before = b.rows().clone();
    let mut malformed_receiver = b.clone();
    let mut conflict = one.clone();
    conflict.rows[0].payload = Some(payload("evil"));
    assert_eq!(b.receive(&conflict, 101), Err(Error::Integrity));
    assert_eq!(b.rows(), &before);
    let mut malformed = two.clone();
    malformed.dot.seq = 3;
    malformed.rows[0].stamp.dot = malformed.dot;
    malformed.rows.push(malformed.rows[0].clone());
    assert_eq!(
        malformed_receiver.receive(&malformed, 101),
        Err(Error::InvalidEnvelope)
    );
    assert_eq!(b.rows(), &before);
}
#[test]
fn bounded_history_schema_and_restart_roundtrip() {
    let constraints = Constraints {
        secondary_unique: true,
        ..Constraints::default()
    };
    assert_eq!(
        Schema::new(schema().columns.clone(), constraints),
        Err(Error::UnsupportedConstraint)
    );
    let mut a = replica(1);
    let e = a.local(vec![Change::Insert(payload("one"))], 100).unwrap();
    let bytes = a.encode().unwrap();
    let mut restored = Replica::decode(&bytes, Limits::default()).unwrap();
    assert_eq!(a.rows(), restored.rows());
    let next = restored
        .local(vec![Change::Put(e.rows[0].id, payload("two"))], 90)
        .unwrap();
    assert_eq!(next.dot.seq, 2);
    assert!(next.rows[0].stamp > e.rows[0].stamp);
    assert!(Replica::decode(&bytes[..bytes.len() - 1], Limits::default()).is_err());
    let limits = Limits {
        max_history: 1,
        ..Limits::default()
    };
    let mut bounded =
        Replica::new([9; 16], 1, schema(), origin(1), vec![origin(1)], limits).unwrap();
    bounded
        .local(vec![Change::Insert(payload("one"))], 100)
        .unwrap();
    assert_eq!(
        bounded.local(vec![Change::Insert(payload("two"))], 101),
        Err(Error::Backpressure)
    );
    assert_eq!(bounded.rows().len(), 1);
}
#[test]
fn stable_gc_rejection_and_epoch_resnapshot_prevent_zombies() {
    let mut a = replica(1);
    let mut b = replica(2);
    let mut c = replica(3);
    let old = a.local(vec![Change::Insert(payload("old"))], 100).unwrap();
    b.receive(&old, 100).unwrap();
    c.receive(&old, 100).unwrap();
    let del = a.local(vec![Change::Delete(old.rows[0].id)], 101).unwrap();
    b.receive(&del, 101).unwrap();
    c.receive(&del, 101).unwrap();
    assert_eq!(a.collect_stable(), Err(Error::Unstable));
    a.record_ack(origin(2), b.ack()).unwrap();
    a.record_ack(origin(3), c.ack()).unwrap();
    assert_eq!(a.collect_stable().unwrap(), 1);
    assert!(a.rows().is_empty());
    assert_eq!(a.receive(&old, 102), Err(Error::RejectedFrontier));
    let snap = a
        .reconfigure(2, origin(4), vec![origin(4), origin(5)])
        .unwrap();
    let mut rejoined = Replica::resnapshot(&snap, origin(5), Limits::default()).unwrap();
    assert_eq!(rejoined.receive(&del, 102), Err(Error::WrongEpoch));
    assert!(Replica::resnapshot(&snap, origin(1), Limits::default()).is_err());
}

#[test]
fn invalid_peer_is_quarantined_without_changing_rows_and_survives_restart() {
    let mut a = replica(1);
    let mut b = replica(2);
    let e = a.local(vec![Change::Insert(payload("one"))], 100).unwrap();
    b.receive(&e, 100).unwrap();
    let mut corrupt = e.clone();
    corrupt.rows[0].payload = Some(payload("different"));
    let before = b.rows().clone();
    assert_eq!(b.receive(&corrupt, 100), Err(Error::Integrity));
    assert_eq!(b.rows(), &before);
    let mut reopened = Replica::decode(&b.encode().unwrap(), Limits::default()).unwrap();
    assert_eq!(reopened.receive(&e, 100), Err(Error::Quarantined));
}

#[test]
fn partially_winning_envelope_and_whole_row_conflicts_are_deterministic() {
    let mut a = replica(1);
    let mut b = replica(2);
    let create = a
        .local(
            vec![Change::Insert(payload("x")), Change::Insert(payload("y"))],
            100,
        )
        .unwrap();
    b.receive(&create, 100).unwrap();
    let x = create.rows[0].id;
    let y = create.rows[1].id;
    let batch = a
        .local(
            vec![
                Change::Put(x, payload("batch-x")),
                Change::Put(y, payload("batch-y")),
            ],
            101,
        )
        .unwrap();
    let later = b
        .local(vec![Change::Put(x, payload("later-x"))], 102)
        .unwrap();
    let mut c = replica(3);
    c.receive(&later, 102).unwrap();
    c.receive(&batch, 102).unwrap();
    c.receive(&create, 102).unwrap();
    assert_eq!(c.row(x).unwrap().payload, Some(payload("later-x")));
    assert_eq!(c.row(y).unwrap().payload, Some(payload("batch-y")));
}

#[test]
fn canonical_transport_payload_and_corruption_rejection_are_bounded() {
    let mut a = replica(1);
    let e = a
        .local(vec![Change::Insert(payload("roundtrip"))], 100)
        .unwrap();
    let wire = e.encode(Limits::default()).unwrap();
    assert_eq!(Envelope::decode(&wire, Limits::default()).unwrap(), e);
    let bytes = schema()
        .encode_payload(&payload("roundtrip"), Limits::default())
        .unwrap();
    assert_eq!(
        schema().decode_payload(&bytes, Limits::default()).unwrap(),
        payload("roundtrip")
    );
    for n in 0..wire.len() {
        assert!(Envelope::decode(&wire[..n], Limits::default()).is_err());
    }
    let snapshot = a.encode().unwrap();
    for i in 0..snapshot.len() {
        let mut corrupt = snapshot.clone();
        corrupt[i] ^= 1;
        assert!(Replica::decode(&corrupt, Limits::default()).is_err());
    }
    let small = Limits {
        max_envelope_bytes: 16,
        ..Limits::default()
    };
    assert_eq!(e.encode(small), Err(Error::Backpressure));
}

#[test]
fn full_dot_equivocation_is_quarantined_even_if_changed_payload_is_invalid() {
    let mut a = replica(1);
    let mut b = replica(2);
    let envelope = a
        .local(vec![Change::Insert(payload("valid"))], 100)
        .unwrap();
    b.receive(&envelope, 100).unwrap();
    let mut conflict = envelope.clone();
    conflict.rows[0].payload = Some(vec![Cell::Integer(1)]);
    assert_eq!(b.receive(&conflict, 100), Err(Error::Integrity));
    assert_eq!(b.receive(&envelope, 100), Err(Error::Quarantined));
}

#[test]
fn resnapshot_honors_all_receiver_resource_limits() {
    let mut a = replica(1);
    a.local(
        vec![
            Change::Insert(payload("one")),
            Change::Insert(payload("two")),
        ],
        100,
    )
    .unwrap();
    let snapshot = a
        .reconfigure(2, origin(4), vec![origin(4), origin(5)])
        .unwrap();
    assert!(Replica::resnapshot(
        &snapshot,
        origin(5),
        Limits {
            max_rows: 1,
            ..Limits::default()
        }
    )
    .is_err());
}

#[test]
fn quarantine_disallows_ack_evidence_and_gc_until_epoch_handoff() {
    let mut a = replica(1);
    let mut b = replica(2);
    let mut c = replica(3);
    let e = b
        .local(vec![Change::Insert(payload("birth"))], 100)
        .unwrap();
    a.receive(&e, 100).unwrap();
    c.receive(&e, 100).unwrap();
    a.record_ack(origin(2), b.ack()).unwrap();
    a.record_ack(origin(3), c.ack()).unwrap();
    let mut conflict = e.clone();
    conflict.rows[0].payload = Some(payload("equivocation"));
    assert_eq!(a.receive(&conflict, 100), Err(Error::Integrity));
    assert_eq!(a.record_ack(origin(2), b.ack()), Err(Error::Quarantined));
    assert_eq!(a.collect_stable(), Err(Error::Quarantined));
}
