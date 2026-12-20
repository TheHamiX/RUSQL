//! Process termination and per-store physical I/O faults. These tests use local
//! callback state and a child working-directory job file; no environment hooks.
#![cfg(unix)]

use rusql::storage::io::{FileIo, IoBackend};
use rusql::storage::pager::{PagedMap, PagerBarrier, PagerOptions};
use rusql::storage::wal::{
    DurableLog, IoFactory, Observer, ReplaceBarrier, StorageErrorKind, WalBarrier,
};
use rusql::Value;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rusql-crash-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn file(&self) -> PathBuf {
        self.0.join("store")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn replacements() -> [ReplaceBarrier; 8] {
    use ReplaceBarrier::*;
    [
        BeforeWrite,
        AfterWrite,
        BeforeSync,
        AfterSync,
        BeforeRename,
        AfterRename,
        BeforeDirectorySync,
        AfterDirectorySync,
    ]
}
fn wal_barriers() -> Vec<WalBarrier> {
    use WalBarrier::*;
    let mut v = vec![
        BeforeWrite,
        AfterHeader,
        AfterPayload,
        AfterMarker,
        BeforeSync,
        AfterSync,
        BeforeCheckpointPublish,
        AfterCheckpointPublish,
        BeforeWalRotation,
        AfterWalRotation,
    ];
    for b in replacements() {
        v.extend([Checkpoint(b), Rotation(b)]);
    }
    v
}
fn pager_barriers() -> Vec<PagerBarrier> {
    use PagerBarrier::*;
    let mut v = vec![
        BeforePageWrite,
        AfterPageWrite,
        BeforeDataSync,
        AfterDataSync,
        BeforeRootPublish,
        AfterRootPublish,
    ];
    v.extend(replacements().map(Root));
    v
}
fn pause_for_kill() {
    std::fs::write("ready", b"reached physical barrier").unwrap();
    loop {
        std::thread::park();
    }
}
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn kill_at_barrier(temp: &Temp, job: &str) {
    std::fs::write(temp.0.join("job"), job).unwrap();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .current_dir(&temp.0)
            .args(["--exact", "crash_child", "--ignored", "--nocapture"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !temp.0.join("ready").exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before barrier {job}"
        );
        assert!(Instant::now() < deadline, "child never reached {job}");
        std::thread::sleep(Duration::from_millis(2));
    }
    child.0.kill().unwrap();
    let status = child.0.wait().unwrap();
    assert!(!status.success());
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "test must terminate without unwinding"
        );
    }
}
#[test]
#[ignore = "subprocess driver; requires a job in its working directory"]
fn crash_child() {
    let job = std::fs::read_to_string("job").unwrap();
    let (kind, barrier) = job.split_once('|').unwrap();
    let target = barrier.to_owned();
    if kind == "pager" {
        let mut db = PagedMap::open(Path::new("store"), PagerOptions::default()).unwrap();
        db.set_observer(Some(Arc::new(move |b| {
            if format!("{b:?}") == target {
                pause_for_kill();
            }
            Ok(())
        })))
        .unwrap();
        db.put(vec![Value::Integer(1)], vec![9; 12000], 2, 2)
            .unwrap();
    } else if kind == "wal-recovery" {
        let observer: Observer = Arc::new(move |b| {
            if format!("{b:?}") == target {
                pause_for_kill();
            }
            Ok(())
        });
        DurableLog::open_with_observer(Path::new("store"), 32768, Some(observer)).unwrap();
    } else {
        let (mut log, _) = DurableLog::open(Path::new("store"), 32768).unwrap();
        log.set_observer(Some(Arc::new(move |b| {
            if format!("{b:?}") == target {
                pause_for_kill();
            }
            Ok(())
        })));
        if kind == "append" {
            log.append(2, b"new").unwrap();
        } else {
            log.checkpoint(b"new").unwrap();
        }
    }
    panic!("requested crash barrier was not reached: {job}");
}
#[test]
fn process_kills_at_every_wal_and_checkpoint_barrier_preserve_commits() {
    for barrier in wal_barriers() {
        let t = Temp::new();
        let (mut log, _) = DurableLog::open(&t.file(), 32768).unwrap();
        let acknowledged = log.append(1, b"old").unwrap();
        log.checkpoint(b"old").unwrap();
        let checkpoint = !matches!(
            barrier,
            WalBarrier::BeforeWrite
                | WalBarrier::AfterHeader
                | WalBarrier::AfterPayload
                | WalBarrier::AfterMarker
                | WalBarrier::BeforeSync
                | WalBarrier::AfterSync
        );
        let acknowledged = if checkpoint {
            log.append(2, b"new").unwrap()
        } else {
            acknowledged
        };
        drop(log);
        kill_at_barrier(
            &t,
            &format!(
                "{}|{barrier:?}",
                if checkpoint { "checkpoint" } else { "append" }
            ),
        );
        let (mut log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert!(log.durable_lsn() >= acknowledged.durable_lsn, "{barrier:?}");
        let final_value = recovery
            .commits
            .last()
            .map(|c| c.payload.as_slice())
            .or(recovery.checkpoint.as_deref());
        if checkpoint || barrier == WalBarrier::AfterSync {
            assert_eq!(final_value, Some(b"new".as_slice()), "{barrier:?}");
        } else {
            assert!(matches!(final_value, Some(b"old" | b"new")), "{barrier:?}");
        }
        let next = log.append(3, b"after recovery").unwrap();
        assert!(next.commit_seq > acknowledged.commit_seq);
        assert!(next.durable_lsn > acknowledged.durable_lsn);
    }
}
#[test]
fn process_kills_at_every_page_and_root_barrier_publish_one_complete_root() {
    for barrier in pager_barriers() {
        let t = Temp::new();
        let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        db.put(vec![Value::Integer(1)], b"old".to_vec(), 1, 1)
            .unwrap();
        drop(db);
        kill_at_barrier(&t, &format!("pager|{barrier:?}"));
        let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        let recovered = db.snapshot().get(&[Value::Integer(1)]).unwrap().unwrap();
        if barrier == PagerBarrier::AfterRootPublish
            || barrier == PagerBarrier::Root(ReplaceBarrier::AfterDirectorySync)
        {
            assert_eq!(recovered, vec![9; 12000], "{barrier:?}");
        } else {
            assert!(
                recovered == b"old" || recovered == vec![9; 12000],
                "{barrier:?}"
            );
        }
        db.put(vec![Value::Integer(2)], b"next".to_vec(), 3, 3)
            .unwrap();
    }
}
#[derive(Clone, Copy)]
enum Fault {
    Short,
    Write(usize),
    Sync(usize),
    FullWrite(usize),
    FullSync(usize),
}
struct FaultIo {
    file: FileIo,
    state: Arc<Mutex<(Fault, usize, usize)>>,
}
impl IoBackend for FaultIo {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, buf)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut s = self.state.lock().unwrap();
        s.1 += 1;
        if matches!(s.0, Fault::Write(n) if s.1 == n) {
            return Err(io::Error::other("injected write failure"));
        }
        if matches!(s.0, Fault::FullWrite(n) if s.1 == n) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected disk full",
            ));
        }
        // Every successful call is short, including the writes before a fault.
        self.file.write_at(offset, &buf[..buf.len().min(7)])
    }
    fn sync_all(&mut self) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.2 += 1;
        if matches!(s.0, Fault::Sync(n) if s.2 == n) {
            return Err(io::Error::other("injected sync failure"));
        }
        if matches!(s.0, Fault::FullSync(n) if s.2 == n) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected disk full",
            ));
        }
        self.file.sync_all()
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.sync_all()
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.file.len()
    }
}
fn factory(fault: Fault) -> IoFactory {
    let state = Arc::new(Mutex::new((fault, 0, 0)));
    Arc::new(move |file: File| {
        Ok(Box::new(FaultIo {
            file: FileIo::new(file),
            state: state.clone(),
        }))
    })
}
#[test]
fn wal_retries_physical_short_writes_and_fences_write_or_sync_failures() {
    for fault in [
        Fault::Short,
        Fault::Write(2),
        Fault::Sync(1),
        Fault::FullWrite(1),
        Fault::FullWrite(2),
        Fault::FullSync(1),
    ] {
        let t = Temp::new();
        let (mut log, _) = DurableLog::open(&t.file(), 32768).unwrap();
        log.append(1, b"old").unwrap();
        log.set_backend_factory(factory(fault)).unwrap();
        let result = log.append(2, b"new");
        if matches!(fault, Fault::Short) {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind, StorageErrorKind::OutcomeUnknown);
            assert!(log.is_poisoned());
            assert!(log.append(3, b"forbidden").is_err());
            assert!(log.checkpoint(b"forbidden").is_err());
            assert!(log.set_backend_factory(factory(Fault::Short)).is_err());
        }
        drop(log);
        let (mut log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert_eq!(recovery.commits[0].payload, b"old");
        if matches!(fault, Fault::Short | Fault::Sync(1) | Fault::FullSync(1)) {
            assert_eq!(recovery.commits[1].payload, b"new");
        } else {
            assert_eq!(recovery.commits.len(), 1);
        }
        let next = log.append(3, b"after recovery").unwrap();
        assert!(next.commit_seq >= 2);
    }
}
#[test]
fn checkpoint_physical_file_and_directory_sync_failures_are_recoverable() {
    for fault in [
        Fault::Short,
        Fault::Write(2),
        // Eight short calls write the checkpoint; fail inside the new WAL header.
        Fault::Write(10),
        Fault::Sync(1),
        Fault::Sync(2),
        Fault::Sync(3),
        Fault::Sync(4),
        Fault::FullWrite(1),
        Fault::FullWrite(2),
        Fault::FullSync(1),
        Fault::FullSync(2),
        Fault::FullSync(3),
        Fault::FullSync(4),
    ] {
        let t = Temp::new();
        let (mut log, _) = DurableLog::open(&t.file(), 32768).unwrap();
        let acknowledged = log.append(1, b"old").unwrap();
        log.set_backend_factory(factory(fault)).unwrap();
        let result = log.checkpoint(b"old");
        if matches!(fault, Fault::Short) {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind, StorageErrorKind::OutcomeUnknown);
            assert!(log.is_poisoned());
            assert!(log.append(3, b"forbidden").is_err());
        }
        drop(log);
        let (mut log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert_eq!(
            recovery
                .commits
                .last()
                .map(|c| c.payload.as_slice())
                .or(recovery.checkpoint.as_deref()),
            Some(b"old".as_slice())
        );
        assert!(log.append(2, b"new").unwrap().durable_lsn > acknowledged.durable_lsn);
    }
}
#[test]
fn pager_physical_short_write_and_sync_failures_keep_old_snapshots_readable() {
    for fault in [
        Fault::Short,
        Fault::Write(2),
        // Three overflow pages plus one leaf precede the root manifest write.
        Fault::Write(4 * 4096_usize.div_ceil(7) + 2),
        Fault::Sync(1),
        Fault::Sync(2),
        Fault::Sync(3),
        Fault::FullWrite(1),
        Fault::FullWrite(2),
        Fault::FullSync(1),
        Fault::FullSync(2),
        Fault::FullSync(3),
    ] {
        let t = Temp::new();
        let mut db = PagedMap::open(
            &t.file(),
            PagerOptions {
                cache_pages: 1,
                max_value_bytes: 32768,
            },
        )
        .unwrap();
        db.put(vec![Value::Integer(1)], b"old".to_vec(), 1, 1)
            .unwrap();
        let old = db.snapshot();
        db.set_backend_factory(factory(fault)).unwrap();
        let result = db.put(vec![Value::Integer(1)], vec![7; 9000], 2, 2);
        if matches!(fault, Fault::Short) {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind, StorageErrorKind::OutcomeUnknown);
            assert!(db.is_poisoned());
            assert!(db.put(vec![Value::Integer(2)], vec![1], 3, 3).is_err());
            assert!(db.set_backend_factory(factory(Fault::Short)).is_err());
        }
        assert_eq!(
            old.get(&[Value::Integer(1)]).unwrap(),
            Some(b"old".to_vec())
        );
        drop(old);
        drop(db);
        let db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        let recovered = db.snapshot().get(&[Value::Integer(1)]).unwrap().unwrap();
        assert!(recovered == b"old" || recovered == vec![7; 9000]);
    }
}

#[test]
fn kills_at_every_wal_recovery_truncation_boundary_and_repeatedly_recover() {
    use rusql::storage::wal::WalBarrier::*;
    for barrier in [
        RecoveryBeforeTruncate,
        RecoveryAfterTruncate,
        RecoveryAfterTruncateSync,
    ] {
        let t = Temp::new();
        let (mut log, _) = DurableLog::open(&t.file(), 32768).unwrap();
        log.append(1, b"retained").unwrap();
        log.append(2, b"torn").unwrap();
        drop(log);
        let mut complete = std::fs::read(t.file()).unwrap();
        complete.truncate(complete.len() - 5);
        std::fs::write(t.file(), complete).unwrap();
        kill_at_barrier(&t, &format!("wal-recovery|{barrier:?}"));
        let (log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert_eq!(recovery.commits.len(), 1, "{barrier:?}");
        assert_eq!(recovery.commits[0].payload, b"retained");
        drop(log);
        let (mut log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert_eq!(recovery.commits.len(), 1, "{barrier:?}");
        assert_eq!(log.append(3, b"continued").unwrap().commit_seq, 2);
        drop(log);
        let (_, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
        assert_eq!(recovery.commits.len(), 2);
        assert_eq!(recovery.commits[1].payload, b"continued");
    }

    let t = Temp::new();
    let (mut log, _) = DurableLog::open(&t.file(), 32768).unwrap();
    log.append(1, b"retained").unwrap();
    log.append(2, b"torn").unwrap();
    drop(log);
    let mut complete = std::fs::read(t.file()).unwrap();
    complete.truncate(complete.len() - 5);
    std::fs::write(t.file(), complete).unwrap();
    kill_at_barrier(&t, "wal-recovery|RecoveryBeforeTruncate");
    kill_at_barrier(&t, "wal-recovery|RecoveryBeforeTruncate");
    kill_at_barrier(&t, "wal-recovery|RecoveryAfterTruncate");
    let (mut log, recovery) = DurableLog::open(&t.file(), 32768).unwrap();
    assert_eq!(recovery.commits.len(), 1);
    assert_eq!(recovery.commits[0].payload, b"retained");
    assert_eq!(log.append(3, b"after crashes").unwrap().commit_seq, 2);
}
