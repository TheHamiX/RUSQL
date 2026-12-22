#![cfg(unix)]
use rusql::{
    v2::{
        self,
        disk::{self, migration},
    },
    QueryResult, Value,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from("target/disk-migration").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn rows(db: &mut disk::Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().remove(0) {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!("not rows"),
    }
}

#[test]
fn migrates_v2_checkpoint_wal_exact_ids_schema_metadata_and_values() {
    let temp = Temp::new();
    let source = temp.path("old");
    let (sequence, table, ids);
    {
        let mut old = v2::MemoryDatabase::open(&source).unwrap();
        old.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY,p INT REFERENCES p(id),r REAL DEFAULT -0.0,b BLOB,n INT CHECK(n>0)); CREATE INDEX ci ON c(p); INSERT INTO p VALUES(7); INSERT INTO c VALUES(1,7,-0.0,X'00FF',2)").unwrap();
        old.set_metadata("position", vec![0, 1, 255]).unwrap();
        old.checkpoint().unwrap();
        old.execute_sql("UPDATE c SET n=3; INSERT INTO c VALUES(2,7,1.5,X'',4)")
            .unwrap();
        let s = old.snapshot().unwrap();
        sequence = s.commit_seq();
        table = s.table_id("c").unwrap();
        ids = s.row_ids("c").unwrap().to_vec();
    }
    let before = std::fs::read(&source).unwrap();
    let mut db =
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), sequence);
    assert_eq!(db.snapshot().unwrap().table_id("c").unwrap(), table);
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert_eq!(
        db.snapshot().unwrap().metadata("position"),
        Some([0, 1, 255].as_slice())
    );
    let result = rows(&mut db, "SELECT r,b,n FROM c ORDER BY id");
    assert_eq!(result[0][0].encode(), "r8000000000000000");
    assert_eq!(result[0][1], Value::Blob(vec![0, 255]));
    assert!(db
        .execute_sql("INSERT INTO c(id,p,n) VALUES(9,99,1)")
        .is_err());
    assert!(db
        .execute_sql("INSERT INTO c(id,p,n) VALUES(9,7,0)")
        .is_err());
    migration::export(&db.snapshot().unwrap(), temp.path("export")).unwrap();
    let mut round = migration::migrate(
        temp.path("export"),
        temp.path("round"),
        disk::Database::default_options(),
    )
    .unwrap();
    assert_eq!(
        round.snapshot().unwrap().metadata("position"),
        Some([0, 1, 255].as_slice())
    );
    assert_eq!(round.snapshot().unwrap().table_id("c").unwrap(), table);
    assert_eq!(round.snapshot().unwrap().row_ids("c").unwrap(), ids);
    assert_eq!(
        rows(&mut round, "SELECT * FROM c ORDER BY id"),
        rows(&mut db, "SELECT * FROM c ORDER BY id")
    );
    assert_eq!(std::fs::read(source).unwrap(), before);
}

#[test]
fn empty_v2_and_portable_preserve_zero_sequence() {
    let temp = Temp::new();
    let source = temp.path("empty");
    drop(v2::MemoryDatabase::open(&source).unwrap());
    let db =
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), 0);
    migration::export(&db.snapshot().unwrap(), temp.path("export")).unwrap();
    let mut round = migration::migrate(
        temp.path("export"),
        temp.path("round"),
        disk::Database::default_options(),
    )
    .unwrap();
    assert_eq!(round.snapshot().unwrap().commit_seq(), 0);
    assert_eq!(rows(&mut round, "SELECT 7"), vec![vec![Value::Integer(7)]]);
}

#[test]
fn legacy_export_streams_exact_values_and_rejects_metadata() {
    let temp = Temp::new();
    let mut db = disk::Database::open(temp.path("db")).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,n REAL DEFAULT -0.0,b BLOB); INSERT INTO t VALUES(7,-0.0,X'FFFF')").unwrap();
    migration::export_legacy(&db.snapshot().unwrap(), temp.path("legacy")).unwrap();
    let mut copy = migration::migrate(
        temp.path("legacy"),
        temp.path("copy"),
        disk::Database::default_options(),
    )
    .unwrap();
    assert_eq!(
        rows(&mut copy, "SELECT n,b FROM t")[0][0].encode(),
        "r8000000000000000"
    );
    db.set_metadata("position", vec![1]).unwrap();
    assert!(migration::export_legacy(&db.snapshot().unwrap(), temp.path("rejected")).is_err());
    assert!(!temp.path("rejected").exists());
}

#[test]
fn cancellation_checksum_failure_and_busy_source_never_publish_incomplete_destination() {
    let temp = Temp::new();
    let source = temp.path("legacy");
    {
        let mut old = rusql::db::Database::open(&source).unwrap();
        old.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
        assert!(migration::migrate(
            &source,
            temp.path("busy"),
            disk::Database::default_options()
        )
        .is_err());
    }
    let before = std::fs::read(&source).unwrap();
    let options = disk::Database::default_options();
    options.cancellation.cancel();
    assert!(migration::migrate(&source, temp.path("cancelled"), options).is_err());
    assert!(disk::Database::open(temp.path("cancelled")).is_err());
    let mut db = migration::migrate(
        &source,
        temp.path("good"),
        disk::Database::default_options(),
    )
    .unwrap();
    migration::export(&db.snapshot().unwrap(), temp.path("export")).unwrap();
    let mut bytes = std::fs::read(temp.path("export")).unwrap();
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    std::fs::write(temp.path("bad-export"), bytes).unwrap();
    assert!(migration::migrate(
        temp.path("bad-export"),
        temp.path("bad"),
        disk::Database::default_options()
    )
    .is_err());
    assert!(disk::Database::open(temp.path("bad")).is_err());
    assert_eq!(std::fs::read(source).unwrap(), before);
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(7)]]
    );
}

fn number(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_le_bytes())
}
fn blob(out: &mut Vec<u8>, b: &[u8]) {
    number(out, b.len() as u64);
    out.extend_from_slice(b)
}

#[test]
fn previous_r2b1_format_and_exact_nan_bits_remain_readable() {
    let temp = Temp::new();
    let source = temp.path("old-r2b1");
    let (mut log, _) = rusql::storage::wal::DurableLog::create_new(&source, 1024 * 1024).unwrap();
    let mut batch = b"R2B1".to_vec();
    for n in [1, 7, 11, 41] {
        number(&mut batch, n)
    }
    batch.push(1);
    number(&mut batch, 1);
    number(&mut batch, 7);
    number(&mut batch, 2);
    number(&mut batch, 10);
    number(&mut batch, 11);
    blob(&mut batch,b"RUSQL\nTABLE\ttMixed\nCOL\ttn\tREAL\t0\t0\t0\tr8000000000000000\nCOL\ttb\tBLOB\t0\t0\t0\t-\nENDTABLE\n");
    number(&mut batch, 0);
    number(&mut batch, 1);
    number(&mut batch, 7);
    number(&mut batch, 41);
    number(&mut batch, 2);
    batch.push(2);
    number(&mut batch, 0x7ff8000000000042);
    batch.push(4);
    blob(&mut batch, &[0, 127, 255]);
    number(&mut batch, 1);
    blob(&mut batch, b"offset");
    batch.push(1);
    blob(&mut batch, &[9, 8]);
    log.append(99, &batch).unwrap();
    drop(log);
    let mut db =
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), 1);
    assert_eq!(
        db.snapshot().unwrap().table_id("mixed").unwrap(),
        v2::TableId(7)
    );
    assert_eq!(
        db.snapshot().unwrap().row_ids("mixed").unwrap(),
        vec![v2::RowId(41)]
    );
    assert_eq!(
        rows(&mut db, "SELECT n,b FROM mixed")[0][0].encode(),
        "r7ff8000000000042"
    );
    assert_eq!(db.metadata("offset").unwrap(), Some(vec![9, 8]));
    db.execute_sql("INSERT INTO mixed(b) VALUES(X'')").unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), 2);
    assert_eq!(
        db.snapshot().unwrap().row_ids("mixed").unwrap(),
        vec![v2::RowId(41), v2::RowId(42)]
    );
    assert_eq!(
        rows(&mut db, "SELECT n FROM mixed")[1][0].encode(),
        "r8000000000000000"
    );
    drop(db);
    let reopened = disk::Database::open(temp.path("new")).unwrap();
    assert_eq!(reopened.snapshot().unwrap().commit_seq(), 2);
}

#[test]
fn schema_changes_deleted_ids_empty_frontiers_and_large_index_values_roundtrip() {
    let temp = Temp::new();
    let source = temp.path("old");
    let sequence;
    {
        let mut db = v2::MemoryDatabase::open(&source).unwrap();
        db.execute_sql("CREATE TABLE gone(n INT); INSERT INTO gone VALUES(7); DROP TABLE gone; CREATE TABLE t(id INT PRIMARY KEY,n REAL DEFAULT -0.0); INSERT INTO t VALUES(1,-0.0),(2,2.5); DELETE FROM t WHERE id=1; ALTER TABLE t RENAME TO renamed; ALTER TABLE renamed ADD COLUMN b BLOB; CREATE INDEX bi ON renamed(b)").unwrap();
        db.checkpoint().unwrap();
        db.execute_sql(
            "UPDATE renamed SET b=X'0102'; ALTER TABLE renamed RENAME COLUMN n TO real_value",
        )
        .unwrap();
        sequence = db.snapshot().unwrap().commit_seq();
    }
    let mut db =
        migration::migrate(source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), sequence);
    assert_eq!(
        rows(&mut db, "SELECT * FROM renamed"),
        vec![vec![
            Value::Integer(2),
            Value::Real(2.5),
            Value::Blob(vec![1, 2])
        ]]
    );
    db.execute_sql("INSERT INTO renamed(id) VALUES(3)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT real_value FROM renamed WHERE id=3")[0][0].encode(),
        "r8000000000000000"
    );
}

#[test]
fn incomplete_legacy_journal_is_retained_and_valid_journal_selected_read_only() {
    let temp = Temp::new();
    let source = temp.path("legacy");
    {
        let mut db = rusql::db::Database::open(&source).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(1)")
            .unwrap();
    }
    let first = std::fs::read(&source).unwrap();
    {
        let mut db = rusql::db::Database::open(&source).unwrap();
        db.execute_sql("UPDATE t SET n=2").unwrap();
    }
    let second = std::fs::read(&source).unwrap();
    let journal = rusql::storage::wal::sidecar(&source, ".journal");
    std::fs::write(&journal, &second).unwrap();
    std::fs::write(&source, &first).unwrap();
    let mut migrated =
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(
        rows(&mut migrated, "SELECT n FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(std::fs::read(&source).unwrap(), first);
    assert_eq!(std::fs::read(&journal).unwrap(), second);
    std::fs::write(&journal, b"RUSQL\nSTORAGE\t1").unwrap();
    assert!(
        migration::migrate(&source, temp.path("bad"), disk::Database::default_options()).is_err()
    );
    assert_eq!(std::fs::read(&source).unwrap(), first);
    assert_eq!(std::fs::read(&journal).unwrap(), b"RUSQL\nSTORAGE\t1");
}

fn portable_bytes(batch: &[u8], sequence: u64) -> Vec<u8> {
    let mut bytes = b"RUSQLX1\0".to_vec();
    number(&mut bytes, sequence);
    number(&mut bytes, batch.len() as u64);
    bytes.extend_from_slice(&rusql::storage::wal::checksum(&bytes).to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(batch);
    bytes.extend_from_slice(b"COMPLETE");
    bytes.extend_from_slice(&rusql::storage::wal::checksum(batch).to_le_bytes());
    bytes
}

fn logical_batch(schema: bool, frontier: [u64; 4], puts: &[(u64, u64, Value)]) -> Vec<u8> {
    let mut batch = b"R2B1".to_vec();
    for n in frontier {
        number(&mut batch, n);
    }
    batch.push(u8::from(schema));
    if schema {
        number(&mut batch, 1);
        number(&mut batch, 1);
        number(&mut batch, 1);
        number(&mut batch, 1);
        blob(
            &mut batch,
            b"RUSQL\nTABLE\ttt\nCOL\ttn\tINT\t0\t0\t0\t-\nENDTABLE\n",
        );
    }
    number(&mut batch, 0);
    number(&mut batch, puts.len() as u64);
    for (table, row, value) in puts {
        number(&mut batch, *table);
        number(&mut batch, *row);
        number(&mut batch, 1);
        match value {
            Value::Integer(n) => {
                batch.push(1);
                number(&mut batch, *n as u64);
            }
            _ => panic!("integer fixture expected"),
        }
    }
    number(&mut batch, 0);
    batch
}

#[test]
fn authenticated_but_invalid_logical_records_never_publish() {
    let temp = Temp::new();
    let put = (1, 1, Value::Integer(7));
    let invalid = [
        logical_batch(true, [1, 1, 1, 1], &[put.clone(), put.clone()]),
        logical_batch(true, [1, 1, 1, 0], std::slice::from_ref(&put)),
        logical_batch(true, [1, 1, 1, 1], &[(2, 1, Value::Integer(7))]),
        logical_batch(true, [1, 1, 1, 1], &[(1, 0, Value::Integer(7))]),
        logical_batch(false, [1, 0, 0, 0], &[]),
    ];
    for (index, batch) in invalid.iter().enumerate() {
        let source = temp.path(&format!("source-{index}"));
        let destination = temp.path(&format!("new-{index}"));
        let before = portable_bytes(batch, 1);
        std::fs::write(&source, &before).unwrap();
        assert!(
            migration::migrate(&source, &destination, disk::Database::default_options()).is_err()
        );
        assert!(disk::Database::open(&destination).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), before);
    }
    let source = temp.path("zero");
    let mut batch = b"R2B1".to_vec();
    for n in [1, 0, 0, 0] {
        number(&mut batch, n);
    }
    batch.push(1);
    for _ in 0..4 {
        number(&mut batch, 0);
    }
    let before = portable_bytes(&batch, 0);
    std::fs::write(&source, &before).unwrap();
    assert!(migration::migrate(
        &source,
        temp.path("zero-new"),
        disk::Database::default_options()
    )
    .is_err());
    assert_eq!(std::fs::read(source).unwrap(), before);
}

#[test]
fn old_wal_torn_tail_recovers_read_only_but_completed_corruption_rejects() {
    let temp = Temp::new();
    let source = temp.path("wal");
    let (mut log, _) = rusql::storage::wal::DurableLog::create_new(&source, 1024 * 1024).unwrap();
    log.append(
        1,
        &logical_batch(true, [1, 1, 1, 1], &[(1, 1, Value::Integer(7))]),
    )
    .unwrap();
    let committed = std::fs::read(&source).unwrap();
    log.append(
        2,
        &logical_batch(false, [1, 1, 1, 1], &[(1, 1, Value::Integer(8))]),
    )
    .unwrap();
    drop(log);
    let complete = std::fs::read(&source).unwrap();
    for (index, length) in [
        committed.len() + 1,
        committed.len() + 40,
        complete.len() - 1,
    ]
    .into_iter()
    .enumerate()
    {
        let before = &complete[..length];
        std::fs::write(&source, before).unwrap();
        let mut db = migration::migrate(
            &source,
            temp.path(&format!("tail-{index}")),
            disk::Database::default_options(),
        )
        .unwrap();
        assert_eq!(db.snapshot().unwrap().commit_seq(), 1);
        assert_eq!(
            rows(&mut db, "SELECT n FROM t"),
            vec![vec![Value::Integer(7)]]
        );
        assert_eq!(std::fs::read(&source).unwrap(), before);
    }
    let mut corrupt = complete.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&source, &corrupt).unwrap();
    let destination = temp.path("bad-complete");
    assert!(migration::migrate(&source, &destination, disk::Database::default_options()).is_err());
    assert!(disk::Database::open(destination).is_err());
    assert_eq!(std::fs::read(source).unwrap(), corrupt);
}

#[test]
fn checkpoint_and_legacy_envelope_corruption_preserve_every_source_file() {
    let temp = Temp::new();
    let source = temp.path("v2");
    {
        let mut db = v2::MemoryDatabase::open(&source).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
        db.checkpoint().unwrap();
    }
    let wal = std::fs::read(&source).unwrap();
    let checkpoint = rusql::storage::wal::sidecar(&source, ".checkpoint");
    let good = std::fs::read(&checkpoint).unwrap();
    for (index, offset) in [8, 32, 48, good.len() - 1].into_iter().enumerate() {
        let mut bad = good.clone();
        bad[offset] ^= 1;
        std::fs::write(&checkpoint, &bad).unwrap();
        let destination = temp.path(&format!("checkpoint-{index}"));
        assert!(
            migration::migrate(&source, &destination, disk::Database::default_options()).is_err()
        );
        assert!(disk::Database::open(&destination).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), wal);
        assert_eq!(std::fs::read(&checkpoint).unwrap(), bad);
    }
    std::fs::write(&checkpoint, &good).unwrap();
    let migrated = migration::migrate(
        &source,
        temp.path("checkpoint-good"),
        disk::Database::default_options(),
    )
    .unwrap();
    assert_eq!(migrated.snapshot().unwrap().commit_seq(), 2);

    let source = temp.path("legacy-envelope");
    {
        let mut db = rusql::db::Database::open(&source).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
    }
    let good = std::fs::read(&source).unwrap();
    let data = good.windows(5).position(|w| w == b"DATA\n").unwrap() + 5;
    let page = good.windows(5).position(|w| w == b"PAGE\t").unwrap();
    let positions = [0, page + 5, data + 1, good.len() - 2];
    for (index, offset) in positions.into_iter().enumerate() {
        let mut bad = good.clone();
        bad[offset] ^= 1;
        std::fs::write(&source, &bad).unwrap();
        let destination = temp.path(&format!("legacy-{index}"));
        assert!(
            migration::migrate(&source, &destination, disk::Database::default_options()).is_err()
        );
        assert!(disk::Database::open(&destination).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), bad);
    }
}

#[test]
fn legacy_table_records_charge_the_aggregate_schema_bound_before_catalog_decode() {
    let temp = Temp::new();
    let source = temp.path("schema-only-invalid");
    let mut before = String::from("RUSQL\n");
    for n in 0..20 {
        before.push_str(&format!("TABLE\tttable_{n}\nENDTABLE\n"));
    }
    std::fs::write(&source, &before).unwrap();
    let mut options = disk::Database::default_options();
    options.max_wal_payload_bytes = 128;
    let error = match migration::migrate(&source, temp.path("new"), options) {
        Err(error) => error,
        Ok(_) => panic!("invalid legacy schema accepted"),
    };
    assert!(
        error.message.contains("schema exceeds migration bound"),
        "{error}"
    );
    assert_eq!(std::fs::read(source).unwrap(), before.as_bytes());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "parent kills this process after private migration pages exist"]
fn migration_crash_child() {
    let Some(root) = std::env::var_os("RUSQL_MIGRATION_CRASH_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    migration::migrate(
        root.join("source"),
        root.join("interrupted"),
        disk::Database::default_options(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn killed_private_page_import_retains_source_and_refuses_partial_destination() {
    use std::{
        io::Write,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let temp = Temp::new();
    let source = temp.path("source");
    let mut file = std::fs::File::create(&source).unwrap();
    file.write_all(b"RUSQL\nTABLE\ttt\nCOL\ttb\tBLOB\t0\t0\t0\t-\n")
        .unwrap();
    let record = format!("ROW\tx{}\n", "ab".repeat(65536));
    for _ in 0..128 {
        file.write_all(record.as_bytes()).unwrap();
    }
    file.write_all(b"ENDTABLE\n").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let before = std::fs::read(&source).unwrap();
    let destination = temp.path("interrupted");
    let pages = rusql::storage::wal::sidecar(&destination, ".pages");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "migration_crash_child"])
        .env("RUSQL_MIGRATION_CRASH_CHILD", &temp.0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if std::fs::metadata(&pages).is_ok_and(|m| m.len() > 1024 * 1024) {
            child.kill().unwrap();
            assert!(!child.wait().unwrap().success());
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("migration child exited before interruption: {status}");
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("migration did not write private pages before deadline");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let marker = rusql::storage::wal::sidecar(&destination, ".migration-incomplete");
    assert!(marker.exists());
    assert!(disk::Database::open(&destination).is_err());
    assert!(migration::migrate(&source, &destination, disk::Database::default_options()).is_err());
    assert_eq!(std::fs::read(&source).unwrap(), before);
    let mut copy = migration::migrate(
        &source,
        temp.path("retry"),
        disk::Database::default_options(),
    )
    .unwrap();
    assert_eq!(
        rows(&mut copy, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(128)]]
    );
    assert_eq!(std::fs::read(source).unwrap(), before);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "parent invokes child under a hard memory limit"]
fn migration_memory_child() {
    let Some(root) = std::env::var_os("RUSQL_MIGRATION_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let mut options = disk::Database::default_options();
    options.pager_options.cache_pages = 4;
    options.pager_options.max_value_bytes = 256 * 1024;
    options.max_wal_payload_bytes = 1024 * 1024;
    options.execution_limits.max_work_steps = u64::MAX;
    options.execution_limits.max_output_bytes = usize::MAX;
    options.execution_limits.max_output_rows = usize::MAX;
    options.query_limits = rusql::QueryLimits {
        max_intermediate_rows: usize::MAX,
        max_intermediate_bytes: usize::MAX,
        max_join_pairs: usize::MAX,
    };
    let db = migration::migrate(root.join("old"), root.join("new"), options.clone()).unwrap();
    let expected: usize = std::env::var("RUSQL_MIGRATION_ROWS")
        .unwrap()
        .parse()
        .unwrap();
    let mut count = 0;
    let mut sum = 0u64;
    for row in db.query("SELECT id,b FROM t").unwrap() {
        let row = row.unwrap();
        let id = match row[0] {
            Value::Integer(n) => n as usize,
            _ => panic!("id"),
        };
        let b = match &row[1] {
            Value::Blob(b) => b,
            _ => panic!("blob"),
        };
        assert_eq!(b.len(), 65536);
        let expected = (id % 251) as u8;
        assert!(b.iter().all(|&v| v == expected));
        sum = sum.wrapping_add(id as u64);
        count += 1;
    }
    assert_eq!(count, expected);
    assert_eq!(sum, (expected as u64 - 1) * expected as u64 / 2);
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    migration::export(&db.snapshot().unwrap(), root.join("export")).unwrap();
    drop(db);
    let round = migration::migrate(root.join("export"), root.join("round"), options).unwrap();
    assert_eq!(round.snapshot().unwrap().resident_row_count(), 0);
    let count = round
        .query("SELECT COUNT(*) FROM t")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(count, vec![Value::Integer(expected as i64)]);
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    println!(
        "migration rows={expected} live_bytes={} {}",
        expected * 65536,
        status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .unwrap()
    );
}

#[cfg(target_os = "linux")]
fn migration_memory(rows: usize) {
    use std::{io::Write, process::Command};
    let temp = Temp::new();
    let source = temp.path("old");
    let mut file = std::fs::File::create(&source).unwrap();
    // A real old R2B1 commit, deliberately much larger than the importer record
    // bound and (for the large case) the child's complete address-space limit.
    let mut batch = b"R2B1".to_vec();
    for n in [1, 1, 2, rows as u64] {
        number(&mut batch, n)
    }
    batch.push(1);
    number(&mut batch, 1);
    number(&mut batch, 1);
    number(&mut batch, 2);
    number(&mut batch, 1);
    number(&mut batch, 2);
    blob(
        &mut batch,
        b"RUSQL\nTABLE\ttt\nCOL\ttid\tINT\t0\t0\t0\t-\nCOL\ttb\tBLOB\t0\t0\t0\t-\nENDTABLE\n",
    );
    number(&mut batch, 0);
    number(&mut batch, rows as u64);
    let payload_len = batch.len() as u64 + rows as u64 * (24 + 9 + 9 + 65536) + 8;
    let mut header = [0u8; 64];
    header[..8].copy_from_slice(b"RUSQLW2\0");
    header[8..12].copy_from_slice(&1u32.to_le_bytes());
    header[12..16].copy_from_slice(&64u32.to_le_bytes());
    header[16..32].copy_from_slice(&123u128.to_le_bytes());
    header[40..48].copy_from_slice(&64u64.to_le_bytes());
    let c = rusql::storage::wal::checksum(&header[..48]);
    header[48..52].copy_from_slice(&c.to_le_bytes());
    file.write_all(&header).unwrap();
    let mut frame = [0u8; 40];
    frame[..4].copy_from_slice(b"TXN2");
    frame[4..8].copy_from_slice(&1u32.to_le_bytes());
    frame[8..16].copy_from_slice(&payload_len.to_le_bytes());
    frame[16..24].copy_from_slice(&1u64.to_le_bytes());
    frame[24..32].copy_from_slice(&1u64.to_le_bytes());
    let c = rusql::storage::wal::checksum(&frame[..32]);
    frame[32..36].copy_from_slice(&c.to_le_bytes());
    fn crc_add(mut crc: u32, b: &[u8]) -> u32 {
        for &b in b {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = (crc >> 1) ^ ((0u32.wrapping_sub(crc & 1)) & 0x82f63b78)
            }
        }
        crc
    }
    let mut crc = crc_add(!0, &frame);
    file.write_all(&frame).unwrap();
    file.write_all(&batch).unwrap();
    crc = crc_add(crc, &batch);
    for id in 0..rows {
        let mut row = Vec::with_capacity(65578);
        number(&mut row, 1);
        number(&mut row, id as u64 + 1);
        number(&mut row, 2);
        row.push(1);
        number(&mut row, id as u64);
        row.push(4);
        blob(&mut row, &vec![(id % 251) as u8; 65536]);
        file.write_all(&row).unwrap();
        crc = crc_add(crc, &row);
    }
    let metadata = 0u64.to_le_bytes();
    file.write_all(&metadata).unwrap();
    crc = crc_add(crc, &metadata);
    let mut tail = [0u8; 24];
    tail[..4].copy_from_slice(b"CMIT");
    tail[4..12].copy_from_slice(&1u64.to_le_bytes());
    tail[12..20].copy_from_slice(&1u64.to_le_bytes());
    tail[20..24].copy_from_slice(&(!crc).to_le_bytes());
    file.write_all(&tail).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let result = Command::new("prlimit")
        .arg("--as=134217728:134217728")
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "migration_memory_child",
            "--nocapture",
        ])
        .env("RUSQL_MIGRATION_CHILD", &temp.0)
        .env("RUSQL_MIGRATION_ROWS", rows.to_string())
        .env("RUSQL_TEMP_DIR", &temp.0)
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&result.stdout));
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_migration_memory_control() {
    migration_memory(12)
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "512 MiB real rows under 128 MiB process address-space ceiling"]
fn streaming_migration_exceeds_process_memory() {
    migration_memory(8192)
}

#[test]
fn migrates_legacy_envelope_and_rejects_invalid_destination_or_input() {
    let temp = Temp::new();
    let source = temp.path("legacy");
    {
        let mut old = rusql::db::Database::open(&source).unwrap();
        old.execute_sql(
            "CREATE TABLE t(n INT PRIMARY KEY,v TEXT DEFAULT 'ok'); INSERT INTO t(n) VALUES(7)",
        )
        .unwrap();
    }
    let before = std::fs::read(&source).unwrap();
    let mut db =
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM t"),
        vec![vec![Value::Integer(7), Value::Text("ok".into())]]
    );
    assert!(
        migration::migrate(&source, temp.path("new"), disk::Database::default_options()).is_err()
    );
    let broken = temp.path("broken");
    std::fs::write(&broken, b"RUSQL\nTABLE\ttx\nROW\ti7\n").unwrap();
    assert!(
        migration::migrate(&broken, temp.path("bad"), disk::Database::default_options()).is_err()
    );
    assert!(disk::Database::open(temp.path("bad")).is_err());
    assert_eq!(std::fs::read(source).unwrap(), before);
}

#[test]
fn bounded_migration_checks_row_identity_across_batch_boundaries() {
    let temp = Temp::new();
    let mut puts = (1..=4096)
        .map(|i| (1, i, Value::Integer(i as i64)))
        .collect::<Vec<_>>();
    let source = temp.path("streamed-source");
    let target = temp.path("streamed-copy");
    let write = |puts: &[(u64, u64, Value)]| {
        let batch = logical_batch(true, [1, 1, 1, 4096], puts);
        std::fs::write(&source, portable_bytes(&batch, 1)).unwrap();
    };
    write(&puts);
    let mut copy = migration::migrate(&source, &target, disk::Database::default_options()).unwrap();
    assert_eq!(
        rows(&mut copy, "SELECT COUNT(*), SUM(n) FROM t"),
        vec![vec![Value::Integer(4096), Value::Integer(8390656)]]
    );
    let bytes = std::fs::metadata(temp.path("streamed-copy.pages"))
        .unwrap()
        .len();
    puts.push(puts[7].clone());
    write(&puts);
    let bad = temp.path("bad-stream");
    assert!(migration::migrate(&source, &bad, disk::Database::default_options()).is_err());
    assert!(disk::Database::open(&bad).is_err());
    assert!(
        bytes < 4 * 1024 * 1024,
        "small portable import used {bytes} bytes"
    );
}
