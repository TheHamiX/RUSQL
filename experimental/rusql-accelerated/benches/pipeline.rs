//! Manual end-to-end experiment, not a performance threshold in CI.
use rusql::{query::CursorLimits, Database, Value};
use rusql_accelerated::{Comparison, ComparisonFilter, Config, Dispatch, ParallelCursor};
use std::{hint::black_box, time::Instant};

const ROWS: usize = 20_000;
const SAMPLES: usize = 30;
fn main() {
    let root = std::env::temp_dir().join(format!(
        "rusql-accelerated-bench-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let mut db = Database::open(root.join("db")).unwrap();
    db.execute_sql("CREATE TABLE t (x INTEGER, label TEXT, payload BLOB);")
        .unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..ROWS).map(|i| {
            Ok(vec![
                Value::Integer(i as i64),
                Value::Text("bounded payload".into()),
                Value::Blob(vec![0, 255, 1, 35, 69, 103, 137, 171]),
            ])
        }),
    )
    .unwrap();
    let snapshot = db.snapshot().unwrap();
    let limits = CursorLimits {
        batch_rows: 1024,
        batch_bytes: 256 * 1024,
        max_query_bytes: 16 * 1024 * 1024,
    };
    println!(
        "dataset={ROWS} rows; samples={SAMPLES}; durability=disk-root; avx512={}",
        rusql_accelerated::avx512_available()
    );
    println!("mode,p50_ms,p95_ms,p99_ms,rows_per_second,peak_accounted_bytes");
    for (name, workers, dispatch) in [
        ("p5_scalar", 0, Dispatch::Scalar),
        ("wave_1_scalar", 1, Dispatch::Scalar),
        ("wave_3_auto", 3, Dispatch::Auto),
    ] {
        let mut elapsed = Vec::new();
        let mut peak = 0;
        for sample in 0..=SAMPLES {
            let start = Instant::now();
            let mut matched = 0;
            if workers == 0 {
                let mut source = snapshot
                    .query_cursor("SELECT x, label, payload FROM t;", limits)
                    .unwrap();
                let budget = source.budget().clone();
                for batch in &mut source {
                    let batch = batch
                        .unwrap()
                        .filter_scalar(
                            |row| Ok(!row[0].is_null() && row[0] >= Value::Integer(10_000)),
                            &budget,
                        )
                        .unwrap();
                    matched += black_box(batch.len());
                }
                peak = peak.max(budget.peak());
            } else {
                let mut source = ParallelCursor::from_snapshot(
                    &snapshot,
                    "SELECT x, label, payload FROM t;",
                    limits,
                    vec![ComparisonFilter {
                        column: 0,
                        op: Comparison::Ge,
                        value: Value::Integer(10_000),
                    }],
                    Config {
                        workers,
                        max_in_flight_batches: workers,
                        max_in_flight_bytes: 4 * 1024 * 1024,
                        dispatch,
                    },
                )
                .unwrap();
                let budget = source.budget().clone();
                for batch in &mut source {
                    matched += black_box(batch.unwrap().len());
                }
                peak = peak.max(budget.peak());
            }
            assert_eq!(matched, 10_000);
            if sample > 0 {
                elapsed.push(start.elapsed().as_secs_f64());
            }
        }
        elapsed.sort_by(f64::total_cmp);
        let p50 = elapsed[SAMPLES / 2];
        let p95 = elapsed[(SAMPLES * 95).div_ceil(100) - 1];
        let p99 = elapsed[(SAMPLES * 99).div_ceil(100) - 1];
        println!(
            "{name},{:.3},{:.3},{:.3},{:.0},{peak}",
            p50 * 1000.0,
            p95 * 1000.0,
            p99 * 1000.0,
            ROWS as f64 / p50
        );
    }
    drop(snapshot);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}
