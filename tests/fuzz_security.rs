#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{cases, diagnostic, seed, Rng, TempDir, CORRUPTION_SEED};
#[cfg(unix)]
use fuzz_support::CRASH_SEED;
use rusql::v2::disk::Database as DiskDatabase;
use rusql::{QueryResult, Value};
use std::path::Path;

fn disk_rows(db: &mut DiskDatabase, sql: &str) -> std::result::Result<Vec<Vec<Value>>, String> {
    let results = db.execute_sql(sql).map_err(|error| error.to_string())?;
    match results.into_iter().last() {
        Some(QueryResult::Select { rows, .. }) => Ok(rows),
        other => Err(format!("expected SELECT, got {other:?}")),
    }
}

fn copy_nonlock_files(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_file() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".lock") {
            continue;
        }
        std::fs::copy(entry.path(), to.join(Path::new(&name))).unwrap();
    }
}

#[test]
fn malformed_database_files_fuzz_target() {
    let target = "malformed_database_files";
    let seed = seed(CORRUPTION_SEED);
    let mut rng = Rng::new(seed);
    let fixed: [&[u8]; 4] = [b"", b"RUSQL\n", b"SQLite format 3\0", b"RUSQLW1\0"];
    let count = cases(10);
    for case in 0..count {
        let temp = TempDir::new("malformed-db");
        let path = temp.path("db");
        let bytes = if case < fixed.len() {
            fixed[case].to_vec()
        } else {
            let length = match rng.below(5) {
                0 => 1,
                1 => 15,
                2 => 64,
                3 => 257,
                _ => 1 + rng.below(4096),
            };
            (0..length).map(|_| rng.byte()).collect()
        };
        let prefix = &bytes[..bytes.len().min(16)];
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!("len={} prefix={prefix:?}", bytes.len()),
        );
        std::fs::write(&path, &bytes).unwrap();
        match DiskDatabase::open(&path) {
            Ok(mut db) => {
                let probe = db.execute_sql("SELECT 1").map_err(|e| e.to_string());
                assert!(
                    probe.is_ok(),
                    "opened database is unusable: {probe:?}; {diag}"
                );
                drop(db);
            }
            Err(error) => {
                assert!(!error.to_string().is_empty(), "empty open error; {diag}");
            }
        }
    }
}

#[test]
fn disk_corruption_fuzz_target() {
    let target = "disk_corruption";
    let seed = seed(CORRUPTION_SEED);
    let mut rng = Rng::new(seed);
    let base = TempDir::new("corruption-base");
    let base_path = base.path("db");
    {
        let mut db = DiskDatabase::open(&base_path).unwrap();
        db.execute_sql(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b')",
        )
        .unwrap();
        db.checkpoint().unwrap();
    }
    let mut files: Vec<(std::ffi::OsString, Vec<u8>)> = std::fs::read_dir(base.dir())
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            if !entry.file_type().unwrap().is_file() {
                return None;
            }
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".lock") {
                return None;
            }
            Some((name, std::fs::read(entry.path()).unwrap()))
        })
        .collect();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    assert!(
        files.iter().any(|(name, _)| name.to_string_lossy() == "db"),
        "base database file missing"
    );
    let count = cases(10);
    for case in 0..count {
        let (name, original) = files[rng.below(files.len())].clone();
        let mut mutated = original.clone();
        let mutation = if mutated.is_empty() {
            "empty file".to_string()
        } else {
            match rng.below(4) {
                0 => {
                    let cut = rng.below(mutated.len());
                    mutated.truncate(cut);
                    format!("truncate to {cut}")
                }
                1 => {
                    let flips = 1 + rng.below(3);
                    let mut offsets = Vec::with_capacity(flips);
                    for _ in 0..flips {
                        let offset = rng.below(mutated.len());
                        let bit = rng.below(8);
                        mutated[offset] ^= 1 << bit;
                        offsets.push((offset, bit));
                    }
                    format!("flip bits {offsets:?}")
                }
                2 => {
                    let start = rng.below(mutated.len());
                    let length = 1 + rng.below((mutated.len() - start).min(16));
                    mutated[start..start + length].fill(0);
                    format!("zero {start}..{}", start + length)
                }
                _ => {
                    let extra = 1 + rng.below(64);
                    let start = mutated.len();
                    for _ in 0..extra {
                        mutated.push(rng.byte());
                    }
                    format!("append {extra} bytes at {start}")
                }
            }
        };
        let file_name = name.to_string_lossy().to_string();
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!(
                "file={file_name} original_len={} mutation={mutation}",
                original.len()
            ),
        );
        let temp = TempDir::new("corruption-case");
        copy_nonlock_files(base.dir(), temp.dir());
        std::fs::write(temp.path(&file_name), &mutated).unwrap();
        let path = temp.path("db");
        match DiskDatabase::open(&path) {
            Ok(mut db) => match disk_rows(&mut db, "SELECT id, v FROM t ORDER BY id") {
                Ok(rows) => {
                    assert!(
                        rows.iter().all(|row| row.len() == 2),
                        "unexpected row width {rows:?}; {diag}"
                    );
                }
                Err(error) => assert!(!error.is_empty(), "empty query error; {diag}"),
            },
            Err(error) => assert!(!error.to_string().is_empty(), "empty open error; {diag}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn fuzz_crash_child() {
    let Ok(path) = std::env::var("RUSQL_FUZZ_CRASH_PATH") else {
        return;
    };
    let barrier = std::env::var("RUSQL_FUZZ_CRASH_BARRIER").unwrap();
    let row = std::env::var("RUSQL_FUZZ_CRASH_ROW").unwrap();
    let value = std::env::var("RUSQL_FUZZ_CRASH_VALUE").unwrap();
    let mut db = DiskDatabase::open(&path).unwrap();
    let target = barrier.clone();
    db.set_storage_observer(Some(std::sync::Arc::new(move |observed| {
        if format!("{observed:?}") == target {
            std::process::exit(73);
        }
        Ok(())
    })))
    .unwrap();
    db.execute_sql(&format!("INSERT INTO t VALUES ({row}, '{value}')"))
        .unwrap();
    panic!("crash barrier {barrier} was not reached");
}

#[cfg(unix)]
#[test]
fn crash_recovery_fuzz_target() {
    let target = "crash_recovery";
    let seed = seed(CRASH_SEED);
    let mut rng = Rng::new(seed);
    let mut barriers = [
        "BeforeWrite",
        "AfterHeader",
        "AfterPayload",
        "AfterMarker",
        "BeforeSync",
        "AfterSync",
    ];
    rng.shuffle(&mut barriers);
    let count = cases(4).min(barriers.len());
    for (case, barrier) in barriers.iter().enumerate().take(count) {
        let barrier = *barrier;
        let temp = TempDir::new("crash-recovery");
        let path = temp.path("db");
        {
            let mut db = DiskDatabase::open(&path).unwrap();
            db.execute_sql(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'base')",
            )
            .unwrap();
        }
        let row = 2 + case as i64;
        let value = format!("v{}", rng.below(1000));
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!("barrier={barrier} row={row} value={value:?}"),
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fuzz_crash_child", "--nocapture"])
            .env("RUSQL_FUZZ_CRASH_PATH", &path)
            .env("RUSQL_FUZZ_CRASH_BARRIER", barrier)
            .env("RUSQL_FUZZ_CRASH_ROW", row.to_string())
            .env("RUSQL_FUZZ_CRASH_VALUE", &value)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(73),
            "crash child did not reach barrier {barrier}: {output:?}; {diag}"
        );
        let mut db = DiskDatabase::open(&path)
            .unwrap_or_else(|error| panic!("{diag}: reopen failed: {error}"));
        let rows = disk_rows(&mut db, "SELECT id, v FROM t ORDER BY id")
            .unwrap_or_else(|error| panic!("{diag}: query failed: {error}"));
        let base = vec![vec![Value::Integer(1), Value::Text("base".into())]];
        let with_new = vec![
            base[0].clone(),
            vec![Value::Integer(row), Value::Text(value.clone())],
        ];
        assert!(
            rows == base || rows == with_new,
            "unexpected recovered rows {rows:?}; {diag}"
        );
        let extra = 100 + case as i64;
        db.execute_sql(&format!("INSERT INTO t VALUES ({extra}, 'after')"))
            .unwrap_or_else(|error| panic!("{diag}: {error}"));
        let after = disk_rows(&mut db, "SELECT id, v FROM t ORDER BY id").unwrap();
        assert_eq!(after.last().unwrap()[0], Value::Integer(extra), "{diag}");
        drop(db);
        let mut reopened = DiskDatabase::open(&path).unwrap();
        let reopened_rows = disk_rows(&mut reopened, "SELECT id, v FROM t ORDER BY id").unwrap();
        assert_eq!(
            reopened_rows, after,
            "post-recovery reopen changed rows; {diag}"
        );
    }
}
