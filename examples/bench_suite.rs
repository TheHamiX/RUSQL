//! Reproducible disk benchmark suite with an optional SQLite comparison.
//!
//! The suite builds the same dataset and runs the same workloads against RUSQL
//! and, when a Python driver is supplied, against SQLite's standard `sqlite3`
//! module. It writes a dated Markdown report with throughput, P50/P95/P99
//! latency, write volume, write amplification, disk usage, page-cache hit ratio
//! and cross-engine checksums.
//!
//! Every timing in the report is one run on one host. It is not a claim of a
//! guaranteed speedup and it does not predict other hardware, other data sizes
//! or future revisions.
//!
//! ```text
//! cargo run --release --example bench_suite -- \
//!     --profile ci --seed 20261222 --date 2026-12-22 \
//!     --sqlite-driver benchmarks/sqlite_driver.py \
//!     --report docs/benchmarks/2026-12-22-bench-suite-ci.md
//! ```

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::storage::wal::sidecar;
use rusql::{Database, DatabaseResult, PreparedStatement, QueryResult, Row, Value};

type Fail = Box<dyn StdError>;

const DB: &str = "bench.db";
const PRIME: u64 = 0x9e37_79b9_7f4a_7c15;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const SIDECARS: [&str; 9] = [
    "",
    ".lock",
    ".checkpoint",
    ".pages",
    ".pages.root",
    ".pages.lock",
    ".journal",
    ".migration-incomplete",
    ".wal",
];
const SCHEMA: &str = "\
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, group_id INTEGER NOT NULL, score REAL NOT NULL);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, amount REAL NOT NULL, note TEXT NOT NULL);
CREATE TABLE events (id INTEGER PRIMARY KEY, payload TEXT NOT NULL, at INTEGER NOT NULL);
CREATE INDEX users_group_idx ON users (group_id, score);
CREATE INDEX orders_user_idx ON orders (user_id);
";
const SQL_POINT: &str = "SELECT name, score FROM users WHERE id = ?1";
const SQL_INDEX_SCAN: &str =
    "SELECT count(*), min(score), max(score) FROM users WHERE group_id = ?1";
const SQL_JOIN: &str = "SELECT count(*), min(o.amount), max(o.amount) FROM orders o JOIN users u ON u.id = o.user_id WHERE u.group_id = ?1";
const SQL_AGGREGATE: &str = "SELECT group_id, count(*), min(score), max(score) FROM users GROUP BY group_id ORDER BY group_id";
const SQL_SORT: &str = "SELECT id, score FROM users ORDER BY score DESC, id";
const SQL_WINDOW: &str = "SELECT group_id, id, ROW_NUMBER() OVER (PARTITION BY group_id ORDER BY score DESC, id) AS rn FROM users";
const SQL_INSERT_EVENT: &str = "INSERT INTO events (id, payload, at) VALUES (?1, ?2, ?3)";
const SQL_UPDATE_USER: &str = "UPDATE users SET score = score + 0.5 WHERE id = ?1";
const SQL_DELETE_EVENT: &str = "DELETE FROM events WHERE id = ?1";
const VERIFY_EVENTS: &str =
    "SELECT count(*), min(id), max(id), min(payload), max(payload) FROM events";
const VERIFY_USERS: &str = "SELECT count(*), min(score), max(score) FROM users";

const USAGE: &str = "\
usage: bench_suite [options]

  --profile smoke|ci|local   workload size preset (default: ci)
  --rows N                   override the preset table size
  --samples N                override the measured samples per workload
  --warmup N                 override the discarded warmup samples
  --batch N                  override the operations in one sample
  --seed N                   access-pattern seed (default: 20261222)
  --date YYYY-MM-DD          report date (default: the current UTC date)
  --sqlite-driver PATH       run the SQLite comparison through this driver
  --python CMD               interpreter for the driver (default: python3)
  --report PATH              write the Markdown report here, else stdout
  --require-sqlite           fail instead of continuing without the comparison
  --keep                     keep the benchmark scratch directory
";

fn main() {
    if let Err(error) = run() {
        eprintln!("bench_suite: {error}");
        std::process::exit(1);
    }
}

fn fail(message: impl Into<String>) -> Fail {
    Box::new(std::io::Error::other(message.into()))
}

// ---------------------------------------------------------------- arguments

#[derive(Clone, Copy)]
struct Profile {
    name: &'static str,
    rows: usize,
    samples: usize,
    warmup: usize,
    batch: usize,
}

impl Profile {
    fn named(name: &str) -> Option<Self> {
        match name {
            "smoke" => Some(Self {
                name: "smoke",
                rows: 400,
                samples: 5,
                warmup: 1,
                batch: 10,
            }),
            "ci" => Some(Self {
                name: "ci",
                rows: 1_000,
                samples: 11,
                warmup: 2,
                batch: 25,
            }),
            "local" => Some(Self {
                name: "local",
                rows: 10_000,
                samples: 31,
                warmup: 5,
                batch: 100,
            }),
            _ => None,
        }
    }

    fn validate(self) -> std::result::Result<Self, Fail> {
        if self.samples == 0 {
            return Err(fail("--samples must be at least 1"));
        }
        if self.batch == 0 {
            return Err(fail("--batch must be at least 1"));
        }
        if self.rows < 64 {
            return Err(fail("--rows must be at least 64 for the group workloads"));
        }
        // The delete workload removes one fresh row per statement, so warmup and
        // measured samples together must stay inside a single seeded table.
        let units = self
            .warmup
            .checked_add(self.samples)
            .and_then(|count| count.checked_mul(self.batch))
            .ok_or_else(|| fail("benchmark iteration count overflows usize"))?;
        if units > self.rows {
            let name = self.name;
            let rounds = self.warmup + self.samples;
            let batch = self.batch;
            let rows = self.rows;
            let message = format!("profile {name}: needs rows >= {units} for {rounds} samples of {batch} statements, got {rows}");
            return Err(fail(message));
        }
        Ok(self)
    }
}

struct Args {
    profile: String,
    rows: Option<usize>,
    samples: Option<usize>,
    warmup: Option<usize>,
    batch: Option<usize>,
    seed: u64,
    date: Option<String>,
    sqlite_driver: Option<PathBuf>,
    python: String,
    report: Option<PathBuf>,
    require_sqlite: bool,
    keep: bool,
}

fn take(it: &mut impl Iterator<Item = String>, flag: &str) -> std::result::Result<String, Fail> {
    it.next()
        .ok_or_else(|| fail(format!("{flag} needs a value\n\n{USAGE}")))
}

fn take_number<T: std::str::FromStr>(
    it: &mut impl Iterator<Item = String>,
    flag: &str,
) -> std::result::Result<T, Fail> {
    let raw = take(it, flag)?;
    raw.parse()
        .map_err(|_| fail(format!("{flag} expects a number, got {raw}")))
}

fn parse_args() -> std::result::Result<Args, Fail> {
    let mut args = Args {
        profile: "ci".to_string(),
        rows: None,
        samples: None,
        warmup: None,
        batch: None,
        seed: 20_261_222,
        date: None,
        sqlite_driver: None,
        python: "python3".to_string(),
        report: None,
        require_sqlite: false,
        keep: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--profile" => args.profile = take(&mut it, &flag)?,
            "--rows" => args.rows = Some(take_number(&mut it, &flag)?),
            "--samples" => args.samples = Some(take_number(&mut it, &flag)?),
            "--warmup" => args.warmup = Some(take_number(&mut it, &flag)?),
            "--batch" => args.batch = Some(take_number(&mut it, &flag)?),
            "--seed" => args.seed = take_number(&mut it, &flag)?,
            "--date" => args.date = Some(take(&mut it, &flag)?),
            "--sqlite-driver" => args.sqlite_driver = Some(PathBuf::from(take(&mut it, &flag)?)),
            "--python" => args.python = take(&mut it, &flag)?,
            "--report" => args.report = Some(PathBuf::from(take(&mut it, &flag)?)),
            "--require-sqlite" => args.require_sqlite = true,
            "--keep" => args.keep = true,
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(fail(format!("unknown argument {other}\n\n{USAGE}"))),
        }
    }
    Ok(args)
}

fn profile(args: &Args) -> std::result::Result<Profile, Fail> {
    let name = args.profile.as_str();
    let mut profile =
        Profile::named(name).ok_or_else(|| fail(format!("unknown profile {name}")))?;
    if let Some(rows) = args.rows {
        profile.rows = rows;
    }
    if let Some(samples) = args.samples {
        profile.samples = samples;
    }
    if let Some(warmup) = args.warmup {
        profile.warmup = warmup;
    }
    if let Some(batch) = args.batch {
        profile.batch = batch;
    }
    profile.validate()
}

// ---------------------------------------------------------------- checksums

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// One value's contribution. The SQLite driver computes the same numbers, so a
/// mismatch means the two engines did not perform the same logical work.
fn mix(value: &Value) -> u64 {
    match value {
        Value::Null => PRIME,
        Value::Boolean(flag) => u64::from(*flag),
        Value::Integer(number) => *number as u64,
        Value::Real(number) => number.to_bits(),
        Value::Text(text) => fnv(text.as_bytes()),
        Value::Blob(bytes) => fnv(bytes),
    }
}

/// Row order is deliberately irrelevant: rows are summed, values inside a row
/// are chained. Aggregates and window functions may then return rows in any
/// engine order without breaking cross-engine equality.
fn feed_row(acc: u64, row: &[Value]) -> u64 {
    let hash = row.iter().fold(0u64, |inner, value| {
        inner.wrapping_mul(31).wrapping_add(mix(value))
    });
    acc.wrapping_add(hash)
}

fn affected(result: &QueryResult) -> u64 {
    match result {
        QueryResult::Command { affected, .. } => *affected as u64,
        QueryResult::Select { rows, .. } => rows.len() as u64,
    }
}

// ------------------------------------------------------------------- metrics

#[derive(Clone, Copy, Default)]
struct Counters {
    write_bytes: u64,
    cache_hits: u64,
    cache_misses: u64,
}

fn counters() -> Counters {
    let io = io_counters();
    let (cache_hits, cache_misses) = cache_counters();
    Counters {
        // The process-wide counter is the comparable one: the SQLite driver
        // reads the same `/proc/self/io` field for its own process. On a
        // platform without `/proc`, the engine's own backend counters are the
        // honest fallback and the driver reports nothing.
        write_bytes: proc_write_bytes().unwrap_or(io.write_bytes),
        cache_hits,
        cache_misses,
    }
}

#[derive(Clone, Copy, Default)]
struct Unit {
    checksum: u64,
    logical_bytes: u64,
}

fn read_unit(checksum: u64) -> Unit {
    Unit {
        checksum,
        logical_bytes: 0,
    }
}

fn write_unit(checksum: u64, logical_bytes: u64) -> Unit {
    Unit {
        checksum,
        logical_bytes,
    }
}

/// Runs `warmup + samples` units in order. `prepare` runs outside the timer and
/// is where a fresh destination is built; `unit` is the measured work.
fn measure<P, F>(profile: &Profile, mut prepare: P, mut unit: F) -> (Vec<u64>, Unit)
where
    P: FnMut(usize),
    F: FnMut(usize) -> Unit,
{
    let total = profile.warmup + profile.samples;
    let mut samples = Vec::with_capacity(profile.samples);
    let mut measured = Unit::default();
    for index in 0..total {
        prepare(index);
        if index < profile.warmup {
            unit(index);
            continue;
        }
        let start = Instant::now();
        let value = unit(index);
        samples.push(start.elapsed().as_nanos() as u64);
        measured.checksum = measured.checksum.wrapping_add(value.checksum);
        measured.logical_bytes += value.logical_bytes;
    }
    (samples, measured)
}

struct Outcome {
    name: &'static str,
    unit_ops: u64,
    samples_ns: Vec<u64>,
    checksum: u64,
    write_bytes: u64,
    logical_bytes: u64,
    disk_bytes: u64,
    cache_hits: u64,
    cache_misses: u64,
}

impl Outcome {
    fn p50(&self) -> u64 {
        percentile(&self.samples_ns, 50)
    }

    fn p95(&self) -> u64 {
        percentile(&self.samples_ns, 95)
    }

    fn p99(&self) -> u64 {
        percentile(&self.samples_ns, 99)
    }

    fn ops(&self) -> u64 {
        self.unit_ops * self.samples_ns.len() as u64
    }

    fn throughput(&self) -> f64 {
        let total_ns: u64 = self.samples_ns.iter().sum();
        if total_ns == 0 {
            return 0.0;
        }
        self.ops() as f64 * 1e9 / total_ns as f64
    }
}

/// Nearest-rank percentile: the `ceil(p/100 * n)`-th smallest sample.
fn percentile(samples: &[u64], percent: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = (percent * sorted.len()).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

fn finish(
    name: &'static str,
    unit_ops: u64,
    samples: Vec<u64>,
    unit: Unit,
    disk_bytes: u64,
    before: Counters,
) -> Outcome {
    let after = counters();
    Outcome {
        name,
        unit_ops,
        samples_ns: samples,
        checksum: unit.checksum,
        write_bytes: after.write_bytes.saturating_sub(before.write_bytes),
        logical_bytes: unit.logical_bytes,
        disk_bytes,
        cache_hits: after.cache_hits.saturating_sub(before.cache_hits),
        cache_misses: after.cache_misses.saturating_sub(before.cache_misses),
    }
}

// -------------------------------------------------------------------- dataset

/// Sum of the value payload bytes of the seeded dataset. Text lengths are fixed
/// by zero padding, so both engines agree without scanning the tables.
fn payload_bytes(rows: usize) -> u64 {
    let rows = rows as u64;
    // users: 8-byte id, 11-byte "user-000000", 8-byte group, 8-byte score.
    // orders: 8-byte id, 8-byte user, 8-byte amount, 12-byte "order-000000".
    // events: 8-byte id, 12-byte "event-000000", 8-byte at.
    rows * (8 + 11 + 8 + 8) + rows * (8 + 8 + 8 + 12) + rows * (8 + 12 + 8)
}

/// Deterministic slot below `modulus`, identical in the SQLite driver.
fn slot(index: usize, step: usize, strides: (u64, u64), seed: u64, modulus: u64) -> u64 {
    let from_index = (index as u64).wrapping_mul(strides.0);
    let from_step = (step as u64).wrapping_mul(strides.1);
    ((u128::from(from_index) + u128::from(from_step) + u128::from(seed)) % u128::from(modulus))
        as u64
}

fn user_row(index: usize) -> Row {
    vec![
        Value::Integer(index as i64),
        Value::Text(format!("user-{index:06}")),
        Value::Integer((index % 64) as i64),
        Value::Real(index as f64 * 0.5),
    ]
}

fn order_row(index: usize, rows: usize) -> Row {
    let user_id = 1 + slot(index, 0, (7_919, 1), 0, rows as u64);
    vec![
        Value::Integer(index as i64),
        Value::Integer(user_id as i64),
        Value::Real(index as f64 * 0.25),
        Value::Text(format!("order-{index:06}")),
    ]
}

fn event_row(index: usize) -> Row {
    vec![
        Value::Integer(index as i64),
        Value::Text(format!("event-{index:06}")),
        Value::Integer(index as i64),
    ]
}

fn seed_database(dir: &Path, profile: &Profile) -> DatabaseResult<Database> {
    let mut db = Database::open(dir.join(DB))?;
    db.execute_atomic(SCHEMA)?;
    let rows = profile.rows;
    let users = (1..=rows).map(|index| Ok(user_row(index)));
    db.bulk_insert("users", &[], users)?;
    let orders = (1..=rows).map(|index| Ok(order_row(index, rows)));
    db.bulk_insert("orders", &[], orders)?;
    let events = (1..=rows).map(|index| Ok(event_row(index)));
    db.bulk_insert("events", &[], events)?;
    Ok(db)
}

fn verify(db: &Database, sql: &str) -> u64 {
    let mut cursor = db.query(sql).expect("verify query");
    let mut acc = 0u64;
    for row in &mut cursor {
        acc = feed_row(acc, &row.expect("verify row"));
    }
    acc
}

// ------------------------------------------------------------- read workloads

fn bench_read_seq(db: &Database, dir: &Path, profile: &Profile, seed: u64) -> Outcome {
    let stmt = db.prepare(SQL_POINT).expect("prepare point lookup");
    let before = counters();
    let rows = profile.rows as u64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            let mut acc = 0u64;
            for step in 0..batch {
                let position = slot(index, step, (batch as u64, 1), seed, rows);
                let mut cursor = db
                    .query_prepared(&stmt, &[Value::Integer((position + 1) as i64)])
                    .expect("point lookup");
                let row = cursor.next().expect("row").expect("row");
                acc = feed_row(acc, &row);
            }
            read_unit(acc)
        },
    );
    finish(
        "read_seq",
        profile.batch as u64,
        samples,
        unit,
        dir_bytes(dir),
        before,
    )
}

fn bench_read_random(db: &Database, dir: &Path, profile: &Profile, seed: u64) -> Outcome {
    let stmt = db.prepare(SQL_POINT).expect("prepare point lookup");
    let before = counters();
    let rows = profile.rows as u64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            let mut acc = 0u64;
            for step in 0..batch {
                let position = slot(index, step, (7_919, 104_729), seed, rows);
                let mut cursor = db
                    .query_prepared(&stmt, &[Value::Integer((position + 1) as i64)])
                    .expect("point lookup");
                let row = cursor.next().expect("row").expect("row");
                acc = feed_row(acc, &row);
            }
            read_unit(acc)
        },
    );
    finish(
        "read_random",
        profile.batch as u64,
        samples,
        unit,
        dir_bytes(dir),
        before,
    )
}

fn bench_index_scan(db: &Database, dir: &Path, profile: &Profile, seed: u64) -> Outcome {
    let stmt = db.prepare(SQL_INDEX_SCAN).expect("prepare index scan");
    let before = counters();
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            let mut acc = 0u64;
            for step in 0..batch {
                let group = slot(index, step, (31, 1), seed, 64);
                let mut cursor = db
                    .query_prepared(&stmt, &[Value::Integer(group as i64)])
                    .expect("index scan");
                for row in &mut cursor {
                    acc = feed_row(acc, &row.expect("row"));
                }
            }
            read_unit(acc)
        },
    );
    finish(
        "index_scan",
        profile.batch as u64,
        samples,
        unit,
        dir_bytes(dir),
        before,
    )
}

/// Whole-table analytical queries. One sample is one query, so latency and
/// throughput describe complete scans rather than single-row probes.
fn bench_query(
    db: &Database,
    dir: &Path,
    profile: &Profile,
    name: &'static str,
    sql: &str,
    binds_group: bool,
) -> Outcome {
    let stmt = db.prepare(sql).expect("prepare query");
    let before = counters();
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            let group = slot(index, 0, (31, 1), 0, 64) as i64;
            let mut acc = 0u64;
            let mut cursor = if binds_group {
                db.query_prepared(&stmt, &[Value::Integer(group)])
                    .expect("query")
            } else {
                db.query_prepared(&stmt, &[]).expect("query")
            };
            for row in &mut cursor {
                acc = feed_row(acc, &row.expect("row"));
            }
            read_unit(acc)
        },
    );
    finish(name, 1, samples, unit, dir_bytes(dir), before)
}

// ------------------------------------------------------------ write workloads

fn insert_event(db: &mut Database, stmt: &PreparedStatement, id: i64) -> (u64, u64) {
    let payload = format!("event-{id:06}");
    let logical = 8 + payload.len() as u64 + 8;
    let values = [Value::Integer(id), Value::Text(payload), Value::Integer(id)];
    let result = db.execute_prepared(stmt, &values).expect("insert");
    (affected(&result), logical)
}

fn bench_insert(dir: &Path, profile: &Profile) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_INSERT_EVENT).expect("prepare insert");
    let before = counters();
    let base = profile.rows as i64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            db.begin().expect("begin");
            let mut acc = 0u64;
            let mut logical = 0u64;
            for step in 0..batch {
                let id = base + (index * batch + step) as i64 + 1;
                let (rows, bytes) = insert_event(&mut db, &stmt, id);
                acc = acc.wrapping_add(rows);
                logical += bytes;
            }
            db.commit().expect("commit");
            write_unit(acc, logical)
        },
    );
    let checksum = verify(&db, VERIFY_EVENTS);
    drop(db);
    finish(
        "insert",
        profile.batch as u64,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_update(dir: &Path, profile: &Profile, seed: u64) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_UPDATE_USER).expect("prepare update");
    let before = counters();
    let rows = profile.rows as u64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            db.begin().expect("begin");
            let mut acc = 0u64;
            for step in 0..batch {
                let position = slot(index, step, (6_151, 769), seed, rows);
                let result = db
                    .execute_prepared(&stmt, &[Value::Integer((position + 1) as i64)])
                    .expect("update");
                acc = acc.wrapping_add(affected(&result));
            }
            db.commit().expect("commit");
            write_unit(acc, 16 * batch as u64)
        },
    );
    let checksum = verify(&db, VERIFY_USERS);
    drop(db);
    finish(
        "update",
        profile.batch as u64,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_delete(dir: &Path, profile: &Profile, seed: u64) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_DELETE_EVENT).expect("prepare delete");
    let before = counters();
    let rows = profile.rows as u64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            db.begin().expect("begin");
            let mut acc = 0u64;
            for step in 0..batch {
                let position = slot(index, step, (batch as u64, 1), seed, rows);
                let result = db
                    .execute_prepared(&stmt, &[Value::Integer((position + 1) as i64)])
                    .expect("delete");
                acc = acc.wrapping_add(affected(&result));
            }
            db.commit().expect("commit");
            write_unit(acc, 8 * batch as u64)
        },
    );
    let checksum = verify(&db, VERIFY_EVENTS);
    drop(db);
    finish(
        "delete",
        profile.batch as u64,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_wal_commit(dir: &Path, profile: &Profile) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_INSERT_EVENT).expect("prepare insert");
    let before = counters();
    let base = profile.rows as i64;
    let batch = profile.batch;
    let (samples, unit) = measure(
        profile,
        |_| {},
        |index| {
            let mut acc = 0u64;
            let mut logical = 0u64;
            for step in 0..batch {
                let id = base + (index * batch + step) as i64 + 1;
                // No explicit transaction: every statement pays a durable commit.
                let (rows, bytes) = insert_event(&mut db, &stmt, id);
                acc = acc.wrapping_add(rows);
                logical += bytes;
            }
            write_unit(acc, logical)
        },
    );
    let checksum = verify(&db, VERIFY_EVENTS);
    drop(db);
    finish(
        "wal_commit",
        profile.batch as u64,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_checkpoint(dir: &Path, profile: &Profile) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_INSERT_EVENT).expect("prepare insert");
    let before = counters();
    let base = profile.rows as i64;
    let batch = profile.batch;
    let total = profile.warmup + profile.samples;
    let mut samples = Vec::with_capacity(profile.samples);
    let mut logical = 0u64;
    for index in 0..total {
        // Grow the log to a comparable size before each measured checkpoint.
        for step in 0..batch {
            let id = base + (index * batch + step) as i64 + 1;
            insert_event(&mut db, &stmt, id);
        }
        if index < profile.warmup {
            db.checkpoint().expect("checkpoint");
            continue;
        }
        let start = Instant::now();
        db.checkpoint().expect("checkpoint");
        samples.push(start.elapsed().as_nanos() as u64);
        logical += payload_bytes(profile.rows);
    }
    let checksum = verify(&db, VERIFY_EVENTS);
    drop(db);
    finish(
        "checkpoint",
        1,
        samples,
        Unit {
            checksum,
            logical_bytes: logical,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_recovery(dir: &Path, copies: &Path, profile: &Profile) -> Outcome {
    let mut db = seed_database(dir, profile).expect("seed database");
    let stmt = db.prepare(SQL_INSERT_EVENT).expect("prepare insert");
    let source = dir.join(DB);
    let before = counters();
    let base = profile.rows as i64;
    let batch = profile.batch;
    let mut copied = 0u64;
    let mut last = None;
    let (samples, unit) = measure(
        profile,
        |index| {
            // Leave a log of durable commits, then copy the authoritative files.
            // The copy is outside the timer; only replay is measured.
            for step in 0..batch {
                let id = base + (index * batch + step) as i64 + 1;
                insert_event(&mut db, &stmt, id);
            }
            let copy = copies.join(format!("copy-{index}"));
            fs::create_dir_all(&copy).expect("copy directory");
            copy_authoritative(&source, &copy.join(DB));
            if index == 0 {
                copied = dir_bytes(&copy);
            }
            if index >= 2 {
                let _ = fs::remove_dir_all(copies.join(format!("copy-{}", index - 2)));
            }
            last = Some(index);
        },
        |index| {
            let path = copies.join(format!("copy-{index}")).join(DB);
            let recovered = Database::open(&path).expect("recover");
            let acc = verify(&recovered, VERIFY_EVENTS);
            drop(recovered);
            read_unit(acc)
        },
    );
    if let Some(index) = last {
        let _ = fs::remove_dir_all(copies.join(format!("copy-{index}")));
    }
    drop(db);
    finish("recovery", 1, samples, unit, copied, before)
}

fn bench_vacuum(dir: &Path, profile: &Profile) -> Outcome {
    let db = seed_database(dir, profile).expect("seed database");
    let before = counters();
    let mut last = None;
    let (samples, unit) = measure(
        profile,
        |index| {
            if index > 0 {
                remove_family(&dir.join(format!("vacuum-{}.db", index - 1)));
            }
            last = Some(index);
        },
        |index| {
            let destination = dir.join(format!("vacuum-{index}.db"));
            db.vacuum(&destination).expect("vacuum");
            write_unit(0, payload_bytes(profile.rows))
        },
    );
    let checksum = reopen_checksum(dir, "vacuum", last);
    finish(
        "vacuum",
        1,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_export(dir: &Path, profile: &Profile) -> Outcome {
    let db = seed_database(dir, profile).expect("seed database");
    let before = counters();
    let (samples, unit) = measure(
        profile,
        |index| {
            if index > 0 {
                let previous = dir.join(format!("export-{}.snapshot", index - 1));
                let _ = fs::remove_file(previous);
            }
        },
        |index| {
            let destination = dir.join(format!("export-{index}.snapshot"));
            db.export(&destination).expect("export");
            write_unit(0, payload_bytes(profile.rows))
        },
    );
    // The portable file is an interchange format, so the checksum describes the
    // state that was exported rather than the exported bytes.
    let checksum = verify(&db, VERIFY_EVENTS);
    drop(db);
    finish(
        "export",
        1,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

fn bench_import(dir: &Path, profile: &Profile) -> Outcome {
    let db = seed_database(dir, profile).expect("seed database");
    let source = dir.join("import-source.snapshot");
    db.export(&source).expect("export source");
    drop(db);
    let before = counters();
    let mut last = None;
    let (samples, unit) = measure(
        profile,
        |index| {
            if index > 0 {
                remove_family(&dir.join(format!("import-{}.db", index - 1)));
            }
            last = Some(index);
        },
        |index| {
            let destination = dir.join(format!("import-{index}.db"));
            let imported = Database::import(&source, &destination).expect("import");
            drop(imported);
            write_unit(0, payload_bytes(profile.rows))
        },
    );
    let checksum = reopen_checksum(dir, "import", last);
    finish(
        "import",
        1,
        samples,
        Unit {
            checksum,
            logical_bytes: unit.logical_bytes,
        },
        dir_bytes(dir),
        before,
    )
}

/// Reopen the last destination a copy workload produced and checksum it.
fn reopen_checksum(dir: &Path, prefix: &str, last: Option<usize>) -> u64 {
    let Some(index) = last else {
        return 0;
    };
    let path = dir.join(format!("{prefix}-{index}.db"));
    let copy = Database::open(path).expect("reopen copy");
    verify(&copy, VERIFY_EVENTS)
}

// ---------------------------------------------------------------- SQLite side

struct SqliteRun {
    samples_ns: Vec<u64>,
    checksum: u64,
    write_bytes: u64,
    logical_bytes: u64,
    disk_bytes: u64,
}

struct SqliteReport {
    meta: BTreeMap<String, String>,
    workloads: BTreeMap<String, SqliteRun>,
}

fn run_sqlite(
    driver: &Path,
    python: &str,
    profile: &Profile,
    seed: u64,
) -> std::result::Result<SqliteReport, Fail> {
    let rows = profile.rows.to_string();
    let samples = profile.samples.to_string();
    let warmup = profile.warmup.to_string();
    let batch = profile.batch.to_string();
    let seed_text = seed.to_string();
    let output = Command::new(python)
        .arg(driver)
        .arg("--rows")
        .arg(&rows)
        .arg("--samples")
        .arg(&samples)
        .arg("--warmup")
        .arg(&warmup)
        .arg("--batch")
        .arg(&batch)
        .arg("--seed")
        .arg(&seed_text)
        .output()
        .map_err(|error| fail(format!("cannot run {python}: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim().to_string();
        return Err(fail(format!("sqlite driver failed: {stderr}")));
    }
    parse_sqlite(&String::from_utf8_lossy(&output.stdout))
}

fn parse_sqlite(output: &str) -> std::result::Result<SqliteReport, Fail> {
    let mut meta = BTreeMap::new();
    let mut workloads = BTreeMap::new();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("@meta\t") {
            for field in rest.split('\t') {
                if let Some((key, value)) = field.split_once('=') {
                    meta.insert(key.to_string(), value.to_string());
                }
            }
        } else if let Some(rest) = line.strip_prefix("@workload\t") {
            let mut name = None;
            let mut checksum = None;
            let mut run = SqliteRun {
                samples_ns: Vec::new(),
                checksum: 0,
                write_bytes: 0,
                logical_bytes: 0,
                disk_bytes: 0,
            };
            for field in rest.split('\t') {
                let Some((key, value)) = field.split_once('=') else {
                    continue;
                };
                match key {
                    "name" => name = Some(value.to_string()),
                    "samples" => run.samples_ns = parse_samples(value)?,
                    "checksum" => checksum = Some(parse_number(value, "checksum")?),
                    "write_bytes" => run.write_bytes = value.parse().unwrap_or(0),
                    "logical_bytes" => run.logical_bytes = value.parse().unwrap_or(0),
                    "disk_bytes" => run.disk_bytes = value.parse().unwrap_or(0),
                    _ => {}
                }
            }
            let name = name.ok_or_else(|| fail("sqlite workload without a name"))?;
            run.checksum = checksum.ok_or_else(|| fail("sqlite workload without checksum"))?;
            if run.samples_ns.is_empty() || workloads.insert(name, run).is_some() {
                return Err(fail("missing SQLite samples or duplicate workload"));
            }
        }
    }
    if workloads.is_empty() {
        return Err(fail("sqlite driver returned no workloads"));
    }
    Ok(SqliteReport { meta, workloads })
}

fn parse_number(value: &str, field: &str) -> std::result::Result<u64, Fail> {
    value
        .parse()
        .map_err(|_| fail(format!("sqlite driver sent a bad {field}: {value}")))
}

fn parse_samples(value: &str) -> std::result::Result<Vec<u64>, Fail> {
    value
        .split(',')
        .map(|item| parse_number(item, "sample"))
        .collect()
}

// ------------------------------------------------------------------ filesystem

/// Copy the files that carry committed state: the log, its checkpoint root and
/// the page projection the published roots point into. Locks are left behind.
fn copy_authoritative(source: &Path, destination: &Path) {
    const STATEFUL: [&str; 4] = ["", ".checkpoint", ".pages", ".pages.root"];
    for suffix in STATEFUL {
        let from = if suffix.is_empty() {
            source.to_path_buf()
        } else {
            sidecar(source, suffix)
        };
        if !from.exists() {
            continue;
        }
        let to = if suffix.is_empty() {
            destination.to_path_buf()
        } else {
            sidecar(destination, suffix)
        };
        fs::copy(&from, &to).expect("copy database state");
    }
}

fn remove_family(path: &Path) {
    for suffix in SIDECARS {
        let target = if suffix.is_empty() {
            path.to_path_buf()
        } else {
            sidecar(path, suffix)
        };
        let _ = fs::remove_file(target);
    }
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            total += meta.len();
        } else if meta.is_dir() {
            total += dir_bytes(&entry.path());
        }
    }
    total
}

fn bench_dir(root: &Path, name: &str) -> std::result::Result<PathBuf, Fail> {
    let dir = root.join(name);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

// ------------------------------------------------------------ machine profile

fn read_proc(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn cpu_model() -> Option<String> {
    let text = read_proc("/proc/cpuinfo")?;
    let line = text.lines().find(|line| line.starts_with("model name"))?;
    let (_, value) = line.split_once(':')?;
    Some(value.trim().to_string())
}

fn mem_total_kb() -> Option<u64> {
    let text = read_proc("/proc/meminfo")?;
    let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn peak_rss_kb() -> Option<u64> {
    let text = read_proc("/proc/self/status")?;
    let line = text.lines().find(|line| line.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn proc_write_bytes() -> Option<u64> {
    let text = read_proc("/proc/self/io")?;
    let line = text.lines().find(|line| line.starts_with("write_bytes:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn kernel_release() -> Option<String> {
    read_proc("/proc/sys/kernel/osrelease").map(|text| text.trim().to_string())
}

fn rustc_version() -> Option<String> {
    let output = Command::new("rustc").arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.trim().to_string())
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

fn today_utc() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

// -------------------------------------------------------------------- report

fn ms(ns: u64) -> String {
    let value = ns as f64 / 1e6;
    format!("{value:.3}")
}

fn mib(bytes: u64) -> String {
    let value = bytes as f64 / (1024.0 * 1024.0);
    format!("{value:.2}")
}

fn rate(ops: f64) -> String {
    if ops < 1.0 {
        format!("{ops:.3}")
    } else {
        format!("{ops:.0}")
    }
}

fn amplification(write_bytes: u64, logical_bytes: u64) -> String {
    if logical_bytes == 0 {
        return "—".to_string();
    }
    let value = write_bytes as f64 / logical_bytes as f64;
    format!("{value:.2}")
}

fn cache_hit_ratio(hits: u64, misses: u64) -> String {
    let total = hits + misses;
    if total == 0 {
        return "—".to_string();
    }
    let value = hits as f64 * 100.0 / total as f64;
    format!("{value:.1}%")
}

fn micros_per_op(p50: u64, unit_ops: u64) -> String {
    let value = p50 as f64 / 1000.0 / unit_ops.max(1) as f64;
    format!("{value:.2}")
}

fn rusql_row(outcome: &Outcome) -> String {
    let name = outcome.name;
    let unit = outcome.unit_ops;
    let per_second = rate(outcome.throughput());
    let p50 = ms(outcome.p50());
    let p95 = ms(outcome.p95());
    let p99 = ms(outcome.p99());
    let micro = micros_per_op(outcome.p50(), outcome.unit_ops);
    let write = mib(outcome.write_bytes);
    let wa = amplification(outcome.write_bytes, outcome.logical_bytes);
    let disk = mib(outcome.disk_bytes);
    let hit = cache_hit_ratio(outcome.cache_hits, outcome.cache_misses);
    let checksum = outcome.checksum;
    let head =
        format!("| {name} | {unit} | {per_second} | {p50} | {p95} | {p99} | {micro} | {write}");
    let tail = format!(" | {wa} | {disk} | {hit} | {checksum} |");
    format!("{head}{tail}")
}

fn run_throughput(unit_ops: u64, run: &SqliteRun) -> f64 {
    let total: u64 = run.samples_ns.iter().sum();
    if total == 0 {
        return 0.0;
    }
    let count = run.samples_ns.len() as f64;
    unit_ops as f64 * count * 1e9 / total as f64
}

fn sqlite_row(name: &str, unit_ops: u64, run: &SqliteRun) -> String {
    let unit = unit_ops.max(1);
    let per_second = rate(run_throughput(unit, run));
    let p50_ns = percentile(&run.samples_ns, 50);
    let p50 = ms(p50_ns);
    let p95 = ms(percentile(&run.samples_ns, 95));
    let p99 = ms(percentile(&run.samples_ns, 99));
    let micro = micros_per_op(p50_ns, unit);
    let write = mib(run.write_bytes);
    let wa = amplification(run.write_bytes, run.logical_bytes);
    let disk = mib(run.disk_bytes);
    let checksum = run.checksum;
    let head =
        format!("| {name} | {unit} | {per_second} | {p50} | {p95} | {p99} | {micro} | {write}");
    let tail = format!(" | {wa} | {disk} | {checksum} |");
    format!("{head}{tail}")
}

fn comparison_row(outcome: &Outcome, report: &SqliteReport) -> String {
    let name = outcome.name;
    let engine = outcome.throughput();
    let engine_text = rate(engine);
    let Some(run) = report.workloads.get(outcome.name) else {
        return format!("| {name} | {engine_text} | — | — | missing |");
    };
    let sqlite_text = rate(run_throughput(outcome.unit_ops, run));
    let ratio = if engine > 0.0 {
        let value = run_throughput(outcome.unit_ops, run) / engine;
        format!("{value:.2}×")
    } else {
        "—".to_string()
    };
    let parity = if run.samples_ns.len() != outcome.samples_ns.len() {
        "sample mismatch"
    } else if run.checksum == outcome.checksum {
        "match"
    } else {
        "mismatch"
    };
    format!("| {name} | {engine_text} | {sqlite_text} | {ratio} | {parity} |")
}

struct ReportInput<'a> {
    date: &'a str,
    profile: &'a Profile,
    seed: u64,
    rusql: &'a [Outcome],
    sqlite: Option<&'a SqliteReport>,
    sqlite_error: Option<&'a str>,
    driver: Option<&'a Path>,
}

const SUMMARY: &str = "Reproducible disk benchmarks for the primary engine, compared against \
SQLite under the same workloads. One run on one host: these are observations, not a promise of a \
guaranteed speedup, and they do not predict other hardware, larger datasets or future revisions.";
const RUSTC_PLAIN: &str = "- RUSQL build: release profile with LTO.";
const SQLITE_BUILD: &str = "- SQLite build: `journal_mode=WAL`, `synchronous=FULL`, \
`page_size=4096`, `cache_size=-256` (256 KiB, matching the engine's 64-page cache).";
const PEAK_NONE: &str = "- Peak resident set size: not exposed by this platform.";
const TABLE_HEADER: &str = "| Workload | Unit | Ops/s | P50 ms | P95 ms | P99 ms | µs/op | \
Write MiB | WA | Disk MiB | Cache hit | Checksum |";
const TABLE_RULE: &str = "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | \
---: | ---: | ---: |";
const WRITE_NOTE: &str = "Write MiB includes setup within a workload, warmup and verification. \
WA divides that total by the measured logical payload.";
const SQLITE_HEADER: &str = "| Workload | Unit | Ops/s | P50 ms | P95 ms | P99 ms | µs/op | \
Write MiB | WA | Disk MiB | Checksum |";
const SQLITE_RULE: &str = "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | \
---: | ---: |";
const PARITY_HEADER: &str = "| Workload | RUSQL ops/s | SQLite ops/s | SQLite / RUSQL | Parity |";
const PARITY_RULE: &str = "| --- | ---: | ---: | ---: | :---: |";
const PARITY_NOTE: &str = "Parity compares the cross-engine checksum over the same logical \
results: a match indicates equal checksums and sample counts. The ratio \
describes this run only.";
const TRAILER: &str = "Compare results only across the same profile, seed and host class. \
Timing varies with CPU frequency, page cache, filesystem and background load.";
const METHOD_NOTES: [&str; 8] = [
    "- One sample is one measured unit: a group of lookups or statements, one analytical query, \
or one administrative operation. µs/op divides P50 by the unit's operation count.",
    "- Percentiles are nearest-rank over the recorded samples; throughput divides the total \
operations by the summed sample time.",
    "- `insert`, `update` and `delete` run each batch inside one transaction; `wal_commit` runs \
one transaction per statement, so it measures the durable commit path.",
    "- `checkpoint` grows the log with an unmeasured batch before each measured checkpoint, so \
every sample checkpoints a comparable log.",
    "- `recovery` copies the database and its log outside the timer, then measures reopening and \
verifying the copy: the work is log replay plus view rebuild.",
    "- `vacuum`, `export` and `import` write a fresh destination per sample; earlier destinations \
are removed outside the timer. SQLite exports its SQL text dump and imports it into a fresh file, \
which is its documented interchange path rather than a byte-identical format.",
    "- Checksums chain values inside a row and sum rows, so aggregate and window results compare \
without depending on row order.",
    "- Write volume comes from the process write counter on both sides, so one measurement applies \
to each engine. Cache hit reads the engine's own page-cache counters and has no SQLite \
counterpart.",
];

fn run_section(lines: &mut Vec<String>, input: &ReportInput<'_>) {
    let profile = input.profile;
    let name = profile.name;
    let rows = profile.rows;
    let warmup = profile.warmup;
    let samples = profile.samples;
    let batch = profile.batch;
    let seed = input.seed;
    lines.push(format!(
        "- Profile: `{name}` — {rows} rows per table, {warmup} warmup samples, {samples} measured samples, {batch} operations per sample."
    ));
    lines.push(format!(
        "- Seed: `{seed}` (selects the access order; the dataset is derived from row ids)."
    ));
    let engine = env!("CARGO_PKG_VERSION");
    let sqlite = match input.sqlite {
        Some(report) => {
            let version = report.meta.get("version").map(String::as_str);
            let version = version.unwrap_or("unknown");
            format!("SQLite {version}")
        }
        None => "SQLite (not run)".to_string(),
    };
    lines.push(format!("- Engines: RUSQL {engine} and {sqlite}."));
    match rustc_version() {
        Some(toolchain) => lines.push(format!(
            "- RUSQL build: release profile with LTO, `{toolchain}`."
        )),
        None => lines.push(RUSTC_PLAIN.to_string()),
    }
    lines.push(SQLITE_BUILD.to_string());
}

fn machine_line() -> String {
    let cpu = cpu_model().unwrap_or_else(|| "unknown CPU".to_string());
    let memory = match mem_total_kb() {
        Some(kb) => {
            let gib = kb as f64 / (1024.0 * 1024.0);
            format!("{gib:.1} GiB RAM")
        }
        None => "unknown memory".to_string(),
    };
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(0);
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let kernel = kernel_release().unwrap_or_else(|| "unknown kernel".to_string());
    format!("- Host: {cpu}, {memory}, {cpus} logical CPUs, {os} {arch}, kernel {kernel}.")
}

fn peak_line() -> String {
    match peak_rss_kb() {
        Some(kb) => {
            let mib = kb as f64 / 1024.0;
            format!("- Peak resident set size of the benchmark process: {mib:.1} MiB.")
        }
        None => PEAK_NONE.to_string(),
    }
}

fn method_section(lines: &mut Vec<String>, profile: &Profile) {
    let rows = profile.rows;
    lines.push(format!(
        "- Every workload runs against a freshly seeded database: {rows} rows in `users`, {rows} in `orders` and {rows} in `events`, with indexes on `users.group_id, users.score` and `orders.user_id`."
    ));
    for note in METHOD_NOTES {
        lines.push(note.to_string());
    }
}

fn reproduce_section(lines: &mut Vec<String>, input: &ReportInput<'_>) {
    let name = input.profile.name;
    let Profile {
        rows,
        samples,
        warmup,
        batch,
        ..
    } = *input.profile;
    let options = format!("--rows {rows} --samples {samples} --warmup {warmup} --batch {batch}");
    let seed = input.seed;
    let date = input.date;
    lines.push("```sh".to_string());
    lines.push("cargo run --release --example bench_suite -- \\".to_string());
    match input.driver {
        Some(driver) => {
            let driver = driver.display();
            let first = format!("--profile {name} --seed {seed} {options}");
            let second = format!("--sqlite-driver {driver} --require-sqlite");
            lines.push(format!("    {first} \\"));
            lines.push(format!("    {second} \\"));
        }
        None => {
            let first = format!("--profile {name} --seed {seed} {options} \\");
            lines.push(format!("    {first}"));
        }
    }
    let report_path = format!("docs/benchmarks/{date}-bench-suite-{name}.md");
    lines.push(format!("    --report {report_path}"));
    lines.push("```".to_string());
}

fn render(input: &ReportInput<'_>) -> String {
    let mut lines: Vec<String> = Vec::new();
    let date = input.date;
    let name = input.profile.name;
    lines.push(format!("# Benchmark suite report — {date} ({name})"));
    lines.push(String::new());
    lines.push(SUMMARY.to_string());
    lines.push(String::new());
    lines.push("## Run".to_string());
    lines.push(String::new());
    run_section(&mut lines, input);
    lines.push(machine_line());
    lines.push(peak_line());
    lines.push(String::new());

    lines.push("## RUSQL".to_string());
    lines.push(String::new());
    lines.push(TABLE_HEADER.to_string());
    lines.push(TABLE_RULE.to_string());
    for outcome in input.rusql {
        lines.push(rusql_row(outcome));
    }
    lines.push(String::new());
    lines.push(WRITE_NOTE.to_string());
    lines.push(String::new());

    lines.push("## SQLite comparison".to_string());
    lines.push(String::new());
    match input.sqlite {
        Some(report) => {
            lines.push(SQLITE_HEADER.to_string());
            lines.push(SQLITE_RULE.to_string());
            for outcome in input.rusql {
                if let Some(run) = report.workloads.get(outcome.name) {
                    lines.push(sqlite_row(outcome.name, outcome.unit_ops, run));
                }
            }
            lines.push(String::new());
            lines.push(PARITY_HEADER.to_string());
            lines.push(PARITY_RULE.to_string());
            for outcome in input.rusql {
                lines.push(comparison_row(outcome, report));
            }
            lines.push(String::new());
            lines.push(PARITY_NOTE.to_string());
        }
        None => {
            let reason = input
                .sqlite_error
                .unwrap_or("no driver was supplied with --sqlite-driver");
            lines.push(format!("Not run: {reason}"));
        }
    }
    lines.push(String::new());

    lines.push("## Method".to_string());
    lines.push(String::new());
    method_section(&mut lines, input.profile);
    lines.push(String::new());

    lines.push("## Reproduce".to_string());
    lines.push(String::new());
    reproduce_section(&mut lines, input);
    lines.push(String::new());
    lines.push(TRAILER.to_string());
    lines.join("\n")
}

// ---------------------------------------------------------------------- main

fn announce(outcome: &Outcome) {
    let name = outcome.name;
    let p50 = ms(outcome.p50());
    let per_second = rate(outcome.throughput());
    println!("rusql {name} p50 {p50} ms  {per_second} ops/s");
}

fn record(outcomes: &mut Vec<Outcome>, outcome: Outcome) {
    announce(&outcome);
    outcomes.push(outcome);
}

fn run() -> std::result::Result<(), Fail> {
    let args = parse_args()?;
    if args.require_sqlite && args.sqlite_driver.is_none() {
        return Err(fail("--require-sqlite requires --sqlite-driver PATH"));
    }
    let profile = profile(&args)?;
    let date = args.date.clone().unwrap_or_else(today_utc);
    let seed = args.seed;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!("rusql-bench-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&root)?;
    reset_io_counters();
    reset_cache_counters();

    let name = profile.name;
    let rows = profile.rows;
    let samples = profile.samples;
    let batch = profile.batch;
    println!("profile {name}: rows {rows} samples {samples} batch {batch} seed {seed}");

    let mut outcomes: Vec<Outcome> = Vec::new();

    // Reads share one seeded database: none of them mutates it.
    let read_dir = bench_dir(&root, "reads")?;
    {
        let db = seed_database(&read_dir, &profile)?;
        record(
            &mut outcomes,
            bench_read_seq(&db, &read_dir, &profile, seed),
        );
        let random = bench_read_random(&db, &read_dir, &profile, seed);
        record(&mut outcomes, random);
        let scan = bench_index_scan(&db, &read_dir, &profile, seed);
        record(&mut outcomes, scan);
        let join = bench_query(&db, &read_dir, &profile, "join", SQL_JOIN, true);
        record(&mut outcomes, join);
        let aggregate = bench_query(&db, &read_dir, &profile, "aggregate", SQL_AGGREGATE, false);
        record(&mut outcomes, aggregate);
        let sort = bench_query(&db, &read_dir, &profile, "sort", SQL_SORT, false);
        record(&mut outcomes, sort);
        let window = bench_query(&db, &read_dir, &profile, "window", SQL_WINDOW, false);
        record(&mut outcomes, window);
    }

    let insert = bench_dir(&root, "insert")?;
    record(&mut outcomes, bench_insert(&insert, &profile));
    let update = bench_dir(&root, "update")?;
    record(&mut outcomes, bench_update(&update, &profile, seed));
    let delete = bench_dir(&root, "delete")?;
    record(&mut outcomes, bench_delete(&delete, &profile, seed));
    let wal = bench_dir(&root, "wal_commit")?;
    record(&mut outcomes, bench_wal_commit(&wal, &profile));
    let checkpoint = bench_dir(&root, "checkpoint")?;
    record(&mut outcomes, bench_checkpoint(&checkpoint, &profile));
    let vacuum = bench_dir(&root, "vacuum")?;
    record(&mut outcomes, bench_vacuum(&vacuum, &profile));
    let export = bench_dir(&root, "export")?;
    record(&mut outcomes, bench_export(&export, &profile));
    let import = bench_dir(&root, "import")?;
    record(&mut outcomes, bench_import(&import, &profile));
    let recovery = bench_dir(&root, "recovery")?;
    let copies = bench_dir(&root, "copies")?;
    record(&mut outcomes, bench_recovery(&recovery, &copies, &profile));

    let mut sqlite = None;
    let mut sqlite_error = None;
    if let Some(driver) = args.sqlite_driver.as_deref() {
        match run_sqlite(driver, &args.python, &profile, seed) {
            Ok(report) => {
                let count = report.workloads.len();
                println!("sqlite comparison: {count} workloads");
                sqlite = Some(report);
            }
            Err(error) => {
                let text = error.to_string();
                if args.require_sqlite {
                    let _ = fs::remove_dir_all(&root);
                    return Err(fail(text));
                }
                println!("sqlite comparison unavailable: {text}");
                sqlite_error = Some(text);
            }
        }
    }

    let failed: Vec<_> = outcomes
        .iter()
        .filter(|outcome| {
            sqlite.as_ref().is_none_or(|report| {
                report.workloads.get(outcome.name).is_none_or(|run| {
                    run.samples_ns.len() != outcome.samples_ns.len()
                        || run.checksum != outcome.checksum
                })
            })
        })
        .map(|outcome| outcome.name)
        .collect();
    let document = render(&ReportInput {
        date: &date,
        profile: &profile,
        seed,
        rusql: &outcomes,
        sqlite: sqlite.as_ref(),
        sqlite_error: sqlite_error.as_deref(),
        driver: args.sqlite_driver.as_deref(),
    });

    match args.report.as_deref() {
        Some(path) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, format!("{document}\n"))?;
            let shown = path.display();
            println!("report: {shown}");
        }
        None => println!("{document}"),
    }

    if args.keep {
        let shown = root.display();
        println!("scratch directory kept at {shown}");
    } else {
        let _ = fs::remove_dir_all(&root);
    }
    if args.require_sqlite && !failed.is_empty() {
        return Err(fail(format!(
            "SQLite parity failed for {}",
            failed.join(", ")
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_seed_keeps_slot_inside_dataset() {
        assert_eq!(slot(1, 1, (1, 1), u64::MAX, 100), 17);
    }

    #[test]
    fn report_reproduces_custom_profile() {
        let mut lines = Vec::new();
        let profile = Profile {
            name: "smoke",
            rows: 100,
            samples: 3,
            warmup: 0,
            batch: 7,
        };
        reproduce_section(
            &mut lines,
            &ReportInput {
                date: "2026-12-22",
                profile: &profile,
                seed: 123,
                rusql: &[],
                sqlite: None,
                sqlite_error: None,
                driver: None,
            },
        );
        let command = lines.join(" ");
        for flag in ["--rows 100", "--samples 3", "--warmup 0", "--batch 7"] {
            assert!(command.contains(flag), "missing {flag} in {command}");
        }
    }

    #[test]
    fn malformed_comparison_cannot_look_like_a_zero_checksum_match() {
        let valid = "@workload\tname=read_seq\tsamples=1\tchecksum=0\n";
        assert!(parse_sqlite(valid).is_ok());
        for invalid in [
            "@workload\tname=read_seq\tsamples=1",
            "@workload\tname=read_seq\tchecksum=0",
            &valid.repeat(2),
        ] {
            assert!(parse_sqlite(invalid).is_err(), "accepted {invalid}");
        }
    }
}
