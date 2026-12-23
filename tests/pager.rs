// Durable storage currently requires directory sync support on Unix.
#![cfg(unix)]

use rusql::storage::pager::{PagedMap, PagerBarrier, PagerOptions};
use rusql::storage::wal::{sidecar, ReplaceBarrier, StorageErrorKind};
use rusql::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rusql-pages-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn file(&self) -> PathBuf {
        self.0.join("map")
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
fn open_error(t: &Temp) -> StorageErrorKind {
    match PagedMap::open(&t.file(), PagerOptions::default()) {
        Ok(_) => panic!("accepted corrupt pager"),
        Err(error) => error.kind,
    }
}
#[test]
fn splits_overflow_delete_and_snapshot_survive_reopen() {
    let t = Temp::new();
    let options = PagerOptions {
        cache_pages: 3,
        max_value_bytes: 32768,
    };
    let mut db = PagedMap::open(&t.file(), options).unwrap();
    for n in 0..300 {
        db.put(key(n), vec![n as u8; 17], 1, 1).unwrap();
    }
    let old = db.snapshot();
    db.put(key(55), vec![8; 16000], 2, 2).unwrap();
    db.remove(key(60), 2, 2).unwrap();
    assert_eq!(old.get(&key(55)).unwrap().unwrap(), vec![55; 17]);
    assert!(old.get(&key(60)).unwrap().is_some());
    let current = db.snapshot();
    assert_eq!(current.get(&key(55)).unwrap().unwrap(), vec![8; 16000]);
    assert!(current.get(&key(60)).unwrap().is_none());
    let rows = current
        .scan(Some(key(50)), Some(key(70)))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 19);
    assert!(rows.windows(2).all(|p| p[0].0 < p[1].0));
    for snapshot in [&old, &current] {
        for (lo, hi) in [
            (None, None),
            (Some(50), Some(70)),
            (Some(34), Some(266)),
            (Some(60), Some(61)),
            (None, Some(0)),
            (Some(300), None),
            (Some(100), Some(100)),
            (Some(215), Some(17)),
            (Some(71), None),
            (None, Some(62)),
        ] {
            let mut expected = snapshot
                .scan(lo.map(key), hi.map(key))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            expected.reverse();
            let reversed = snapshot
                .scan_reverse(lo.map(key), hi.map(key))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(reversed, expected, "range {lo:?}..{hi:?}");
        }
    }
    drop(old);
    drop(current);
    drop(db);
    let db = PagedMap::open(&t.file(), options).unwrap();
    assert_eq!(db.snapshot().get(&key(55)).unwrap().unwrap().len(), 16000);
    assert!(db.cached_pages() <= 3);
}
#[test]
fn publication_requires_wal_barrier_and_rejects_oversized_values() {
    let t = Temp::new();
    let mut db = PagedMap::open(
        &t.file(),
        PagerOptions {
            cache_pages: 1,
            max_value_bytes: 10,
        },
    )
    .unwrap();
    assert!(db.put(key(1), vec![0; 11], 1, 1).is_err());
    assert!(db.put(key(1), vec![0], 2, 1).is_err());
    assert!(db.snapshot().get(&key(1)).unwrap().is_none());
    db.put(key(1), vec![3], 2, 2).unwrap();
    assert_eq!(db.snapshot().get(&key(1)).unwrap(), Some(vec![3]));
}
#[test]
fn numeric_key_order_matches_value_and_live_snapshot_keeps_file_ownership() {
    let t = Temp::new();
    let options = PagerOptions::default();
    let mut db = PagedMap::open(&t.file(), options).unwrap();
    db.put(
        vec![Value::Integer(9007199254740993)],
        b"large".to_vec(),
        1,
        1,
    )
    .unwrap();
    db.put(
        vec![Value::Real(9007199254740992.0)],
        b"small".to_vec(),
        1,
        1,
    )
    .unwrap();
    let snap = db.snapshot();
    drop(db);
    assert!(PagedMap::open(&t.file(), options).is_err());
    assert_eq!(snap.scan(None, None).next().unwrap().unwrap().1, b"small");
    drop(snap);
    assert!(PagedMap::open(&t.file(), options).is_ok());
}

#[test]
fn variable_width_keys_split_internal_nodes_and_compact_offline() {
    let t = Temp::new();
    let mut db = PagedMap::open(
        &t.file(),
        PagerOptions {
            cache_pages: 2,
            max_value_bytes: 1024,
        },
    )
    .unwrap();
    for n in 0..400 {
        let key = vec![Value::Text(format!("{n:08}{}", "x".repeat(250)))];
        db.put(key, vec![n as u8], 1, 1).unwrap();
    }
    for n in (0..400).step_by(3) {
        let key = vec![Value::Text(format!("{n:08}{}", "x".repeat(250)))];
        db.remove(key, 2, 2).unwrap();
    }
    let expected = db
        .snapshot()
        .scan(None, None)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(expected.len(), 266);
    let compact = db.vacuum_to(&t.0.join("compacted")).unwrap();
    assert_eq!(
        compact
            .snapshot()
            .scan(None, None)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
    assert!(
        std::fs::metadata(t.0.join("compacted")).unwrap().len()
            < std::fs::metadata(t.file()).unwrap().len()
    );
}

#[test]
fn large_single_key_is_rejected_before_it_makes_tree_unrepresentable() {
    let t = Temp::new();
    let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    let too_wide = vec![Value::Text("x".repeat(3000))];
    assert_eq!(
        db.put(too_wide, vec![1], 1, 1).unwrap_err().kind,
        rusql::storage::wal::StorageErrorKind::Limit
    );
    db.put(key(1), vec![2], 1, 1).unwrap();
    assert_eq!(db.snapshot().get(&key(1)).unwrap(), Some(vec![2]));
}

#[test]
fn unequal_key_widths_and_repeated_upserts_survive_root_promotion() {
    let t = Temp::new();
    let options = PagerOptions {
        cache_pages: 1,
        max_value_bytes: 32768,
    };
    let mut db = PagedMap::open(&t.file(), options).unwrap();
    let mut expected = std::collections::BTreeMap::new();
    for n in 0..120 {
        let width = if n % 3 == 0 { 1900 } else { 8 };
        let k = vec![Value::Text(format!("{n:06}{}", "x".repeat(width)))];
        let value = vec![n as u8; if n % 2 == 0 { 8192 } else { 1 }];
        db.put(k.clone(), value.clone(), 1, 1).unwrap();
        expected.insert(k, value);
    }
    let old = db.snapshot();
    for (k, v) in &mut expected {
        *v = vec![9; 9000];
        db.put(k.clone(), v.clone(), 2, 2).unwrap();
    }
    assert_eq!(old.scan(None, None).count(), 120);
    drop(old);
    drop(db);
    let db = PagedMap::open(&t.file(), options).unwrap();
    assert_eq!(
        db.snapshot()
            .scan(None, None)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected.into_iter().collect::<Vec<_>>()
    );
    assert!(db.cached_pages() <= 1);
}

fn reseal_page(bytes: &mut [u8], id: u64) {
    use rusql::storage::wal::checksum;
    let page = &mut bytes[id as usize * 4096..(id as usize + 1) * 4096];
    page[40..44].fill(0);
    let crc = checksum(page);
    page[40..44].copy_from_slice(&crc.to_le_bytes());
}
#[test]
fn checksummed_cycles_forward_values_and_future_generations_fail_closed() {
    use rusql::storage::wal::{sidecar, StorageErrorKind};
    for kind in ["cycle", "forward-value", "generation"] {
        let t = Temp::new();
        let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        for n in 0..110 {
            db.put(key(n), vec![5], 1, 1).unwrap();
        }
        drop(db);
        let manifest = std::fs::read(sidecar(&t.file(), ".root")).unwrap();
        let root = u64::from_le_bytes(manifest[24..32].try_into().unwrap());
        let mut bytes = std::fs::read(t.file()).unwrap();
        let mut id = root;
        if kind == "forward-value" {
            while bytes[id as usize * 4096 + 4] == 2 {
                // First key is one encoded integer; its text is length-prefixed.
                let start = id as usize * 4096 + 48 + 4 + 4;
                let n = u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
                id = u64::from_le_bytes(bytes[start + 4 + n..start + 12 + n].try_into().unwrap());
            }
        }
        let base = id as usize * 4096;
        if kind == "generation" {
            bytes[base + 16..base + 24].copy_from_slice(&u64::MAX.to_le_bytes());
        } else {
            let start = base + 48 + 4 + 4;
            let n = u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
            let target = if kind == "forward-value" {
                let value_page =
                    u64::from_le_bytes(bytes[start + 4 + n..start + 12 + n].try_into().unwrap())
                        as usize;
                let mut copy = bytes[value_page * 4096..(value_page + 1) * 4096].to_vec();
                let future = bytes.len() as u64 / 4096;
                copy[8..16].copy_from_slice(&future.to_le_bytes());
                bytes.extend_from_slice(&copy);
                reseal_page(&mut bytes, future);
                future
            } else {
                id
            };
            bytes[start + 4 + n..start + 12 + n].copy_from_slice(&target.to_le_bytes());
        }
        reseal_page(&mut bytes, id);
        std::fs::write(t.file(), &bytes).unwrap();
        match PagedMap::open(&t.file(), PagerOptions::default()) {
            Err(error) => assert_eq!(error.kind, StorageErrorKind::Corruption),
            Ok(db) => assert_eq!(
                db.snapshot().get(&key(0)).unwrap_err().kind,
                StorageErrorKind::Corruption,
                "{kind}"
            ),
        }
    }
}

#[test]
fn duplicate_branch_children_are_corruption_instead_of_duplicate_scan_rows() {
    use rusql::storage::wal::{sidecar, StorageErrorKind};
    let t = Temp::new();
    let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    for n in 0..150 {
        db.put(key(n), vec![5], 1, 1).unwrap();
    }
    drop(db);
    let manifest = std::fs::read(sidecar(&t.file(), ".root")).unwrap();
    let root = u64::from_le_bytes(manifest[24..32].try_into().unwrap());
    let mut bytes = std::fs::read(t.file()).unwrap();
    assert_eq!(bytes[root as usize * 4096 + 4], 2);
    let mut at = root as usize * 4096 + 52;
    let mut first = [0; 8];
    for index in 0..2 {
        let arity = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        at += 4;
        for _ in 0..arity {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            at += 4 + len;
        }
        if index == 0 {
            first.copy_from_slice(&bytes[at..at + 8]);
        } else {
            bytes[at..at + 8].copy_from_slice(&first);
        }
        at += 8;
    }
    reseal_page(&mut bytes, root);
    std::fs::write(t.file(), bytes).unwrap();
    match PagedMap::open(&t.file(), PagerOptions::default()) {
        Err(error) => assert_eq!(error.kind, StorageErrorKind::Corruption),
        Ok(db) => assert!(db
            .snapshot()
            .scan(None, None)
            .collect::<Result<Vec<_>, _>>()
            .is_err()),
    }
}

#[cfg(unix)]
#[test]
fn hard_link_page_alias_cannot_bypass_root_ownership() {
    let t = Temp::new();
    let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    db.put(key(1), vec![1], 1, 1).unwrap();
    let alias = t.0.join("alias");
    std::fs::hard_link(t.file(), &alias).unwrap();
    // Copying the root must not let a differently named owner mutate the inode.
    std::fs::copy(
        rusql::storage::wal::sidecar(&t.file(), ".root"),
        rusql::storage::wal::sidecar(&alias, ".root"),
    )
    .unwrap();
    assert!(PagedMap::open(&alias, PagerOptions::default()).is_err());
}

#[test]
fn overflow_pages_cannot_claim_a_future_generation_or_lsn() {
    use rusql::storage::wal::{sidecar, StorageErrorKind};
    let t = Temp::new();
    let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    db.put(key(0), vec![5; 5000], 1, 1).unwrap();
    drop(db);
    let manifest = std::fs::read(sidecar(&t.file(), ".root")).unwrap();
    let root = u64::from_le_bytes(manifest[24..32].try_into().unwrap());
    let mut bytes = std::fs::read(t.file()).unwrap();
    let at = root as usize * 4096 + 56;
    let n = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let value = u64::from_le_bytes(bytes[at + 4 + n..at + 12 + n].try_into().unwrap());
    let start = value as usize * 4096;
    bytes[start + 16..start + 24].copy_from_slice(&u64::MAX.to_le_bytes());
    reseal_page(&mut bytes, value);
    std::fs::write(t.file(), bytes).unwrap();
    let db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    assert_eq!(
        db.snapshot().get(&key(0)).unwrap_err().kind,
        StorageErrorKind::Corruption
    );
}

#[test]
fn page_header_layout_identity_generation_and_frontier_fail_closed() {
    let t = Temp::new();
    let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
    db.put(key(1), vec![7; 32], 1, 1).unwrap();
    drop(db);
    let manifest_path = sidecar(&t.file(), ".root");
    let manifest = std::fs::read(&manifest_path).unwrap();
    let root = u64::from_le_bytes(manifest[24..32].try_into().unwrap()) as usize;
    let original = std::fs::read(t.file()).unwrap();

    let mut bytes = original.clone();
    bytes[36] ^= 1;
    std::fs::write(t.file(), &bytes).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);

    for (offset, value) in [(5usize, 1u8), (32, 1), (44, 1), (4, 0), (4, 4)] {
        let mut bytes = original.clone();
        bytes[root * 4096 + offset] = value;
        reseal_page(&mut bytes, root as u64);
        std::fs::write(t.file(), &bytes).unwrap();
        assert_eq!(
            open_error(&t),
            StorageErrorKind::Corruption,
            "offset {offset} value {value}"
        );
    }

    let mut bytes = original.clone();
    bytes[root * 4096 + 8] ^= 1;
    reseal_page(&mut bytes, root as u64);
    std::fs::write(t.file(), &bytes).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);

    let mut bytes = original.clone();
    bytes[root * 4096 + 16..root * 4096 + 24].copy_from_slice(&u64::MAX.to_le_bytes());
    reseal_page(&mut bytes, root as u64);
    std::fs::write(t.file(), &bytes).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);

    let mut bytes = original.clone();
    bytes[root * 4096 + 24..root * 4096 + 32].copy_from_slice(&u64::MAX.to_le_bytes());
    reseal_page(&mut bytes, root as u64);
    std::fs::write(t.file(), &bytes).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);

    let mut bytes = original.clone();
    bytes[root * 4096 + 40] ^= 1;
    std::fs::write(t.file(), &bytes).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);

    for changed in [
        manifest[..51].to_vec(),
        {
            let mut copy = manifest.clone();
            copy.push(0);
            copy
        },
        {
            let mut copy = manifest.clone();
            copy[8] ^= 1;
            copy
        },
        {
            let mut copy = manifest.clone();
            copy[48] ^= 1;
            copy
        },
    ] {
        std::fs::write(&manifest_path, changed).unwrap();
        assert_eq!(open_error(&t), StorageErrorKind::Corruption);
    }

    std::fs::write(&manifest_path, &manifest).unwrap();
    std::fs::write(t.file(), &original[..100]).unwrap();
    assert_eq!(open_error(&t), StorageErrorKind::Corruption);
}

#[test]
fn failed_manifest_publication_cleans_temporary_files() {
    use std::sync::Arc;
    for barrier in [ReplaceBarrier::BeforeWrite, ReplaceBarrier::AfterRename] {
        let t = Temp::new();
        let mut db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        db.put(key(1), b"old".to_vec(), 1, 1).unwrap();
        db.set_observer(Some(Arc::new(move |observed| {
            if observed == PagerBarrier::Root(barrier) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "injected manifest failure",
                ))
            } else {
                Ok(())
            }
        })))
        .unwrap();
        assert_eq!(
            db.put(key(1), b"new".to_vec(), 2, 2).unwrap_err().kind,
            StorageErrorKind::OutcomeUnknown
        );
        drop(db);
        for entry in std::fs::read_dir(&t.0).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().ends_with(".next"),
                "left temporary file {name:?}"
            );
        }
        let db = PagedMap::open(&t.file(), PagerOptions::default()).unwrap();
        let value = db.snapshot().get(&key(1)).unwrap().unwrap();
        if barrier == ReplaceBarrier::BeforeWrite {
            assert_eq!(value, b"old");
        } else {
            assert_eq!(value, b"new");
        }
    }
}
