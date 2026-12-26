//! Torn-sector, torn-frame, dropped/reordered-fsync and recovery-crash tests.
//! Recovered state is compared with a clean run at every boundary.
#![cfg(unix)]

use rusql::storage::fault::{FaultAction, FaultIo, FaultPlan, Operation};
use rusql::storage::io::FileIo;
use rusql::storage::pager::{PagedMap, PagerBarrier, PagerObserver, PagerOptions};
use rusql::storage::wal::{
    sidecar, DurableLog, IoFactory, Observer, Recovery, ReplaceBarrier, StorageErrorKind,
    WalBarrier,
};
use rusql::v2::disk_store::DiskStore;
use rusql::{Database, Value};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Temp(PathBuf);
impl Temp {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-torn-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fault_factory(plan: FaultPlan) -> IoFactory {
    Arc::new(move |file: File| Ok(Box::new(FaultIo::new(FileIo::new(file), plan.clone()))))
}

fn payloads(recovery: &Recovery) -> Vec<Vec<u8>> {
    recovery
        .commits
        .iter()
        .map(|commit| commit.payload.clone())
        .collect()
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

fn store_options() -> PagerOptions {
    PagerOptions {
        cache_pages: 4,
        max_value_bytes: 32768,
    }
}

fn key(n: i64) -> Vec<Value> {
    vec![Value::Integer(n)]
}

type StoredEntries = Vec<(Vec<Value>, Vec<u8>)>;

fn store_snapshot(store: &DiskStore) -> (u64, StoredEntries) {
    let snapshot = store.snapshot();
    let rows = snapshot
        .scan(None, None)
        .map(|row| row.unwrap())
        .collect::<Vec<_>>();
    (snapshot.commit_seq(), rows)
}

fn build_store(path: &Path, torn_tails: bool) {
    {
        let mut store = DiskStore::open(path, store_options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"one".to_vec()).unwrap();
        store.commit(tx).unwrap();
        store.checkpoint().unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(2), b"two".to_vec()).unwrap();
        store.commit(tx).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(3), b"three".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    if torn_tails {
        append_bytes(path, &[0xAA; 17]);
        append_bytes(&sidecar(path, ".pages"), &[0x55; 123]);
    }
}

#[test]
fn torn_wal_sector_at_every_prefix_recovers_clean_prefix() {
    let payload = b"new";
    for (call, length, barrier) in [
        (1usize, 40usize, WalBarrier::AfterHeader),
        (2, payload.len(), WalBarrier::AfterPayload),
        (3, 24, WalBarrier::AfterMarker),
    ] {
        for keep in 0..=length {
            let temp = Temp::new("torn-wal");
            let path = temp.path();
            let base;
            {
                let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
                log.append(1, b"old").unwrap();
                log.append(2, b"keep").unwrap();
                base = fs::metadata(&path).unwrap().len() as usize;
                log.set_backend_factory(fault_factory({
                    let plan = FaultPlan::new(keep as u64 + call as u64 * 100);
                    plan.inject(Operation::Write, call, FaultAction::Torn(keep));
                    plan
                }))
                .unwrap();
                let target = barrier;
                log.set_observer(Some(Arc::new(move |observed| {
                    if observed == target {
                        Err(io::Error::other("injected crash after torn write"))
                    } else {
                        Ok(())
                    }
                })));
                let error = log.append(3, payload).unwrap_err();
                assert_eq!(error.kind, StorageErrorKind::OutcomeUnknown);
                assert!(log.is_poisoned());
            }
            let complete = call == 3 && keep == length;
            let (mut log, recovery) = DurableLog::open(&path, 4096).unwrap();
            let mut expected = vec![b"old".to_vec(), b"keep".to_vec()];
            if complete {
                expected.push(payload.to_vec());
            }
            assert_eq!(payloads(&recovery), expected, "call={call} keep={keep}");
            let frame = 40 + payload.len() + 24;
            let expected_len = if complete { base + frame } else { base };
            assert_eq!(
                fs::metadata(&path).unwrap().len() as usize,
                expected_len,
                "call={call} keep={keep}"
            );
            assert_eq!(
                log.last_commit_seq(),
                if complete { 3 } else { 2 },
                "call={call} keep={keep}"
            );
            let receipt = log.append(9, b"after").unwrap();
            assert_eq!(
                receipt.commit_seq,
                if complete { 4 } else { 3 },
                "call={call} keep={keep}"
            );
            drop(log);

            let clean = Temp::new("clean-wal");
            let clean_path = clean.path();
            let clean_receipt;
            {
                let (mut log, _) = DurableLog::open(&clean_path, 4096).unwrap();
                log.append(1, b"old").unwrap();
                log.append(2, b"keep").unwrap();
                if complete {
                    log.append(3, payload).unwrap();
                }
                clean_receipt = log.append(9, b"after").unwrap();
            }
            let (_, clean_recovery) = DurableLog::open(&clean_path, 4096).unwrap();
            let (_, recovered) = DurableLog::open(&path, 4096).unwrap();
            assert_eq!(
                payloads(&recovered),
                payloads(&clean_recovery),
                "call={call} keep={keep}"
            );
            assert_eq!(
                receipt.durable_lsn, clean_receipt.durable_lsn,
                "call={call} keep={keep}"
            );
            assert_eq!(
                fs::metadata(&path).unwrap().len(),
                fs::metadata(&clean_path).unwrap().len(),
                "call={call} keep={keep}"
            );
        }
    }
}

#[test]
fn fault_plan_covers_short_zero_disk_full_and_reports_schedule() {
    let cases = [
        (
            Operation::Write,
            1,
            FaultAction::Short(5),
            true,
            true,
            "Short(5)",
        ),
        (Operation::Write, 1, FaultAction::Zero, false, false, "Zero"),
        (
            Operation::Write,
            1,
            FaultAction::Error(io::ErrorKind::StorageFull),
            false,
            false,
            "StorageFull",
        ),
        (
            Operation::SyncAll,
            1,
            FaultAction::Error(io::ErrorKind::StorageFull),
            false,
            true,
            "StorageFull",
        ),
    ];
    for (operation, call, action, committed, recovered_new, label) in cases {
        let temp = Temp::new("plan-fault");
        let path = temp.path();
        let plan = FaultPlan::new(3);
        plan.inject(operation, call, action);
        {
            let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
            log.append(1, b"old").unwrap();
            log.set_backend_factory(fault_factory(plan.clone()))
                .unwrap();
            let result = log.append(2, b"new");
            if committed {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind, StorageErrorKind::OutcomeUnknown);
                assert!(log.is_poisoned());
            }
        }
        let report = plan.report();
        assert!(report.contains(label), "{report}");
        assert!(report.contains("event "), "{report}");
        let (_, recovery) = DurableLog::open(&path, 4096).unwrap();
        let mut expected = vec![b"old".to_vec()];
        if recovered_new {
            expected.push(b"new".to_vec());
        }
        assert_eq!(payloads(&recovery), expected, "{label}");
        let clean = Temp::new("plan-clean");
        let clean_path = clean.path();
        {
            let (mut other, _) = DurableLog::open(&clean_path, 4096).unwrap();
            other.append(1, b"old").unwrap();
            if recovered_new {
                other.append(2, b"new").unwrap();
            }
        }
        let (_, clean_recovery) = DurableLog::open(&clean_path, 4096).unwrap();
        assert_eq!(payloads(&recovery), payloads(&clean_recovery), "{label}");
    }
}

#[test]
fn dropped_and_reordered_fsyncs_keep_committed_state_clean() {
    for (action, label) in [
        (FaultAction::DropSync, "DropSync"),
        (FaultAction::ReorderSync, "ReorderSync"),
    ] {
        let temp = Temp::new("sync-fault");
        let path = temp.path();
        let plan = FaultPlan::new(7);
        plan.inject(Operation::SyncAll, 1, action);
        {
            let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
            log.append(1, b"old").unwrap();
            log.set_backend_factory(fault_factory(plan.clone()))
                .unwrap();
            log.append(2, b"new").unwrap();
            if label == "ReorderSync" {
                // The next write flushes the deferred sync before its own work.
                log.append(3, b"next").unwrap();
            }
        }
        let report = plan.report();
        assert!(report.contains(label), "{report}");
        let (_, recovery) = DurableLog::open(&path, 4096).unwrap();
        let expected = if label == "ReorderSync" {
            vec![b"old".to_vec(), b"new".to_vec(), b"next".to_vec()]
        } else {
            vec![b"old".to_vec(), b"new".to_vec()]
        };
        assert_eq!(payloads(&recovery), expected);
        let clean = Temp::new("sync-clean");
        let clean_path = clean.path();
        {
            let (mut log, _) = DurableLog::open(&clean_path, 4096).unwrap();
            log.append(1, b"old").unwrap();
            log.append(2, b"new").unwrap();
            if label == "ReorderSync" {
                log.append(3, b"next").unwrap();
            }
        }
        let (_, clean_recovery) = DurableLog::open(&clean_path, 4096).unwrap();
        assert_eq!(payloads(&recovery), payloads(&clean_recovery), "{label}");
    }

    // A dropped sync during checkpoint publication still leaves a recoverable
    // old/new pair and a clean run.
    for dropped in 1..=3 {
        let temp = Temp::new("sync-checkpoint");
        let path = temp.path();
        let plan = FaultPlan::new(9);
        plan.inject(Operation::SyncAll, dropped, FaultAction::DropSync);
        {
            let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
            log.append(1, b"old").unwrap();
            log.set_backend_factory(fault_factory(plan.clone()))
                .unwrap();
            log.checkpoint(b"snap").unwrap();
            log.append(2, b"new").unwrap();
        }
        let (_, recovery) = DurableLog::open(&path, 4096).unwrap();
        assert_eq!(recovery.checkpoint.as_deref(), Some(b"snap".as_slice()));
        assert_eq!(recovery.checkpoint_seq, 1);
        assert_eq!(payloads(&recovery), vec![b"new".to_vec()]);
    }
}

#[test]
fn torn_checkpoint_or_rotation_publication_preserves_one_complete_pair() {
    // A torn checkpoint temp write fails before rename; the old WAL remains.
    let temp = Temp::new("torn-checkpoint");
    let path = temp.path();
    {
        let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
        log.append(1, b"old").unwrap();
        let plan = FaultPlan::new(11);
        plan.inject(Operation::Write, 1, FaultAction::Torn(10));
        log.set_backend_factory(fault_factory(plan)).unwrap();
        log.set_observer(Some(Arc::new(|barrier| {
            if barrier == WalBarrier::Checkpoint(ReplaceBarrier::BeforeRename) {
                Err(io::Error::other("torn checkpoint"))
            } else {
                Ok(())
            }
        })));
        assert_eq!(
            log.checkpoint(b"snap").unwrap_err().kind,
            StorageErrorKind::OutcomeUnknown
        );
    }
    let (mut log, recovery) = DurableLog::open(&path, 4096).unwrap();
    assert!(recovery.checkpoint.is_none());
    assert_eq!(payloads(&recovery), vec![b"old".to_vec()]);
    assert_eq!(log.append(2, b"after").unwrap().commit_seq, 2);

    // A torn WAL rotation temp write after the checkpoint is published leaves
    // the old WAL and the new checkpoint, which recovery pairs cleanly.
    let temp = Temp::new("torn-rotation");
    let path = temp.path();
    {
        let (mut log, _) = DurableLog::open(&path, 4096).unwrap();
        log.append(1, b"old").unwrap();
        let plan = FaultPlan::new(12);
        plan.inject(Operation::Write, 2, FaultAction::Torn(5));
        log.set_backend_factory(fault_factory(plan)).unwrap();
        log.set_observer(Some(Arc::new(|barrier| {
            if barrier == WalBarrier::Rotation(ReplaceBarrier::BeforeRename) {
                Err(io::Error::other("torn rotation"))
            } else {
                Ok(())
            }
        })));
        assert_eq!(
            log.checkpoint(b"snap").unwrap_err().kind,
            StorageErrorKind::OutcomeUnknown
        );
    }
    let (mut log, recovery) = DurableLog::open(&path, 4096).unwrap();
    assert_eq!(recovery.checkpoint.as_deref(), Some(b"snap".as_slice()));
    assert_eq!(recovery.checkpoint_seq, 1);
    assert!(payloads(&recovery).is_empty());
    assert_eq!(log.append(2, b"after").unwrap().commit_seq, 2);
    drop(log);
    let (_, recovery) = DurableLog::open(&path, 4096).unwrap();
    assert_eq!(payloads(&recovery), vec![b"after".to_vec()]);
}

#[test]
fn dropped_and_reordered_page_syncs_keep_published_root_clean() {
    for (action, label) in [
        (FaultAction::DropSync, "DropSync"),
        (FaultAction::ReorderSync, "ReorderSync"),
    ] {
        let temp = Temp::new("page-sync-fault");
        let path = temp.path();
        {
            let mut map = PagedMap::open(&path, store_options()).unwrap();
            map.put(key(1), b"old".to_vec(), 1, 1).unwrap();
        }
        {
            let mut map = PagedMap::open(&path, store_options()).unwrap();
            let plan = FaultPlan::new(21);
            plan.inject(Operation::SyncAll, 1, action);
            map.set_backend_factory(fault_factory(plan.clone()))
                .unwrap();
            map.put(key(1), b"new".to_vec(), 2, 2).unwrap();
            let report = plan.report();
            assert!(report.contains(label), "{report}");
            assert!(report.contains("event "), "{report}");
        }
        let reopened = PagedMap::open(&path, store_options()).unwrap();
        assert_eq!(
            reopened.snapshot().get(&[Value::Integer(1)]).unwrap(),
            Some(b"new".to_vec()),
            "{label}"
        );
        let clean = Temp::new("page-sync-clean");
        let clean_path = clean.path();
        {
            let mut other = PagedMap::open(&clean_path, store_options()).unwrap();
            other.put(key(1), b"old".to_vec(), 1, 1).unwrap();
        }
        let mut other = PagedMap::open(&clean_path, store_options()).unwrap();
        other.put(key(1), b"new".to_vec(), 2, 2).unwrap();
        let rows = |m: &PagedMap| -> Vec<(Vec<Value>, Vec<u8>)> {
            m.snapshot()
                .scan(None, None)
                .map(|row| row.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&reopened), rows(&other), "{label}");
    }
}

#[test]
fn torn_page_write_before_publication_leaves_old_root_readable() {
    for keep in [0usize, 256, 512, 2048] {
        let temp = Temp::new("torn-page");
        let path = temp.path();
        {
            let mut map = PagedMap::open(&path, store_options()).unwrap();
            map.put(key(1), b"old".to_vec(), 1, 1).unwrap();
        }
        let mut map = PagedMap::open(&path, store_options()).unwrap();
        let plan = FaultPlan::new(keep as u64);
        plan.inject(Operation::Write, 1, FaultAction::Torn(keep));
        map.set_backend_factory(fault_factory(plan)).unwrap();
        map.set_observer(Some(Arc::new(|barrier| {
            if barrier == PagerBarrier::AfterPageWrite {
                Err(io::Error::other("torn page write"))
            } else {
                Ok(())
            }
        })))
        .unwrap();
        let error = map.put(key(1), vec![9; 600], 2, 2).unwrap_err();
        assert_eq!(error.kind, StorageErrorKind::OutcomeUnknown);
        assert!(map.is_poisoned());
        drop(map);
        let mut map = PagedMap::open(&path, store_options()).unwrap();
        assert_eq!(
            map.snapshot().get(&[Value::Integer(1)]).unwrap(),
            Some(b"old".to_vec())
        );
        map.put(key(2), b"next".to_vec(), 2, 2).unwrap();

        let clean = Temp::new("torn-page-clean");
        let clean_path = clean.path();
        {
            let mut other = PagedMap::open(&clean_path, store_options()).unwrap();
            other.put(key(1), b"old".to_vec(), 1, 1).unwrap();
        }
        let mut other = PagedMap::open(&clean_path, store_options()).unwrap();
        other.put(key(2), b"next".to_vec(), 2, 2).unwrap();
        let rows = |m: &PagedMap| -> Vec<(Vec<Value>, Vec<u8>)> {
            m.snapshot()
                .scan(None, None)
                .map(|row| row.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&map), rows(&other), "keep={keep}");
    }
}

#[test]
fn sql_torn_wal_frame_recovers_clean_state_and_passes_verifier() {
    let temp = Temp::new("sql-torn");
    let path = temp.path();
    let baseline;
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO t VALUES (1, 'one');",
        )
        .unwrap();
        let mut dump = Vec::new();
        db.dump_sql(&mut dump).unwrap();
        baseline = dump;
    }
    let clean = Temp::new("sql-clean");
    let clean_path = clean.path();
    let clean_baseline;
    {
        let mut db = Database::open(&clean_path).unwrap();
        db.execute_atomic(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO t VALUES (1, 'one');",
        )
        .unwrap();
        let mut dump = Vec::new();
        db.dump_sql(&mut dump).unwrap();
        clean_baseline = dump;
    }
    assert_eq!(baseline, clean_baseline);
    let before_journal = fs::metadata(&path).unwrap().len();

    {
        let mut db = Database::open(&path).unwrap();
        let plan = FaultPlan::new(13);
        plan.inject(Operation::Write, 3, FaultAction::Torn(7));
        db.set_storage_backend(fault_factory(plan)).unwrap();
        db.set_storage_observer(Some(Arc::new(|barrier| {
            if barrier == WalBarrier::AfterMarker {
                Err(io::Error::other("torn WAL trailer"))
            } else {
                Ok(())
            }
        })))
        .unwrap();
        let error = db
            .execute_sql("INSERT INTO t VALUES (2, 'two')")
            .unwrap_err();
        assert_eq!(error.kind, rusql::v2::ErrorKind::OutcomeUnknown);
    }
    let report = Database::recovery_report_file(&path).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    let journal_bytes = fs::metadata(&path).unwrap().len();
    assert_eq!(
        report.truncated_journal_bytes,
        journal_bytes - before_journal
    );
    assert_eq!(report.truncate_offset, Some(before_journal));
    assert_eq!(report.replayed.len(), 1);
    assert_eq!(report.replayed[0].commit_seq, 1);
    assert!(report
        .render()
        .contains("recovery report: pending recovery"));

    let db = Database::open(&path).unwrap();
    let check = db.verify_storage().unwrap();
    assert!(check.is_ok(), "{}", check.render());
    let mut recovered = Vec::new();
    db.dump_sql(&mut recovered).unwrap();
    assert_eq!(recovered, baseline);
    drop(db);
    let verified = Database::verify_storage_file(&path).unwrap();
    assert!(verified.is_ok(), "{}", verified.render());

    let clean = Database::open(&clean_path).unwrap();
    let mut clean_dump = Vec::new();
    clean.dump_sql(&mut clean_dump).unwrap();
    assert_eq!(recovered, clean_dump);
    drop(clean);
}

#[test]
fn recovery_boundary_child() {
    let Ok(path) = std::env::var("RUSQL_TORN_RECOVERY_PATH") else {
        return;
    };
    let boundary = std::env::var("RUSQL_TORN_RECOVERY_BOUNDARY").unwrap();
    let wal_target = boundary.clone();
    let wal: Observer = Arc::new(move |barrier| {
        if format!("{barrier:?}") == wal_target {
            std::process::exit(72);
        }
        Ok(())
    });
    let page_target = boundary.clone();
    let page: PagerObserver = Arc::new(move |barrier| {
        if format!("{barrier:?}") == page_target {
            std::process::exit(72);
        }
        Ok(())
    });
    DiskStore::open_with_observers(Path::new(&path), store_options(), Some(wal), Some(page))
        .unwrap();
    panic!("recovery boundary was not reached: {boundary}");
}

fn crash_during_recovery(path: &Path, boundary: &str) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery_boundary_child", "--nocapture"])
        .env("RUSQL_TORN_RECOVERY_PATH", path)
        .env("RUSQL_TORN_RECOVERY_BOUNDARY", boundary)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(72),
        "boundary={boundary}, {output:?}"
    );
}

fn recovery_boundaries() -> Vec<String> {
    let mut boundaries = vec![
        format!("{:?}", WalBarrier::RecoveryBeforeTruncate),
        format!("{:?}", WalBarrier::RecoveryAfterTruncate),
        format!("{:?}", WalBarrier::RecoveryAfterTruncateSync),
        format!("{:?}", PagerBarrier::RecoveryBeforeTruncate),
        format!("{:?}", PagerBarrier::RecoveryAfterTruncate),
        format!("{:?}", PagerBarrier::RecoveryAfterTruncateSync),
        format!("{:?}", PagerBarrier::BeforeRootPublish),
        format!("{:?}", PagerBarrier::AfterRootPublish),
    ];
    for barrier in [
        ReplaceBarrier::BeforeWrite,
        ReplaceBarrier::AfterWrite,
        ReplaceBarrier::BeforeSync,
        ReplaceBarrier::AfterSync,
        ReplaceBarrier::BeforeRename,
        ReplaceBarrier::AfterRename,
        ReplaceBarrier::BeforeDirectorySync,
        ReplaceBarrier::AfterDirectorySync,
    ] {
        boundaries.push(format!("{:?}", PagerBarrier::Root(barrier)));
    }
    boundaries
}

#[test]
fn crashes_at_every_recovery_publication_boundary_match_clean_run() {
    let clean = Temp::new("recovery-clean");
    let clean_path = clean.path();
    build_store(&clean_path, false);
    let expected = {
        let store = DiskStore::open(&clean_path, store_options()).unwrap();
        store_snapshot(&store)
    };
    for boundary in recovery_boundaries() {
        let temp = Temp::new("recovery-crash");
        let path = temp.path();
        build_store(&path, true);
        let before = Database::recovery_report_file(&path).unwrap();
        assert!(before.is_ok(), "{boundary}: {}", before.render());
        assert!(before.truncated_journal_bytes > 0, "{boundary}");
        assert!(before.truncated_page_bytes > 0, "{boundary}");
        crash_during_recovery(&path, &boundary);
        let leftover = Database::recovery_report_file(&path).unwrap();
        assert!(leftover.is_ok(), "{boundary}: {}", leftover.render());

        let store = DiskStore::open(&path, store_options()).unwrap();
        assert_eq!(store_snapshot(&store), expected, "{boundary}");
        drop(store);
        let store = DiskStore::open(&path, store_options()).unwrap();
        assert_eq!(store_snapshot(&store), expected, "{boundary}");
        drop(store);

        let mut store = DiskStore::open(&path, store_options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(4), b"four".to_vec()).unwrap();
        let receipt = store.commit(tx).unwrap();
        assert_eq!(receipt.commit_seq, 4, "{boundary}");
        drop(store);
        let verified = Database::verify_storage_file(&path).unwrap();
        assert!(verified.is_ok(), "{boundary}: {}", verified.render());
    }
}

#[test]
fn repeated_crashes_during_recovery_converge_to_clean_run() {
    let clean = Temp::new("repeat-clean");
    let clean_path = clean.path();
    build_store(&clean_path, false);
    let expected = {
        let store = DiskStore::open(&clean_path, store_options()).unwrap();
        store_snapshot(&store)
    };
    let temp = Temp::new("repeat-crash");
    let path = temp.path();
    build_store(&path, true);
    let wal_before = format!("{:?}", WalBarrier::RecoveryBeforeTruncate);
    crash_during_recovery(&path, &wal_before);
    crash_during_recovery(&path, &wal_before);
    let manifest = format!("{:?}", PagerBarrier::Root(ReplaceBarrier::AfterRename));
    crash_during_recovery(&path, &manifest);
    crash_during_recovery(&path, &manifest);
    let store = DiskStore::open(&path, store_options()).unwrap();
    assert_eq!(store_snapshot(&store), expected);
    drop(store);
    let verified = Database::verify_storage_file(&path).unwrap();
    assert!(verified.is_ok(), "{}", verified.render());
}
