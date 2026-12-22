use rusql::storage::pager::{cache_counters, reset_cache_counters, PagedMap, PagerOptions};
use rusql::Value;

#[test]
fn one_leaf_lookup_visits_each_page_once_and_respects_cursor_bounds() {
    let dir = std::env::temp_dir().join(format!("rusql-page-visits-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut map = PagedMap::open(&dir.join("db"), PagerOptions::default()).unwrap();
    for i in 0..5 {
        map.put(vec![Value::Integer(i)], vec![i as u8], 1, 1)
            .unwrap();
    }
    let snap = map.snapshot();
    reset_cache_counters();
    assert_eq!(snap.get(&[Value::Integer(3)]).unwrap(), Some(vec![3]));
    let (hits, misses) = cache_counters();
    let mut rows = snap.scan(Some(vec![Value::Integer(2)]), Some(vec![Value::Integer(3)]));
    assert_eq!(rows.next().unwrap().unwrap().1, vec![2]);
    assert!(rows.next().is_none());
    assert!(rows.next().is_none());
    drop((rows, snap, map));
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(hits + misses, 2, "one leaf and one value page");
}
