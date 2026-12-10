#[path = "support/legacy_fault_dir.rs"]
mod legacy_fault_dir;

use std::fs::OpenOptions;
use std::io::{self, ErrorKind};

use legacy_fault_dir::FaultDir;
use rusql::catalog::Catalog;
use rusql::storage::fault::{FaultAction, FaultIo, FaultPlan, FaultSaveIo, Operation};
use rusql::storage::io::{
    read_exact_at, read_to_end_limited, save_atomic_with_io, write_all_at, FileIo, IoBackend,
    SaveOperation, StdSaveIo,
};

const OLD: &str = "RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti1\nENDTABLE\n";
const NEW: &str = "RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti2\nENDTABLE\n";

fn file_io(dir: &FaultDir) -> FileIo {
    FileIo::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("io.bin"))
            .unwrap(),
    )
}

// This guard is declared after the owned temp directory, so even an assertion
// before explicit evidence capture leaves the schedule and call trace behind.
struct EvidenceGuard {
    path: std::path::PathBuf,
    plan: FaultPlan,
}

impl EvidenceGuard {
    fn new(dir: &FaultDir, plan: &FaultPlan) -> Self {
        Self {
            path: dir.path().join("failure-order.txt"),
            plan: plan.clone(),
        }
    }
}
impl Drop for EvidenceGuard {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.path, self.plan.report());
    }
}

fn evidence(dir: &FaultDir, plan: &FaultPlan) {
    std::fs::write(dir.path().join("failure-order.txt"), plan.report()).unwrap();
}

#[test]
fn complete_io_retries_short_operations_at_the_correct_offset() {
    let dir = FaultDir::new();
    let plan = FaultPlan::new(0x5107);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(Operation::Write, 1, FaultAction::Short(2));
    plan.inject(Operation::Write, 2, FaultAction::Short(1));
    plan.inject(Operation::Read, 1, FaultAction::Short(3));
    let mut backend = FaultIo::new(file_io(&dir), plan.clone());
    write_all_at(&mut backend, 3, b"abcdef").unwrap();
    let mut actual = [0; 9];
    read_exact_at(&mut backend, 0, &mut actual).unwrap();
    evidence(&dir, &plan);
    assert_eq!(&actual, b"\0\0\0abcdef");
}

#[test]
fn complete_io_stops_on_zero_progress_and_preserves_partial_bytes() {
    let dir = FaultDir::new();
    let plan = FaultPlan::new(0x5108);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(Operation::Write, 1, FaultAction::Short(2));
    plan.inject(Operation::Write, 2, FaultAction::Zero);
    let mut backend = FaultIo::new(file_io(&dir), plan.clone());
    assert_eq!(
        write_all_at(&mut backend, 0, b"abcdef").unwrap_err().kind(),
        ErrorKind::WriteZero
    );
    let mut actual = [0; 2];
    read_exact_at(&mut backend, 0, &mut actual).unwrap();
    assert_eq!(&actual, b"ab");
    assert_eq!(
        read_exact_at(&mut backend, 1, &mut actual)
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    );
    evidence(&dir, &plan);
}

#[test]
fn complete_io_retries_interrupted_and_enforces_byte_and_offset_bounds() {
    let dir = FaultDir::new();
    let plan = FaultPlan::new(0x5109);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(
        Operation::Write,
        1,
        FaultAction::Error(ErrorKind::Interrupted),
    );
    plan.inject(
        Operation::Read,
        1,
        FaultAction::Error(ErrorKind::Interrupted),
    );
    let mut backend = FaultIo::new(file_io(&dir), plan.clone());
    write_all_at(&mut backend, 0, b"abcdef").unwrap();
    assert_eq!(read_to_end_limited(&mut backend, 0, 6).unwrap(), b"abcdef");
    assert_eq!(
        read_to_end_limited(&mut backend, 0, 5).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        write_all_at(&mut backend, u64::MAX, b"ab")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        read_exact_at(&mut backend, u64::MAX, &mut [0; 2])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    backend.set_len(3).unwrap();
    assert_eq!(backend.len().unwrap(), 3);
    backend.sync_data().unwrap();
    evidence(&dir, &plan);
}

#[test]
fn perpetual_interruptions_have_a_bounded_retry_budget() {
    struct Interrupted;
    impl IoBackend for Interrupted {
        fn read_at(&mut self, _: u64, _: &mut [u8]) -> io::Result<usize> {
            Err(ErrorKind::Interrupted.into())
        }
        fn write_at(&mut self, _: u64, _: &[u8]) -> io::Result<usize> {
            Err(ErrorKind::Interrupted.into())
        }
        fn sync_all(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn sync_data(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn set_len(&mut self, _: u64) -> io::Result<()> {
            Ok(())
        }
        fn len(&mut self) -> io::Result<u64> {
            Ok(0)
        }
    }
    assert_eq!(
        write_all_at(&mut Interrupted, 0, b"a").unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(
        read_exact_at(&mut Interrupted, 0, &mut [0])
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted
    );
}

#[test]
fn save_failures_before_rename_keep_old_file_and_remove_owned_temp() {
    for (operation, action, classified) in [
        (Operation::Write, FaultAction::Zero, SaveOperation::Write),
        (
            Operation::Write,
            FaultAction::Error(ErrorKind::StorageFull),
            SaveOperation::Write,
        ),
        (
            Operation::SyncAll,
            FaultAction::Error(ErrorKind::Other),
            SaveOperation::SyncFile,
        ),
        (
            Operation::Rename,
            FaultAction::Error(ErrorKind::PermissionDenied),
            SaveOperation::Rename,
        ),
        (
            Operation::PreservePermissions,
            FaultAction::Error(ErrorKind::PermissionDenied),
            SaveOperation::Permissions,
        ),
    ] {
        let dir = FaultDir::new();
        let path = dir.path().join("db");
        std::fs::write(&path, OLD).unwrap();
        let unrelated = dir.path().join("unrelated.tmp");
        std::fs::write(&unrelated, b"keep").unwrap();
        let plan = FaultPlan::new(0x5110);
        let _evidence = EvidenceGuard::new(&dir, &plan);
        plan.inject(operation, 1, action);
        let mut backend = FaultSaveIo::new(StdSaveIo, plan.clone());
        let err = save_atomic_with_io(&path, NEW.as_bytes(), &mut backend).unwrap_err();
        evidence(&dir, &plan);
        assert_eq!(err.operation, classified);
        assert_eq!(Catalog::load_from(&path).unwrap().to_storage_string(), OLD);
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
        // Once the injected call has passed, the same adapter and bytes retry.
        save_atomic_with_io(&path, NEW.as_bytes(), &mut backend).unwrap();
        assert_eq!(Catalog::load_from(&path).unwrap().to_storage_string(), NEW);
    }
}

#[test]
fn short_save_writes_finish_before_publish_and_directory_sync_is_best_effort() {
    let dir = FaultDir::new();
    let path = dir.path().join("db");
    std::fs::write(&path, OLD).unwrap();
    let plan = FaultPlan::new(0x5111);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(Operation::Write, 1, FaultAction::Short(4));
    plan.inject(Operation::Write, 2, FaultAction::Short(1));
    plan.inject(
        Operation::SyncDirectory,
        1,
        FaultAction::Error(ErrorKind::Other),
    );
    let mut backend = FaultSaveIo::new(StdSaveIo, plan.clone());
    save_atomic_with_io(&path, NEW.as_bytes(), &mut backend).unwrap();
    evidence(&dir, &plan);
    assert_eq!(Catalog::load_from(&path).unwrap().to_storage_string(), NEW);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn exclusive_create_collision_retries_without_touching_existing_file() {
    let dir = FaultDir::new();
    let path = dir.path().join("db");
    let plan = FaultPlan::new(0x5112);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(
        Operation::CreateNew,
        1,
        FaultAction::Error(ErrorKind::AlreadyExists),
    );
    let mut backend = FaultSaveIo::new(StdSaveIo, plan.clone());
    save_atomic_with_io(&path, NEW.as_bytes(), &mut backend).unwrap();
    evidence(&dir, &plan);
    assert_eq!(std::fs::read_to_string(path).unwrap(), NEW);
}

#[path = "support/legacy_crash_child.rs"]
mod legacy_crash_child;

#[test]
fn process_kill_at_named_save_barriers_reopens_old_or_new_catalog() {
    for barrier in [
        "before_write",
        "after_write",
        "before_sync",
        "after_sync",
        "before_rename",
        "after_rename",
    ] {
        let dir = FaultDir::new();
        let path = dir.path().join("db");
        std::fs::write(&path, OLD).unwrap();
        legacy_crash_child::kill_at_barrier(&path, barrier);
        let expected = if barrier == "after_rename" { NEW } else { OLD };
        assert_eq!(
            Catalog::load_from(&path).unwrap().to_storage_string(),
            expected,
            "{barrier}"
        );
        let mut db = rusql::Database::open(&path).unwrap();
        let result = db.execute_sql("SELECT n FROM t").unwrap();
        assert_eq!(
            result,
            vec![rusql::QueryResult::Select {
                columns: vec!["n".into()],
                rows: vec![vec![rusql::Value::Integer(if barrier == "after_rename" {
                    2
                } else {
                    1
                })]],
            }],
            "{barrier}"
        );
    }
}

#[test]
#[ignore = "invoked only by the crash-test parent with child-local controls"]
fn legacy_crash_child_entry() {
    legacy_crash_child::child_entry(NEW.as_bytes());
}

#[test]
fn partial_write_then_error_never_publishes_and_cleanup_error_keeps_original_failure() {
    for cleanup_fails in [false, true] {
        let dir = FaultDir::new();
        let path = dir.path().join("db");
        std::fs::write(&path, OLD).unwrap();
        let plan = FaultPlan::new(0x5113);
        let _evidence = EvidenceGuard::new(&dir, &plan);
        plan.inject(Operation::Write, 1, FaultAction::Short(4));
        plan.inject(
            Operation::Write,
            2,
            FaultAction::Error(ErrorKind::StorageFull),
        );
        if cleanup_fails {
            plan.inject(
                Operation::RemoveFile,
                1,
                FaultAction::Error(ErrorKind::PermissionDenied),
            );
        }
        let mut backend = FaultSaveIo::new(StdSaveIo, plan.clone());
        let result = save_atomic_with_io(&path, NEW.as_bytes(), &mut backend);
        evidence(&dir, &plan);
        let err = result.unwrap_err();
        assert_eq!(err.operation, SaveOperation::Write);
        assert_eq!(err.source.kind(), ErrorKind::StorageFull);
        assert_eq!(std::fs::read_to_string(path).unwrap(), OLD);
        let temp_files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .collect();
        assert_eq!(temp_files.len(), usize::from(cleanup_fails));
        if cleanup_fails {
            assert_eq!(std::fs::read(&temp_files[0]).unwrap(), b"RUSQ");
        }
    }
}

#[test]
fn create_error_leaves_existing_destination_and_other_files_untouched() {
    let dir = FaultDir::new();
    let path = dir.path().join("db");
    std::fs::write(&path, OLD).unwrap();
    let plan = FaultPlan::new(0x5114);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    plan.inject(
        Operation::CreateNew,
        1,
        FaultAction::Error(ErrorKind::PermissionDenied),
    );
    let mut backend = FaultSaveIo::new(StdSaveIo, plan.clone());
    let result = save_atomic_with_io(&path, NEW.as_bytes(), &mut backend);
    evidence(&dir, &plan);
    assert_eq!(result.unwrap_err().operation, SaveOperation::Create);
    assert_eq!(std::fs::read_to_string(path).unwrap(), OLD);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn complete_read_reports_backend_error_and_zero_limit_handles_empty_file() {
    let dir = FaultDir::new();
    let plan = FaultPlan::new(0x5115);
    let _evidence = EvidenceGuard::new(&dir, &plan);
    let mut backend = FaultIo::new(file_io(&dir), plan.clone());
    assert_eq!(read_to_end_limited(&mut backend, 0, 0).unwrap(), b"");
    write_all_at(&mut backend, 0, b"abc").unwrap();
    plan.inject(
        Operation::Read,
        2,
        FaultAction::Error(ErrorKind::PermissionDenied),
    );
    assert_eq!(
        read_exact_at(&mut backend, 0, &mut [0; 3])
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        read_to_end_limited(&mut backend, 0, 0).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    evidence(&dir, &plan);
}
