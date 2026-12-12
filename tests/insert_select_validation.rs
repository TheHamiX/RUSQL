use rusql::MemoryDatabase as Database;

#[test]
fn insert_select_validates_target_and_source_width_before_source_evaluation() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT)").unwrap();
    for (sql, expected) in [
        ("INSERT INTO missing SELECT 1/0", "no such table"),
        ("INSERT INTO t(missing) SELECT 1/0", "no such column"),
        ("INSERT INTO t(n,n) SELECT 1/0, 2", "duplicate"),
        ("INSERT INTO t SELECT 1/0, 2", "width"),
        (
            "WITH x AS (SELECT 1 AS n) INSERT INTO t SELECT 1/0, n FROM x",
            "width",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.message.contains(expected), "{sql}: {error}");
    }
    assert_eq!(db.export_csv("t").unwrap(), "n\r\n");
    db.execute_sql("WITH x AS (SELECT 7 AS n) INSERT INTO t SELECT n FROM x")
        .unwrap();
    assert_eq!(db.export_csv("t").unwrap(), "n\r\n7\r\n");
}
