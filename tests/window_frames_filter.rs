use rusql::v2::disk::Database;
use rusql::{MemoryDatabase, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusql-window-filter-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn disk_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .map(|row| row.unwrap())
        .collect()
}

fn mem_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    rows
}

fn i(value: i64) -> Value {
    Value::Integer(value)
}

fn seed() -> &'static str {
    "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
     INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20),\
                        (4,'b',5),(5,'b',NULL),(6,'b',5);"
}

#[test]
fn groups_frames_and_exclude_match_between_memory_and_disk() {
    let dir = temp_dir("groups");
    let mut disk = Database::open(dir.join("app.db")).unwrap();
    disk.execute_sql(seed()).unwrap();
    let mut memory = MemoryDatabase::new();
    memory.execute_sql(seed()).unwrap();

    for sql in [
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN CURRENT ROW AND CURRENT ROW) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING) AS v FROM s ORDER BY id",
        "SELECT id, COUNT(*) OVER (GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE NO OTHERS) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES) AS v FROM s ORDER BY id",
        "SELECT id, ROW_NUMBER() OVER (ORDER BY id GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) AS v FROM s ORDER BY id",
    ] {
        assert_eq!(disk_rows(&disk, sql), mem_rows(&mut memory, sql), "{sql}");
    }

    assert_eq!(
        disk_rows(
            &disk,
            "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN CURRENT ROW AND CURRENT ROW) AS v FROM s ORDER BY id"
        ),
        vec![
            vec![i(1), i(10)],
            vec![i(2), i(40)],
            vec![i(3), i(40)],
            vec![i(4), i(10)],
            vec![i(5), Value::Null],
            vec![i(6), i(10)],
        ]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) AS v FROM s ORDER BY id"
        ),
        vec![
            vec![i(1), i(10)],
            vec![i(2), i(50)],
            vec![i(3), i(50)],
            vec![i(4), i(10)],
            vec![i(5), Value::Null],
            vec![i(6), i(10)],
        ]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING) AS v FROM s ORDER BY id"
        ),
        vec![
            vec![i(1), i(50)],
            vec![i(2), i(40)],
            vec![i(3), i(40)],
            vec![i(4), i(10)],
            vec![i(5), i(10)],
            vec![i(6), i(10)],
        ]
    );

    let frame = "SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING";
    for (suffix, expected) in [
        (
            " EXCLUDE NO OTHERS) AS v",
            vec![
                vec![i(1), i(50)],
                vec![i(2), i(50)],
                vec![i(3), i(50)],
                vec![i(4), i(10)],
                vec![i(5), i(10)],
                vec![i(6), i(10)],
            ],
        ),
        (
            " EXCLUDE CURRENT ROW) AS v",
            vec![
                vec![i(1), i(40)],
                vec![i(2), i(30)],
                vec![i(3), i(30)],
                vec![i(4), i(5)],
                vec![i(5), i(10)],
                vec![i(6), i(5)],
            ],
        ),
        (
            " EXCLUDE GROUP) AS v",
            vec![
                vec![i(1), i(40)],
                vec![i(2), i(10)],
                vec![i(3), i(10)],
                vec![i(4), Value::Null],
                vec![i(5), i(10)],
                vec![i(6), Value::Null],
            ],
        ),
        (
            " EXCLUDE TIES) AS v",
            vec![
                vec![i(1), i(50)],
                vec![i(2), i(30)],
                vec![i(3), i(30)],
                vec![i(4), i(5)],
                vec![i(5), i(10)],
                vec![i(6), i(5)],
            ],
        ),
    ] {
        let sql = format!("SELECT id, {frame}{suffix} FROM s ORDER BY id");
        assert_eq!(disk_rows(&disk, &sql), expected, "{sql}");
        assert_eq!(mem_rows(&mut memory, &sql), expected, "{sql}");
    }

    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn filter_on_aggregates_and_windows_matches_between_engines() {
    let dir = temp_dir("filter");
    let mut disk = Database::open(dir.join("app.db")).unwrap();
    disk.execute_sql(seed()).unwrap();
    let mut memory = MemoryDatabase::new();
    memory.execute_sql(seed()).unwrap();

    for sql in [
        "SELECT id, COUNT(*) FILTER (WHERE score = 20) OVER (PARTITION BY team) AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) FILTER (WHERE score > 10) OVER (PARTITION BY team) AS v FROM s ORDER BY id",
        "SELECT id, COUNT(*) FILTER (WHERE NULL) OVER () AS v FROM s ORDER BY id",
        "SELECT id, SUM(score) FILTER (WHERE 0) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS v FROM s ORDER BY id",
        "SELECT team, COUNT(*), COUNT(*) FILTER (WHERE score >= 10) AS hi, SUM(score) FILTER (WHERE score IS NOT NULL) AS total, AVG(score) FILTER (WHERE score = 20) AS twenty FROM s GROUP BY team ORDER BY team",
        "SELECT COUNT(*) FILTER (WHERE 0), SUM(score) FILTER (WHERE 0), COUNT(*) FILTER (WHERE NULL) FROM s",
        "SELECT COUNT(*) FILTER (WHERE 1) FROM s WHERE 0",
        "SELECT SUM(score) FILTER (WHERE 1) FROM s WHERE 0",
    ] {
        assert_eq!(disk_rows(&disk, sql), mem_rows(&mut memory, sql), "{sql}");
    }

    assert_eq!(
        disk_rows(
            &disk,
            "SELECT id, COUNT(*) FILTER (WHERE score = 20) OVER (PARTITION BY team) AS v FROM s ORDER BY id"
        ),
        vec![
            vec![i(1), i(2)],
            vec![i(2), i(2)],
            vec![i(3), i(2)],
            vec![i(4), i(0)],
            vec![i(5), i(0)],
            vec![i(6), i(0)],
        ]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT id, SUM(score) FILTER (WHERE score > 10) OVER (PARTITION BY team) AS v FROM s ORDER BY id"
        ),
        vec![
            vec![i(1), i(40)],
            vec![i(2), i(40)],
            vec![i(3), i(40)],
            vec![i(4), Value::Null],
            vec![i(5), Value::Null],
            vec![i(6), Value::Null],
        ]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT team, COUNT(*), COUNT(*) FILTER (WHERE score >= 10) AS hi, SUM(score) FILTER (WHERE score IS NOT NULL) AS total, AVG(score) FILTER (WHERE score = 20) AS twenty FROM s GROUP BY team ORDER BY team"
        ),
        vec![
            vec![Value::Text("a".into()), i(3), i(3), i(50), Value::Real(20.0)],
            vec![Value::Text("b".into()), i(3), i(0), i(10), Value::Null],
        ]
    );
    for sql in [
        "SELECT ABS(score) FILTER (WHERE 1) FROM s",
        "SELECT MIN(score, 1) FILTER (WHERE 1) FROM s",
        "SELECT ROW_NUMBER() FILTER (WHERE 1) OVER () FROM s",
        "SELECT SUM(score) FILTER (WHERE ROW_NUMBER() OVER () = 1) OVER () FROM s",
        "SELECT id FROM s WHERE 0 AND COUNT(*) FILTER (WHERE 1) > 0",
    ] {
        assert!(disk.query(sql).is_err(), "{sql}");
        assert!(memory.execute_sql(sql).is_err(), "{sql}");
    }

    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn groups_and_exclude_parser_rejections_are_explicit() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(seed()).unwrap();
    for (sql, needle) in [
        (
            "SELECT SUM(score) OVER (ORDER BY id GROUPS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM s",
            "frame start must not come after frame end",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING EXCLUDE) FROM s",
            "EXCLUDE",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING EXCLUDE OTHERS) FROM s",
            "EXCLUDE",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id EXCLUDE TIES) FROM s",
            "expected",
        ),
        (
            "SELECT SUM(score) FILTER (WHERE 1) FILTER (WHERE 2) FROM s",
            "",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err().to_string();
        assert!(error.contains(needle), "{sql}: {error}");
    }
}

fn check_windows(tag: &str, sql: &str, expected: Vec<Vec<Value>>) {
    let dir = temp_dir(tag);
    let setup="CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT COLLATE NOCASE, k INTEGER, v INTEGER); INSERT INTO t VALUES(1,'A',1,3),(2,'a',1,NULL),(3,'A',2,4),(4,'a',3,6),(5,'a',3,8),(6,'A',7,0),(7,'B',2,55)";
    let mut memory = MemoryDatabase::new();
    memory.execute_sql(setup).unwrap();
    assert_eq!(mem_rows(&mut memory, sql), expected, "memory: {sql}");
    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(setup).unwrap();
    let QueryResult::Select { rows, .. } = v2.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!()
    };
    assert_eq!(rows, expected, "v2: {sql}");
    let mut disk = Database::open(dir.join("t")).unwrap();
    disk.execute_atomic(setup).unwrap();
    assert_eq!(disk_rows(&disk, sql), expected, "disk: {sql}");
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn distribution_and_balanced_buckets_respect_peers_collations_and_singletons() {
    let sql="SELECT percent_rank() OVER (PARTITION BY g ORDER BY k), cume_dist() OVER (PARTITION BY g ORDER BY k), ntile(4) OVER (PARTITION BY g ORDER BY id), ntile(99) OVER (PARTITION BY g ORDER BY id) FROM t ORDER BY id";
    let expected = [
        (0., 2. / 6., 1, 1),
        (0., 2. / 6., 1, 2),
        (2. / 5., 3. / 6., 2, 3),
        (3. / 5., 5. / 6., 2, 4),
        (3. / 5., 5. / 6., 3, 5),
        (1., 1., 4, 6),
        (0., 1., 1, 1),
    ]
    .into_iter()
    .map(|(r, c, a, b)| vec![Value::Real(r), Value::Real(c), i(a), i(b)])
    .collect();
    check_windows("distribution", sql, expected);
}
#[test]
fn offset_functions_look_outside_frames_and_distinguish_null_from_missing() {
    let sql="SELECT lag(v,1,99) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN CURRENT ROW AND CURRENT ROW), lead(v,2,id+100) OVER (PARTITION BY g ORDER BY id), lag(v,0) OVER (ORDER BY id), lead(v,-1) OVER (PARTITION BY g ORDER BY id) FROM t ORDER BY id";
    let n = Value::Null;
    check_windows(
        "offset",
        sql,
        vec![
            vec![i(99), i(4), i(3), n.clone()],
            vec![i(3), i(6), n.clone(), i(3)],
            vec![n.clone(), i(8), i(4), n.clone()],
            vec![i(4), i(0), i(6), i(4)],
            vec![i(6), i(105), i(8), i(6)],
            vec![i(8), i(106), i(0), i(8)],
            vec![i(99), i(107), i(55), n],
        ],
    );
}
#[test]
fn value_functions_use_the_effective_frame_including_exclusions() {
    let sql="SELECT first_value(id) OVER (PARTITION BY g ORDER BY k GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE GROUP), last_value(id) OVER (PARTITION BY g ORDER BY k), nth_value(id,2) OVER (PARTITION BY g ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES), last_value(id) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM t ORDER BY id";
    let n = Value::Null;
    check_windows(
        "values",
        sql,
        vec![
            vec![n.clone(), i(2), n.clone(), i(3)],
            vec![n.clone(), i(2), n.clone(), i(4)],
            vec![i(1), i(3), i(2), i(5)],
            vec![i(3), i(5), i(2), i(6)],
            vec![i(3), i(5), i(2), i(6)],
            vec![i(4), i(6), i(2), n.clone()],
            vec![n.clone(), i(7), n.clone(), n],
        ],
    );
}
#[test]
fn invalid_windows_fail_at_binding_or_execution_and_parameters_are_reusable() {
    let dir = temp_dir("params");
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_sql(seed()).unwrap();
    for expr in [
        "ntile(0)",
        "ntile(NULL)",
        "nth_value(id,-1)",
        "nth_value(id,1.5)",
        "nth_value(id,NULL)",
        "first_value(*)",
        "lead()",
        "lag(id,1,0,1)",
        "last_value(id,0)",
        "cume_dist(1)",
        "percent_rank() FILTER (WHERE id=2)",
    ] {
        let sql = format!("SELECT {expr} OVER (ORDER BY id) FROM s");
        assert!(db.query(&sql).is_err(), "{sql}");
    }
    assert!(db.query("SELECT lead() OVER () FROM s WHERE id<0").is_err());
    assert!(disk_rows(&db, "SELECT ntile(0) OVER () FROM s WHERE id<0").is_empty());
    let stmt = db
        .prepare("SELECT lead(id,?,99) OVER (ORDER BY id) FROM s ORDER BY id")
        .unwrap();
    for (offset, expected) in [
        (i(0), 1),
        (i(2), 3),
        (Value::Real(1.5), 99),
        (Value::Null, 99),
        (i(i64::MAX), 99),
        (i(i64::MIN), 99),
    ] {
        let mut cursor = db.query_prepared(&stmt, &[offset]).unwrap();
        assert_eq!(cursor.next().unwrap().unwrap(), vec![i(expected)]);
    }
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn disk_window_spills_preserve_original_ordinals_peer_groups_and_frame_values() {
    let dir = temp_dir("spill");
    let mut disk = Database::open(dir.join("db")).unwrap();
    let mut memory = MemoryDatabase::new();
    let rows = (0..1093)
        .map(|i| {
            let group = ["a", "A", "b", "b "][i % 4];
            let k = if i % 17 == 0 {
                "NULL".to_owned()
            } else {
                ((i * 73) % 19).to_string()
            };
            format!("({i},'{group}',{k},{})", i % 7)
        })
        .collect::<Vec<_>>()
        .join(",");
    let setup = format!(
        "CREATE TABLE w(i INT,g TEXT COLLATE NOCASE,k INT,v INT);INSERT INTO w VALUES {rows}"
    );
    memory.execute_sql(&setup).unwrap();
    disk.execute_atomic(&setup).unwrap();
    disk.set_spill_config(rusql::v2::spill::Config {
        run_bytes: 16 * 1024,
        max_row_bytes: 4096,
        merge_fan_in: 3,
    });
    let common =
        "(PARTITION BY g ORDER BY k DESC GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES)";
    let many = [
        "row_number()",
        "rank()",
        "dense_rank()",
        "percent_rank()",
        "cume_dist()",
        "ntile(9)",
        "lag(k,i%3,-5)",
        "lead(i,-2,i+1)",
        "nth_value(i,1+v)",
        "first_value(i)",
        "last_value(i)",
        "count(*) FILTER (WHERE v>3)",
    ]
    .into_iter()
    .map(|call| format!("{call} OVER {common}"))
    .collect::<Vec<_>>()
    .join(",");
    for sql in [
        format!("SELECT i,{many} FROM w"),
        "SELECT i,lead(i,(i*311)%1200,-1) OVER(ORDER BY i DESC),first_value(k) OVER(ORDER BY i GROUPS BETWEEN 2 PRECEDING AND CURRENT ROW EXCLUDE CURRENT ROW),lag(i,2) OVER(ORDER BY i) FROM w ORDER BY i DESC".into(),
        "SELECT i,nth_value(i,3) OVER(ORDER BY k DESC RANGE BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP), sum(v) FILTER (WHERE k>0) OVER(ORDER BY k) FROM w".into(),
        "SELECT i,group_concat(k) OVER(PARTITION BY g COLLATE RTRIM ORDER BY i ROWS 3 PRECEDING),json_group_object(i,v) OVER(ORDER BY i ROWS 1 PRECEDING) FROM w ORDER BY row_number() OVER(ORDER BY k,i)".into(),
        "SELECT row_number() OVER(),lag(k) OVER() FROM w WHERE 0".into(),
    ] {
        let expected=mem_rows(&mut memory,&sql);
        assert_eq!(disk_rows(&disk,&sql),expected,"{sql}");
    }
    for sql in [
        "SELECT nth_value(i,1092-i) OVER(ORDER BY i) FROM w",
        "SELECT ntile(0) OVER(ORDER BY k) FROM w",
    ] {
        assert!(disk.query(sql).is_err(), "{sql}");
    }
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}
