#![cfg(unix)]

use rusql::storage::{
    pager::{PagerBarrier, PagerOptions},
    wal::{sidecar, StorageErrorKind, WalBarrier},
};
use rusql::v2::disk_store::DiskStore;
use rusql::Value;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-disk-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("disk.wal")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn key(n: i64) -> Vec<Value> {
    vec![Value::Integer(n)]
}
fn options() -> PagerOptions {
    PagerOptions {
        cache_pages: 2,
        max_value_bytes: 32768,
    }
}

#[test]
fn private_multirow_roots_savepoints_and_immutable_snapshots() {
    let temp = Temp::new();
    let mut store = DiskStore::create_new(&temp.file(), options()).unwrap();
    let original = store.snapshot();
    let mut tx = store.begin().unwrap();
    for n in 0..1000 {
        tx.put(key(n), n.to_le_bytes().to_vec()).unwrap();
    }
    assert!(store.snapshot().get(&key(400)).unwrap().is_none());
    assert_eq!(tx.scan(Some(key(990)), None).count(), 10);
    let saved = tx.savepoint();
    tx.remove(key(2)).unwrap();
    tx.put(key(1001), b"temporary".to_vec()).unwrap();
    tx.restore(&saved).unwrap();
    assert!(tx.get(&key(2)).unwrap().is_some());
    assert!(tx.get(&key(1001)).unwrap().is_none());
    let current = tx.snapshot();
    tx.put(key(5), b"changed".to_vec()).unwrap();
    assert_eq!(current.get(&key(5)).unwrap().unwrap(), 5i64.to_le_bytes());
    let receipt = store.commit(tx).unwrap();
    assert_eq!(receipt.commit_seq, 1);
    assert!(receipt.durable_lsn > 0);
    assert_eq!(store.snapshot().commit_seq(), 1);
    assert_eq!(store.snapshot().durable_lsn(), receipt.durable_lsn);
    assert_eq!(store.snapshot().get(&key(5)).unwrap().unwrap(), b"changed");
    assert!(original.get(&key(5)).unwrap().is_none());
    assert!(store.cached_pages() <= 2);
}

#[test]
fn foreign_savepoints_and_stale_transactions_are_rejected() {
    let temp = Temp::new();
    let mut store = DiskStore::open(&temp.file(), options()).unwrap();
    let mut first = store.begin().unwrap();
    let mut second = store.begin().unwrap();
    let foreign = first.savepoint();
    assert!(second.restore(&foreign).is_err());
    first.put(key(1), b"winner".to_vec()).unwrap();
    second.put(key(1), b"stale".to_vec()).unwrap();
    store.commit(first).unwrap();
    assert_eq!(
        store.commit(second).unwrap_err().kind,
        StorageErrorKind::NotCommitted
    );
    assert!(!store.is_poisoned());
    assert_eq!(store.snapshot().get(&key(1)).unwrap().unwrap(), b"winner");
}

#[test]
fn checkpoints_and_lazy_reopen_hold_descriptors_not_row_payloads() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut store = DiskStore::open(&path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        for n in 0..400 {
            tx.put(key(n), vec![n as u8; 8192]).unwrap();
        }
        store.commit(tx).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 172);
        store.checkpoint().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 64);
        assert_eq!(
            std::fs::metadata(sidecar(&path, ".checkpoint"))
                .unwrap()
                .len(),
            92
        );
        let mut tx = store.begin().unwrap();
        tx.remove(key(2)).unwrap();
        tx.put(key(399), b"after-checkpoint".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    let store = DiskStore::open(&path, options()).unwrap();
    assert!(store.cached_pages() <= 2);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.commit_seq(), 2);
    assert_eq!(snapshot.scan(None, None).count(), 399);
    assert_eq!(
        snapshot.get(&key(399)).unwrap().unwrap(),
        b"after-checkpoint"
    );
    assert_eq!(snapshot.get(&key(0)).unwrap().unwrap(), vec![0; 8192]);
    assert!(snapshot.get(&key(2)).unwrap().is_none());
}

#[test]
fn root_journal_replay_streams_past_the_legacy_aggregate_recovery_budget() {
    use rusql::storage::wal::checksum;
    use std::io::{Read, Seek, SeekFrom, Write};
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut store = DiskStore::open(&path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"unchanged-row".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    // Extend a valid one-row fixture with 11,000 valid no-op root commits.
    // Each root points to the same immutable pages and advances its generation.
    // The fixture writer itself retains only one frame, independent of length.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.seek(SeekFrom::Start(64)).unwrap();
    let mut frame = [0u8; 108];
    file.read_exact(&mut frame).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    for sequence in 2u64..=11_000 {
        frame[16..24].copy_from_slice(&sequence.to_le_bytes());
        frame[24..32].copy_from_slice(&sequence.to_le_bytes());
        let header_crc = checksum(&frame[..32]);
        frame[32..36].copy_from_slice(&header_crc.to_le_bytes());
        frame[68..76].copy_from_slice(&sequence.to_le_bytes());
        frame[88..96].copy_from_slice(&sequence.to_le_bytes());
        frame[96..104].copy_from_slice(&sequence.to_le_bytes());
        let commit_crc = checksum(&frame[..84]);
        frame[104..108].copy_from_slice(&commit_crc.to_le_bytes());
        file.write_all(&frame).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    assert!(std::fs::metadata(&path).unwrap().len() > 1024 * 1024);
    let store = DiskStore::open(&path, options()).unwrap();
    assert_eq!(store.snapshot().commit_seq(), 11_000);
    assert_eq!(
        store.snapshot().get(&key(1)).unwrap().unwrap(),
        b"unchanged-row"
    );
    assert!(store.cached_pages() <= 2);
}

#[test]
fn checkpoint_root_identity_and_frontier_are_validated_before_later_commits() {
    use rusql::storage::wal::checksum;
    for field in [4usize, 20, 36] {
        let temp = Temp::new();
        let path = temp.file();
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(1), b"checkpoint".to_vec()).unwrap();
            store.commit(tx).unwrap();
            store.checkpoint().unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(2), b"later".to_vec()).unwrap();
            store.commit(tx).unwrap();
        }
        let checkpoint = sidecar(&path, ".checkpoint");
        let mut bytes = std::fs::read(&checkpoint).unwrap();
        if field == 4 {
            bytes[40 + field] ^= 1;
        } else {
            bytes[40 + field..48 + field].copy_from_slice(&u64::MAX.to_le_bytes());
        }
        let crc = checksum(&bytes[..84]);
        bytes[88..92].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(checkpoint, bytes).unwrap();
        match DiskStore::open(&path, options()) {
            Ok(_) => panic!("accepted mismatched checkpoint root at field {field}"),
            Err(error) => assert_eq!(error.kind, StorageErrorKind::Corruption),
        }
    }
}

#[test]
fn authoritative_root_repairs_missing_or_corrupt_auxiliary_manifest() {
    for corrupt in [false, true] {
        let temp = Temp::new();
        let path = temp.file();
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(7), b"durable".to_vec()).unwrap();
            store.commit(tx).unwrap();
        }
        let root_path = sidecar(&sidecar(&path, ".pages"), ".root");
        if corrupt {
            std::fs::write(&root_path, b"damaged").unwrap();
        } else {
            std::fs::remove_file(&root_path).unwrap();
        }
        let store = DiskStore::open(&path, options()).unwrap();
        assert_eq!(store.snapshot().get(&key(7)).unwrap().unwrap(), b"durable");
        assert_eq!(std::fs::metadata(&root_path).unwrap().len(), 52);
    }
}

#[test]
fn private_page_sync_and_pre_wal_failure_publish_nothing() {
    let temp = Temp::new();
    let mut store = DiskStore::open(&temp.file(), options()).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(key(1), b"private".to_vec()).unwrap();
    store
        .set_page_observer(Some(Arc::new(|barrier| {
            if barrier == PagerBarrier::BeforeDataSync {
                Err(std::io::Error::other("injected private sync failure"))
            } else {
                Ok(())
            }
        })))
        .unwrap();
    assert_eq!(
        store.commit(tx).unwrap_err().kind,
        StorageErrorKind::NotCommitted
    );
    assert!(store.snapshot().get(&key(1)).unwrap().is_none());
    store.set_page_observer(None).unwrap();
    store.set_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::BeforeWrite {
            Err(std::io::Error::other("injected pre-WAL failure"))
        } else {
            Ok(())
        }
    })));
    let mut tx = store.begin().unwrap();
    tx.put(key(1), b"private-again".to_vec()).unwrap();
    assert_eq!(
        store.commit(tx).unwrap_err().kind,
        StorageErrorKind::NotCommitted
    );
    assert!(store.snapshot().get(&key(1)).unwrap().is_none());
    assert!(!store.is_poisoned());
    store.set_observer(None);
    let mut tx = store.begin().unwrap();
    tx.put(key(2), b"committed".to_vec()).unwrap();
    store.commit(tx).unwrap();
}

#[test]
fn private_page_failure_is_not_committed_and_requires_reopen() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut store = DiskStore::open(&path, options()).unwrap();
        store
            .set_page_observer(Some(Arc::new(|barrier| {
                if barrier == PagerBarrier::AfterPageWrite {
                    Err(std::io::Error::other("injected private write failure"))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        let mut tx = store.begin().unwrap();
        assert_eq!(
            tx.put(key(1), b"private".to_vec()).unwrap_err().kind,
            StorageErrorKind::NotCommitted
        );
        drop(tx);
        assert!(store.is_poisoned());
        assert!(store.begin().is_err());
        assert!(store.snapshot().get(&key(1)).unwrap().is_none());
    }
    let store = DiskStore::open(&path, options()).unwrap();
    assert!(store.snapshot().get(&key(1)).unwrap().is_none());
    assert!(!store.is_poisoned());
}

#[test]
fn manifest_failure_after_wal_success_keeps_receipt_and_live_state() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut store = DiskStore::open(&path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"one".to_vec()).unwrap();
        tx.put(key(2), b"two".to_vec()).unwrap();
        store
            .set_page_observer(Some(Arc::new(|barrier| {
                if barrier == PagerBarrier::BeforeRootPublish {
                    Err(std::io::Error::other("injected manifest failure"))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        let receipt = store.commit(tx).unwrap();
        assert_eq!(receipt.commit_seq, 1);
        assert!(store.is_poisoned());
        assert!(store.manifest_error().is_some());
        assert!(store.begin().is_err());
        assert_eq!(store.snapshot().get(&key(1)).unwrap().unwrap(), b"one");
        assert_eq!(store.snapshot().get(&key(2)).unwrap().unwrap(), b"two");
    }
    let store = DiskStore::open(&path, options()).unwrap();
    assert_eq!(store.snapshot().scan(None, None).count(), 2);
    assert!(!store.is_poisoned());
}

#[test]
fn uncertain_wal_sync_fences_and_reopen_recovers_whole_root() {
    let temp = Temp::new();
    let path = temp.file();
    {
        let mut store = DiskStore::open(&path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"one".to_vec()).unwrap();
        tx.put(key(2), b"two".to_vec()).unwrap();
        store.set_observer(Some(Arc::new(|barrier| {
            if barrier == WalBarrier::AfterSync {
                Err(std::io::Error::other("injected unknown outcome"))
            } else {
                Ok(())
            }
        })));
        assert_eq!(
            store.commit(tx).unwrap_err().kind,
            StorageErrorKind::OutcomeUnknown
        );
        assert!(store.is_poisoned());
        assert!(store.begin().is_err());
    }
    let store = DiskStore::open(&path, options()).unwrap();
    assert_eq!(store.snapshot().scan(None, None).count(), 2);
}

fn crash_stage(name: &str, page: Option<PagerBarrier>, wal: Option<WalBarrier>) -> bool {
    match name {
        "private-page" => page == Some(PagerBarrier::AfterPageWrite),
        "page-sync" => page == Some(PagerBarrier::AfterDataSync),
        "wal-header" => wal == Some(WalBarrier::AfterHeader),
        "wal-sync" => wal == Some(WalBarrier::AfterSync),
        "manifest" => page == Some(PagerBarrier::BeforeRootPublish),
        _ => false,
    }
}

#[test]
fn disk_store_crash_driver() {
    let Ok(path) = std::env::var("RUSQL_DISK_STORE_CRASH_PATH") else {
        return;
    };
    let stage = std::env::var("RUSQL_DISK_STORE_CRASH_STAGE").unwrap();
    let mut store = DiskStore::open(Path::new(&path), options()).unwrap();
    let page_stage = stage.clone();
    store
        .set_page_observer(Some(Arc::new(move |barrier| {
            if crash_stage(&page_stage, Some(barrier), None) {
                std::process::exit(71);
            }
            Ok(())
        })))
        .unwrap();
    store.set_observer(Some(Arc::new(move |barrier| {
        if crash_stage(&stage, None, Some(barrier)) {
            std::process::exit(71);
        }
        Ok(())
    })));
    let mut tx = store.begin().unwrap();
    tx.put(key(1), b"new-one".to_vec()).unwrap();
    tx.put(key(2), b"new-two".to_vec()).unwrap();
    store.commit(tx).unwrap();
    panic!("crash stage was not reached");
}

#[test]
fn process_exit_at_each_storage_phase_recovers_one_complete_root() {
    for stage in [
        "private-page",
        "page-sync",
        "wal-header",
        "wal-sync",
        "manifest",
    ] {
        let temp = Temp::new();
        let path = temp.file();
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(1), b"old-one".to_vec()).unwrap();
            tx.put(key(2), b"old-two".to_vec()).unwrap();
            store.commit(tx).unwrap();
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "disk_store_crash_driver", "--nocapture"])
            .env("RUSQL_DISK_STORE_CRASH_PATH", &path)
            .env("RUSQL_DISK_STORE_CRASH_STAGE", stage)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(71), "stage={stage}, {output:?}");
        let store = DiskStore::open(&path, options()).unwrap();
        let values = store
            .snapshot()
            .scan(None, None)
            .map(|r| r.unwrap().1)
            .collect::<Vec<_>>();
        let expected: Vec<Vec<u8>> = if matches!(stage, "wal-sync" | "manifest") {
            vec![b"new-one".to_vec(), b"new-two".to_vec()]
        } else {
            vec![b"old-one".to_vec(), b"old-two".to_vec()]
        };
        assert_eq!(values, expected, "stage={stage}");
    }
}
