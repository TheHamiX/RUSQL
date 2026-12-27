use rusql::{Database, MemoryDatabase, QueryResult, Value};
use std::sync::atomic::{AtomicU32, Ordering};

fn rows(results: Vec<QueryResult>) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = results.into_iter().last().unwrap() else {
        panic!("expected SELECT")
    };
    rows
}
fn s(text: &str) -> Value {
    Value::Text(text.into())
}
fn i(int: i64) -> Value {
    Value::Integer(int)
}
use Value::Null as N;

const SCHEMA: &str = r#"CREATE TABLE docs(id INTEGER PRIMARY KEY, payload TEXT);
INSERT INTO docs VALUES (1,'{"tags":["blue","red"],"n":7}'),(2,'{"tags":[]}'),(3,NULL),(4,'{"tags":["red"]}');"#;
const TREE: &str = r#"SELECT key,value,type,atom,id,parent,fullkey,path FROM json_tree('{"a":[1,null,true],"b":false}')"#;
const TAGS: &str="SELECT d.id, j.key, j.value FROM docs d LEFT JOIN json_each(d.payload,'$.tags') AS j ON j.value='red' ORDER BY d.id";
const VIEW: &str="CREATE VIEW tags AS SELECT d.id AS owner, j.key AS idx, j.value AS tag FROM docs AS d, json_each(d.payload,'$.tags') j";

fn verify_tree(result: Vec<QueryResult>) {
    let rows = rows(result);
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0][2], s("object"));
    assert_eq!(rows[0][4..], [i(0), N, s("$"), s("$")]);
    assert_eq!(rows[1][0..4], [s("a"), s("[1,null,true]"), s("array"), N]);
    assert_eq!(rows[1][5..], [i(0), s("$.a"), s("$")]);
    assert_eq!(rows[2][0..4], [i(0), i(1), s("integer"), i(1)]);
    assert_eq!(rows[3][0..4], [i(1), N, s("null"), N]);
    assert_eq!(rows[4][0..4], [i(2), i(1), s("true"), i(1)]);
    assert_eq!(rows[4][5..], [rows[1][4].clone(), s("$.a[2]"), s("$.a")]);
    assert_eq!(rows[5][0..4], [s("b"), i(0), s("false"), i(0)]);
}

fn verify_tags(result: Vec<QueryResult>) {
    assert_eq!(
        rows(result),
        vec![
            vec![i(1), i(1), s("red")],
            vec![i(2), N, N],
            vec![i(3), N, N],
            vec![i(4), i(0), s("red")]
        ]
    );
}

fn suite<E: std::fmt::Debug>(mut query: impl FnMut(&str) -> Result<Vec<QueryResult>, E>) {
    query(SCHEMA).unwrap();
    verify_tree(query(TREE).unwrap());
    verify_tags(query(TAGS).unwrap());
    let star = query("SELECT * FROM json_each(42)").unwrap();
    let QueryResult::Select {
        columns,
        rows: data,
    } = &star[0]
    else {
        panic!()
    };
    assert_eq!(
        columns.as_slice(),
        ["key", "value", "type", "atom", "id", "parent", "fullkey", "path"]
    );
    assert_eq!(
        data,
        &vec![vec![N, i(42), s("integer"), i(42), i(0), N, s("$"), s("$")]]
    );
    for sql in [
        "SELECT * FROM json_each('{}')",
        "SELECT * FROM json_each(NULL)",
        "SELECT * FROM json_tree('{}','$.missing')",
        "SELECT * FROM json_each('[3]',NULL)",
    ] {
        assert!(rows(query(sql).unwrap()).is_empty(), "{sql}");
    }
    for sql in [
        "SELECT * FROM json_each()",
        "SELECT * FROM json_tree(1,2,3)",
        "SELECT * FROM json_each('bad')",
        "SELECT * FROM json_tree('[]','wrong')",
        "SELECT * FROM wrong_json('[]')",
        "SELECT * FROM docs d, json_each(wrong) j",
        "SELECT * FROM json_each(d.payload) j, docs d",
    ] {
        assert!(query(sql).is_err(), "{sql}");
    }
    let check = "SELECT d.id,(SELECT count(*) FROM json_each(d.payload,'$.tags')) AS n FROM docs d ORDER BY d.id";
    assert_eq!(
        rows(query(check).unwrap()),
        vec![
            vec![i(1), i(2)],
            vec![i(2), i(0)],
            vec![i(3), i(0)],
            vec![i(4), i(1)]
        ]
    );
    let grouped = "SELECT j.value,count(*) FROM docs d CROSS JOIN json_each(d.payload,'$.tags') j GROUP BY j.value ORDER BY j.value";
    assert_eq!(
        rows(query(grouped).unwrap()),
        vec![vec![s("blue"), i(1)], vec![s("red"), i(2)]]
    );
    let nested = "SELECT a.key,b.value FROM json_each('[[1,2],[3]]') a, json_each(a.value) b ORDER BY a.key,b.key";
    assert_eq!(
        rows(query(nested).unwrap()),
        vec![vec![i(0), i(1)], vec![i(0), i(2)], vec![i(1), i(3)]]
    );
    let binary =
        "SELECT type,typeof(value),json(value) FROM jsonb_each(jsonb('[{},[1,2]]')) ORDER BY key";
    assert_eq!(
        rows(query(binary).unwrap()),
        vec![
            vec![s("object"), s("blob"), s("{}")],
            vec![s("array"), s("blob"), s("[1,2]")]
        ]
    );
    let input = r#"SELECT fullkey,path FROM jsonb_tree('{"a.b":[1],"":2,"a1":{},"a_b":false}') WHERE atom IS NOT NULL"#;
    assert_eq!(
        rows(query(input).unwrap()),
        vec![
            vec![s("$.\"a.b\"[0]"), s("$.\"a.b\"")],
            vec![s("$.\"\""), s("$")],
            vec![s("$.\"a_b\""), s("$")]
        ]
    );
    query(VIEW).unwrap();
    assert_eq!(
        rows(query("SELECT tag FROM tags ORDER BY owner,idx").unwrap()),
        vec![vec![s("blue")], vec![s("red")], vec![s("red")]]
    );
    assert!(
        !rows(query("EXPLAIN QUERY PLAN SELECT value FROM json_each('[4]')").unwrap()).is_empty()
    );

    let join =
        "SELECT d.id, j.value FROM docs d JOIN json_each(d.payload,'$.tags') j ORDER BY d.id,j.key";
    assert_eq!(
        rows(query(join).unwrap()),
        vec![
            vec![i(1), s("blue")],
            vec![i(1), s("red")],
            vec![i(4), s("red")]
        ]
    );
    let left = "SELECT d.id, count(j.key) FROM docs d LEFT JOIN json_each(d.payload,'$.tags') j GROUP BY d.id ORDER BY d.id";
    assert_eq!(
        rows(query(left).unwrap()),
        vec![
            vec![i(1), i(2)],
            vec![i(2), i(0)],
            vec![i(3), i(0)],
            vec![i(4), i(1)]
        ]
    );
    let repeated = r#"SELECT j.fullkey, json_extract('{"":4,"a.b":[2],"x\"y":7}', j.fullkey) FROM json_tree('{"":4,"a.b":[2],"x\"y":7}') j WHERE j.atom IS NOT NULL"#;
    assert_eq!(
        rows(query(repeated).unwrap()),
        vec![
            vec![s("$.\"\""), i(4)],
            vec![s("$.\"a.b\"[0]"), i(2)],
            vec![s("$.\"x\\\"y\""), i(7)]
        ]
    );
    let selection =
        r#"SELECT key,atom,fullkey,path FROM json_tree('{"a":[1,{"b":"v"}]}','$.a[1]')"#;
    assert_eq!(
        rows(query(selection).unwrap()),
        vec![
            vec![i(1), N, s("$.a[1]"), s("$.a")],
            vec![s("b"), s("v"), s("$.a[1].b"), s("$.a[1]")]
        ]
    );
    let last = "SELECT key,value,fullkey,path FROM json_each('[1,2,3]', '$[#-1]')";
    assert_eq!(
        rows(query(last).unwrap()),
        vec![vec![N, i(3), s("$[#-1]"), s("$[#-1]")]]
    );
    query("CREATE TABLE numbers AS SELECT j.* FROM json_each('[1,2,3]') j").unwrap();
    let types = "SELECT typeof(key), typeof(value), typeof(atom), sum(value) OVER () FROM numbers WHERE key=1";
    assert_eq!(
        rows(query(types).unwrap()),
        vec![vec![s("integer"), s("integer"), s("integer"), i(2)]]
    );
    query("CREATE TABLE objects AS SELECT value FROM jsonb_each('[{},[1]]')").unwrap();
    assert_eq!(
        rows(query("SELECT typeof(value),json(value) FROM objects").unwrap()),
        vec![vec![s("blob"), s("{}")], vec![s("blob"), s("[1]")]]
    );
    let source =
        "WITH nested AS (SELECT value FROM json_each('[1,2,3]')) SELECT sum(value) FROM nested";
    assert_eq!(rows(query(source).unwrap()), vec![vec![i(6)]]);
    let hidden =
        "SELECT j.json, j.root, j.key, j.value FROM json_each('[7]') j";
    assert_eq!(
        rows(query(hidden).unwrap()),
        vec![vec![s("[7]"), s("$"), i(0), i(7)]]
    );
    let rooted = "SELECT json, root FROM json_each('{\"a\":1}','$.a')";
    assert_eq!(
        rows(query(rooted).unwrap()),
        vec![vec![s("{\"a\":1}"), s("$.a")]]
    );
    let tree_hidden = "SELECT json, root FROM json_tree('{\"a\":1}') WHERE key='a'";
    assert_eq!(
        rows(query(tree_hidden).unwrap()),
        vec![vec![s("{\"a\":1}"), s("$")]]
    );
    let star_columns = query("SELECT j.* FROM json_each('[1]') j").unwrap();
    let QueryResult::Select { columns, .. } = &star_columns[0] else {
        panic!()
    };
    assert_eq!(
        columns.as_slice(),
        ["key", "value", "type", "atom", "id", "parent", "fullkey", "path"]
    );
}
#[test]
fn resident_json_tables() {
    let mut db = MemoryDatabase::new();
    suite(|sql| db.execute_sql(sql));
}
#[test]
fn v2_json_tables() {
    let mut db = rusql::v2::MemoryDatabase::new();
    suite(|sql| db.execute_sql(sql));
}
fn directory() -> std::path::PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rusql-json-table-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).unwrap();
    dir
}
#[test]
fn disk_json_tables_rebind_and_persist() {
    let dir = directory();
    let mut db = Database::open(dir.join("db")).unwrap();
    suite(|sql| db.execute_sql(sql));
    let stmt = db
        .prepare("SELECT value FROM json_each(?1,?2) ORDER BY key")
        .unwrap();
    assert!(db.execute_prepared(&stmt, &[s("[]")]).is_err());
    let vals = [s(r#"{"x":[2,3]}"#), s("$.x")];
    assert_eq!(
        rows(vec![db.execute_prepared(&stmt, &vals).unwrap()]),
        vec![vec![i(2)], vec![i(3)]]
    );
    db.execute_batch("CREATE TABLE json_each(k INT); INSERT INTO json_each VALUES(99)")
        .unwrap();
    assert_eq!(
        rows(
            db.execute_sql("SELECT count(*) FROM json_each('[1,2,3]')")
                .unwrap()
        ),
        vec![vec![i(3)]]
    );
    assert_eq!(
        rows(db.execute_sql("SELECT k FROM json_each").unwrap()),
        vec![vec![i(99)]]
    );
    drop(db);
    let mut db = Database::open(dir.join("db")).unwrap();
    assert_eq!(
        rows(db.execute_sql("SELECT count(*) FROM tags").unwrap()),
        vec![vec![i(3)]]
    );
    let mut dump = Vec::new();
    db.dump_sql(&mut dump).unwrap();
    let mut copy = Database::open(dir.join("copy")).unwrap();
    copy.restore_sql(dump.as_slice()).unwrap();
    assert_eq!(
        rows(copy.execute_sql("SELECT count(*) FROM tags").unwrap()),
        vec![vec![i(3)]]
    );
    drop((db, copy));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn depth_boundary_and_malformed_jsonb() {
    let mut db = MemoryDatabase::new();
    let text = format!("{}7{}", "[".repeat(1000), "]".repeat(1000));
    let sql = format!("SELECT count(*),max(atom) FROM json_tree(jsonb('{text}'))");
    assert_eq!(
        rows(db.execute_sql(&sql).unwrap()),
        vec![vec![i(1001), i(7)]]
    );
    assert!(db
        .execute_sql(&format!("SELECT * FROM json_each('[{text}]')"))
        .is_err());
    assert!(db.execute_sql("SELECT * FROM json_tree(X'1BFF')").is_err());
}

#[test]
fn table_functions_charge_source_and_pair_budgets() {
    let limits = rusql::QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 2,
        ..Default::default()
    };
    let mut memory = MemoryDatabase::new();
    memory.set_query_limits(limits);
    let dir = directory();
    let mut disk = Database::open_with_options(
        dir.join("limited"),
        rusql::DatabaseOptions {
            query_limits: limits,
            ..Default::default()
        },
    )
    .unwrap();
    for (sql, reason) in [
        (
            "SELECT count(*) FROM json_each('[1,2,3]')",
            "intermediate row",
        ),
        (
            "SELECT a.key FROM json_each('[1,2]') a JOIN json_each('[3,4]') b ON a.value=b.value",
            "join pair",
        ),
    ] {
        let e = memory.execute_sql(sql).unwrap_err().to_string();
        assert!(e.contains(reason), "{sql}: {e}");
        let e = disk.execute_sql(sql).unwrap_err().to_string();
        assert!(e.contains(reason), "{sql}: {e}");
    }
    let sql = "SELECT count(*) FROM json_each('[1,2]')";
    assert_eq!(rows(memory.execute_sql(sql).unwrap()), vec![vec![i(2)]]);
    assert_eq!(rows(disk.execute_sql(sql).unwrap()), vec![vec![i(2)]]);
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn disk_reduces_large_members_without_spilling_unused_values() {
    let dir = directory();
    let mut disk = Database::open(dir.join("db")).unwrap();
    disk.set_spill_config(rusql::v2::spill::Config {
        run_bytes: 256,
        max_row_bytes: 256,
        merge_fan_in: 2,
    });
    let doc = format!(r#"["{}",42]"#, "x".repeat(4096));
    let count = format!("SELECT count(*) FROM json_tree('{doc}') WHERE type='text'");
    assert_eq!(rows(disk.execute_sql(&count).unwrap()), vec![vec![i(1)]]);
    let keys = format!("SELECT key FROM jsonb_each(jsonb('{doc}'))");
    assert_eq!(
        rows(disk.execute_sql(&keys).unwrap()),
        vec![vec![i(0)], vec![i(1)]]
    );
    let oversized = format!("SELECT value FROM json_each('{doc}')");
    assert!(disk.execute_sql(&oversized).is_err());
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}
