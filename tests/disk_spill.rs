use rusql::v2::spill::{Config, RelationBuilder};
use rusql::{CancellationToken, Value};
use std::cmp::Ordering;

fn tiny() -> Config {
    Config {
        run_bytes: 384,
        max_row_bytes: 4096,
        merge_fan_in: 3,
    }
}

#[test]
fn disk_rows_restart_and_preserve_exact_types_and_real_bits() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    builder
        .push(&[
            Value::Null,
            Value::Boolean(true),
            Value::Integer(9_007_199_254_740_993),
            Value::Real(-0.0),
            Value::Real(f64::from_bits(0x7ff8_0000_0000_0042)),
            Value::Text("\"line\nسلام".into()),
            Value::Blob(vec![0, 255]),
        ])
        .unwrap();
    builder.push(&[]).unwrap();
    let relation = builder.finish().unwrap();
    assert_eq!(relation.len(), 2);
    for _ in 0..2 {
        let mut rows = relation.iter().unwrap();
        let row = rows.next().unwrap().unwrap();
        assert!(matches!(row[0], Value::Null));
        assert!(matches!(row[1], Value::Boolean(true)));
        assert!(matches!(row[2], Value::Integer(9_007_199_254_740_993)));
        assert!(matches!(row[3], Value::Real(n) if n.to_bits() == (-0.0f64).to_bits()));
        assert!(matches!(row[4], Value::Real(n) if n.to_bits() == 0x7ff8_0000_0000_0042));
        assert_eq!(row[5], Value::Text("\"line\nسلام".into()));
        assert_eq!(row[6], Value::Blob(vec![0, 255]));
        assert!(rows.next().unwrap().unwrap().is_empty());
        assert!(rows.next().is_none());
    }
}

#[test]
fn external_sort_spills_many_runs_and_keeps_ties_in_source_order() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    for ordinal in 0..1000 {
        builder
            .push(&[
                Value::Integer((999 - ordinal) % 7),
                Value::Integer(ordinal),
                Value::Blob(vec![ordinal as u8; 128]),
            ])
            .unwrap();
    }
    let source = builder.finish().unwrap();
    assert!(source.bytes() > 100_000);
    let sorted = source.sort_by(|a, b| a[0].cmp(&b[0])).unwrap();
    let mut prior = None;
    let mut count = 0;
    for row in sorted.iter().unwrap() {
        let row = row.unwrap();
        let key = (row[0].as_i64().unwrap(), row[1].as_i64().unwrap());
        assert!(prior.is_none_or(|old| old < key));
        prior = Some(key);
        count += 1;
    }
    assert_eq!(count, 1000);
    assert_eq!(
        source.iter().unwrap().next().unwrap().unwrap()[1],
        Value::Integer(0)
    );
}

#[test]
fn dedup_retains_first_stable_representative_and_handles_empty_relations() {
    let empty = RelationBuilder::new(tiny()).unwrap().finish().unwrap();
    assert!(empty.sort_by(|a, b| a.cmp(b)).unwrap().is_empty());
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    for (key, text) in [
        (2, "first-two"),
        (1, "first-one"),
        (2, "later"),
        (1, "last"),
    ] {
        builder
            .push(&[Value::Integer(key), Value::Text(text.into())])
            .unwrap();
    }
    let sorted = builder
        .finish()
        .unwrap()
        .sort_by(|a, b| a[0].cmp(&b[0]))
        .unwrap();
    let unique = sorted.dedup_sorted_by(|a, b| a[0].cmp(&b[0])).unwrap();
    let rows = unique
        .iter()
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            vec![Value::Integer(1), Value::Text("first-one".into())],
            vec![Value::Integer(2), Value::Text("first-two".into())],
        ]
    );
}

#[test]
fn lease_retains_file_until_last_relation_or_iterator_drops() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    builder.push(&[Value::Integer(1)]).unwrap();
    let relation = builder.finish().unwrap();
    let path = relation.file_path().to_path_buf();
    let cloned = relation.clone();
    let mut iterator = relation.iter().unwrap();
    drop(relation);
    drop(cloned);
    assert!(path.exists());
    assert_eq!(iterator.next().unwrap().unwrap(), vec![Value::Integer(1)]);
    drop(iterator);
    assert!(!path.exists());
}

#[test]
fn per_row_rejection_does_not_limit_total_relation_or_publish_partial_row() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    assert!(builder.push(&[Value::Blob(vec![0; 4096])]).is_err());
    for _ in 0..128 {
        builder.push(&[Value::Blob(vec![7; 3000])]).unwrap();
    }
    let source = builder.finish().unwrap();
    assert_eq!(source.len(), 128);
    assert_eq!(source.sort_by(|_, _| Ordering::Equal).unwrap().len(), 128);
}

#[test]
fn cancelled_read_is_terminal_and_does_not_remove_shared_source() {
    let cancellation = CancellationToken::new();
    let mut builder = RelationBuilder::with_cancellation(tiny(), cancellation.clone()).unwrap();
    builder.push(&[Value::Integer(1)]).unwrap();
    let source = builder.finish().unwrap();
    let path = source.file_path().to_path_buf();
    let mut reader = source.iter().unwrap();
    cancellation.cancel();
    assert!(reader.next().unwrap().is_err());
    assert!(reader.next().is_none());
    assert!(source.sort_by(|a, b| a.cmp(b)).is_err());
    assert!(path.exists());
    drop(reader);
    drop(source);
    assert!(!path.exists());
}

#[test]
fn truncated_or_corrupted_records_fail_once_without_large_allocation() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    builder.push(&[Value::Blob(vec![1, 2, 3])]).unwrap();
    let relation = builder.finish().unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(relation.file_path())
        .unwrap();
    file.set_len(relation.bytes() - 1).unwrap();
    let mut rows = relation.iter().unwrap();
    assert!(rows.next().unwrap().is_err());
    assert!(rows.next().is_none());
}

#[test]
fn malformed_length_and_payload_corruption_are_terminal() {
    use std::io::{Seek, SeekFrom, Write};
    for length in [true, false] {
        let mut builder = RelationBuilder::new(tiny()).unwrap();
        builder.push(&[Value::Integer(73)]).unwrap();
        let relation = builder.finish().unwrap();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(relation.file_path())
            .unwrap();
        file.seek(SeekFrom::Start(if length { 8 } else { 28 }))
            .unwrap();
        file.write_all(if length { &[255; 8] } else { &[255] })
            .unwrap();
        let mut reader = relation.iter().unwrap();
        assert!(reader.next().unwrap().is_err());
        assert!(reader.next().is_none());
    }
}

#[test]
fn cancellation_during_sort_discards_derived_work_and_preserves_source() {
    let token = CancellationToken::new();
    let mut builder = RelationBuilder::with_cancellation(tiny(), token.clone()).unwrap();
    for value in (0..100).rev() {
        builder.push(&[Value::Integer(value)]).unwrap();
    }
    let relation = builder.finish().unwrap();
    assert!(relation
        .sort_by(|a, b| {
            token.cancel();
            a.cmp(b)
        })
        .is_err());
    token.reset();
    assert_eq!(relation.iter().unwrap().count(), 100);
    assert_eq!(
        relation.iter().unwrap().next().unwrap().unwrap(),
        vec![Value::Integer(99)]
    );
}

#[test]
fn invalid_working_limits_fail_without_creating_relation() {
    for config in [
        Config {
            run_bytes: 0,
            ..tiny()
        },
        Config {
            merge_fan_in: 1,
            ..tiny()
        },
        Config {
            merge_fan_in: 65,
            ..tiny()
        },
        Config {
            max_row_bytes: 7,
            ..tiny()
        },
    ] {
        assert!(RelationBuilder::new(config).is_err());
    }
}

#[test]
fn row_byte_bound_also_covers_decoded_wide_null_rows() {
    use std::io::{Seek, SeekFrom, Write};
    let config = Config {
        max_row_bytes: 128,
        ..tiny()
    };
    let mut builder = RelationBuilder::new(config).unwrap();
    assert!(builder.push(&vec![Value::Null; 64]).is_err());
    builder.push(&[Value::Null]).unwrap();
    assert_eq!(builder.finish().unwrap().len(), 1);

    // Keep the record's encoded length valid while forging many tiny values.
    // A decoder that bounds only encoded bytes would allocate 64 Value slots.
    let mut builder = RelationBuilder::new(config).unwrap();
    builder.push(&[Value::Blob(vec![0; 55])]).unwrap();
    let relation = builder.finish().unwrap();
    let mut payload = 64u64.to_le_bytes().to_vec();
    payload.extend_from_slice(&[0; 64]);
    let checksum = rusql::storage::wal::checksum(&payload);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(relation.file_path())
        .unwrap();
    file.seek(SeekFrom::Start(16)).unwrap();
    file.write_all(&checksum.to_le_bytes()).unwrap();
    file.write_all(&payload).unwrap();
    let mut rows = relation.iter().unwrap();
    assert!(rows.next().unwrap().is_err());
    assert!(rows.next().is_none());
}

#[test]
fn temporary_record_crc_covers_exact_encoded_bytes() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    builder
        .push(&[Value::Text("تست".into()), Value::Blob(vec![5; 128])])
        .unwrap();
    let relation = builder.finish().unwrap();
    let bytes = std::fs::read(relation.file_path()).unwrap();
    assert_eq!(
        &bytes[16..20],
        &rusql::storage::wal::checksum(&bytes[20..]).to_le_bytes()
    );
    assert_eq!(&bytes[..8], b"RSPILL2\0");
}

#[test]
fn ordered_unique_input_reuses_its_lease_but_late_inversions_still_sort() {
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    for n in 0..80 {
        builder
            .push(&[Value::Integer(n), Value::Blob(vec![0; 300])])
            .unwrap();
    }
    let rows = builder.finish().unwrap();
    let ordered = rows.sort_by(Ord::cmp).unwrap();
    let distinct = ordered.dedup_sorted_by(Ord::cmp).unwrap();
    assert_eq!(rows.file_path(), ordered.file_path());
    assert_eq!(rows.file_path(), distinct.file_path());
    drop((rows, ordered));
    assert_eq!(distinct.iter().unwrap().count(), 80);
    let mut builder = RelationBuilder::new(tiny()).unwrap();
    for n in (0..80).chain([79, 1]) {
        builder.push(&[Value::Integer(n)]).unwrap();
    }
    let rows = builder.finish().unwrap();
    let ordered = rows.sort_by(Ord::cmp).unwrap();
    let distinct = ordered.dedup_sorted_by(Ord::cmp).unwrap();
    assert_ne!(rows.file_path(), ordered.file_path());
    assert_ne!(ordered.file_path(), distinct.file_path());
    assert_eq!(
        distinct
            .iter()
            .unwrap()
            .collect::<rusql::Result<Vec<_>>>()
            .unwrap(),
        (0..80).map(|n| vec![Value::Integer(n)]).collect::<Vec<_>>()
    );
}
