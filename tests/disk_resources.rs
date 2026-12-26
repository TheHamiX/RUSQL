//! Resource budgets, live accounting, temp-directory quotas and free-page
//! reclamation for the disk engine.
use rusql::storage::pager::PagerOptions;
use rusql::storage::wal::sidecar;
use rusql::v2::disk::Database;
use rusql::v2::spill::Config;
use rusql::v2::{ErrorKind, Options, ResourceLimits, ResourceStats};
use rusql::{QueryResult, Value};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "rusql-resources-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TempDirEnv {
    previous: Option<OsString>,
}
impl TempDirEnv {
    fn set(path: &Path) -> Self {
        let previous = std::env::var_os("RUSQL_TEMP_DIR");
        std::env::set_var("RUSQL_TEMP_DIR", path);
        Self { previous }
    }
}
impl Drop for TempDirEnv {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("RUSQL_TEMP_DIR", value),
            None => std::env::remove_var("RUSQL_TEMP_DIR"),
        }
    }
}

fn options(limits: ResourceLimits) -> Options {
    Options {
        pager_options: PagerOptions {
            cache_pages: 8,
            max_value_bytes: 256 * 1024,
        },
        resource_limits: limits,
        ..Options::default()
    }
}

/// Deterministic blob whose first eight bytes descend with `id`, so scan order
/// is never already sorted by the blob column.
fn payload(id: usize, size: usize) -> Vec<u8> {
    let mut out = vec![(id as u8).wrapping_mul(29); size];
    if size >= 8 {
        out[..8].copy_from_slice(&(u64::MAX - id as u64).to_be_bytes());
    }
    let mut state = (id as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(0x6a09_e667_f3bc_c909);
    let mut index = 8;
    while index < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let take = (size - index).min(bytes.len());
        out[index..index + take].copy_from_slice(&bytes[..take]);
        index += take;
    }
    out
}

fn fill_table(db: &mut Database, rows: usize, size: usize) {
    db.execute_atomic("CREATE TABLE t(id INTEGER, body BLOB NOT NULL)")
        .unwrap();
    db.begin().unwrap();
    let inserted = db
        .bulk_insert(
            "t",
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

fn dir_entries(path: &Path) -> usize {
    std::fs::read_dir(path)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

fn tree_bytes(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .map(|entry| {
            if entry.is_dir() {
                tree_bytes(&entry)
            } else {
                std::fs::metadata(entry).map_or(0, |meta| meta.len())
            }
        })
        .fold(0u64, u64::saturating_add)
}

fn assert_pragma_row(row: &[Value], stats: &ResourceStats) {
    let values = [
        stats.cache_bytes,
        stats.cache_peak_bytes,
        stats.cache_limit_bytes,
        stats.sort_buffer_bytes,
        stats.sort_buffer_peak_bytes,
        stats.sort_buffer_limit_bytes,
        stats.spill_file_bytes,
        stats.spill_file_peak_bytes,
        stats.spill_file_limit_bytes,
        stats.temp_dir_bytes,
        stats.temp_dir_peak_bytes,
        stats.temp_dir_limit_bytes,
        stats.cached_pages,
        stats.free_pages,
    ];
    assert_eq!(row.len(), 17);
    for (index, value) in values.into_iter().enumerate() {
        assert_eq!(row[index], Value::Integer(value as i64), "column {index}");
    }
    assert_eq!(
        row[14],
        Value::Integer(stats.reclaimed_pages.min(i64::MAX as u64) as i64)
    );
    assert_eq!(row[15], Value::Integer(stats.free_page_threshold as i64));
    assert_eq!(row[16], Value::Integer(stats.free_page_target as i64));
}

const PRAGMA_COLUMNS: &[&str] = &[
    "cache_bytes",
    "cache_peak_bytes",
    "cache_limit_bytes",
    "sort_buffer_bytes",
    "sort_buffer_peak_bytes",
    "sort_buffer_limit_bytes",
    "spill_file_bytes",
    "spill_file_peak_bytes",
    "spill_file_limit_bytes",
    "temp_dir_bytes",
    "temp_dir_peak_bytes",
    "temp_dir_limit_bytes",
    "cached_pages",
    "free_pages",
    "reclaimed_pages",
    "free_page_threshold",
    "free_page_target",
];

#[test]
fn stats_api_pragma_and_limits_stay_in_sync() {
    let _serial = serial();
    let scratch = Scratch::new("stats");
    let limits = ResourceLimits {
        max_decode_cache_bytes: 4 * 1024 * 1024,
        max_sort_buffer_bytes: 32 * 1024,
        max_spill_file_bytes: 4 * 1024 * 1024,
        max_temp_dir_bytes: 8 * 1024 * 1024,
        free_page_reclaim_threshold: 64,
        free_page_reclaim_target: 16,
    };
    let mut db = Database::open_with_options(scratch.0.join("db"), options(limits)).unwrap();
    fill_table(&mut db, 120, 512);
    let mut cursor = db.query("SELECT id,body FROM t ORDER BY body").unwrap();
    let mut seen = 0;
    for row in &mut cursor {
        row.unwrap();
        seen += 1;
    }
    assert_eq!(seen, 120);
    drop(cursor);
    let stats = db.resource_stats();
    assert_eq!(stats.cache_limit_bytes, limits.max_decode_cache_bytes);
    assert_eq!(stats.sort_buffer_limit_bytes, limits.max_sort_buffer_bytes);
    assert_eq!(stats.spill_file_limit_bytes, limits.max_spill_file_bytes);
    assert_eq!(stats.temp_dir_limit_bytes, limits.max_temp_dir_bytes);
    assert_eq!(
        stats.free_page_threshold,
        limits.free_page_reclaim_threshold
    );
    assert_eq!(stats.free_page_target, limits.free_page_reclaim_target);
    assert!(stats.cached_pages > 0);
    assert!(stats.cache_bytes >= stats.cached_pages * 4096);
    assert!(stats.cache_bytes <= stats.cache_limit_bytes);
    assert!(stats.cache_peak_bytes >= stats.cache_bytes);
    assert!(stats.sort_buffer_peak_bytes > 0);
    assert!(stats.sort_buffer_peak_bytes <= stats.sort_buffer_limit_bytes);
    assert!(stats.spill_file_peak_bytes > 0);
    assert!(stats.spill_file_peak_bytes <= stats.spill_file_limit_bytes);
    assert!(stats.temp_dir_peak_bytes >= stats.spill_file_peak_bytes);
    assert_eq!(stats.sort_buffer_bytes, 0);
    assert_eq!(stats.spill_file_bytes, 0);
    assert_eq!(stats.temp_dir_bytes, 0);

    let snapshot = db.snapshot().unwrap();
    let results = snapshot.execute_sql("PRAGMA resource_stats").unwrap();
    assert_eq!(results.len(), 1);
    let QueryResult::Select { columns, rows } = &results[0] else {
        panic!("expected resource_stats select");
    };
    assert_eq!(
        columns.iter().map(String::as_str).collect::<Vec<_>>(),
        PRAGMA_COLUMNS
    );
    assert_eq!(rows.len(), 1);
    assert_pragma_row(&rows[0], &stats);
    assert_eq!(snapshot.resource_stats(), stats);
    let queried = db
        .query("PRAGMA resource_stats")
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(queried.len(), 1);
    assert_pragma_row(&queried[0], &stats);

    let updated = ResourceLimits {
        max_decode_cache_bytes: 2 * 1024 * 1024,
        max_sort_buffer_bytes: 256 * 1024,
        max_spill_file_bytes: 6 * 1024 * 1024,
        max_temp_dir_bytes: 12 * 1024 * 1024,
        free_page_reclaim_threshold: 32,
        free_page_reclaim_target: 8,
    };
    db.set_resource_limits(updated);
    let stats = db.resource_stats();
    assert_eq!(stats.cache_limit_bytes, updated.max_decode_cache_bytes);
    assert_eq!(stats.sort_buffer_limit_bytes, updated.max_sort_buffer_bytes);
    assert_eq!(stats.spill_file_limit_bytes, updated.max_spill_file_bytes);
    assert_eq!(stats.temp_dir_limit_bytes, updated.max_temp_dir_bytes);
    assert_eq!(stats.free_page_threshold, 32);
    assert_eq!(stats.free_page_target, 8);
    let results = snapshot.execute_sql("PRAGMA resource_stats").unwrap();
    let QueryResult::Select { rows, .. } = &results[0] else {
        panic!("expected resource_stats select");
    };
    assert_pragma_row(&rows[0], &stats);
}

#[test]
fn decode_cache_budget_returns_resource_limit_and_recovers() {
    let _serial = serial();
    let scratch = Scratch::new("cache");
    let mut db =
        Database::open_with_options(scratch.0.join("db"), options(ResourceLimits::default()))
            .unwrap();
    fill_table(&mut db, 40, 600);
    let rows = db
        .query("SELECT count(*) FROM t")
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(40)]]);
    let before = db.resource_stats();
    assert!(before.cached_pages > 0);
    assert!(before.cache_bytes > 0);
    assert!(before.cache_bytes <= before.cache_limit_bytes);

    let tight = ResourceLimits {
        max_decode_cache_bytes: 1024,
        ..ResourceLimits::default()
    };
    db.set_resource_limits(tight);
    assert_eq!(db.resource_stats().cache_limit_bytes, 1024);
    let error = match db.query("SELECT id FROM t") {
        Ok(_) => panic!("decode cache budget was not enforced"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::ResourceLimit, "{}", error.message);
    assert!(error.message.contains("decode cache"), "{}", error.message);

    db.set_resource_limits(ResourceLimits::default());
    let rows = db
        .query("SELECT count(*) FROM t")
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(40)]]);
    let after = db.resource_stats();
    assert!(after.cached_pages > 0);
    assert!(after.cache_bytes <= after.cache_limit_bytes);
    assert!(after.cache_peak_bytes >= after.cache_bytes);
}

#[test]
fn sort_buffer_budget_spills_and_errors_when_rows_do_not_fit() {
    let _serial = serial();
    let scratch = Scratch::new("sort");
    let limits = ResourceLimits {
        max_sort_buffer_bytes: 16 * 1024,
        ..ResourceLimits::default()
    };
    let mut db = Database::open_with_options(scratch.0.join("db"), options(limits)).unwrap();
    db.set_spill_config(Config {
        run_bytes: 64 * 1024,
        max_row_bytes: 256 * 1024,
        merge_fan_in: 4,
    });
    fill_table(&mut db, 240, 512);
    let mut cursor = db.query("SELECT id,body FROM t ORDER BY body").unwrap();
    let live = db.resource_stats();
    assert!(live.spill_file_bytes > 0);
    assert_eq!(live.temp_dir_bytes, live.spill_file_bytes);
    assert!(live.temp_dir_bytes <= live.temp_dir_limit_bytes);
    assert!(live.sort_buffer_bytes <= live.sort_buffer_limit_bytes);
    assert!(live.sort_buffer_peak_bytes > 0);
    assert!(live.sort_buffer_peak_bytes <= 16 * 1024);
    assert!(live.temp_dir_peak_bytes <= live.temp_dir_limit_bytes);
    let mut previous: Option<Vec<u8>> = None;
    let mut seen = 0;
    for row in &mut cursor {
        let row = row.unwrap();
        let Value::Blob(bytes) = &row[1] else {
            panic!("expected blob");
        };
        if let Some(old) = &previous {
            assert!(old <= bytes, "result rows are not ordered");
        }
        previous = Some(bytes.clone());
        seen += 1;
    }
    assert_eq!(seen, 240);
    drop(cursor);
    let done = db.resource_stats();
    assert_eq!(done.sort_buffer_bytes, 0);
    assert_eq!(done.spill_file_bytes, 0);
    assert_eq!(done.temp_dir_bytes, 0);
    assert!(done.temp_dir_peak_bytes > 0);

    let too_small = ResourceLimits {
        max_sort_buffer_bytes: 128,
        ..ResourceLimits::default()
    };
    db.set_resource_limits(too_small);
    let error = match db.query("SELECT id,body FROM t ORDER BY body") {
        Ok(_) => panic!("sort buffer budget was not enforced"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::ResourceLimit, "{}", error.message);
    assert!(error.message.contains("sort buffer"), "{}", error.message);
    let after = db.resource_stats();
    assert_eq!(after.sort_buffer_bytes, 0);
    assert_eq!(after.spill_file_bytes, 0);
    assert_eq!(after.temp_dir_bytes, 0);
}

#[test]
fn spill_and_temp_directory_quotas_are_enforced_separately() {
    let _serial = serial();
    let scratch = Scratch::new("quotas");
    let mut db =
        Database::open_with_options(scratch.0.join("db"), options(ResourceLimits::default()))
            .unwrap();
    fill_table(&mut db, 400, 512);
    let sql = "SELECT id,body FROM t ORDER BY body";

    db.set_resource_limits(ResourceLimits {
        max_spill_file_bytes: 1024,
        max_temp_dir_bytes: 64 * 1024 * 1024,
        ..ResourceLimits::default()
    });
    let error = match db.query(sql) {
        Ok(_) => panic!("spill file budget was not enforced"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::ResourceLimit, "{}", error.message);
    assert!(
        error.message.contains("spill file bytes"),
        "{}",
        error.message
    );

    db.set_resource_limits(ResourceLimits {
        max_spill_file_bytes: 64 * 1024 * 1024,
        max_temp_dir_bytes: 1024,
        ..ResourceLimits::default()
    });
    let error = match db.query(sql) {
        Ok(_) => panic!("temp directory budget was not enforced"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::ResourceLimit, "{}", error.message);
    assert!(
        error.message.contains("temp directory bytes"),
        "{}",
        error.message
    );
    let failed = db.resource_stats();
    assert_eq!(failed.spill_file_bytes, 0);
    assert_eq!(failed.temp_dir_bytes, 0);

    db.set_resource_limits(ResourceLimits {
        max_spill_file_bytes: 4 * 1024 * 1024,
        max_temp_dir_bytes: 2 * 1024 * 1024,
        ..ResourceLimits::default()
    });
    let mut cursor = db.query(sql).unwrap();
    let live = db.resource_stats();
    assert!(live.spill_file_bytes > 0);
    assert_eq!(live.temp_dir_bytes, live.spill_file_bytes);
    assert!(live.spill_file_bytes <= live.spill_file_limit_bytes);
    assert!(live.temp_dir_bytes <= live.temp_dir_limit_bytes);
    assert!(live.temp_dir_peak_bytes <= live.temp_dir_limit_bytes);
    let mut count = 0;
    for row in &mut cursor {
        row.unwrap();
        count += 1;
    }
    assert_eq!(count, 400);
    drop(cursor);
    assert_eq!(db.resource_stats().temp_dir_bytes, 0);
}

#[test]
fn each_connection_has_its_own_temp_quota_and_workspace_cleanup() {
    let _serial = serial();
    let scratch = Scratch::new("connections");
    let scratch_temp = scratch.0.join("scratch");
    std::fs::create_dir_all(&scratch_temp).unwrap();
    let _env = TempDirEnv::set(&scratch_temp);
    let limits = ResourceLimits {
        max_spill_file_bytes: 8 * 1024 * 1024,
        max_temp_dir_bytes: 4 * 1024 * 1024,
        ..ResourceLimits::default()
    };
    let mut db = Database::open_with_options(scratch.0.join("db"), options(limits)).unwrap();
    fill_table(&mut db, 400, 512);
    let mut connection = db.connect().unwrap();
    connection.set_resource_limits(ResourceLimits {
        max_temp_dir_bytes: 1024,
        ..limits
    });
    let sql = "SELECT id,body FROM t ORDER BY body";

    let mut cursor = db.query(sql).unwrap();
    let db_stats = db.resource_stats();
    assert!(db_stats.temp_dir_bytes > 0);
    assert_eq!(db_stats.spill_file_bytes, db_stats.temp_dir_bytes);
    assert_eq!(db_stats.temp_dir_bytes as u64, tree_bytes(&scratch_temp));
    assert!(dir_entries(&scratch_temp) > 0);
    assert_eq!(connection.resource_stats().temp_dir_bytes, 0);
    assert_eq!(connection.resource_stats().temp_dir_limit_bytes, 1024);
    let error = match connection.query(sql) {
        Ok(_) => panic!("per-connection temp quota was not enforced"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::ResourceLimit, "{}", error.message);
    assert!(
        error.message.contains("temp directory bytes"),
        "{}",
        error.message
    );
    assert_eq!(connection.resource_stats().temp_dir_bytes, 0);
    assert_eq!(db.resource_stats().temp_dir_bytes, db_stats.temp_dir_bytes);

    let mut seen = 0;
    for row in &mut cursor {
        row.unwrap();
        seen += 1;
    }
    assert_eq!(seen, 400);
    drop(cursor);
    assert_eq!(db.resource_stats().temp_dir_bytes, 0);
    assert_eq!(dir_entries(&scratch_temp), 0);

    connection.set_resource_limits(limits);
    let mut second = connection.query(sql).unwrap();
    assert!(connection.resource_stats().temp_dir_bytes > 0);
    assert_eq!(
        connection.resource_stats().temp_dir_bytes as u64,
        tree_bytes(&scratch_temp)
    );
    let mut seen = 0;
    for row in &mut second {
        row.unwrap();
        seen += 1;
    }
    assert_eq!(seen, 400);
    drop(second);
    assert_eq!(connection.resource_stats().temp_dir_bytes, 0);
    assert_eq!(dir_entries(&scratch_temp), 0);
}

#[test]
fn free_page_threshold_reclaims_trailing_pages_after_rollback() {
    let _serial = serial();
    let scratch = Scratch::new("reclaim");
    let path = scratch.0.join("db");
    let limits = ResourceLimits {
        free_page_reclaim_threshold: 8,
        free_page_reclaim_target: 2,
        ..ResourceLimits::default()
    };
    let mut db = Database::open_with_options(&path, options(limits)).unwrap();
    db.execute_atomic("CREATE TABLE t(id INTEGER, body BLOB NOT NULL)")
        .unwrap();
    db.begin().unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..20).map(|id| {
            Ok(vec![
                Value::Integer(id),
                Value::Blob(payload(id as usize, 1000)),
            ])
        }),
    )
    .unwrap();
    db.commit().unwrap();
    let baseline = std::fs::metadata(sidecar(&path, ".pages")).unwrap().len();
    db.begin().unwrap();
    db.bulk_insert(
        "t",
        &[],
        (100..220).map(|id| {
            Ok(vec![
                Value::Integer(id),
                Value::Blob(payload(id as usize, 3000)),
            ])
        }),
    )
    .unwrap();
    let during = std::fs::metadata(sidecar(&path, ".pages")).unwrap().len();
    assert!(during > baseline);
    db.rollback().unwrap();
    let after = std::fs::metadata(sidecar(&path, ".pages")).unwrap().len();
    let stats = db.resource_stats();
    assert!(stats.reclaimed_pages > 0);
    assert_eq!(stats.free_pages, 2);
    assert!(
        after <= baseline + 2 * 4096,
        "reclaimed file should shrink near baseline: baseline={baseline} during={during} after={after}"
    );
    assert!(after < during);
    let rows = db
        .query("SELECT COUNT(*) FROM t")
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(20)]]);
    drop(db);
    let db = Database::open(&path).unwrap();
    let rows = db
        .query("SELECT COUNT(*) FROM t")
        .unwrap()
        .collect::<rusql::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(20)]]);
}

#[cfg(target_os = "linux")]
const CHILD_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(target_os = "linux")]
const CHILD_TEMP_LIMIT: usize = 80 * 1024 * 1024;

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
#[test]
fn bounded_resources_child() {
    let Ok(path) = std::env::var("RUSQL_RESOURCE_CHILD_PATH") else {
        return;
    };
    let rows: usize = std::env::var("RUSQL_RESOURCE_CHILD_ROWS")
        .unwrap()
        .parse()
        .unwrap();
    let size: usize = std::env::var("RUSQL_RESOURCE_CHILD_BLOB_BYTES")
        .unwrap()
        .parse()
        .unwrap();
    let scratch = PathBuf::from(std::env::var_os("RUSQL_TEMP_DIR").unwrap());
    let limits = ResourceLimits {
        max_decode_cache_bytes: 4 * 1024 * 1024,
        max_sort_buffer_bytes: 512 * 1024,
        max_spill_file_bytes: CHILD_TEMP_LIMIT,
        max_temp_dir_bytes: CHILD_TEMP_LIMIT,
        ..ResourceLimits::default()
    };
    let mut db = Database::open_with_options(&path, options(limits)).unwrap();
    db.set_spill_config(Config {
        run_bytes: 512 * 1024,
        max_row_bytes: 256 * 1024,
        merge_fan_in: 4,
    });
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

    let mut cursor = db
        .query("SELECT id,payload FROM big ORDER BY payload")
        .unwrap();
    let live = db.resource_stats();
    assert!(live.temp_dir_bytes > 0);
    assert_eq!(live.temp_dir_bytes, live.spill_file_bytes);
    assert!(live.temp_dir_bytes <= live.temp_dir_limit_bytes);
    assert!(live.temp_dir_peak_bytes <= live.temp_dir_limit_bytes);
    assert!(live.spill_file_peak_bytes <= live.spill_file_limit_bytes);
    assert!(live.sort_buffer_bytes <= live.sort_buffer_limit_bytes);
    assert!(live.sort_buffer_peak_bytes <= live.sort_buffer_limit_bytes);
    assert!(live.cache_bytes <= live.cache_limit_bytes);
    let actual = tree_bytes(&scratch);
    assert_eq!(
        actual, live.temp_dir_bytes as u64,
        "temp accounting must match actual file bytes"
    );
    std::thread::sleep(std::time::Duration::from_millis(250));
    let mut previous: Option<Vec<u8>> = None;
    let mut seen = 0usize;
    for item in &mut cursor {
        let row = item.unwrap();
        let Value::Integer(id) = &row[0] else {
            panic!("expected integer id");
        };
        let Value::Blob(bytes) = &row[1] else {
            panic!("expected blob payload");
        };
        assert_eq!(*bytes, payload(*id as usize, size));
        if let Some(old) = &previous {
            assert!(old <= bytes, "rows are not sorted by payload");
        }
        previous = Some(bytes.clone());
        seen += 1;
    }
    assert_eq!(seen, rows);
    drop(cursor);
    let done = db.resource_stats();
    assert_eq!(done.temp_dir_bytes, 0);
    assert_eq!(done.spill_file_bytes, 0);
    assert_eq!(done.sort_buffer_bytes, 0);
    assert!(done.temp_dir_peak_bytes > 0);
    assert!(done.temp_dir_peak_bytes <= CHILD_TEMP_LIMIT);
    assert_eq!(dir_entries(&scratch), 0);
    let rss = vm_hwm_kib();
    assert!(
        rss * 1024 < CHILD_MEMORY_BYTES,
        "peak RSS exceeded allowance: {rss} KiB"
    );
    println!(
        "rows={rows} blob_bytes={size} peak_rss_kib={rss} temp_peak_bytes={} spill_peak_bytes={}",
        done.temp_dir_peak_bytes, done.spill_file_peak_bytes
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bounded_rss_and_disk_on_large_dataset() {
    let _serial = serial();
    let rows = 512usize;
    let size = 16 * 1024usize;
    assert!(rows * size >= 8 * 1024 * 1024);
    let scratch = Scratch::new("bounded");
    let temp_dir = scratch.0.join("scratch");
    std::fs::create_dir_all(&temp_dir).unwrap();
    let db_path = scratch.0.join("big.db");
    let stdout_path = scratch.0.join("child.stdout");
    let stderr_path = scratch.0.join("child.stderr");
    let executable = std::env::current_exe().unwrap();
    let mut command = std::process::Command::new("prlimit");
    command
        .arg(format!("--as={CHILD_MEMORY_BYTES}:{CHILD_MEMORY_BYTES}"))
        .arg("--")
        .arg(&executable)
        .args([
            "--exact",
            "bounded_resources_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("RUSQL_RESOURCE_CHILD_PATH", &db_path)
        .env("RUSQL_RESOURCE_CHILD_ROWS", rows.to_string())
        .env("RUSQL_RESOURCE_CHILD_BLOB_BYTES", size.to_string())
        .env("RUSQL_TEMP_DIR", &temp_dir)
        .stdout(std::fs::File::create(&stdout_path).unwrap())
        .stderr(std::fs::File::create(&stderr_path).unwrap());
    let mut child = command.spawn().unwrap();
    let mut observed_peak = 0u64;
    let status = loop {
        observed_peak = observed_peak.max(tree_bytes(&temp_dir));
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    observed_peak = observed_peak.max(tree_bytes(&temp_dir));
    let stdout = std::fs::read_to_string(&stdout_path).unwrap();
    let stderr = std::fs::read_to_string(&stderr_path).unwrap();
    assert!(
        status.success(),
        "bounded child failed: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        observed_peak > 4 * 1024 * 1024,
        "large dataset never appeared as bounded scratch files: {observed_peak}"
    );
    assert!(
        observed_peak <= CHILD_TEMP_LIMIT as u64,
        "scratch files exceeded temp quota: {observed_peak}"
    );
    assert_eq!(
        dir_entries(&temp_dir),
        0,
        "temporary workspace leaked after child exit"
    );
}
