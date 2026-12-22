//! Single-table scale and recovery check. Run on real storage via TMPDIR.
//! cargo run --release --example bench_scale -- 1000000 20000 5000 64
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::{Database, Row, Value};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn row(id: i64) -> Row {
    vec![
        Value::Integer(id),
        Value::Text(format!("member-{id:08}")),
        Value::Integer(id * 17 % 10007),
    ]
}
fn start() -> Instant {
    reset_io_counters();
    reset_cache_counters();
    Instant::now()
}
fn report(name: &str, count: i64, since: Instant) {
    let seconds = since.elapsed().as_secs_f64();
    let io = io_counters();
    let (hits, misses) = cache_counters();
    println!("{name} count={count} seconds={seconds:.6} ops_s={:.0} read_bytes={} written_bytes={} cache_hits={hits} cache_misses={misses}", count as f64 / seconds, io.read_bytes, io.write_bytes);
}
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut arg = |default| -> Result<i64> {
        let value = args
            .next()
            .map(|value| value.parse())
            .transpose()?
            .unwrap_or(default);
        if !(1..=100_000_000).contains(&value) {
            return Err("counts must be in 1..=100000000".into());
        }
        Ok(value)
    };
    let rows = arg(1_000_000)?;
    let lookups = arg(20_000)?;
    let prepared = arg(5_000)?;
    let cache_pages = usize::try_from(arg(64)?)?;
    if args.next().is_some() {
        return Err("usage: bench_scale [rows [lookups [prepared_inserts [cache_pages]]]]".into());
    }
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("rusql-scale-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let dir = Scratch(dir);
    let path = dir.0.join("database");
    let mut options = Database::default_options();
    options.pager_options.cache_pages = cache_pages;
    println!(
        "rows={rows} lookups={lookups} prepared={prepared} cache_pages={cache_pages} seed=20261222"
    );
    let mut db = Database::open_with_options(&path, options.clone())?;
    db.execute_sql(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, score INT NOT NULL)",
    )?;
    let begin = start();
    assert_eq!(
        db.bulk_insert("users", &[], (1..=rows).map(|id| Ok(row(id))))?,
        rows as usize
    );
    report("bulk_insert_and_commit", rows, begin);
    let insert = db.prepare("INSERT INTO users VALUES(?1, ?2, ?3)")?;
    let begin = start();
    db.begin()?;
    for id in rows + 1..=rows + prepared {
        db.execute_prepared(&insert, &row(id))?;
    }
    db.commit()?;
    report("prepared_insert_and_commit", prepared, begin);
    let total = rows + prepared;
    let sequence = db.snapshot()?.commit_seq();
    drop(db);
    let begin = start();
    let db = Database::open_with_options(&path, options.clone())?;
    assert_eq!(db.snapshot()?.commit_seq(), sequence);
    report("reopen_wal", 1, begin);
    let select = db.prepare("SELECT name,score FROM users WHERE id=?1")?;
    for random in [false, true] {
        let mut state = 20261222_u64;
        let begin = start();
        for i in 0..lookups {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let id = 1 + if random {
                (state % rows as u64) as i64
            } else {
                i % rows
            };
            let mut cursor = db.query_prepared(&select, &[Value::Integer(id)])?;
            let answer = cursor.next().ok_or("missing lookup")??;
            assert_eq!(answer, &row(id)[1..]);
            assert!(cursor.next().is_none());
        }
        report(
            if random {
                "verified_random"
            } else {
                "verified_sequential"
            },
            lookups,
            begin,
        );
    }
    let begin = start();
    db.checkpoint()?;
    report("checkpoint", 1, begin);
    drop(db);
    let begin = start();
    let db = Database::open_with_options(&path, options)?;
    let snapshot = db.snapshot()?;
    assert_eq!(snapshot.commit_seq(), sequence);
    assert_eq!(snapshot.resident_row_count(), 0);
    let mut count = 0;
    for item in snapshot.scan_table("users")? {
        let (rid, stored) = item?;
        count += 1;
        assert_eq!(rid, count as u64);
        assert_eq!(stored, row(count));
    }
    assert_eq!(count, total);
    report("reopen_and_verify_all", count, begin);
    let bytes = std::fs::read_dir(&dir.0)?.try_fold(0u64, |n, entry| -> std::io::Result<u64> {
        Ok(n + entry?.metadata()?.len())
    })?;
    println!(
        "verified_rows={total} generation={sequence} disk_bytes={bytes} bytes_per_row={:.2}",
        bytes as f64 / total as f64
    );
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(high_water) = status.lines().find(|line| line.starts_with("VmHWM:")) {
            println!("{high_water}");
        }
    }
    Ok(())
}
