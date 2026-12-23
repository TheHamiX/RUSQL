//! Leaf scans and random lookups must not evict hot routing pages on every miss.
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::{Database, Value};

#[test]
fn random_reads_keep_the_small_routing_tree_hot() {
    let dir = std::env::temp_dir().join(format!("rusql-random-cache-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut options = Database::default_options();
    options.pager_options.cache_pages = 8;
    let mut db = Database::open_with_options(dir.join("db"), options).unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB)")
        .unwrap();
    let payload = |i: i64| Value::Blob(vec![i as u8; 240]);
    db.bulk_insert(
        "t",
        &[],
        (1..=8000).map(|i| Ok(vec![Value::Integer(i), payload(i)])),
    )
    .unwrap();
    let query = db.prepare("SELECT body FROM t WHERE id=?").unwrap();
    let mut seed = 7117u64;
    let mut probe = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let id = 1 + ((seed >> 32) % 8000) as i64;
        let row = db
            .query_prepared(&query, &[Value::Integer(id)])
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(row, [payload(id)]);
    };
    for _ in 0..150 {
        probe();
    }
    reset_cache_counters();
    for _ in 0..700 {
        probe();
    }
    let (hits, misses) = cache_counters();
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        misses <= 1430,
        "expected about two leaf misses per lookup, hits={hits} misses={misses}"
    );
}
