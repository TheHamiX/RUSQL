//! Within-engine ORDER BY benchmark: `cargo run --release --example bench_topk`.
//!
//! Compares unlimited stable ordering followed by Rust `take(10)` with SQL
//! `LIMIT 10` on identical prebuilt data. Preparation and inserts are not timed;
//! query execution, the same first-ten checksum, and result destruction are timed.
//! This measures this workload only, not performance against another database.

#![forbid(unsafe_code)]

use std::hint::black_box;
use std::process::Command;
use std::time::{Duration, Instant};

use rusql::{MemoryDatabase as Database, PreparedStatement, QueryResult, Value};

const ROWS: usize = 20_000;
const TOP_K: usize = 10;
const WARMUP_PAIRS: usize = 6;
const SAMPLE_PAIRS: usize = 21;
const FULL_SQL: &str =
    "SELECT id, sort_key, group_key FROM topk ORDER BY sort_key ASC, group_key DESC";
const LIMITED_SQL: &str =
    "SELECT id, sort_key, group_key FROM topk ORDER BY sort_key ASC, group_key DESC LIMIT 10";

fn checksum(rows: &[Vec<Value>]) -> u64 {
    rows.iter().take(TOP_K).fold(0_u64, |sum, row| {
        row.iter().fold(sum, |sum, value| {
            let Value::Integer(value) = value else {
                panic!("benchmark columns must be integers");
            };
            sum.rotate_left(7).wrapping_add(*value as u64)
        })
    })
}

fn select(db: &mut Database, statement: &PreparedStatement) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_prepared(statement, &[]).unwrap() else {
        panic!("expected SELECT");
    };
    rows
}

fn sample(db: &mut Database, statement: &PreparedStatement) -> (Duration, u64) {
    let start = Instant::now();
    let result = db.execute_prepared(statement, &[]).unwrap();
    let QueryResult::Select { rows, .. } = &result else {
        panic!("expected SELECT");
    };
    let sum = black_box(checksum(rows));
    // Destruction is included for both paths, including all unconsumed full rows.
    drop(result);
    (start.elapsed(), sum)
}

fn summarize(samples: &[Duration]) -> (Duration, Duration) {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    // Nearest-rank 95th percentile, not an interpolated estimate.
    let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
    (median, p95)
}

fn context() {
    println!("Within-engine full-sort versus top-k workload");
    println!(
        "host: {}-{}, logical CPUs available: {}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        std::thread::available_parallelism().map_or(1, usize::from)
    );
    for (program, args) in [
        ("rustc", vec!["--version", "--verbose"]),
        ("uname", vec!["-a"]),
    ] {
        if let Ok(output) = Command::new(program).args(args).output() {
            if output.status.success() {
                println!("{}", String::from_utf8_lossy(&output.stdout).trim());
            }
        }
    }
    if cfg!(debug_assertions) {
        eprintln!("Use --release for meaningful timings; this build has debug assertions enabled.");
    }
}

fn main() {
    context();
    let mut db = Database::new();
    db.execute_atomic("CREATE TABLE topk (id INTEGER, sort_key INTEGER, group_key INTEGER)")
        .unwrap();

    // Keep source construction below the default query row budget. Build every
    // INSERT before executing batches; no data or SQL construction is timed.
    let mut batches = Vec::new();
    let mut expected = Vec::with_capacity(ROWS);
    for start in (0..ROWS).step_by(200) {
        let mut sql = String::from("INSERT INTO topk VALUES ");
        for id in start..(start + 200).min(ROWS) {
            // Scrambled keys with duplicates on both ORDER BY expressions.
            let sort_key = ((id * 48_271 + 17) % 20_011) % 257;
            let group_key = id % 13;
            if id != start {
                sql.push(',');
            }
            sql.push_str(&format!("({id}, {sort_key}, {group_key})"));
            expected.push(vec![
                Value::Integer(id as i64),
                Value::Integer(sort_key as i64),
                Value::Integer(group_key as i64),
            ]);
        }
        batches.push(sql);
    }
    for sql in &batches {
        db.execute_atomic(sql).unwrap();
    }
    drop(batches);
    // Independently check the encounter-stable first ten outside the timers.
    expected.sort_by(|a, b| a[1].cmp(&b[1]).then_with(|| b[2].cmp(&a[2])));
    expected.truncate(TOP_K);
    let expected_checksum = checksum(&expected);
    let full = db.prepare(FULL_SQL).unwrap();
    let limited = db.prepare(LIMITED_SQL).unwrap();
    let full_rows = select(&mut db, &full);
    let limited_rows = select(&mut db, &limited);
    assert_eq!(full_rows.len(), ROWS);
    assert_eq!(limited_rows.len(), TOP_K);
    assert_eq!(&full_rows[..TOP_K], limited_rows.as_slice());
    assert_eq!(limited_rows, expected);
    assert_eq!(checksum(&full_rows), expected_checksum);
    drop(full_rows);
    drop(limited_rows);

    for pair in 0..WARMUP_PAIRS {
        let statements = if pair % 2 == 0 {
            [&full, &limited]
        } else {
            [&limited, &full]
        };
        for statement in statements {
            assert_eq!(sample(&mut db, statement).1, expected_checksum);
        }
    }

    let mut full_samples = Vec::with_capacity(SAMPLE_PAIRS);
    let mut limited_samples = Vec::with_capacity(SAMPLE_PAIRS);
    let mut full_checksum = 0_u64;
    let mut limited_checksum = 0_u64;
    for pair in 0..SAMPLE_PAIRS {
        let (full_sample, limited_sample) = if pair % 2 == 0 {
            let full_sample = sample(&mut db, &full);
            (full_sample, sample(&mut db, &limited))
        } else {
            let limited_sample = sample(&mut db, &limited);
            (sample(&mut db, &full), limited_sample)
        };
        assert_eq!(full_sample.1, expected_checksum);
        assert_eq!(limited_sample.1, expected_checksum);
        full_checksum = full_checksum.wrapping_add(full_sample.1);
        limited_checksum = limited_checksum.wrapping_add(limited_sample.1);
        full_samples.push(full_sample.0);
        limited_samples.push(limited_sample.0);
    }
    assert_eq!(full_checksum, limited_checksum);

    println!("rows={ROWS}, k={TOP_K}, warmup pairs={WARMUP_PAIRS}, measured pairs={SAMPLE_PAIRS}");
    println!("Prepared SQL; alternating execution order; checksum and result drop timed for both.");
    println!("full SQL: {FULL_SQL}");
    println!("limited SQL: {LIMITED_SQL}");
    println!("sample     full ORDER BY + Rust take(10) (ms)     LIMIT 10 (ms)");
    for (index, (full, limited)) in full_samples.iter().zip(&limited_samples).enumerate() {
        println!(
            "{:>6} {:>37.3} {:>17.3}",
            index + 1,
            full.as_secs_f64() * 1e3,
            limited.as_secs_f64() * 1e3
        );
    }
    let (full_median, full_p95) = summarize(&full_samples);
    let (limited_median, limited_p95) = summarize(&limited_samples);
    println!(
        "full-sort median={:.3} ms, p95={:.3} ms",
        full_median.as_secs_f64() * 1e3,
        full_p95.as_secs_f64() * 1e3
    );
    println!(
        "top-k median={:.3} ms, p95={:.3} ms",
        limited_median.as_secs_f64() * 1e3,
        limited_p95.as_secs_f64() * 1e3
    );
    println!(
        "Within-engine full-sort/top-k median ratio: {:.3}x for this workload only.",
        full_median.as_secs_f64() / limited_median.as_secs_f64()
    );
    println!("Equal first-ten checksums: {full_checksum} / {limited_checksum}");
    println!("Single-host observations; no comparison with other databases or guaranteed speedup.");
}
