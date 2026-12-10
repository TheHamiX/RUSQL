//! Windows must fail closed until durable directory publication is supported.
#![cfg(windows)]

use rusql::storage::{
    pager::{PagedMap, PagerOptions},
    wal::DurableLog,
    StorageErrorKind,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-windows-persistence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unsupported_persistence_does_not_create_database_or_sidecars() {
    let temp = Temp::new();
    let path = temp.0.join("store");
    for error in [
        DurableLog::open(&path, 1024).unwrap_err(),
        DurableLog::create_new(&path, 1024).unwrap_err(),
        PagedMap::open(&path, PagerOptions::default())
            .err()
            .expect("Windows pager open must fail"),
        PagedMap::create_new(&path, PagerOptions::default())
            .err()
            .expect("Windows pager create must fail"),
    ] {
        assert_eq!(error.kind, StorageErrorKind::Io);
        assert!(error.message.contains("directory sync support"));
    }
    let error = rusql::v2::Database::open(&path)
        .err()
        .expect("Windows durable database open must fail");
    assert!(error.message.contains("directory sync support"));
    assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 0);
}

#[test]
fn unsupported_persistence_preserves_existing_file_without_sidecars() {
    let temp = Temp::new();
    let path = temp.0.join("store");
    let original = b"existing database bytes must remain untouched";
    std::fs::write(&path, original).unwrap();
    assert!(DurableLog::open(&path, 1024).is_err());
    assert!(DurableLog::create_new(&path, 1024).is_err());
    assert!(PagedMap::open(&path, PagerOptions::default()).is_err());
    assert!(PagedMap::create_new(&path, PagerOptions::default()).is_err());
    assert!(rusql::v2::Database::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 1);
}
