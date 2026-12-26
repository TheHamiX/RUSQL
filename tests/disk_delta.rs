use rusql::storage::io::io_counters;
use rusql::storage::pager::PagerOptions;
use rusql::storage::wal::{checksum, sidecar, StorageErrorKind};
use rusql::v2::disk_store::DiskStore;
use rusql::{Database, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-delta-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir.join("db"))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn key(n: i64) -> Vec<Value> {
    vec![Value::Integer(n)]
}

fn frames(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = 64usize;
    while at + 64 <= bytes.len() {
        let len = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap()) as usize;
        out.push((at, len));
        at += 40 + len + 24;
    }
    out
}

struct Entry {
    kind: u8,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

fn decode_delta(payload: &[u8]) -> Vec<Entry> {
    assert_eq!(&payload[..4], b"DPR2");
    let count = u32::from_le_bytes(payload[44..48].try_into().unwrap()) as usize;
    let mut at = 48usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = payload[at];
        at += 1;
        let key_len = u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let key = payload[at..at + key_len].to_vec();
        at += key_len;
        let value = if kind == 1 {
            let len = u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()) as usize;
            at += 4;
            let value = payload[at..at + len].to_vec();
            at += len;
            Some(value)
        } else {
            None
        };
        out.push(Entry { kind, key, value });
    }
    assert_eq!(at, payload.len());
    out
}

#[test]
fn commits_record_row_delta_frames_and_verify_their_encoding() {
    let temp = Temp::new("frames");
    let path = temp.0.clone();
    let options = PagerOptions {
        cache_pages: 8,
        max_value_bytes: 4096,
    };
    {
        let mut store = DiskStore::create_new(&path, options).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"old".to_vec()).unwrap();
        store.commit(tx).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), b"new".to_vec()).unwrap();
        tx.put(key(2), b"two".to_vec()).unwrap();
        store.commit(tx).unwrap();
        let mut tx = store.begin().unwrap();
        tx.remove(key(1)).unwrap();
        store.commit(tx).unwrap();
        assert_eq!(store.snapshot().get(&key(1)).unwrap(), None);
        assert_eq!(
            store.snapshot().get(&key(2)).unwrap(),
            Some(b"two".to_vec())
        );
    }
    let bytes = std::fs::read(&path).unwrap();
    let list = frames(&bytes);
    assert_eq!(list.len(), 3);
    let payload = |index: usize| -> &[u8] {
        let (at, len) = list[index];
        &bytes[at + 40..at + 40 + len]
    };
    let put = decode_delta(payload(0));
    assert_eq!(put.len(), 1);
    assert_eq!(put[0].kind, 1);
    assert_eq!(put[0].value.as_deref(), Some(b"old".as_slice()));

    let batch = decode_delta(payload(1));
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].kind, 1);
    assert_eq!(batch[0].value.as_deref(), Some(b"new".as_slice()));
    assert_eq!(batch[1].kind, 1);
    assert_eq!(batch[1].value.as_deref(), Some(b"two".as_slice()));
    assert!(batch[0].key < batch[1].key);

    let delete = decode_delta(payload(2));
    assert_eq!(delete.len(), 1);
    assert_eq!(delete[0].kind, 0);
    assert_eq!(delete[0].value, None);

    // A malformed delta payload is named by the read-only verifier and
    // rejected by a writable open.
    let (at, len) = list[1];
    let mut changed = bytes.clone();
    changed[at + 40 + 48] = 9;
    let crc = checksum(&changed[at..at + 40 + len]);
    changed[at + 40 + len + 20..at + 40 + len + 24].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&path, &changed).unwrap();
    let report = Database::verify_storage_file(&path).unwrap();
    assert!(
        report.violated().contains(&"root.delta"),
        "{}",
        report.render()
    );
    let error = match DiskStore::open(&path, options) {
        Ok(_) => panic!("malformed delta was accepted"),
        Err(error) => error,
    };
    assert_eq!(error.kind, StorageErrorKind::Corruption);
}

#[test]
fn page_region_writes_and_deferred_manifest_reduce_write_volume() {
    let temp = Temp::new("volume");
    let path = temp.0.clone();
    let options = PagerOptions {
        cache_pages: 16,
        max_value_bytes: 4096,
    };
    let mut store = DiskStore::create_new(&path, options).unwrap();
    let before = io_counters().write_bytes;
    let mut tx = store.begin().unwrap();
    for round in 0..20u8 {
        tx.put(key(1), vec![b'a' + round; 64]).unwrap();
    }
    store.commit(tx).unwrap();
    let written = io_counters().write_bytes - before;
    assert!(
        written < 16 * 1024,
        "20 small updates wrote {written} bytes"
    );
    // Ordinary commits defer the redundant manifest; verification accepts an
    // older manifest and a writable open refreshes it.
    let manifest = std::fs::read(sidecar(&path, ".pages.root")).unwrap();
    let generation = u64::from_le_bytes(manifest[32..40].try_into().unwrap());
    assert_eq!(generation, 0);
    let report = Database::verify_storage_file(&path).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    drop(store);
    // A writable open repairs the older manifest to the journal root.
    let store = DiskStore::open(&path, options).unwrap();
    let manifest = std::fs::read(sidecar(&path, ".pages.root")).unwrap();
    let generation = u64::from_le_bytes(manifest[32..40].try_into().unwrap());
    assert_eq!(generation, 1);
    assert_eq!(
        store.snapshot().get(&key(1)).unwrap(),
        Some(vec![b'a' + 19; 64])
    );
}

#[test]
fn sql_row_changes_record_delta_frames_and_clean_close_repins_manifest() {
    let temp = Temp::new("sql");
    let path = temp.0.clone();
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INT);
             INSERT INTO t VALUES (1, 1);",
        )
        .unwrap();
        db.execute_sql("UPDATE t SET v = 2 WHERE id = 1").unwrap();
    }
    let bytes = std::fs::read(&path).unwrap();
    let list = frames(&bytes);
    assert!(!list.is_empty());
    let mut last_generation = 0u64;
    let mut saw_delta = false;
    for &(at, len) in &list {
        let payload = &bytes[at + 40..at + 40 + len];
        if payload.starts_with(b"DPR2") {
            saw_delta = true;
            assert!(!decode_delta(payload).is_empty());
        }
        last_generation = u64::from_le_bytes(payload[28..36].try_into().unwrap());
    }
    assert!(saw_delta, "SQL row commits must record DPR2 delta frames");
    let manifest = std::fs::read(sidecar(&path, ".pages.root")).unwrap();
    let manifest_generation = u64::from_le_bytes(manifest[32..40].try_into().unwrap());
    assert_eq!(manifest_generation, last_generation);
    let report = Database::verify_storage_file(&path).unwrap();
    assert!(report.is_ok(), "{}", report.render());
    let mut db = Database::open(&path).unwrap();
    let rows = db
        .query("SELECT v FROM t WHERE id = 1")
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(2)]]);
}
