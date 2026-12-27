//! Opt-in multi-hundred-gigabyte dataset acceptance test.
//!
//! Run manually with a bounded RSS target, for example:
//! `RUSQL_BIG_ROWS=100000000 RUSQL_BIG_ROW_BYTES=1024 RUSQL_BIG_RSS_MIB=128 \
//!  cargo test --release --test disk_large_dataset -- --ignored --nocapture`
use rusql::{Database, Value};
use std::time::Instant;

fn status_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name != field {
            return None;
        }
        value.split_whitespace().next()?.parse().ok()
    })
}

#[test]
#[ignore]
fn multi_hundred_gigabyte_dataset_under_rss_ceiling() {
    let rows: u64 = std::env::var("RUSQL_BIG_ROWS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000_000);
    let row_bytes: usize = std::env::var("RUSQL_BIG_ROW_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1024);
    let rss_limit_mib: u64 = std::env::var("RUSQL_BIG_RSS_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(128);
    let directory = std::env::var_os("RUSQL_TEMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("rusql-big-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("big.db");
    let body = "x".repeat(row_bytes);
    let started = Instant::now();
    let mut db = Database::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE big(id INTEGER PRIMARY KEY, bucket INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE INDEX big_bucket ON big(bucket);",
    )
    .unwrap();
    let mut inserted = 0u64;
    while inserted < rows {
        let chunk = (rows - inserted).min(2000);
        db.begin().unwrap();
        for offset in 0..chunk {
            let id = inserted + offset + 1;
            db.execute_params(
                "INSERT INTO big VALUES(?1, ?2, ?3)",
                &[
                    Value::Integer(id as i64),
                    Value::Integer((id % 4096) as i64),
                    Value::Text(body.clone()),
                ],
            )
            .unwrap();
        }
        db.commit().unwrap();
        inserted += chunk;
        if let Some(rss) = status_kib("VmRSS") {
            assert!(
                rss <= rss_limit_mib * 1024 + 16 * 1024,
                "RSS {rss} KiB exceeded {rss_limit_mib} MiB ceiling"
            );
        }
    }
    db.checkpoint().unwrap();
    let count = db
        .query("SELECT COUNT(*) FROM big WHERE bucket = 7")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let expected = (0..rows).filter(|id| (id + 1) % 4096 == 7).count() as i64;
    assert_eq!(count, vec![Value::Integer(expected)]);
    let verify = db.verify_storage().unwrap();
    assert!(verify.is_ok(), "{}", verify.render());
    let compact = directory.join("compact.db");
    db.vacuum(&compact).unwrap();
    drop(db);
    let reopened = Database::open_read_only(&compact).unwrap();
    assert!(reopened.resource_stats().cache_limit_bytes > 0);
    let report = Database::recovery_report_file(&compact).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    eprintln!(
        "big dataset rows={rows} row_bytes={row_bytes} elapsed={:?}",
        started.elapsed()
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&directory);
}
