#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{cases, diagnostic, seed, Rng, TempDir, CONCURRENCY_SEED, RESOURCE_SEED};
use rusql::v2::disk::Database as DiskDatabase;
use rusql::{
    DatabaseOptions, ExecutionLimits, Limits, MemoryDatabase, QueryLimits, QueryResult, Value,
};
use std::sync::{Arc, Barrier};

#[test]
fn resource_exhaustion_fuzz_target() {
    let target = "resource_limits";
    let seed = seed(RESOURCE_SEED);
    let mut rng = Rng::new(seed);
    let count = cases(16);
    for case in 0..count {
        let max_sql = 24 + rng.below(160);
        let mut db = MemoryDatabase::with_limits(Limits {
            max_sql_bytes: max_sql,
            max_storage_bytes: 1024 * 1024,
        });
        let setup = "CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1), (2), (3)";
        if let Err(error) = db.execute_sql(setup) {
            assert!(!error.message.is_empty());
        }
        let query_limits = QueryLimits {
            max_intermediate_rows: rng.below(5),
            max_join_pairs: rng.below(5),
            max_intermediate_bytes: rng.below(64),
        };
        let execution_limits = ExecutionLimits {
            max_output_rows: rng.below(5),
            max_output_bytes: rng.below(64),
            max_work_steps: rng.below(32) as u64,
        };
        db.set_query_limits(query_limits);
        db.set_execution_limits(execution_limits);
        let long = format!("SELECT {} FROM t", vec!["1"; 2 + rng.below(40)].join("+"));
        for sql in [
            long.as_str(),
            "SELECT n FROM t",
            "SELECT n FROM t WHERE n > 0 ORDER BY n",
            "SELECT COUNT(*) FROM t",
            "SELECT a.n FROM t a CROSS JOIN t b",
            "SELECT SUM(n) FROM t",
        ] {
            let diag = diagnostic(
                seed,
                target,
                case,
                &format!(
                    "engine=memory sql={sql:?} max_sql={max_sql} query_limits={query_limits:?} execution_limits={execution_limits:?}"
                ),
            );
            let result = db.execute_sql(sql);
            if sql.len() > max_sql {
                assert!(result.is_err(), "oversized SQL accepted; {diag}");
            }
            if let Err(error) = result {
                assert!(!error.message.is_empty(), "empty limit error; {diag}");
            }
        }
        db.set_query_limits(QueryLimits::default());
        db.set_execution_limits(ExecutionLimits::default());
        let token = db.cancellation_token();
        token.cancel();
        let cancelled = db.execute_sql("SELECT 1");
        let error = cancelled.expect_err("cancelled SELECT succeeded");
        assert!(
            error.message.contains("cancelled"),
            "unexpected cancellation error: {error}; case={case}"
        );
        token.reset();
        assert!(db.execute_sql("SELECT 1").is_ok());
    }
    let disk_cases = cases(8);
    for case in 0..disk_cases {
        let temp = TempDir::new("resource-disk");
        let path = temp.path("db");
        let options = DatabaseOptions {
            limits: Limits {
                max_sql_bytes: 32 + rng.below(128),
                max_storage_bytes: 1024 * 1024,
            },
            query_limits: QueryLimits {
                max_intermediate_rows: rng.below(5),
                max_join_pairs: rng.below(5),
                max_intermediate_bytes: rng.below(64),
            },
            execution_limits: ExecutionLimits {
                max_output_rows: rng.below(5),
                max_output_bytes: rng.below(64),
                max_work_steps: rng.below(32) as u64,
            },
            max_wal_payload_bytes: 32 + rng.below(256),
            max_metadata_bytes: 32 + rng.below(256),
            ..DatabaseOptions::default()
        };
        let mut disk = DiskDatabase::open_with_options(&path, options.clone()).unwrap();
        let setup =
            disk.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1), (2), (3)");
        if let Err(error) = &setup {
            assert!(!error.to_string().is_empty(), "case={case}");
        }
        let sql = match rng.below(6) {
            0 => "SELECT n FROM t",
            1 => "SELECT COUNT(*) FROM t",
            2 => "SELECT n FROM t WHERE n > 1 ORDER BY n",
            3 => "SELECT a.n FROM t a CROSS JOIN t b",
            4 => "SELECT SUM(n) FROM t",
            _ => "SELECT n FROM t ORDER BY n DESC LIMIT 2",
        };
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!(
                "engine=disk sql={sql:?} max_sql={} wal_limit={} metadata_limit={}",
                options.limits.max_sql_bytes,
                options.max_wal_payload_bytes,
                options.max_metadata_bytes
            ),
        );
        let result = disk.execute_sql(sql);
        if let Err(error) = &result {
            assert!(!error.to_string().is_empty(), "empty limit error; {diag}");
        }
        let token = disk.cancellation_token();
        token.cancel();
        let cancelled = disk.execute_sql("SELECT 1");
        assert!(
            cancelled.is_err(),
            "cancelled disk SELECT succeeded; {diag}"
        );
        token.reset();
        let _ = disk.execute_sql("SELECT 1");
        let _ = disk.rollback();
        drop(disk);
        let reopened = DiskDatabase::open(&path);
        assert!(reopened.is_ok(), "reopen failed after limits; {diag}");
    }
}

fn v2_value(db: &mut rusql::v2::MemoryDatabase, sql: &str) -> i64 {
    let results = db.execute_sql(sql).unwrap();
    match results.into_iter().last() {
        Some(QueryResult::Select { rows, .. }) => rows[0][0].as_i64().unwrap(),
        other => panic!("expected SELECT, got {other:?}"),
    }
}

#[test]
fn concurrency_stress_fuzz_target() {
    let target = "concurrency_stress";
    let seed = seed(CONCURRENCY_SEED);
    let mut rng = Rng::new(seed);
    let writer_steps = 6 + rng.below(10) as i64;
    let readers = 3usize;
    let reader_queries = 32 + rng.below(40);
    let final_value = writer_steps * 2;
    let mut shared = rusql::v2::MemoryDatabase::new();
    shared
        .execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, v INT); INSERT INTO t VALUES (0, 0)")
        .unwrap();
    let barrier = Arc::new(Barrier::new(readers + 2));
    let writer = shared.connect();
    let writer_barrier = barrier.clone();
    let writer_seed = seed ^ 0xa5a5_5a5a_1234_5678;
    let writer_handle = std::thread::spawn(move || {
        let mut writer = writer;
        let mut local = Rng::new(writer_seed);
        writer_barrier.wait();
        for _ in 0..writer_steps {
            writer.begin().unwrap();
            writer
                .execute_sql("UPDATE t SET v = v + 1 WHERE id = 0")
                .unwrap();
            writer
                .execute_sql("UPDATE t SET v = v + 1 WHERE id = 0")
                .unwrap();
            if local.below(4) == 0 {
                std::thread::yield_now();
            }
            writer.commit().unwrap();
        }
        v2_value(&mut writer, "SELECT v FROM t WHERE id = 0")
    });
    let mut handles = Vec::new();
    for reader_index in 0..readers {
        let mut reader = shared.connect();
        let reader_barrier = barrier.clone();
        let reader_seed = seed ^ ((reader_index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        handles.push(std::thread::spawn(move || {
            let mut local = Rng::new(reader_seed);
            reader_barrier.wait();
            for _ in 0..reader_queries {
                if local.below(3) == 0 {
                    let snapshot = reader.snapshot().unwrap();
                    let results = snapshot
                        .execute_sql("SELECT v FROM t WHERE id = 0")
                        .unwrap();
                    let value = match results.last() {
                        Some(QueryResult::Select { rows, .. }) => rows[0][0].as_i64().unwrap(),
                        other => panic!("expected snapshot SELECT, got {other:?}"),
                    };
                    assert!(
                        (0..=final_value).contains(&value),
                        "snapshot value {value} outside 0..={final_value} (reader {reader_index})"
                    );
                    let count = snapshot.execute_sql("SELECT COUNT(*) FROM t").unwrap();
                    match count.last() {
                        Some(QueryResult::Select { rows, .. }) => {
                            assert_eq!(rows[0][0], Value::Integer(1));
                        }
                        other => panic!("expected snapshot count, got {other:?}"),
                    }
                } else {
                    let results = reader.execute_sql("SELECT v FROM t WHERE id = 0").unwrap();
                    let value = match results.last() {
                        Some(QueryResult::Select { rows, .. }) => rows[0][0].as_i64().unwrap(),
                        other => panic!("expected reader SELECT, got {other:?}"),
                    };
                    assert!(
                        (0..=final_value).contains(&value),
                        "reader value {value} outside 0..={final_value}"
                    );
                }
                if local.below(5) == 0 {
                    std::thread::yield_now();
                }
            }
        }));
    }
    barrier.wait();
    let observed = writer_handle.join().unwrap();
    assert_eq!(observed, final_value, "writer final value mismatch");
    for handle in handles {
        handle.join().unwrap();
    }
    let diag = diagnostic(
        seed,
        target,
        0,
        &format!("writer_steps={writer_steps} readers={readers} reader_queries={reader_queries}"),
    );
    assert_eq!(
        v2_value(&mut shared, "SELECT v FROM t WHERE id = 0"),
        final_value,
        "{diag}"
    );
}

#[test]
fn concurrent_writers_stress_target() {
    const WRITERS_SEED: u64 = 0xc0c0_0009_5eed_000d;
    let target = "concurrent_writers_stress";
    let seed = seed(WRITERS_SEED);
    let mut rng = Rng::new(seed);
    let writers = 3usize;
    let rows_per_writer = 4usize;
    let steps = 2 + rng.below(3);
    let temp = TempDir::new("writers-stress");
    let path = temp.path("db");
    let mut db = DiskDatabase::open_multi_writer(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
         CREATE TABLE u(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);",
    )
    .unwrap();
    db.begin().unwrap();
    for writer in 0..writers {
        for row in 0..rows_per_writer {
            let id = (writer * rows_per_writer + row) as i64;
            db.execute_params(
                "INSERT INTO t VALUES (?, 0)",
                &[Value::Integer(id)],
            )
            .unwrap();
            db.execute_params(
                "INSERT INTO u VALUES (?, 0)",
                &[Value::Integer(id)],
            )
            .unwrap();
        }
    }
    db.commit().unwrap();
    let barrier = Arc::new(Barrier::new(writers + 1));
    let mut handles = Vec::new();
    for writer in 0..writers {
        let mut connection = db.connect().unwrap();
        let barrier = barrier.clone();
        let writer_seed = seed ^ ((writer as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        handles.push(std::thread::spawn(move || {
            let mut local = Rng::new(writer_seed);
            barrier.wait();
            for _ in 0..steps {
                connection.begin().unwrap();
                for row in 0..rows_per_writer {
                    let id = (writer * rows_per_writer + row) as i64;
                    if writer % 2 == 0 {
                        connection
                            .execute_params(
                                "UPDATE t SET v = v + 1 WHERE id = ?",
                                &[Value::Integer(id)],
                            )
                            .unwrap();
                    } else {
                        connection
                            .execute_params(
                                "UPDATE u SET v = v + 1 WHERE id = ?",
                                &[Value::Integer(id)],
                            )
                            .unwrap();
                    }
                    if local.below(4) == 0 {
                        std::thread::yield_now();
                    }
                }
                connection.commit().unwrap();
            }
            connection.begin().unwrap();
            let count = match connection
                .execute_sql("PRAGMA active_writers")
                .unwrap()
                .remove(0)
            {
                QueryResult::Select { rows, .. } => rows[0][0].as_i64().unwrap(),
                other => panic!("expected PRAGMA SELECT, got {other:?}"),
            };
            assert!(
                (1..=writers as i64).contains(&count),
                "active writer count {count} outside 1..={writers}"
            );
            connection.rollback().unwrap();
        }));
    }
    barrier.wait();
    for handle in handles {
        handle.join().unwrap();
    }
    let diag = diagnostic(
        seed,
        target,
        0,
        &format!("writers={writers} rows_per_writer={rows_per_writer} steps={steps}"),
    );
    assert_eq!(db.active_writers(), 0, "{diag}");
    assert_eq!(
        db.query("SELECT SUM(v), COUNT(*) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![
            Value::Integer((writers - writers / 2) as i64 * rows_per_writer as i64 * steps as i64),
            Value::Integer((writers * rows_per_writer) as i64)
        ],
        "{diag}"
    );
    assert_eq!(
        db.query("SELECT SUM(v), COUNT(*) FROM u")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![
            Value::Integer((writers / 2) as i64 * rows_per_writer as i64 * steps as i64),
            Value::Integer((writers * rows_per_writer) as i64)
        ],
        "{diag}"
    );
    db.query("PRAGMA integrity_check").unwrap().count();
    assert_eq!(
        db.query("PRAGMA active_writers")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Integer(0)],
        "{diag}"
    );
    drop(db);
    let db = DiskDatabase::open(&path).unwrap();
    assert_eq!(
        db.query("SELECT COUNT(*) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Integer((writers * rows_per_writer) as i64)],
        "{diag}"
    );
}
