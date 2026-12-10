use rusql::storage::io::{read_exact_at, write_all_at, IoBackend};
use rusql_uring::{AlignedBuffer, Alignment, Backend, Config, Policy, Selection};
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
static SEQ: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "rusql-uring-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )))
    }
    fn file(&self) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&self.0)
            .unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&self.0, ".lock"));
        let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&self.0, ".checkpoint"));
    }
}
#[test]
fn denied_capability_falls_back_before_first_write_only() {
    let path = Temp::new();
    let (mut io, selected) =
        Backend::with_probe(path.file(), Config::default(), Policy::PreferUring, || {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap();
    assert!(matches!(selected, Selection::Portable { .. }));
    write_all_at(&mut io, 0, b"complete write").unwrap();
    io.sync_all().unwrap();
    let mut read = [0; 14];
    read_exact_at(&mut io, 0, &mut read).unwrap();
    assert_eq!(&read, b"complete write");
}
#[test]
fn required_capability_failure_and_direct_wal_are_explicit() {
    let path = Temp::new();
    assert!(Backend::with_probe(
        path.file(),
        Config::default(),
        Policy::RequireUring,
        || Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    )
    .is_err());
    let path = Temp::new();
    assert!(Backend::new(
        path.file(),
        Config {
            direct: true,
            ..Config::default()
        },
        Policy::PreferUring
    )
    .is_err());
}
#[test]
fn owned_buffers_are_aligned_bounded_and_alignment_rules_checked() {
    let mut buffer = AlignedBuffer::new(8192, 8192).unwrap();
    assert_eq!(buffer.as_ptr() as usize % 4096, 0);
    buffer.copy_from_slice(&vec![7; 8192]).unwrap();
    assert_eq!(buffer.to_vec(), vec![7; 8192]);
    assert!(AlignedBuffer::new(8193, 8192).is_err());
    let alignment = Alignment::new(4096).unwrap();
    assert!(alignment.validate(4096, 8192).is_ok());
    assert!(alignment.validate(1, 8192).is_err());
    assert!(alignment.validate(4096, 1).is_err());
    assert!(Alignment::new(3).is_err());
}
#[test]
fn optional_native_backend_roundtrip_or_report_capability() {
    let path = Temp::new();
    let (mut backend, selection) =
        Backend::new(path.file(), Config::default(), Policy::PreferUring).unwrap();
    eprintln!("backend selection: {selection:?}");
    write_all_at(&mut backend, 0, b"uring data").unwrap();
    backend.sync_all().unwrap();
    let mut bytes = [0; 10];
    read_exact_at(&mut backend, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"uring data");
}
#[test]
fn actual_sql_commits_and_checkpoint_use_configured_factory() {
    let path = Temp::new();
    let mut db = rusql::v2::Database::open(&path.0).unwrap();
    db.set_storage_backend(rusql_uring::wal_factory(
        Config::default(),
        Policy::PreferUring,
    ))
    .unwrap();
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    db.checkpoint().unwrap();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    drop(db);
    let mut db = rusql::v2::Database::open(&path.0).unwrap();
    let rusql::QueryResult::Select { rows, .. } = db
        .execute_sql("SELECT COUNT(*) FROM t")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(rows[0][0], rusql::Value::Integer(2));
}

#[test]
fn direct_pages_require_native_policy_before_creating_files() {
    let path = Temp::new();
    for policy in [Policy::PreferUring, Policy::Portable] {
        assert_eq!(
            rusql_uring::DirectPageFile::open(&path.0, policy)
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(
            rusql_uring::DirectPageFile::create_new(&path.0, policy)
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }
    assert!(!path.0.exists());
    assert!(!rusql::storage::wal::sidecar(&path.0, ".lock").exists());
}

#[test]
#[ignore = "requires a Linux filesystem permitting O_DIRECT and io_uring"]
fn required_direct_pages_roundtrip() {
    let path = Temp::new();
    let mut page = rusql_uring::DirectPageFile::create_new(&path.0, Policy::RequireUring)
        .expect("native direct page I/O is required for this test");
    assert_eq!(page.page_count().unwrap(), 0);
    assert!(page.write_page(0, &[0; 1]).is_err());
    assert!(page.read_page(0, &mut [0; 1]).is_err());
    let data = [0xa5u8; 4096];
    assert_eq!(page.append_page(&data).unwrap(), 0);
    page.sync_data().unwrap();
    page.sync_all().unwrap();
    let mut out = [0u8; 4096];
    page.read_page(0, &mut out).unwrap();
    assert_eq!(out, data);
    assert_eq!(page.page_count().unwrap(), 1);
    drop(page);

    let alias = Temp::new();
    std::fs::hard_link(&path.0, &alias.0).unwrap();
    for name in [&path.0, &alias.0] {
        let error = rusql_uring::DirectPageFile::open(name, Policy::RequireUring)
            .err()
            .expect("direct pages must reject hard-link aliases");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn checkpoint_reconstructs_adapters_for_checkpoint_and_rotated_wal() {
    use std::sync::Arc;
    let path = Temp::new();
    let calls = Arc::new(AtomicU64::new(0));
    let count = calls.clone();
    let factory: rusql::storage::wal::IoFactory = Arc::new(move |file| {
        count.fetch_add(1, Ordering::SeqCst);
        let (backend, selection) = Backend::new(file, Config::default(), Policy::Portable)?;
        assert!(matches!(selection, Selection::Portable { .. }));
        Ok(Box::new(backend))
    });
    let mut db = rusql::v2::Database::open(&path.0).unwrap();
    db.set_storage_backend(factory).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    db.checkpoint().unwrap();
    // Two images, each directory sync, then reopened active WAL.
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    drop(db);
    let db = rusql::v2::Database::open(&path.0).unwrap();
    let result = db
        .snapshot()
        .unwrap()
        .execute_sql("SELECT COUNT(*) FROM t")
        .unwrap();
    assert!(
        matches!(&result[0], rusql::QueryResult::Select { rows, .. } if rows[0][0] == rusql::Value::Integer(2))
    );
}

/// Deliberately fails if the host denies io_uring: fallback must never count as
/// evidence for the native safety/performance gate.
#[test]
#[ignore = "requires a Linux host permitting io_uring; run explicitly with --ignored"]
fn required_native_short_reads_chunked_writes_and_sql_recovery() {
    let path = Temp::new();
    let (mut backend, selection) = Backend::new(
        path.file(),
        Config {
            max_buffer_bytes: 4096,
            ..Config::default()
        },
        Policy::RequireUring,
    )
    .expect("native io_uring is required for this test");
    assert_eq!(selection, Selection::Uring);
    let input = vec![23; 8193];
    write_all_at(&mut backend, 0, &input).unwrap();
    backend.sync_data().unwrap();
    let mut output = vec![0; input.len()];
    read_exact_at(&mut backend, 0, &mut output).unwrap();
    assert_eq!(output, input);
    let mut short = [0; 32];
    assert_eq!(backend.read_at(8192, &mut short).unwrap(), 1);
    assert_eq!(short[0], 23);
    drop(backend);
    let sql = Temp::new();
    let mut db = rusql::v2::Database::open(&sql.0).unwrap();
    db.set_storage_backend(rusql_uring::wal_factory(
        Config::default(),
        Policy::RequireUring,
    ))
    .unwrap();
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    db.checkpoint().unwrap();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    drop(db);
    let db = rusql::v2::Database::open(&sql.0).unwrap();
    let result = db
        .snapshot()
        .unwrap()
        .execute_sql("SELECT COUNT(*) FROM t")
        .unwrap();
    assert!(
        matches!(&result[0], rusql::QueryResult::Select { rows, .. } if rows[0][0] == rusql::Value::Integer(2))
    );
}
