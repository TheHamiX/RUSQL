#![cfg(unix)]

use rusql::storage::{
    pager::{PagerBarrier, PagerOptions},
    wal::{sidecar, ReplaceBarrier, StorageErrorKind, WalBarrier},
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
    let mut head = [0u8; 40];
    file.read_exact(&mut head).unwrap();
    let payload_len = u64::from_le_bytes(head[8..16].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; payload_len];
    file.read_exact(&mut payload).unwrap();
    let mut tail = [0u8; 24];
    file.read_exact(&mut tail).unwrap();
    assert!(payload.len() >= 44);
    // Normalize the first frame to a plain 44-byte DPR1 root record.
    let mut frame = [0u8; 108];
    frame[..40].copy_from_slice(&head);
    frame[8..16].copy_from_slice(&44u64.to_le_bytes());
    frame[40..84].copy_from_slice(&payload[..44]);
    frame[40..44].copy_from_slice(b"DPR1");
    frame[84..108].copy_from_slice(&tail);
    let header_crc = checksum(&frame[..32]);
    frame[32..36].copy_from_slice(&header_crc.to_le_bytes());
    let commit_crc = checksum(&frame[..84]);
    frame[104..108].copy_from_slice(&commit_crc.to_le_bytes());
    file.seek(SeekFrom::Start(64)).unwrap();
    file.set_len(64 + 108).unwrap();
    file.write_all(&frame).unwrap();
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
        store.checkpoint().unwrap();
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
    if std::env::var("RUSQL_DISK_STORE_CRASH_STAGE").as_deref() == Ok("manifest") {
        store.checkpoint().unwrap();
    }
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

fn store_with_torn_tails(path: &Path) {
    use std::io::Write;
    {
        let mut store = DiskStore::open(path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"one".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    let mut wal = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    wal.write_all(&[0xAA; 17]).unwrap();
    wal.sync_all().unwrap();
    let pages = sidecar(path, ".pages");
    let mut page_file = std::fs::OpenOptions::new()
        .append(true)
        .open(pages)
        .unwrap();
    page_file.write_all(&[0x55; 123]).unwrap();
    page_file.sync_all().unwrap();
}

#[test]
fn disk_store_recovery_child() {
    let Ok(path) = std::env::var("RUSQL_DISK_STORE_RECOVERY_PATH") else {
        return;
    };
    let boundary = std::env::var("RUSQL_DISK_STORE_RECOVERY_BOUNDARY").unwrap();
    let wal_boundary = boundary.clone();
    let wal_observer: rusql::storage::wal::Observer = Arc::new(move |barrier| {
        if format!("{barrier:?}") == wal_boundary {
            std::process::exit(71);
        }
        Ok(())
    });
    let page_boundary = boundary.clone();
    let page_observer: rusql::storage::pager::PagerObserver = Arc::new(move |barrier| {
        if format!("{barrier:?}") == page_boundary {
            std::process::exit(71);
        }
        Ok(())
    });
    DiskStore::open_with_observers(
        Path::new(&path),
        options(),
        Some(wal_observer),
        Some(page_observer),
    )
    .unwrap();
    panic!("recovery boundary was not reached: {boundary}");
}

fn crash_during_recovery(path: &Path, boundary: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "disk_store_recovery_child", "--nocapture"])
        .env("RUSQL_DISK_STORE_RECOVERY_PATH", path)
        .env("RUSQL_DISK_STORE_RECOVERY_BOUNDARY", boundary)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(71),
        "boundary={boundary}, {output:?}"
    );
}

#[test]
fn crashes_at_every_disk_store_recovery_boundary_recover_and_retry() {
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
    for boundary in boundaries {
        let temp = Temp::new();
        let path = temp.file();
        store_with_torn_tails(&path);
        crash_during_recovery(&path, &boundary);
        for _ in 0..2 {
            let store = DiskStore::open(&path, options()).unwrap();
            assert_eq!(store.snapshot().get(&key(1)).unwrap().unwrap(), b"one");
        }
        let mut store = DiskStore::open(&path, options()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(2), b"two".to_vec()).unwrap();
        let receipt = store.commit(tx).unwrap();
        assert!(receipt.commit_seq > 1, "{boundary}");
        drop(store);
        let store = DiskStore::open(&path, options()).unwrap();
        assert_eq!(store.snapshot().get(&key(2)).unwrap().unwrap(), b"two");
    }
}

#[test]
fn repeated_crashes_during_recovery_converge_to_the_durable_root() {
    let temp = Temp::new();
    let path = temp.file();
    store_with_torn_tails(&path);
    let before = format!("{:?}", WalBarrier::RecoveryBeforeTruncate);
    crash_during_recovery(&path, &before);
    crash_during_recovery(&path, &before);
    let manifest = format!("{:?}", PagerBarrier::Root(ReplaceBarrier::AfterRename));
    crash_during_recovery(&path, &manifest);
    crash_during_recovery(&path, &manifest);
    let mut store = DiskStore::open(&path, options()).unwrap();
    assert_eq!(store.snapshot().get(&key(1)).unwrap().unwrap(), b"one");
    let mut tx = store.begin().unwrap();
    tx.put(key(2), b"after repeated crashes".to_vec()).unwrap();
    assert_eq!(store.commit(tx).unwrap().commit_seq, 2);
}

#[test]
fn commit_wal_boundary_disk_full_faults_recover_and_retry() {
    use std::io;
    for (barrier, new_visible) in [
        (WalBarrier::AfterHeader, false),
        (WalBarrier::AfterPayload, false),
        (WalBarrier::AfterMarker, true),
        (WalBarrier::BeforeSync, true),
        (WalBarrier::AfterSync, true),
    ] {
        let temp = Temp::new();
        let path = temp.file();
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(1), b"old".to_vec()).unwrap();
            store.commit(tx).unwrap();
        }
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            store.set_observer(Some(Arc::new(move |observed| {
                if observed == barrier {
                    Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "injected disk full",
                    ))
                } else {
                    Ok(())
                }
            })));
            let mut tx = store.begin().unwrap();
            tx.put(key(1), b"new".to_vec()).unwrap();
            tx.put(key(2), b"extra".to_vec()).unwrap();
            let error = store.commit(tx).unwrap_err();
            assert_eq!(error.kind, StorageErrorKind::OutcomeUnknown);
            assert!(store.is_poisoned());
            assert!(store.begin().is_err());
        }
        let mut store = DiskStore::open(&path, options()).unwrap();
        let snapshot = store.snapshot();
        if new_visible {
            assert_eq!(snapshot.get(&key(1)).unwrap().unwrap(), b"new");
            assert_eq!(snapshot.get(&key(2)).unwrap().unwrap(), b"extra");
        } else {
            assert_eq!(snapshot.get(&key(1)).unwrap().unwrap(), b"old");
            assert!(snapshot.get(&key(2)).unwrap().is_none());
        }
        drop(snapshot);
        let mut tx = store.begin().unwrap();
        tx.put(key(3), b"retried".to_vec()).unwrap();
        let receipt = store.commit(tx).unwrap();
        assert!(receipt.commit_seq > 1);
        drop(store);
        let store = DiskStore::open(&path, options()).unwrap();
        assert_eq!(store.snapshot().get(&key(3)).unwrap().unwrap(), b"retried");
    }
}

#[test]
fn after_data_sync_failure_publishes_nothing_and_retries_cleanly() {
    let temp = Temp::new();
    let path = temp.file();
    let mut store = DiskStore::open(&path, options()).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(key(1), b"private".to_vec()).unwrap();
    store
        .set_page_observer(Some(Arc::new(|barrier| {
            if barrier == PagerBarrier::AfterDataSync {
                Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "injected private sync failure",
                ))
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
    assert!(!store.is_poisoned());
    store.set_page_observer(None).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(key(1), b"committed".to_vec()).unwrap();
    store.commit(tx).unwrap();
    drop(store);
    let store = DiskStore::open(&path, options()).unwrap();
    assert_eq!(
        store.snapshot().get(&key(1)).unwrap().unwrap(),
        b"committed"
    );
}

#[test]
fn manifest_swap_faults_preserve_wal_receipt_and_repin_on_reopen() {
    use std::io;
    let mut boundaries = vec![
        PagerBarrier::BeforeRootPublish,
        PagerBarrier::AfterRootPublish,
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
        boundaries.push(PagerBarrier::Root(barrier));
    }
    for boundary in boundaries {
        let temp = Temp::new();
        let path = temp.file();
        {
            let mut store = DiskStore::open(&path, options()).unwrap();
            let mut tx = store.begin().unwrap();
            tx.put(key(1), b"old".to_vec()).unwrap();
            store.commit(tx).unwrap();
        }
        let mut store = DiskStore::open(&path, options()).unwrap();
        store
            .set_page_observer(Some(Arc::new(move |observed| {
                if observed == boundary {
                    Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "injected manifest failure",
                    ))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"new".to_vec()).unwrap();
        let receipt = store.commit(tx).unwrap();
        assert_eq!(receipt.commit_seq, 2, "{boundary:?}");
        store.checkpoint().unwrap();
        assert!(store.is_poisoned(), "{boundary:?}");
        assert!(store.manifest_error().is_some(), "{boundary:?}");
        assert!(store.begin().is_err(), "{boundary:?}");
        assert_eq!(
            store.snapshot().get(&key(1)).unwrap().unwrap(),
            b"new",
            "{boundary:?}"
        );
        drop(store);
        let mut store = DiskStore::open(&path, options()).unwrap();
        assert_eq!(
            store.snapshot().get(&key(1)).unwrap().unwrap(),
            b"new",
            "{boundary:?}"
        );
        let mut tx = store.begin().unwrap();
        tx.put(key(2), b"after".to_vec()).unwrap();
        assert_eq!(store.commit(tx).unwrap().commit_seq, 3);
    }
}

#[test]
fn savepoint_branches_keep_their_own_reclamation_history() {
    let temp = Temp::new();
    let mut store = DiskStore::create_new(&temp.file(), options()).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(key(1), vec![1; 7000]).unwrap();
    tx.put(key(2), vec![2; 7000]).unwrap();
    let start = tx.savepoint();
    tx.put(key(1), vec![3; 7000]).unwrap();
    let first = tx.savepoint();
    tx.restore(&start).unwrap();
    tx.put(key(2), vec![4; 7000]).unwrap();
    tx.restore(&first).unwrap();
    store.commit(tx).unwrap();
    for i in 0..20 {
        let mut tx = store.begin().unwrap();
        tx.put(key(9), vec![i; 7000]).unwrap();
        store.commit(tx).unwrap();
    }
    drop(store);
    let store = DiskStore::open(&temp.file(), options()).unwrap();
    assert_eq!(store.snapshot().get(&key(1)).unwrap(), Some(vec![3; 7000]));
    assert_eq!(store.snapshot().get(&key(2)).unwrap(), Some(vec![2; 7000]));
}

#[test]
fn small_values_stay_in_their_leaves_and_respect_load_limits() {
    let temp = Temp::new();
    let path = temp.file();
    let mut store = DiskStore::create_new(&path, options()).unwrap();
    let mut tx = store.begin().unwrap();
    for i in 0..8 {
        tx.put(key(i), vec![i as u8; 200]).unwrap();
    }
    store.commit(tx).unwrap();
    drop(store);
    let bytes = std::fs::metadata(sidecar(&path, ".pages")).unwrap().len();
    let store = DiskStore::open(
        &path,
        PagerOptions {
            max_value_bytes: 199,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(
        store.snapshot().get(&key(2)).unwrap_err().kind,
        StorageErrorKind::Limit
    );
    drop(store);
    let store = DiskStore::open(&path, options()).unwrap();
    for i in 0..8 {
        assert_eq!(
            store.snapshot().get(&key(i)).unwrap(),
            Some(vec![i as u8; 200])
        );
    }
    assert!(
        bytes <= 9 * 4096,
        "one header and eight immutable leaves, got {bytes} bytes"
    );
}

#[test]
fn aborted_page_reuse_respects_pinned_views_and_other_writers() {
    let temp = Temp::new();
    let path = temp.file();
    let mut store = DiskStore::create_new(&path, options()).unwrap();
    let mut initial = store.begin().unwrap();
    initial.put(key(1), vec![1; 9000]).unwrap();
    store.commit(initial).unwrap();
    store.checkpoint().unwrap();
    let mut draft = store.begin().unwrap();
    draft.put(key(1), vec![2; 9000]).unwrap();
    let pinned = draft.snapshot();
    drop(draft);
    for value in 3..10 {
        let mut scratch = store.begin().unwrap();
        scratch.put(key(1), vec![value; 9000]).unwrap();
        assert_eq!(scratch.get(&key(1)).unwrap(), Some(vec![value; 9000]));
        assert_eq!(pinned.get(&key(1)).unwrap(), Some(vec![2; 9000]));
        assert_eq!(store.snapshot().get(&key(1)).unwrap(), Some(vec![1; 9000]));
    }
    drop(pinned);
    let mut winner = store.begin().unwrap();
    winner.put(key(1), vec![11; 9000]).unwrap();
    let mut length = 0;
    for value in 12..35 {
        let mut draft = store.begin().unwrap();
        let sp = draft.savepoint();
        draft.put(key(1), vec![value; 9000]).unwrap();
        draft.restore(&sp).unwrap();
        draft.put(key(2), vec![value; 9000]).unwrap();
        drop(draft);
        assert_eq!(winner.get(&key(1)).unwrap(), Some(vec![11; 9000]));
        let bytes = std::fs::metadata(sidecar(&path, ".pages")).unwrap().len();
        if length == 0 {
            length = bytes;
        }
        assert_eq!(bytes, length, "discarded pages were not reused");
    }
    store.commit(winner).unwrap();
    // Pages visible after commit must stay off the rollback free list.
    let mut second = store.begin().unwrap();
    second.put(key(2), vec![99; 9000]).unwrap();
    assert_eq!(store.snapshot().get(&key(1)).unwrap(), Some(vec![11; 9000]));
    store.commit(second).unwrap();
    drop(store);
    let store = DiskStore::open(&path, options()).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.get(&key(1)).unwrap(), Some(vec![11; 9000]));
    assert_eq!(snapshot.get(&key(2)).unwrap(), Some(vec![99; 9000]));
}

#[test]
fn another_write_transaction_keeps_its_original_read_root_until_drop() {
    let temp = Temp::new();
    let mut store = DiskStore::create_new(&temp.file(), options()).unwrap();
    let mut initial = store.begin().unwrap();
    initial.put(key(1), vec![1; 9000]).unwrap();
    store.commit(initial).unwrap();
    let mut old = store.begin().unwrap();
    let old_point = old.savepoint();
    old.put(key(2), vec![2; 9000]).unwrap();
    for n in 3..8 {
        let mut current = store.begin().unwrap();
        current.put(key(1), vec![n; 9000]).unwrap();
        store.commit(current).unwrap();
    }
    assert_eq!(old.get(&key(1)).unwrap(), Some(vec![1; 9000]));
    old.restore(&old_point).unwrap();
    assert_eq!(old.get(&key(1)).unwrap(), Some(vec![1; 9000]));
    assert_eq!(
        store.commit(old).unwrap_err().kind,
        StorageErrorKind::NotCommitted
    );
    assert_eq!(store.snapshot().get(&key(1)).unwrap(), Some(vec![7; 9000]));
}
