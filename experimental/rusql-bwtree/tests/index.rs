use rusql_bwtree::{BwTree, Config};
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

fn config() -> Config {
    Config {
        leaf_capacity: 8,
        max_pages: 2048,
        max_retired_directory_bytes: 64 * 1024 * 1024,
        max_delta_chain: 4,
        max_delta_bytes: 256,
    }
}

#[test]
fn split_delete_snapshot_and_bounds_match_reference() {
    let tree = BwTree::new(config()).unwrap();
    let mut reference = BTreeMap::new();
    let mut seed = 17u64;
    for i in 0..10_000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let key = ((seed >> 32) % 257) as i32;
        if seed & 3 == 0 {
            assert_eq!(tree.remove(&key).unwrap(), reference.remove(&key));
        } else {
            assert_eq!(tree.insert(key, i).unwrap(), reference.insert(key, i));
        }
        if i % 113 == 0 {
            let snap = tree.snapshot();
            assert_eq!(
                snap.range(40..=190),
                reference
                    .range(40..=190)
                    .map(|(k, v)| (*k, *v))
                    .collect::<Vec<_>>()
            );
            assert_eq!(snap.len(), reference.len());
            assert!(tree.stats().max_delta_chain <= config().max_delta_chain);
        }
    }
    assert!(tree.stats().pages > 1);
    let snapshot = tree.snapshot();
    let saved = snapshot.range(..);
    for key in reference.keys() {
        tree.remove(key).unwrap();
    }
    assert!(tree.snapshot().is_empty());
    assert_eq!(snapshot.range(..), saved);
}

#[test]
fn concurrent_cas_splits_do_not_lose_updates() {
    let tree = Arc::new(BwTree::new(config()).unwrap());
    let barrier = Arc::new(Barrier::new(5));
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let tree = tree.clone();
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                for i in 0..1000 {
                    tree.insert(worker * 1000 + i, i).unwrap();
                }
            });
        }
        barrier.wait();
        for _ in 0..100 {
            let rows = tree.snapshot().range(..);
            assert!(rows.windows(2).all(|w| w[0].0 < w[1].0));
            assert!(rows.iter().all(|(k, v)| k % 1000 == *v));
        }
    });
    assert_eq!(tree.snapshot().len(), 4000);
    for key in 0..4000 {
        assert_eq!(tree.get(&key), Some(key % 1000));
    }
}

#[test]
fn invalid_config_is_rejected() {
    assert!(BwTree::<i32, i32>::new(Config {
        leaf_capacity: 1,
        ..config()
    })
    .is_err());
    assert!(BwTree::<i32, i32>::new(Config {
        max_delta_chain: 0,
        ..config()
    })
    .is_err());
}

#[test]
fn mapping_and_retirement_backpressure_leave_map_unchanged() {
    let tree = BwTree::new(Config {
        leaf_capacity: 2,
        max_pages: 1,
        ..Config::default()
    })
    .unwrap();
    tree.insert(1, 1).unwrap();
    tree.insert(2, 2).unwrap();
    assert_eq!(tree.insert(3, 3), Err(rusql_bwtree::Error::Backpressure));
    assert_eq!(tree.snapshot().range(..), vec![(1, 1), (2, 2)]);
    tree.remove(&1).unwrap();
    tree.insert(3, 3).unwrap();
    assert_eq!(tree.snapshot().range(..), vec![(2, 2), (3, 3)]);
}

#[test]
fn exact_half_open_partitions_cover_split_boundaries_once() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let tree = BwTree::new(Config {
        leaf_capacity: 2,
        max_delta_chain: 2,
        ..config()
    })
    .unwrap();
    for key in -64..=64 {
        tree.insert(key, key * 3).unwrap();
    }
    let snapshot = tree.snapshot();
    let mut partitions = Vec::new();
    for lo in (-64..64).step_by(8) {
        partitions.extend(snapshot.range(lo..lo + 8));
    }
    partitions.extend(snapshot.range(64..));
    assert_eq!(partitions, snapshot.range(..));
    for boundary in -64..=64 {
        assert_eq!(
            snapshot.range((Included(boundary), Included(boundary))),
            vec![(boundary, boundary * 3)]
        );
        assert!(snapshot
            .range((Included(boundary), Excluded(boundary)))
            .is_empty());
        assert!(snapshot
            .range((Excluded(boundary), Unbounded))
            .iter()
            .all(|(key, _)| *key > boundary));
    }
    // Empty split leaves retain lower separators; reinsertion must still route.
    for key in -64..=64 {
        tree.remove(&key).unwrap();
    }
    for key in (-64..=64).rev() {
        tree.insert(key, key + 1).unwrap();
    }
    assert_eq!(
        tree.snapshot().range(..),
        (-64..=64).map(|key| (key, key + 1)).collect::<Vec<_>>()
    );
    drop(tree);
    assert_eq!(
        snapshot.range(..),
        (-64..=64).map(|key| (key, key * 3)).collect::<Vec<_>>()
    );
}

#[test]
fn pinned_epoch_enforces_retired_directory_cap_without_partial_publication() {
    let cap = 2048;
    let tree = BwTree::new(Config {
        max_retired_directory_bytes: cap,
        leaf_capacity: 128,
        ..config()
    })
    .unwrap();
    // Holding the collector pinned prevents every directory retired below from
    // becoming collectible; this makes backpressure independent of wall time.
    let pinned = crossbeam_epoch::pin();
    let mut successful = 0;
    for key in 0..100 {
        let before = tree.snapshot();
        match tree.insert(key, key) {
            Ok(None) => successful += 1,
            Err(rusql_bwtree::Error::Backpressure) => {
                assert_eq!(tree.snapshot().generation(), before.generation());
                assert_eq!(tree.snapshot().range(..), before.range(..));
                break;
            }
            result => panic!("unexpected mutation result: {result:?}"),
        }
        assert!(tree.stats().retired_directory_bytes <= cap);
    }
    assert!(successful > 0 && successful < 100);
    assert_eq!(tree.snapshot().len(), successful);
    assert!(tree.stats().retired_directory_bytes <= cap);
    drop(pinned);
    // Reclamation is asynchronous and unrelated tests may hold global collector
    // pins. Recovery timing is not a guarantee of this index's API.
    tree.collect_garbage();
    assert!(tree.stats().retired_directory_bytes <= cap);
}
