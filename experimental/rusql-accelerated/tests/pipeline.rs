use rusql::query::{Cursor, CursorLimits};
use rusql::{Database, Error, QueryResult, Value};
use rusql_accelerated::{Comparison, ComparisonFilter, Config, Dispatch, ParallelCursor};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-accelerated-disk-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn db(&self) -> Database {
        Database::open(self.0.join("db")).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn limits() -> CursorLimits {
    CursorLimits {
        batch_rows: 7,
        batch_bytes: 4096,
        max_query_bytes: 1_000_000,
    }
}
fn config() -> Config {
    Config {
        workers: 3,
        max_in_flight_batches: 3,
        max_in_flight_bytes: 60_000,
        dispatch: Dispatch::Auto,
    }
}
fn filter(column: usize, op: Comparison, value: Value) -> ComparisonFilter {
    ComparisonFilter { column, op, value }
}

#[test]
fn real_snapshot_sql_pipeline_matches_reference_and_survives_new_commits() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.execute_sql("CREATE TABLE t (x INTEGER, note TEXT, b BLOB);")
        .unwrap();
    for i in 0..75 {
        db.execute_sql(&format!("INSERT INTO t VALUES ({i}, 'item {i}', X'00FF');"))
            .unwrap();
    }
    db.execute_sql("INSERT INTO t VALUES (NULL, 'null', X''); INSERT INTO t VALUES (9007199254740993, 'large', X'FF');").unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(snapshot.resident_row_count(), 0);
    let expected = match snapshot
        .execute_sql("SELECT x, note, b FROM t WHERE x >= 23;")
        .unwrap()
        .remove(0)
    {
        QueryResult::Select { rows, .. } => rows,
        _ => unreachable!(),
    };
    let mut parallel = ParallelCursor::from_snapshot(
        &snapshot,
        "SELECT x, note, b FROM t;",
        limits(),
        vec![filter(0, Comparison::Ge, Value::Integer(23))],
        config(),
    )
    .unwrap();
    assert_eq!(parallel.schema_version(), snapshot.schema_version());
    let budget = parallel.budget().clone();
    db.execute_sql("DELETE FROM t; INSERT INTO t VALUES (999, 'new', X'');")
        .unwrap();
    drop(snapshot);
    let mut actual = Vec::new();
    let mut ordinals = Vec::new();
    for batch in &mut parallel {
        let batch = batch.unwrap();
        ordinals.extend((0..batch.len()).map(|i| batch.ordinal(i)));
        actual.extend(batch.to_rows());
    }
    assert_eq!(actual, expected);
    assert!(ordinals.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(ordinals, (23..75).chain([76]).collect::<Vec<_>>());
    assert!(parallel.next().is_none());
    drop(parallel);
    assert_eq!(budget.used(), 0);
}

#[test]
fn fallback_preserves_mixed_value_semantics_and_selected_physical_rows() {
    let values = vec![
        Value::Null,
        Value::Boolean(true),
        Value::Integer(9_007_199_254_740_993),
        Value::Real(9_007_199_254_740_992.0),
        Value::Real(f64::NAN),
        Value::Real(-0.0),
        Value::Real(0.0),
        Value::Text("z".into()),
        Value::Blob(vec![0, 255]),
        Value::Integer(i64::MIN),
    ];
    for rhs in [
        Value::Integer(9_007_199_254_740_992),
        Value::Real(f64::NAN),
        Value::Real(-0.0),
        Value::Blob(vec![0]),
    ] {
        for op in Comparison::ALL {
            let rows = values.iter().cloned().map(|v| vec![v]).collect::<Vec<_>>();
            let expected: Vec<_> = rows
                .iter()
                .filter(|r| !r[0].is_null() && op.test_ordering(r[0].cmp(&rhs)))
                .cloned()
                .collect();
            let cursor =
                Cursor::from_rows(rows.into_iter().map(Ok), vec!["x".into()], limits()).unwrap();
            let mut actual = Vec::new();
            for batch in ParallelCursor::new(
                cursor,
                vec![
                    filter(0, op, rhs.clone()),
                    filter(0, Comparison::Ge, Value::Boolean(false)),
                ],
                config(),
            )
            .unwrap()
            {
                actual.extend(batch.unwrap().to_rows());
            }
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn bounded_wave_is_lazy_and_dropping_cancels_without_leaked_reservations() {
    let pulled = Arc::new(AtomicUsize::new(0));
    let observed = pulled.clone();
    let source = (0..1_000_000).map(move |i| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(vec![Value::Integer(i)])
    });
    let cursor = Cursor::from_rows(source, vec!["x".into()], limits()).unwrap();
    let mut parallel = ParallelCursor::new(cursor, vec![], config()).unwrap();
    let budget = parallel.budget().clone();
    assert_eq!(pulled.load(Ordering::Relaxed), 0);
    let first = parallel.next().unwrap().unwrap();
    assert_eq!(pulled.load(Ordering::Relaxed), 21);
    assert!(parallel.in_flight_batches() <= 2);
    assert!(parallel.in_flight_reserved_bytes() <= config().max_in_flight_bytes);
    assert!(budget.peak() <= limits().max_query_bytes);
    drop(first);
    parallel.cancel();
    assert!(parallel.next().is_none());
    assert_eq!(budget.used(), 0);
}

#[test]
fn byte_cap_reduces_prefetch_and_small_budget_errors_are_fused() {
    let cursor = Cursor::from_rows(
        (0..100).map(|i| Ok(vec![Value::Integer(i)])),
        vec!["x".into()],
        limits(),
    )
    .unwrap();
    let mut cfg = config();
    cfg.max_in_flight_bytes = ParallelCursor::slot_reservation_bytes(limits()).unwrap();
    let mut p = ParallelCursor::new(cursor, vec![], cfg).unwrap();
    assert_eq!(p.capacity(), 1);
    drop(p.next().unwrap().unwrap());
    assert_eq!(p.in_flight_batches(), 0);
    let mut tight = limits();
    tight.max_query_bytes = 100;
    let cursor = Cursor::from_rows(
        std::iter::once(Ok(vec![Value::Integer(1)])),
        vec!["x".into()],
        tight,
    )
    .unwrap();
    assert!(ParallelCursor::new(cursor, vec![], config()).is_err());
}

#[test]
fn sql_phase_barrier_and_source_order_choose_deterministic_errors() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.execute_sql("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2);")
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(snapshot.resident_row_count(), 0);
    let sql = "SELECT 9223372036854775807 + x FROM t WHERE 1 / (x - 2) > 0;";
    let reference = snapshot.execute_sql(sql).unwrap_err();
    for workers in [1, 2, 4] {
        let mut cfg = config();
        cfg.workers = workers;
        let error = ParallelCursor::from_snapshot(&snapshot, sql, limits(), vec![], cfg)
            .err()
            .unwrap();
        assert_eq!(error.message, reference.message);
        assert_eq!(error.message, "division by zero");
    }
    let mut l = limits();
    l.batch_rows = 1;
    let source = vec![
        Ok(vec![Value::Integer(1)]),
        Err(Error::new("earliest source error")),
        Err(Error::new("later source error")),
    ];
    let cursor = Cursor::from_rows(source.into_iter(), vec!["x".into()], l).unwrap();
    let mut p = ParallelCursor::new(cursor, vec![], config()).unwrap();
    assert_eq!(p.next().unwrap().unwrap().row(0), vec![Value::Integer(1)]);
    assert_eq!(
        p.next().unwrap().unwrap_err().message,
        "earliest source error"
    );
    assert!(p.next().is_none());
    assert_eq!(p.budget().used(), 0);
}

#[test]
fn validates_filters_on_empty_inputs_and_limits_before_consumption() {
    let cursor = Cursor::from_rows(std::iter::empty(), vec!["x".into()], limits()).unwrap();
    assert!(ParallelCursor::new(
        cursor,
        vec![filter(1, Comparison::Eq, Value::Integer(1))],
        config()
    )
    .is_err());
    let mut zero_workers = config();
    zero_workers.workers = 0;
    let mut zero_batches = config();
    zero_batches.max_in_flight_batches = 0;
    let mut zero_bytes = config();
    zero_bytes.max_in_flight_bytes = 0;
    for cfg in [zero_workers, zero_batches, zero_bytes] {
        let cursor = Cursor::from_rows(std::iter::empty(), vec!["x".into()], limits()).unwrap();
        assert!(ParallelCursor::new(cursor, vec![], cfg).is_err());
    }
}

#[test]
fn long_stream_has_constant_peak_memory_and_no_boundary_gaps_or_duplicates() {
    for rows in [1, 6, 7, 8, 20, 21, 22, 213, 10_001] {
        let source = (0..rows).map(|i| Ok(vec![Value::Integer(i)]));
        let cursor = Cursor::from_rows(source, vec!["x".into()], limits()).unwrap();
        let mut p = ParallelCursor::new(
            cursor,
            vec![
                filter(0, Comparison::Ge, Value::Integer(3)),
                filter(0, Comparison::Lt, Value::Integer(9000)),
            ],
            config(),
        )
        .unwrap();
        let budget = p.budget().clone();
        let mut ordinal = 3;
        while let Some(batch) = p.next() {
            let batch = batch.unwrap();
            for i in 0..batch.len() {
                assert_eq!(batch.ordinal(i), ordinal as u64);
                assert_eq!(batch.row(i), vec![Value::Integer(ordinal)]);
                ordinal += 1;
            }
            assert!(p.in_flight_reserved_bytes() <= config().max_in_flight_bytes);
        }
        assert_eq!(ordinal, rows.clamp(3, 9000));
        assert!(budget.peak() <= config().max_in_flight_bytes);
        assert_eq!(budget.used(), 0);
    }
}

#[test]
fn output_retention_stays_charged_and_memory_failure_is_terminal() {
    let source = (0..100).map(|i| Ok(vec![Value::Integer(i)]));
    let mut l = limits();
    l.batch_rows = 1;
    l.max_query_bytes = 8000;
    let mut cfg = config();
    cfg.max_in_flight_batches = 1;
    let cursor = Cursor::from_rows(source, vec!["x".into()], l).unwrap();
    let mut p = ParallelCursor::new(cursor, vec![], cfg).unwrap();
    let budget = p.budget().clone();
    let mut held = Vec::new();
    let error = loop {
        match p.next().unwrap() {
            Ok(batch) => held.push(batch),
            Err(error) => break error,
        }
    };
    assert_eq!(error.message, "query memory budget exceeded");
    assert!(!held.is_empty());
    assert!(p.next().is_none());
    drop(p);
    assert!(budget.used() > 0);
    drop(held);
    assert_eq!(budget.used(), 0);
}

#[test]
fn null_comparison_never_matches_even_not_equal() {
    for op in Comparison::ALL {
        for values in [
            vec![Value::Null; 13],
            vec![Value::Integer(1), Value::Null, Value::Integer(3)],
        ] {
            let cursor = Cursor::from_rows(
                values.into_iter().map(|v| Ok(vec![v])),
                vec!["x".into()],
                limits(),
            )
            .unwrap();
            let mut p =
                ParallelCursor::new(cursor, vec![filter(0, op, Value::Null)], config()).unwrap();
            assert_eq!(
                p.by_ref().map(|batch| batch.unwrap().len()).sum::<usize>(),
                0
            );
            assert_eq!(p.budget().used(), 0);
        }
    }
}

#[test]
fn disk_source_spills_full_sql_shapes_and_shared_cancellation_releases_batches() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.execute_sql("CREATE TABLE t(x INT); INSERT INTO t VALUES(3),(1),(2)")
        .unwrap();
    let token = db.cancellation_token();
    let snapshot = db.snapshot().unwrap();
    let sql = "SELECT a.x AS x FROM t a JOIN t b ON a.x=b.x ORDER BY a.x DESC";
    let mut p = ParallelCursor::from_snapshot(&snapshot, sql, limits(), vec![], config()).unwrap();
    let mut actual = Vec::new();
    for batch in &mut p {
        actual.extend(batch.unwrap().to_rows());
    }
    assert_eq!(
        actual,
        vec![
            vec![Value::Integer(3)],
            vec![Value::Integer(2)],
            vec![Value::Integer(1)]
        ]
    );
    assert_eq!(p.budget().used(), 0);
    let mut cancelled =
        ParallelCursor::from_snapshot(&snapshot, "SELECT x FROM t", limits(), vec![], config())
            .unwrap();
    let budget = cancelled.budget().clone();
    token.cancel();
    assert!(cancelled
        .next()
        .unwrap()
        .unwrap_err()
        .message
        .contains("cancel"));
    assert!(cancelled.next().is_none());
    assert_eq!(budget.used(), 0);
    assert_eq!(snapshot.resident_row_count(), 0);
}
