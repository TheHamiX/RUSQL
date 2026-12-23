//! Independent process/RSS acceptance for the disk-authoritative SQL profile.
#![cfg(target_os = "linux")]

use rusql::storage::pager::PagerOptions;
use rusql::v2::disk::Database;
use rusql::v2::spill::Config;
use rusql::v2::Options;
use rusql::{QueryResult, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const MEMORY_BYTES: u64 = 128 * 1024 * 1024;
const LARGE_ROWS: usize = 8192;
const LARGE_BLOB_BYTES: usize = 64 * 1024;
const SMALL_ROWS: usize = 24;
const SMALL_BLOB_BYTES: usize = 1024;

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/disk-acceptance")
            .join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        std::fs::create_dir_all(root.join("scratch")).unwrap();
        Self(root)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn options() -> Options {
    Options {
        pager_options: PagerOptions {
            cache_pages: 8,
            max_value_bytes: 256 * 1024,
        },
        execution_limits: rusql::ExecutionLimits {
            max_output_rows: usize::MAX,
            max_output_bytes: usize::MAX,
            max_work_steps: u64::MAX,
        },
        query_limits: rusql::QueryLimits {
            max_intermediate_rows: usize::MAX,
            max_intermediate_bytes: usize::MAX,
            max_join_pairs: usize::MAX,
        },
        ..Options::default()
    }
}
fn open(path: &Path) -> Database {
    let mut db = Database::open_with_options(path, options()).unwrap();
    db.set_spill_config(Config {
        run_bytes: 1024 * 1024,
        max_row_bytes: 256 * 1024,
        merge_fan_in: 4,
    });
    db
}

/// Per-row deterministic pseudorandom data; generated without retaining any
/// preceding row. Live payload bytes, not sparse/dead page bytes, define size.
fn payload(id: usize, size: usize) -> Vec<u8> {
    let mut state = (id as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(0x6a09_e667_f3bc_c909);
    let mut result = Vec::with_capacity(size);
    while result.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        result.extend_from_slice(&bytes[..(size - result.len()).min(8)]);
    }
    result
}
fn checksum(mut sum: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        sum = sum.rotate_left(5) ^ u64::from(byte);
        sum = sum.wrapping_mul(0x1000_0000_01b3);
    }
    sum
}
fn scalar(db: &Database, sql: &str) -> Value {
    let snapshot = db.snapshot().unwrap();
    let results = snapshot.execute_sql(sql).unwrap();
    let [QueryResult::Select { rows, .. }] = results.as_slice() else {
        panic!("expected one SELECT");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), 1);
    rows[0][0].clone()
}
fn affected(db: &mut Database, sql: &str, expected: usize) {
    let results = db.execute_sql(sql).unwrap();
    let [QueryResult::Command { affected, .. }] = results.as_slice() else {
        panic!("expected one command: {sql}");
    };
    assert_eq!(*affected, expected, "{sql}");
}
fn verify_wide_query(db: &Database, sql: &str, rows: usize, size: usize, grouped: bool) {
    let started = std::time::Instant::now();
    let mut count = 0;
    let mut sum = 0;
    for row in db.query(sql).unwrap() {
        let row = row.unwrap();
        assert_eq!(row[0], Value::Integer(count as i64), "{sql}");
        let Value::Blob(bytes) = &row[1] else {
            panic!("expected BLOB: {sql}");
        };
        assert_eq!(*bytes, payload(count, size), "{sql}");
        if grouped {
            assert_eq!(row[2], Value::Integer(1), "{sql}");
        }
        sum = checksum(sum, bytes);
        count += 1;
    }
    assert_eq!(count, rows, "{sql}");
    println!(
        "wide_query={sql:?} verified_rows={count} payload_checksum={sum} elapsed_seconds={:.3} peak_rss_kib={}",
        started.elapsed().as_secs_f64(), vm_hwm_kib(),
    );
}
fn vm_hwm_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}
fn current_address_limits() -> (u64, u64) {
    let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
    let fields = limits
        .lines()
        .find(|line| line.starts_with("Max address space"))
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    (fields[3].parse().unwrap(), fields[4].parse().unwrap())
}
fn tree_bytes(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                tree_bytes(&path)
            } else {
                entry.metadata().map_or(0, |metadata| metadata.len())
            }
        })
        .sum()
}

#[test]
fn disk_memory_child() {
    let Ok(phase) = std::env::var("RUSQL_DISK_MEMORY_PHASE") else {
        return;
    };
    let path = PathBuf::from(std::env::var_os("RUSQL_DISK_MEMORY_PATH").unwrap());
    let rows: usize = std::env::var("RUSQL_DISK_MEMORY_ROWS")
        .unwrap()
        .parse()
        .unwrap();
    let size: usize = std::env::var("RUSQL_DISK_MEMORY_BLOB_BYTES")
        .unwrap()
        .parse()
        .unwrap();
    let mut db = open(&path);
    assert_eq!(current_address_limits(), (MEMORY_BYTES, MEMORY_BYTES));
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    match phase.as_str() {
        "resume_prepare" => {
            // Only the test-owned fixture is supplied to this recovery helper.
            // An interrupted full_writes phase may have committed its copy.
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM big"),
                Value::Integer(rows as i64)
            );
            let copied_exists = db.snapshot().unwrap().table_id("copied").is_ok();
            if copied_exists {
                db.execute_sql("DROP TABLE copied").unwrap();
            }
            assert!(db.snapshot().unwrap().table_id("constrained").is_err());
            assert!(db.snapshot().unwrap().table_id("crash_ack").is_err());
            db.checkpoint().unwrap();
            println!("resume_original_rows={rows} reset_interrupted_copied_table={copied_exists}");
        }
        "build" => {
            db.execute_atomic("CREATE TABLE big(id INTEGER, payload BLOB NOT NULL)")
                .unwrap();
            db.begin().unwrap();
            let inserted = db
                .bulk_insert(
                    "big",
                    &[],
                    (0..rows).map(|id| {
                        Ok(vec![
                            Value::Integer(id as i64),
                            Value::Blob(payload(id, size)),
                        ])
                    }),
                )
                .unwrap();
            assert_eq!(inserted, rows);
            db.commit().unwrap();
        }
        "read" | "recovery" => {
            if phase == "recovery" {
                assert_eq!(scalar(&db, "SELECT n FROM crash_ack"), Value::Integer(1));
            }
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM big"),
                Value::Integer(rows as i64)
            );
            let snapshot = db.snapshot().unwrap();
            let mut count = 0;
            let mut sum = 0;
            for row in snapshot.scan_table("big").unwrap() {
                let (_, row) = row.unwrap();
                assert_eq!(row[0], Value::Integer(count as i64));
                let Value::Blob(bytes) = &row[1] else {
                    panic!("expected BLOB")
                };
                assert_eq!(*bytes, payload(count, size));
                sum = checksum(sum, bytes);
                count += 1;
            }
            assert_eq!(count, rows);
            assert_ne!(sum, 0);
            let mut cursor = snapshot
                .query("SELECT id,payload FROM big ORDER BY id DESC")
                .unwrap();
            for id in (0..rows).rev() {
                let row = cursor.next().unwrap().unwrap();
                assert_eq!(row[0], Value::Integer(id as i64));
                assert_eq!(row[1], Value::Blob(payload(id, size)));
            }
            assert!(cursor.next().is_none());
            let limited = snapshot
                .query("SELECT id FROM big ORDER BY id DESC LIMIT 3")
                .unwrap()
                .collect::<rusql::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(limited.len(), 3);
            assert_eq!(limited[0], vec![Value::Integer(rows as i64 - 1)]);
            println!("verified_rows={count} payload_checksum={sum}");
        }
        "operators" => {
            // Every result retains all live BLOBs, so the operator relation is
            // at least 512 MiB in the large case. Consume only one row at a time.
            for (sql, grouped) in [
                ("SELECT id,payload,COUNT(*) FROM big GROUP BY id,payload ORDER BY id", true),
                ("SELECT DISTINCT id,payload FROM big ORDER BY id", false),
                ("SELECT id,payload FROM big UNION SELECT id,payload FROM big ORDER BY id", false),
                ("WITH wide AS (SELECT id,payload FROM big) SELECT d.id,d.payload FROM (SELECT id,payload FROM wide) d ORDER BY d.id", false),
                ("SELECT b.id,b.payload FROM big b JOIN (SELECT 1 AS n) singleton ON singleton.n=1 ORDER BY b.id", false),
            ] {
                verify_wide_query(&db, sql, rows, size, grouped);
            }
        }
        "windows" => {
            // Both the individual partition and each result column exceed
            // the address-space ceiling. Only a single BLOB is returned per row.
            verify_wide_query(
                &db,
                "SELECT id,first_value(payload) OVER(ORDER BY id ROWS CURRENT ROW) FROM big",
                rows,
                size,
                false,
            );
            let sql =
                "SELECT id,lag(payload,1) OVER(ORDER BY id),rank() OVER(ORDER BY id DESC) FROM big";
            let mut count = 0;
            for row in db.query(sql).unwrap() {
                let row = row.unwrap();
                assert_eq!(row[0], Value::Integer(count as i64));
                let expected = if count == 0 {
                    Value::Null
                } else {
                    Value::Blob(payload(count - 1, size))
                };
                assert_eq!(row[1], expected);
                assert_eq!(row[2], Value::Integer((rows - count) as i64));
                count += 1;
            }
            assert_eq!(count, rows);
        }
        "temporary" => {
            // The temporary result fits in a few bytes. None of these writes
            // should reconstruct the wide persistent table in memory.
            db.begin().unwrap();
            db.execute_batch(
                "CREATE TEMP TABLE local(id INTEGER PRIMARY KEY, n INT);
                INSERT INTO local SELECT id, length(payload) FROM big WHERE id=0;
                CREATE TEMP TABLE highest AS SELECT max(id) AS id FROM big;
                UPDATE local SET n=b.id FROM big AS b WHERE b.id=1;
                INSERT INTO local VALUES(2,(SELECT count(*) FROM big));",
            )
            .unwrap();
            assert_eq!(
                scalar(&db, "SELECT id FROM highest"),
                Value::Integer(rows as i64 - 1)
            );
            assert_eq!(
                scalar(&db, "SELECT n FROM local WHERE id=0"),
                Value::Integer(1)
            );
            assert_eq!(
                scalar(&db, "SELECT n FROM local WHERE id=2"),
                Value::Integer(rows as i64)
            );
            db.rollback().unwrap();
            assert!(db.query("SELECT * FROM local").is_err());
            println!("temp_input_rows={rows}");
        }
        "create_as" => {
            // The CTE forces runtime type inference, including a BLOB column
            // whose aggregate size alone exceeds the address-space ceiling.
            db.begin().unwrap();
            db.execute_batch("CREATE TABLE inferred AS WITH src AS (SELECT id,payload FROM big) SELECT id,payload FROM src").unwrap();
            verify_wide_query(
                &db,
                "SELECT id,payload FROM inferred ORDER BY id",
                rows,
                size,
                false,
            );
            db.rollback().unwrap();
            assert!(db.snapshot().unwrap().table_id("inferred").is_err());
            println!("inferred_create_as_rollback_rows={rows}");
        }
        "full_writes" => {
            db.begin().unwrap();
            // This writes every wide row to a private root before rollback.
            affected(&mut db, "UPDATE big SET payload=payload", rows);
            db.rollback().unwrap();
            println!("full_update_rollback_rows={rows}");
            db.execute_sql("CREATE TABLE copied(id INTEGER,payload BLOB NOT NULL)")
                .unwrap();
            affected(
                &mut db,
                "INSERT INTO copied SELECT id,payload FROM big",
                rows,
            );
            println!("full_insert_select_rows={rows}");
            verify_wide_query(
                &db,
                "SELECT id,payload FROM copied ORDER BY id",
                rows,
                size,
                false,
            );
            // Index contents and final UNIQUE verification must remain on disk
            // even when each key itself is wider than the page separator bound.
            db.execute_sql("CREATE UNIQUE INDEX copied_payload ON copied(payload)")
                .unwrap();
            println!("long_unique_index_rows={rows}");
            let wanted = rows / 2;
            let result = db
                .execute_params(
                    "SELECT id FROM copied WHERE payload=?",
                    &[Value::Blob(payload(wanted, size))],
                )
                .unwrap();
            assert!(matches!(result, QueryResult::Select { rows: result, .. }
                if result == vec![vec![Value::Integer(wanted as i64)]]));
            db.begin().unwrap();
            affected(&mut db, "DELETE FROM copied", rows);
            db.commit().unwrap();
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM copied"),
                Value::Integer(0)
            );
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM big"),
                Value::Integer(rows as i64)
            );
            db.execute_sql("DROP TABLE copied").unwrap();
            db.checkpoint().unwrap();
            println!("full_update_rows={rows} insert_select_rows={rows} delete_rows={rows} long_unique_index_probe_id={wanted}");
        }
        "constraints" => {
            let mut start = std::time::Instant::now();
            let mut mark = |op: &str| {
                println!(
                    "constraint_op={op} elapsed_seconds={:.3}",
                    start.elapsed().as_secs_f64()
                );
                start = std::time::Instant::now();
            };
            db.execute_atomic("CREATE TABLE acceptance_parent(id INTEGER PRIMARY KEY); INSERT INTO acceptance_parent VALUES(0); CREATE TABLE constrained(id INTEGER PRIMARY KEY,payload BLOB NOT NULL UNIQUE,parent INTEGER REFERENCES acceptance_parent(id) ON DELETE CASCADE,CHECK(id>=0)); INSERT INTO constrained SELECT id,payload,0 FROM big")
                .unwrap();
            mark("copy");
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM constrained"),
                Value::Integer(rows as i64)
            );
            mark("first_count");
            assert!(db
                .execute_params(
                    "INSERT INTO constrained VALUES(?,?,0)",
                    &[Value::Integer(rows as i64), Value::Blob(payload(0, size))],
                )
                .is_err());
            mark("reject_unique");
            assert!(db
                .execute_params(
                    "INSERT INTO constrained VALUES(?,?,999)",
                    &[
                        Value::Integer(rows as i64),
                        Value::Blob(payload(rows, size))
                    ],
                )
                .is_err());
            mark("reject_fk");
            assert!(db
                .execute_params(
                    "INSERT INTO constrained VALUES(-1,?,0)",
                    &[Value::Blob(payload(rows, size))],
                )
                .is_err());
            mark("reject_check");
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM constrained"),
                Value::Integer(rows as i64)
            );
            mark("second_count");
            affected(&mut db, "DELETE FROM acceptance_parent", 1);
            mark("cascade");
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM constrained"),
                Value::Integer(0)
            );
            mark("empty_count");
            db.execute_atomic("DROP TABLE constrained; DROP TABLE acceptance_parent")
                .unwrap();
            mark("drop");
            db.checkpoint().unwrap();
            mark("checkpoint");
            println!("constraint_live_rows={rows} constraint_live_payload_bytes={} unique_check_fk_rejections=3 cascade_deleted_rows={rows}", rows * size);
        }
        "crash" => {
            use std::io::Write;
            db.execute_atomic("CREATE TABLE crash_ack(n INTEGER); INSERT INTO crash_ack VALUES(1)")
                .unwrap();
            println!(
                "acknowledged_before_process_exit=1 peak_rss_kib={}",
                vm_hwm_kib()
            );
            std::io::stdout().flush().unwrap();
            // Leave the owner lock, page handles and journal without Rust drops.
            // The following fresh phase must recover the acknowledged commit.
            std::process::exit(77);
        }
        "rollback" => {
            db.begin().unwrap();
            db.execute_params(
                "UPDATE big SET payload=? WHERE id=0",
                &[Value::Blob(vec![99; size])],
            )
            .unwrap();
            db.execute_atomic("DELETE FROM big WHERE id=1").unwrap();
            db.rollback().unwrap();
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM big"),
                Value::Integer(rows as i64)
            );
            let mut cursor = db.query("SELECT payload FROM big WHERE id=0").unwrap();
            assert_eq!(
                cursor.next().unwrap().unwrap(),
                vec![Value::Blob(payload(0, size))]
            );
        }
        "mutate" => {
            db.begin().unwrap();
            db.execute_params(
                "UPDATE big SET payload=? WHERE id=0",
                &[Value::Blob(vec![99; size])],
            )
            .unwrap();
            db.execute_params(
                "DELETE FROM big WHERE id=?",
                &[Value::Integer(rows as i64 - 1)],
            )
            .unwrap();
            db.execute_params(
                "INSERT INTO big VALUES (?,?)",
                &[
                    Value::Integer(rows as i64),
                    Value::Blob(payload(rows, size)),
                ],
            )
            .unwrap();
            db.commit().unwrap();
            db.checkpoint().unwrap();
        }
        "reopen" => {
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM big"),
                Value::Integer(rows as i64)
            );
            let snapshot = db.snapshot().unwrap();
            let mut count = 0;
            for row in snapshot.scan_table("big").unwrap() {
                let (_, row) = row.unwrap();
                let id = row[0].as_i64().unwrap() as usize;
                let expected_id = if count < rows - 1 { count } else { rows };
                assert_eq!(id, expected_id);
                assert_ne!(id, rows - 1);
                assert_eq!(
                    row[1],
                    Value::Blob(if id == 0 {
                        vec![99; size]
                    } else {
                        payload(id, size)
                    })
                );
                count += 1;
            }
            assert_eq!(count, rows);
            db.checkpoint().unwrap();
        }
        _ => panic!("unknown acceptance phase"),
    }
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    let rss = vm_hwm_kib();
    assert!(
        rss * 1024 < MEMORY_BYTES,
        "peak RSS exceeded allowance: {rss} KiB"
    );
    println!(
        "phase={phase} live_payload_bytes={} process_address_limit_bytes={} peak_rss_kib={rss} resident_catalog_rows=0",
        rows * size,
        MEMORY_BYTES,
    );
}

fn run_phases(rows: usize, size: usize, large: bool) {
    let scratch = Scratch::new();
    let db_path = scratch.0.join("database");
    let log_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".freebuff/orchestration/disk-memory")
        .join(format!(
            "{}-{}",
            if large { "large" } else { "control" },
            std::process::id()
        ));
    std::fs::create_dir_all(&log_root).unwrap();
    if large {
        assert!(rows as u64 * size as u64 >= MEMORY_BYTES * 4);
    }
    for phase in [
        "build",
        "read",
        "operators",
        "windows",
        "temporary",
        "create_as",
        "full_writes",
        "constraints",
        "crash",
        "recovery",
        "rollback",
        "mutate",
        "reopen",
    ] {
        let started = std::time::Instant::now();
        let executable = std::env::current_exe().unwrap();
        let mut command = Command::new("prlimit");
        command
            .arg(format!("--as={MEMORY_BYTES}:{MEMORY_BYTES}"))
            .arg("--")
            .arg(&executable)
            .args([
                "--exact",
                "disk_memory_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUSQL_DISK_MEMORY_PHASE", phase)
            .env("RUSQL_DISK_MEMORY_PATH", &db_path)
            .env("RUSQL_DISK_MEMORY_ROWS", rows.to_string())
            .env("RUSQL_DISK_MEMORY_BLOB_BYTES", size.to_string())
            .env("RUSQL_TEMP_DIR", scratch.0.join("scratch"));
        let command_description = format!("{command:?}");
        let stdout_path = log_root.join(format!("{phase}.stdout"));
        let stderr_path = log_root.join(format!("{phase}.stderr"));
        command
            .stdout(std::fs::File::create(&stdout_path).unwrap())
            .stderr(std::fs::File::create(&stderr_path).unwrap());
        let mut child = command.spawn().unwrap();
        let mut peak_spill_bytes = 0;
        let status = loop {
            peak_spill_bytes = peak_spill_bytes.max(tree_bytes(&scratch.0.join("scratch")));
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        };
        let seconds = started.elapsed().as_secs_f64();
        let stdout = std::fs::read_to_string(stdout_path).unwrap();
        let stderr = std::fs::read_to_string(stderr_path).unwrap();
        let report = format!(
            "phase={phase}\nrows={rows}\nblob_bytes={size}\naddress_limit_bytes={MEMORY_BYTES}\ncache_pages=8\nrun_bytes=1048576\nmax_row_bytes=262144\nmerge_fan_in=4\nelapsed_seconds={seconds:.3}\npeak_observed_spill_bytes={peak_spill_bytes}\ndatabase={}\ncommand={command_description}\nstatus={status}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            db_path.display(),
        );
        std::fs::write(log_root.join(format!("{phase}.log")), &report).unwrap();
        println!("{report}");
        let expected = if phase == "crash" {
            status.code() == Some(77)
        } else {
            status.success()
        };
        assert!(expected, "phase failed; logs: {}", log_root.display());
        if large
            && matches!(
                phase,
                "read" | "operators" | "create_as" | "full_writes" | "constraints"
            )
        {
            assert!(
                peak_spill_bytes > MEMORY_BYTES,
                "large work set never observed on disk: {phase} {peak_spill_bytes}"
            );
        }
    }
    assert_eq!(
        std::fs::read_dir(scratch.0.join("scratch"))
            .unwrap()
            .count(),
        0,
        "temporary relations leaked after child exit"
    );
}

#[test]
fn disk_memory_small_control_under_hard_limit() {
    run_phases(SMALL_ROWS, SMALL_BLOB_BYTES, false);
}

#[test]
#[ignore = "writes >=512 MiB live data and runs fresh children under a 128 MiB hard address-space limit"]
fn disk_database_larger_than_process_memory() {
    run_phases(LARGE_ROWS, LARGE_BLOB_BYTES, true);
}
