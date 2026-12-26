#![cfg(unix)]

#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{cases, diagnostic, seed, Rng, TempDir, PAGE_DECODER_SEED, WAL_DECODER_SEED};
use rusql::storage::pager::{PagedMap, PagerOptions};
use rusql::storage::wal::{sidecar, DurableLog};
use rusql::Value;
use std::collections::BTreeMap;

#[test]
fn wal_decoder_fuzz_target() {
    let target = "wal_decoder";
    let seed = seed(WAL_DECODER_SEED);
    let mut rng = Rng::new(seed);
    let count = cases(12);
    let temp = TempDir::new("wal-decoder");
    let base = temp.path("base.wal");
    let expected = [
        b"one".to_vec(),
        b"two-longer-payload".to_vec(),
        b"three".to_vec(),
    ];
    {
        let (mut log, _) = DurableLog::open(&base, 4096).unwrap();
        for (index, payload) in expected.iter().enumerate() {
            log.append(index as u64 + 1, payload).unwrap();
        }
    }
    let bytes = std::fs::read(&base).unwrap();
    {
        let (_, recovery) = DurableLog::open(&base, 4096).unwrap();
        assert_eq!(recovery.commits.len(), expected.len());
        for (index, commit) in recovery.commits.iter().enumerate() {
            assert_eq!(commit.commit_seq, index as u64 + 1);
            assert_eq!(commit.payload, expected[index]);
        }
    }
    for case in 0..count {
        let (mutated, mutation) = match rng.below(5) {
            0 => {
                let cut = rng.below(bytes.len());
                let mut mutated = bytes.clone();
                mutated.truncate(cut);
                (mutated, format!("truncate to {cut}"))
            }
            1 => {
                let mut mutated = bytes.clone();
                let offset = rng.below(mutated.len());
                let bit = rng.below(8);
                mutated[offset] ^= 1 << bit;
                (mutated, format!("flip byte {offset} bit {bit}"))
            }
            2 => {
                let mut mutated = bytes.clone();
                let extra = 1 + rng.below(24);
                let start = mutated.len();
                for _ in 0..extra {
                    mutated.push(rng.byte());
                }
                (mutated, format!("append {extra} random bytes at {start}"))
            }
            3 => {
                let mut mutated = bytes.clone();
                let flips = 1 + rng.below(3);
                let mut offsets = Vec::with_capacity(flips);
                for _ in 0..flips {
                    let offset = rng.below(mutated.len());
                    let bit = rng.below(8);
                    mutated[offset] ^= 1 << bit;
                    offsets.push((offset, bit));
                }
                (mutated, format!("flip bits {offsets:?}"))
            }
            _ => {
                let start = rng.below(bytes.len());
                let length = 1 + rng.below(bytes.len() - start);
                let mut mutated = bytes.clone();
                mutated[start..start + length].fill(0);
                (
                    mutated,
                    format!("zero torn sector {start}..{}", start + length),
                )
            }
        };
        let diag = diagnostic(seed, target, case, &format!("mutation={mutation}"));
        let path = temp.path(&format!("mut-{case}.wal"));
        std::fs::write(&path, &mutated).unwrap();
        match DurableLog::open(&path, 4096) {
            Ok((log, recovery)) => {
                assert!(recovery.checkpoint.is_none(), "{diag}");
                assert!(recovery.commits.len() <= expected.len(), "{diag}");
                for (index, commit) in recovery.commits.iter().enumerate() {
                    assert_eq!(commit.commit_seq, index as u64 + 1, "{diag}");
                    assert_eq!(commit.payload, expected[index], "{diag}");
                }
                drop(log);
                let (_, again) = DurableLog::open(&path, 4096).unwrap();
                assert_eq!(again.commits.len(), recovery.commits.len(), "{diag}");
                for (first, second) in again.commits.iter().zip(&recovery.commits) {
                    assert_eq!(first.commit_seq, second.commit_seq, "{diag}");
                    assert_eq!(first.payload, second.payload, "{diag}");
                }
            }
            Err(error) => {
                assert!(!error.message.is_empty(), "empty WAL error; {diag}");
            }
        }
    }
}

#[test]
fn page_decoder_fuzz_target() {
    let target = "page_decoder";
    let seed = seed(PAGE_DECODER_SEED);
    let mut rng = Rng::new(seed);
    let options = PagerOptions {
        cache_pages: 2,
        max_value_bytes: 2048,
    };
    let temp = TempDir::new("page-decoder");
    let base = temp.path("base");
    let keys: Vec<Vec<Value>> = (0..6).map(|value| vec![Value::Integer(value)]).collect();
    let expected;
    {
        let mut map = PagedMap::open(&base, options).unwrap();
        let mut model: BTreeMap<Vec<Value>, Vec<u8>> = BTreeMap::new();
        let ops = cases(48);
        for case in 0..ops {
            let key = keys[rng.below(keys.len())].clone();
            let diag = diagnostic(seed, target, case, &format!("valid op key={key:?}"));
            if model.contains_key(&key) && rng.below(3) == 0 {
                map.remove(key.clone(), case as u64 + 1, case as u64 + 1)
                    .unwrap_or_else(|error| panic!("{diag}: {error}"));
                model.remove(&key);
            } else {
                let length = if rng.below(12) == 0 {
                    128 + rng.below(1000)
                } else {
                    rng.below(64)
                };
                let value: Vec<u8> = (0..length).map(|_| rng.byte()).collect();
                map.put(key.clone(), value.clone(), case as u64 + 1, case as u64 + 1)
                    .unwrap_or_else(|error| panic!("{diag}: {error}"));
                model.insert(key, value);
            }
            if case % 6 == 0 {
                let snapshot = map.snapshot();
                let check = keys[rng.below(keys.len())].clone();
                assert_eq!(
                    snapshot.get(&check).unwrap(),
                    model.get(&check).cloned(),
                    "{diag}"
                );
            }
        }
        expected = model
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        let actual = map
            .snapshot()
            .scan(None, None)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(actual, expected, "page model mismatch");
    }
    {
        let reopened = PagedMap::open(&base, options).unwrap();
        assert_eq!(
            reopened
                .snapshot()
                .scan(None, None)
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            expected
        );
    }
    let page_bytes = std::fs::read(&base).unwrap();
    let root_path = sidecar(&base, ".root");
    let root_bytes = std::fs::read(&root_path).unwrap();
    for case in 0..cases(14) {
        let mut pages = page_bytes.clone();
        let mut root = root_bytes.clone();
        let mutation = match rng.below(6) {
            0 => {
                let cut = rng.below(pages.len());
                pages.truncate(cut);
                format!("truncate pages to {cut}")
            }
            1 => {
                let cut = rng.below(root.len());
                root.truncate(cut);
                format!("truncate root to {cut}")
            }
            2 => {
                let flips = 1 + rng.below(3);
                let mut offsets = Vec::with_capacity(flips);
                for _ in 0..flips {
                    let offset = rng.below(pages.len());
                    let bit = rng.below(8);
                    pages[offset] ^= 1 << bit;
                    offsets.push((offset, bit));
                }
                format!("flip page bits {offsets:?}")
            }
            3 => {
                let offset = rng.below(root.len());
                let bit = rng.below(8);
                root[offset] ^= 1 << bit;
                format!("flip root byte {offset} bit {bit}")
            }
            4 => {
                let start = rng.below(pages.len());
                let length = 1 + rng.below((pages.len() - start).min(16));
                pages[start..start + length].fill(0);
                format!("zero pages {start}..{}", start + length)
            }
            _ => {
                let extra = 1 + rng.below(64);
                let start = pages.len();
                for _ in 0..extra {
                    pages.push(rng.byte());
                }
                format!("append {extra} page bytes at {start}")
            }
        };
        let diag = diagnostic(seed, target, case, &format!("mutation={mutation}"));
        let path = temp.path(&format!("mut-{case}"));
        std::fs::write(&path, &pages).unwrap();
        std::fs::write(sidecar(&path, ".root"), &root).unwrap();
        match PagedMap::open(&path, options) {
            Ok(map) => {
                let snapshot = map.snapshot();
                let rows = snapshot.scan(None, None).collect::<Result<Vec<_>, _>>();
                match rows {
                    Ok(rows) => {
                        for pair in rows.windows(2) {
                            assert!(pair[0].0 < pair[1].0, "unsorted page rows; {diag}");
                        }
                    }
                    Err(error) => {
                        assert!(!error.message.is_empty(), "empty page scan error; {diag}")
                    }
                }
            }
            Err(error) => assert!(!error.message.is_empty(), "empty page open error; {diag}"),
        }
    }
}
