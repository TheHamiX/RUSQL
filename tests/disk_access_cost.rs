//! Count physical pager operations in an isolated test process, never wall time.
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::{Database, Value};

fn visits() -> u64 {
    let (hits, misses) = cache_counters();
    hits + misses
}

#[test]
fn point_and_short_range_probes_do_not_walk_unrelated_indexes() {
    let dir = std::env::temp_dir().join(format!("rusql-probe-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_atomic("CREATE TABLE t(k INT PRIMARY KEY, n INT); CREATE INDEX tn ON t(n); CREATE TABLE later(id INT PRIMARY KEY)").unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..128).map(|i| Ok(vec![Value::Integer(i), Value::Integer(i + 1)])),
    )
    .unwrap();
    db.bulk_insert("later", &[], (0..1024).map(|i| Ok(vec![Value::Integer(i)])))
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    // Repeated snapshots at one generation must reuse the decoded catalog,
    // across connections, without holding a pager lease in the cache.
    let peer = db.connect().unwrap();
    reset_cache_counters();
    let observed = peer.snapshot().unwrap();
    assert_eq!(observed.commit_seq(), snapshot.commit_seq());
    let repeated_reads = visits();
    drop(observed);
    let lookup = || {
        reset_cache_counters();
        let row = snapshot
            .query("SELECT k FROM t WHERE k=1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(row, [Value::Integer(1)]);
        visits()
    };
    let initial = lookup();
    let repeated = lookup();
    assert!(
        repeated <= initial,
        "layout probes should be shared per generation, got {initial} then {repeated}"
    );
    // Starting a writer also checks the layout, so measure the cold lookup
    // before changing metadata. The pinned generation must stay hot.
    db.set_metadata("version", vec![7]).unwrap();
    assert_eq!(snapshot.metadata("version"), None);
    assert_eq!(peer.metadata("version").unwrap(), Some(vec![7]));
    drop(peer);
    assert_eq!(lookup(), repeated);
    let mut costs = Vec::new();
    for (sql, value) in [
        ("SELECT n FROM t WHERE k=1", 2),
        ("SELECT k FROM t WHERE k=1", 1),
        ("SELECT n FROM t WHERE k>=1 AND k<2", 2),
        ("SELECT k FROM t WHERE k>=1 AND k<2", 1),
    ] {
        reset_cache_counters();
        let rows = snapshot
            .query_params(sql, &[])
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, vec![vec![Value::Integer(value)]]);
        costs.push(visits());
    }
    drop(snapshot);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        repeated_reads, 0,
        "a cached snapshot should need no pager reads"
    );
    assert!(
        costs.iter().all(|&cost| cost <= 60),
        "pager visits per probe {costs:?}"
    );
}
