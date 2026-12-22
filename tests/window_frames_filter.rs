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
        "SELECT id FROM s WHERE 0 AND COUNT(*) FILTER (WHERE 1) > 0",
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
        "SELECT id FROM s WHERE COUNT(*) FILTER (WHERE 1) > 0",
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
