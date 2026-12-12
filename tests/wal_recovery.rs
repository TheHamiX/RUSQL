// Durable storage currently requires directory sync support on Unix.
#![cfg(unix)]

use rusql::storage::wal::{DurableLog, StorageErrorKind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-wal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("data.wal")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn durable_frames_recover_in_order_with_a_distinct_format() {
    let t = Temp::new();
    let (mut log, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert!(recovery.commits.is_empty());
    let a = log.append(7, b"first").unwrap();
    let b = log.append(8, b"second").unwrap();
    assert_eq!((a.commit_seq, b.commit_seq), (1, 2));
    assert!(b.durable_lsn > a.durable_lsn);
    drop(log);
    let (log, r) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(
        r.commits
            .iter()
            .map(|c| c.payload.as_slice())
            .collect::<Vec<_>>(),
        vec![b"first".as_slice(), b"second".as_slice()]
    );
    assert_eq!(log.last_commit_seq(), 2);
    assert!(!std::fs::read(t.file()).unwrap().starts_with(b"RUSQL\n"));
}

#[test]
fn every_torn_tail_reopens_to_the_last_complete_transaction() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"retained").unwrap();
    let first = std::fs::metadata(t.file()).unwrap().len() as usize;
    log.append(2, b"interrupted").unwrap();
    drop(log);
    let complete = std::fs::read(t.file()).unwrap();
    for end in first..complete.len() {
        let path = t.0.join(format!("tail-{end}"));
        std::fs::write(&path, &complete[..end]).unwrap();
        let (mut log, r) = DurableLog::open(&path, 1024).unwrap();
        assert_eq!(r.commits.len(), 1, "cut={end}");
        assert_eq!(log.append(3, b"after recovery").unwrap().commit_seq, 2);
        drop(log);
        let (_, r) = DurableLog::open(&path, 1024).unwrap();
        assert_eq!(r.commits.len(), 2);
    }
}

#[test]
fn complete_corrupt_frame_and_wrong_file_fail_closed() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"value").unwrap();
    drop(log);
    let mut data = std::fs::read(t.file()).unwrap();
    let i = data.len() - 1;
    data[i] ^= 1;
    std::fs::write(t.file(), data).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).err().unwrap().kind,
        StorageErrorKind::Corruption
    );
    std::fs::write(t.file(), b"RUSQL\n").unwrap();
    assert!(DurableLog::open(&t.file(), 1024).is_err());
}

#[test]
fn checkpoint_survives_log_rotation_and_preserves_sequence() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"one").unwrap();
    log.checkpoint(b"snapshot at one").unwrap();
    log.append(2, b"two").unwrap();
    drop(log);
    let (log, r) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(r.checkpoint.as_deref(), Some(b"snapshot at one".as_slice()));
    assert_eq!(r.checkpoint_seq, 1);
    assert_eq!(r.commits.len(), 1);
    assert_eq!(r.commits[0].commit_seq, 2);
    assert_eq!(log.last_commit_seq(), 2);
}

#[test]
fn limits_and_competing_owners_are_errors() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 4).unwrap();
    assert_eq!(
        log.append(1, b"too large").err().unwrap().kind,
        StorageErrorKind::Limit
    );
    assert_eq!(
        DurableLog::open(&t.file(), 4).err().unwrap().kind,
        StorageErrorKind::Busy
    );
    assert_eq!(log.last_commit_seq(), 0);
    drop(log);
    assert!(DurableLog::open(&t.file(), 4).is_ok());
}

#[test]
fn lsn_is_monotonic_across_checkpoint_and_reopen() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    let first = log.append(1, &[3; 500]).unwrap();
    log.checkpoint(b"checkpoint").unwrap();
    drop(log);
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    let second = log.append(2, b"tiny").unwrap();
    assert!(second.durable_lsn > first.durable_lsn);
}

#[test]
fn failed_sync_is_unknown_and_requires_reopen_before_more_writes() {
    use rusql::storage::wal::WalBarrier;
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.set_observer(Some(std::sync::Arc::new(|barrier| {
        if barrier == WalBarrier::BeforeSync {
            Err(std::io::ErrorKind::Other.into())
        } else {
            Ok(())
        }
    })));
    assert_eq!(
        log.append(9, b"unknown").unwrap_err().kind,
        StorageErrorKind::OutcomeUnknown
    );
    assert!(log.is_poisoned());
    assert!(log.append(10, b"must reject").is_err());
    drop(log);
    let (_, r) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(r.commits[0].tx_id, 9);
}

#[test]
fn checkpoint_does_not_authorize_a_truncated_old_wal_or_lsn_regression() {
    use rusql::storage::wal::{sidecar, WalBarrier};
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"one").unwrap();
    let first_len = std::fs::metadata(t.file()).unwrap().len();
    log.append(2, b"two").unwrap();
    log.set_observer(Some(std::sync::Arc::new(|barrier| {
        if barrier == WalBarrier::BeforeWalRotation {
            Err(std::io::Error::other("stop after checkpoint"))
        } else {
            Ok(())
        }
    })));
    assert!(log.checkpoint(b"checkpoint two").is_err());
    drop(log);
    assert!(sidecar(&t.file(), ".checkpoint").exists());
    std::fs::OpenOptions::new()
        .write(true)
        .open(t.file())
        .unwrap()
        .set_len(first_len)
        .unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );
}

#[test]
fn exclusive_creation_and_export_never_replace_an_existing_destination() {
    use rusql::storage::wal::atomic_create;
    let t = Temp::new();
    let (mut log, _) = DurableLog::create_new(&t.file(), 1024).unwrap();
    log.append(1, b"retained").unwrap();
    drop(log);
    let before = std::fs::read(t.file()).unwrap();
    assert!(DurableLog::create_new(&t.file(), 1024).is_err());
    assert_eq!(std::fs::read(t.file()).unwrap(), before);
    assert!(atomic_create(&t.file(), b"must not overwrite").is_err());
    assert_eq!(std::fs::read(t.file()).unwrap(), before);
    let export = t.0.join("export");
    atomic_create(&export, b"new export").unwrap();
    assert_eq!(std::fs::read(export).unwrap(), b"new export");
}

#[test]
fn empty_transactions_still_consume_the_recovery_budget() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1).unwrap();
    let mut stopped = false;
    for tx in 0..17000 {
        match log.append(tx, b"") {
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e.kind, StorageErrorKind::Limit);
                stopped = true;
                break;
            }
        }
    }
    assert!(stopped, "frame metadata must count toward bounded recovery");
    let seq = log.last_commit_seq();
    drop(log);
    let (mut log, recovery) = DurableLog::open(&t.file(), 1).unwrap();
    assert_eq!(recovery.commits.len() as u64, seq);
    assert!(log.needs_checkpoint(0));
    log.checkpoint(b"").unwrap();
    assert_eq!(log.append(seq + 1, b"").unwrap().commit_seq, seq + 1);
}

#[cfg(unix)]
#[test]
fn hard_link_alias_cannot_bypass_the_owner_lock() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"retained").unwrap();
    let alias = t.0.join("alias");
    std::fs::hard_link(t.file(), &alias).unwrap();
    assert!(DurableLog::open(&alias, 1024).is_err());
    drop(log);
    std::fs::remove_file(alias).unwrap();
    assert!(DurableLog::open(&t.file(), 1024).is_ok());
}
