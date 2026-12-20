use rusql::{MemoryDatabase as Database, QueryResult};

#[test]
fn binary_literal_is_not_text_or_null() {
    let mut db = Database::new();
    let out = db
        .execute_sql("SELECT X'00ff', TYPEOF(X''), LENGTH(X'00ff');")
        .unwrap();
    let QueryResult::Select { rows, .. } = &out[0] else {
        panic!("expected SELECT")
    };
    assert_eq!(rows[0][0].to_display(), "X'00FF'");
    assert_eq!(rows[0][1].to_display(), "blob");
    assert_eq!(rows[0][2].to_display(), "2");
}

#[test]
fn sql_boolean_context_rejects_binary() {
    let mut db = Database::new();
    for sql in [
        "SELECT NOT X''",
        "SELECT X'00' AND TRUE",
        "SELECT FALSE OR X''",
        "SELECT 1 WHERE X'01'",
        "SELECT CASE WHEN X'' THEN 1 ELSE 2 END",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert!(db
        .execute_sql("SELECT FALSE AND X'00', TRUE OR X''")
        .is_ok());
}

use rusql::catalog::Catalog;
use rusql::{DataType, Value};
use std::collections::{BTreeSet, HashSet};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT: {other:?}"),
    }
}

#[test]
fn binary_value_encoding_is_exact_and_distinct() {
    let values = [
        Value::Blob(vec![]),
        Value::Blob((0..=255).collect()),
        Value::Blob(vec![0xff, 0, 0x80]),
    ];
    for value in values {
        assert_eq!(Value::decode(&value.encode()).unwrap(), value);
        assert!(value.as_i64().is_none());
        assert!(value.as_f64().is_none());
        assert_eq!(value.to_text(), value.to_display());
    }
    assert_eq!(Value::Blob(vec![0, 255]).encode(), "x00ff");
    assert_eq!(Value::decode("x00Ff").unwrap(), Value::Blob(vec![0, 255]));
    for encoded in ["x0", "xGG", "xé", "x\n", "x  ", "x0z"] {
        assert!(Value::decode(encoded).is_err(), "{encoded:?}");
    }
    let old = [
        (Value::Null, "~"),
        (Value::Boolean(true), "b1"),
        (Value::Integer(-4), "i-4"),
        (Value::Real(1.5), "r3ff8000000000000"),
        (Value::Text("a\t\n\\".into()), "ta\\t\\n\\\\"),
    ];
    for (value, encoded) in old {
        assert_eq!(value.encode(), encoded);
        assert_eq!(Value::decode(encoded).unwrap(), value);
    }
    let values = [
        Value::Null,
        Value::Text("".into()),
        Value::Blob(vec![]),
        Value::Blob(vec![0]),
        Value::Blob(vec![0, 255]),
        Value::Blob(vec![255]),
    ];
    assert!(values.windows(2).all(|w| w[0] < w[1]));
    let doubled: Vec<_> = values.iter().chain(values.iter()).cloned().collect();
    assert_eq!(doubled.iter().cloned().collect::<HashSet<_>>().len(), 6);
    assert_eq!(doubled.into_iter().collect::<BTreeSet<_>>().len(), 6);
}

#[test]
fn malformed_literals_fail_before_any_batch_mutation() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (b BLOB)").unwrap();
    for literal in ["X'0'", "x'gg'", "X'00 00'", "X'é'", "X'00", "X '00'"] {
        assert!(
            db.execute_sql(&format!("INSERT INTO t VALUES(X'01'); SELECT {literal}"))
                .is_err(),
            "{literal}"
        );
        assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    }
    assert_eq!(
        rows(&mut db, "SELECT /* X'bad' */ x'00fF', 'X''00'''")[0],
        vec![Value::Blob(vec![0, 255]), Value::Text("X'00'".into())]
    );
}

#[test]
fn binary_casts_are_explicit_and_utf8_checked() {
    let mut db = Database::new();
    assert_eq!(rows(&mut db, "SELECT CAST('é' AS BLOB), CAST(X'c3a9' AS TEXT), CAST(NULL AS BLOB), CAST(X'' AS TEXT)")[0], vec![Value::Blob(vec![0xc3,0xa9]), Value::Text("é".into()), Value::Null, Value::Text("".into())]);
    db.execute_sql("CREATE TABLE t (b BLOB, t TEXT)").unwrap();
    for sql in [
        "SELECT CAST(X'ff' AS TEXT)",
        "SELECT CAST(X'01' AS INTEGER)",
        "SELECT CAST(X'' AS REAL)",
        "SELECT CAST(X'00' AS BOOLEAN)",
        "SELECT CAST(1 AS BLOB)",
        "INSERT INTO t VALUES('abc', 'x')",
        "INSERT INTO t VALUES(1, 'x')",
        "INSERT INTO t VALUES(TRUE, 'x')",
        "INSERT INTO t VALUES(X'01', X'61')",
        "CREATE TABLE bad (b BLOB DEFAULT 'abc')",
        "CREATE TABLE bad (t TEXT DEFAULT X'61')",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert!(Value::Blob(vec![0x61]).coerce_to(DataType::Text).is_err());
    db.execute_sql("INSERT INTO t VALUES(CAST('é' AS BLOB), CAST(X'61' AS TEXT)); INSERT INTO t VALUES(NULL, NULL)").unwrap();
    assert_eq!(rows(&mut db, "SELECT b FROM t").len(), 2);
}

#[test]
fn byte_slicing_uses_existing_index_rules() {
    let mut db = Database::new();
    let expressions = [
        "SUBSTR(X'00ff80', 1, 2)",
        "SUBSTRING(X'00ff80', -1)",
        "SUBSTR(X'00ff80', -99, 1)",
        "SUBSTR(X'00ff80', 0, 1)",
        "SUBSTR(X'00ff80', 99)",
        "SUBSTR(X'00ff80', 2, -1)",
        "SUBSTR(X'', 1)",
        "SUBSTR(X'00', 1, 9223372036854775807)",
    ];
    let expected = [
        vec![0, 255],
        vec![128],
        vec![0],
        vec![0],
        vec![],
        vec![],
        vec![],
        vec![0],
    ];
    for (expr, expected) in expressions.iter().zip(expected) {
        assert_eq!(
            rows(&mut db, &format!("SELECT {expr}"))[0][0],
            Value::Blob(expected),
            "{expr}"
        );
    }
    assert_eq!(
        rows(
            &mut db,
            "SELECT LENGTH(X''), LENGTH(X'ff0080'), SUBSTR(NULL,1), SUBSTR(X'ff',NULL)"
        )[0],
        vec![
            Value::Integer(0),
            Value::Integer(3),
            Value::Null,
            Value::Null
        ]
    );
}

#[test]
fn text_and_arithmetic_operations_reject_binary() {
    let mut db = Database::new();
    for expr in [
        "LOWER(X'61')",
        "UPPER(X'61')",
        "TRIM(X'61')",
        "LTRIM(X'61')",
        "RTRIM(X'61')",
        "REPLACE('a',X'61','b')",
        "CONCAT(X'61','b')",
        "X'61' || 'b'",
        "'b' || X'61'",
        "X'61' LIKE '%'",
        "'a' LIKE X'25'",
        "X'01'+1",
        "1-X'01'",
        "X'01'*2",
        "X'01'/2",
        "X'01'%2",
        "-X'01'",
        "ABS(X'01')",
        "ROUND(X'01')",
        "FLOOR(X'01')",
        "SQRT(X'01')",
        "POW(X'01',2)",
    ] {
        assert!(db.execute_sql(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    db.execute_sql("CREATE TABLE t(b BLOB); INSERT INTO t VALUES(X'01')")
        .unwrap();
    for sql in [
        "SELECT SUM(b) FROM t",
        "SELECT AVG(b) FROM t",
        "SELECT COUNT(*) FROM t HAVING X'01'",
        "SELECT * FROM t a JOIN t b ON X'01'",
        "UPDATE t SET b=X'02' WHERE X'01'",
        "DELETE FROM t WHERE X'01'",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn binary_keys_indexes_groups_and_comparisons_agree() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id BLOB PRIMARY KEY, b BLOB UNIQUE, n INTEGER); CREATE UNIQUE INDEX pair ON t(n,id); INSERT INTO t VALUES(X'',X'00',1),(X'00',X'ff',1),(X'00ff',NULL,2),(X'ff',NULL,2)").unwrap();
    for sql in [
        "INSERT INTO t VALUES(X'',X'01',3)",
        "INSERT INTO t VALUES(X'02',X'00',3)",
        "UPDATE t SET id=X'' WHERE id=X'ff'",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id")
            .into_iter()
            .map(|r| r[0].clone())
            .collect::<Vec<_>>(),
        vec![
            Value::Blob(vec![]),
            Value::Blob(vec![0]),
            Value::Blob(vec![0, 255]),
            Value::Blob(vec![255])
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE id=X'00ff'"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(DISTINCT b), MIN(id), MAX(id) FROM t")[0],
        vec![
            Value::Integer(2),
            Value::Blob(vec![]),
            Value::Blob(vec![255])
        ]
    );
    db.execute_sql("CREATE TABLE g(b BLOB); INSERT INTO g VALUES(X'01'),(X'01'),(X''),(NULL)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT b FROM g ORDER BY b").len(),
        3
    );
    assert_eq!(
        rows(&mut db, "SELECT b, COUNT(*) FROM g GROUP BY b ORDER BY b")[2],
        vec![Value::Blob(vec![1]), Value::Integer(2)]
    );
    assert_eq!(rows(&mut db,"SELECT X'' = '', X'' IS NULL, X'00ff' < X'01', X'00' IN(X'00'), X'00' BETWEEN X'' AND X'ff'")[0],vec![Value::Boolean(false),Value::Boolean(false),Value::Boolean(true),Value::Boolean(true),Value::Boolean(true)]);
}

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql_blobs_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn binary_defaults_schema_transactions_and_file_roundtrip() {
    let temp = TempDir::new();
    let path = temp.0.join("data.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB DEFAULT X'00ff80'); INSERT INTO t(id) VALUES(1)").unwrap();
    let all: Vec<u8> = (0..=255).collect();
    let literal = Value::Blob(all.clone()).to_display();
    db.begin().unwrap();
    db.execute_sql(&format!("INSERT INTO t VALUES(2,{literal})"))
        .unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES(3,X'01'); INSERT INTO t VALUES(1,X'02')")
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t")[0][0],
        Value::Integer(2)
    );
    db.commit().unwrap();
    db.begin().unwrap();
    db.execute_sql("UPDATE t SET b=X'' WHERE id=1").unwrap();
    db.rollback().unwrap();
    let schema = db.schema_text();
    assert!(schema.contains("BLOB DEFAULT X'00FF80'"), "{schema}");
    let mut replay = Database::new();
    replay.execute_sql(&schema).unwrap();
    replay.execute_sql("INSERT INTO t(id) VALUES(1)").unwrap();
    assert_eq!(
        rows(&mut replay, "SELECT b FROM t")[0][0],
        Value::Blob(vec![0, 255, 128])
    );
    db.save().unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT b FROM t ORDER BY id"),
        vec![vec![Value::Blob(vec![0, 255, 128])], vec![Value::Blob(all)]]
    );
    drop(reopened);
}

#[test]
fn malformed_binary_storage_and_column_types_fail_cleanly() {
    let prefix = "RUSQL\nTABLE\ttt\nCOL\ttb\tBLOB\t0\t0\t0\t-\n";
    for encoded in ["x0", "xffg0", "tabc", "i1", "b0"] {
        assert!(
            Catalog::from_storage_string(&format!("{prefix}ROW\t{encoded}\nENDTABLE\n")).is_err(),
            "{encoded}"
        );
    }
    for default in ["x0", "xzz", "tabc", "i1"] {
        assert!(Catalog::from_storage_string(&format!(
            "RUSQL\nTABLE\ttt\nCOL\ttb\tBLOB\t0\t0\t0\t{default}\nENDTABLE\n"
        ))
        .is_err());
    }
    assert!(
        Catalog::from_storage_string(&format!("{prefix}ROW\tx00FF\nENDTABLE\n"))
            .unwrap()
            .to_storage_string()
            .contains("ROW\tx00ff")
    );
}

#[test]
fn composite_binary_index_enforces_entire_key_and_updates() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(b BLOB, n INTEGER); CREATE UNIQUE INDEX bn ON t(b,n); INSERT INTO t VALUES(X'ff',1),(X'ff',2),(X'',1),(NULL,1),(NULL,1)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE b=X'ff' ORDER BY n"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE b=X'ff' AND n >= 2"),
        vec![vec![Value::Integer(2)]]
    );
    assert!(db.execute_sql("INSERT INTO t VALUES(X'ff',1)").is_err());
    assert!(db.execute_sql("UPDATE t SET n=1 WHERE b=X'ff'").is_err());
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE b=X'ff' AND n=2"),
        vec![vec![Value::Integer(2)]]
    );
    db.execute_sql("UPDATE t SET b=X'00' WHERE b=X''; DELETE FROM t WHERE b=X'ff' AND n=1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE b=X'00'"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT n FROM t WHERE b=X'ff'"),
        vec![vec![Value::Integer(2)]]
    );
}

#[test]
fn composite_index_prefix_probes_and_non_final_ranges() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t(a INTEGER, b INTEGER, c INTEGER);
         CREATE INDEX iabc ON t(a,b,c);
         INSERT INTO t VALUES (1,2,3),(1,2,4),(1,3,1),(2,2,5);",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT c FROM t WHERE a=1 ORDER BY c"),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(3)],
            vec![Value::Integer(4)]
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT c FROM t WHERE a=1 AND b=2 ORDER BY c"),
        vec![vec![Value::Integer(3)], vec![Value::Integer(4)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT c FROM t WHERE a=1 AND b>2 ORDER BY c"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT c FROM t WHERE a=1 AND b=2 AND c>=4"),
        vec![vec![Value::Integer(4)]]
    );
}
