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
    let complete = {
        let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
        log.append(1, b"first").unwrap();
        log.append(2, b"value").unwrap();
        drop(log);
        std::fs::read(t.file()).unwrap()
    };
    let starts = frame_starts(&complete);
    let mut data = complete.clone();
    data[starts[0] + 41] ^= 1;
    std::fs::write(t.file(), &data).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).err().unwrap().kind,
        StorageErrorKind::Corruption
    );
    // A corrupt final frame is a torn tail and truncates to the prefix.
    let mut data = complete;
    let last = data.len() - 1;
    data[last] ^= 1;
    std::fs::write(t.file(), &data).unwrap();
    let (_, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(recovery.commits.len(), 1);
    assert_eq!(recovery.commits[0].payload, b"first");
    assert_eq!(
        std::fs::metadata(t.file()).unwrap().len() as usize,
        starts[1]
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

fn frame_starts(bytes: &[u8]) -> Vec<usize> {
    bytes
        .windows(4)
        .enumerate()
        .filter_map(|(at, magic)| (magic == b"TXN2").then_some(at))
        .collect()
}

#[test]
fn duplicate_gap_trailing_and_corrupt_frames_fail_closed() {
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"one").unwrap();
    log.append(2, b"two").unwrap();
    drop(log);
    let complete = std::fs::read(t.file()).unwrap();
    let starts = frame_starts(&complete);
    assert_eq!(starts.len(), 2);

    // Repeating a complete commit sequence is rejected.
    let mut duplicate = complete.clone();
    duplicate.extend_from_slice(&complete[starts[1]..]);
    std::fs::write(t.file(), &duplicate).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );

    // A sequence gap is rejected even with valid header and commit checksums.
    let mut gap = complete.clone();
    let frame = &mut gap[starts[1]..];
    frame[24..32].copy_from_slice(&3u64.to_le_bytes());
    let header_crc = rusql::storage::wal::checksum(&frame[..32]);
    frame[32..36].copy_from_slice(&header_crc.to_le_bytes());
    frame[55..63].copy_from_slice(&3u64.to_le_bytes());
    let commit_crc = rusql::storage::wal::checksum(&frame[..43]);
    frame[63..67].copy_from_slice(&commit_crc.to_le_bytes());
    std::fs::write(t.file(), &gap).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );

    // A frame length above the configured limit is a limit error, not truncation.
    let mut oversized = complete.clone();
    let frame = &mut oversized[starts[1]..];
    frame[8..16].copy_from_slice(&1025u64.to_le_bytes());
    let header_crc = rusql::storage::wal::checksum(&frame[..32]);
    frame[32..36].copy_from_slice(&header_crc.to_le_bytes());
    std::fs::write(t.file(), &oversized).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Limit
    );

    // Every single-byte mutation of a non-final committed frame fails closed.
    for at in 64..starts[1] {
        let mut changed = complete.clone();
        changed[at] ^= 1;
        std::fs::write(t.file(), &changed).unwrap();
        assert_eq!(
            DurableLog::open(&t.file(), 1024).unwrap_err().kind,
            StorageErrorKind::Corruption,
            "byte {at}"
        );
    }

    // A sub-frame torn tail is discarded and truncated repeatedly.
    let mut torn = complete.clone();
    torn.extend_from_slice(&[0xAA; 13]);
    std::fs::write(t.file(), &torn).unwrap();
    for _ in 0..2 {
        let (_, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
        assert_eq!(recovery.commits.len(), 2);
        assert_eq!(
            std::fs::metadata(t.file()).unwrap().len() as usize,
            complete.len()
        );
    }

    // A complete garbage frame is corruption, not a torn tail.
    let mut garbage = complete.clone();
    garbage.extend_from_slice(&[0xAA; 64]);
    std::fs::write(t.file(), &garbage).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );

    // Any truncation inside the final frame recovers the first commit only.
    let mut cut = complete.clone();
    cut.truncate(starts[1] + 9);
    std::fs::write(t.file(), &cut).unwrap();
    for _ in 0..2 {
        let (_, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
        assert_eq!(recovery.commits.len(), 1);
        assert_eq!(recovery.commits[0].payload, b"one");
        assert_eq!(
            std::fs::metadata(t.file()).unwrap().len() as usize,
            starts[1]
        );
    }
}

#[test]
fn corrupt_truncated_oversized_and_missing_checkpoints_fail_closed() {
    use rusql::storage::wal::sidecar;
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"one").unwrap();
    log.checkpoint(b"snap").unwrap();
    drop(log);
    let checkpoint = sidecar(&t.file(), ".checkpoint");
    let data = std::fs::read(&checkpoint).unwrap();

    for at in 0..data.len() {
        let mut changed = data.clone();
        changed[at] ^= 1;
        std::fs::write(&checkpoint, &changed).unwrap();
        assert_eq!(
            DurableLog::open(&t.file(), 1024).unwrap_err().kind,
            StorageErrorKind::Corruption,
            "byte {at}"
        );
    }
    for end in 0..data.len() {
        std::fs::write(&checkpoint, &data[..end]).unwrap();
        assert_eq!(
            DurableLog::open(&t.file(), 1024).unwrap_err().kind,
            StorageErrorKind::Corruption,
            "length {end}"
        );
    }
    let mut longer = data.clone();
    longer.push(0);
    std::fs::write(&checkpoint, &longer).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );

    std::fs::write(&checkpoint, &data).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 3).unwrap_err().kind,
        StorageErrorKind::Limit
    );
    std::fs::write(&checkpoint, &data).unwrap();
    std::fs::remove_file(&checkpoint).unwrap();
    assert_eq!(
        DurableLog::open(&t.file(), 1024).unwrap_err().kind,
        StorageErrorKind::Corruption
    );
}

#[test]
fn prewrite_failures_are_retryable_and_unknown_outcomes_retry_after_reopen() {
    use rusql::storage::wal::{ReplaceBarrier, WalBarrier};
    use std::sync::Arc;
    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.set_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::BeforeWrite {
            Err(std::io::Error::other("prewrite"))
        } else {
            Ok(())
        }
    })));
    let error = log.append(1, b"retry").unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::NotCommitted);
    assert!(!log.is_poisoned());
    log.set_observer(None);
    assert_eq!(log.append(1, b"retry").unwrap().commit_seq, 1);

    let first = log.append(2, b"committed").unwrap();
    log.set_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::AfterSync {
            Err(std::io::Error::other("lost acknowledgement"))
        } else {
            Ok(())
        }
    })));
    let error = log.append(3, b"lost").unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::OutcomeUnknown);
    assert!(log.is_poisoned());
    assert_eq!(
        log.append(4, b"blocked").unwrap_err().kind,
        StorageErrorKind::OutcomeUnknown
    );
    drop(log);

    let (mut log, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(
        recovery
            .commits
            .iter()
            .map(|commit| commit.payload.as_slice())
            .collect::<Vec<_>>(),
        vec![
            b"retry".as_slice(),
            b"committed".as_slice(),
            b"lost".as_slice(),
        ]
    );
    let next = log.append(4, b"continued").unwrap();
    assert_eq!(next.commit_seq, 4);
    assert!(next.durable_lsn > first.durable_lsn);
    drop(log);
    let (_, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(recovery.commits.len(), 4);

    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 1024).unwrap();
    log.append(1, b"one").unwrap();
    log.append(2, b"two").unwrap();
    log.set_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::Checkpoint(ReplaceBarrier::AfterRename) {
            Err(std::io::Error::other("lost checkpoint acknowledgement"))
        } else {
            Ok(())
        }
    })));
    let error = log.checkpoint(b"snap").unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::OutcomeUnknown);
    assert!(log.is_poisoned());
    drop(log);

    let (mut log, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(recovery.checkpoint.as_deref(), Some(b"snap".as_slice()));
    assert_eq!(recovery.checkpoint_seq, 2);
    assert!(recovery.commits.is_empty());
    let next = log.append(3, b"three").unwrap();
    assert_eq!(next.commit_seq, 3);
    drop(log);
    let (_, recovery) = DurableLog::open(&t.file(), 1024).unwrap();
    assert_eq!(recovery.checkpoint.as_deref(), Some(b"snap".as_slice()));
    assert_eq!(recovery.commits.len(), 1);
    assert_eq!(recovery.commits[0].payload, b"three");
}
