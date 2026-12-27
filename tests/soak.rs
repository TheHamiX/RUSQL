//! Configurable mixed workload soak test with periodic reopen/verification.
//!
//! Run manually with:
//! `RUSQL_SOAK_SECONDS=3600 cargo test --release --test soak -- --ignored --nocapture`
use rusql::{Database, Value};
use std::time::{Duration, Instant};

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name != "VmRSS" {
                    return None;
                }
                value.split_whitespace().next()?.parse().ok()
            })
        })
        .unwrap_or(0)
}

#[test]
#[ignore]
fn mixed_workload_soak_reports_growth_and_errors() {
    let seconds: u64 = std::env::var("RUSQL_SOAK_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    let directory = std::env::temp_dir().join(format!("rusql-soak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("soak.db");
    let mut db = Database::open_multi_writer(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE s(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, pad TEXT NOT NULL);
         CREATE INDEX s_v ON s(v);",
    )
    .unwrap();
    for id in 1..=100i64 {
        db.execute_params(
            "INSERT INTO s VALUES(?, ?, ?)",
            &[
                Value::Integer(id),
                Value::Integer(0),
                Value::Text("seed".into()),
            ],
        )
        .unwrap();
    }
    let started = Instant::now();
    let initial_rss = rss_kib();
    let mut iterations = 0u64;
    let mut errors = 0u64;
    let mut peak_rss = initial_rss;
    let mut peer = db.connect().unwrap();
    while started.elapsed() < Duration::from_secs(seconds) {
        iterations += 1;
        let value = (iterations % 1000) as i64;
        db.begin().unwrap();
        db.execute_params(
            "UPDATE s SET v = ?, pad = ? WHERE id = ?",
            &[
                Value::Integer(value),
                Value::Text(format!("pad-{iterations}")),
                Value::Integer((iterations % 100) as i64 + 1),
            ],
        )
        .unwrap();
        if let Err(error) = db.commit() {
            // A conflicting peer may win first-committer-wins; rollback is expected.
            let _ = db.rollback();
            if error.kind != rusql::v2::ErrorKind::RetryConflict {
                errors += 1;
                eprintln!("commit error: {error}");
            }
        }
        if iterations % 50 == 0 {
            peer.execute_params(
                "UPDATE s SET v = ? WHERE id = ?",
                &[
                    Value::Integer(value),
                    Value::Integer((iterations % 100) as i64 + 1),
                ],
            )
            .unwrap();
        }
        if iterations % 200 == 0 {
            db.checkpoint().unwrap();
        }
        if iterations % 500 == 0 {
            let report = db.verify_storage().unwrap();
            if !report.is_ok() {
                eprintln!("verify failed: {}", report.render());
                errors += 1;
            }
            drop(peer);
            drop(db);
            db = Database::open_multi_writer(&path).unwrap();
            peer = db.connect().unwrap();
            peak_rss = peak_rss.max(rss_kib());
            let bytes: u64 = ["", ".pages", ".checkpoint"]
                .iter()
                .map(|suffix| {
                    std::fs::metadata(rusql::storage::wal::sidecar(&path, suffix))
                        .map(|meta| meta.len())
                        .unwrap_or(0)
                })
                .sum();
            println!(
                "soak iteration={iterations} elapsed={:?} rss_kib={} peak_rss_kib={} bytes={} errors={}",
                started.elapsed(),
                rss_kib(),
                peak_rss,
                bytes,
                errors
            );
        }
    }
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
    assert_eq!(errors, 0, "soak recorded {errors} errors");
    drop((peer, db));
    let _ = std::fs::remove_dir_all(&directory);
}
