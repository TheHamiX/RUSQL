use rusql::v2::disk::Database;
use rusql::{MemoryDatabase, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusql-date-json-{tag}-{}-{}",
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

fn t(value: &str) -> Value {
    Value::Text(value.to_string())
}

fn i(value: i64) -> Value {
    Value::Integer(value)
}

fn r(value: f64) -> Value {
    Value::Real(value)
}

#[test]
fn date_and_time_functions_match_between_engines() {
    let dir = temp_dir("date");
    let disk = Database::open(dir.join("app.db")).unwrap();
    let mut memory = MemoryDatabase::new();

    let queries = [
        "SELECT date('2024-02-29'), date('2024-02-29','+1 day'), date('2024-02-29','+1 year'), date('2024-02-29','+1 year','floor')",
        "SELECT date('2024-01-31','+1 month'), date('2024-01-31','+1 month','floor'), date('2023-01-01','+1 month','-1 day')",
        "SELECT date('2023-05-17','start of month'), date('2023-05-17','end of month'), date('2023-05-17','start of year'), date('2023-05-17','end of year'), date('2023-05-17','end of day')",
        "SELECT datetime('2013-10-07 04:23:19.120-04:00'), datetime('2013-10-07T08:23:19.120Z'), datetime('2013-10-07 08:23:19.120'), datetime('2013-10-07 08:23:19.120','subsec')",
        "SELECT time('2000-01-01 12:34:56'), time('2000-01-01 12:34:56.789','subsec'), datetime('2000-01-01 12:34:56.789','subsec')",
        "SELECT julianday('2000-01-01 12:00:00'), julianday('2000-01-01'), unixepoch('1970-01-01'), unixepoch('1970-01-01 00:00:01')",
        "SELECT unixepoch('1970-01-01 00:00:01.500','subsec'), datetime(1092941466,'unixepoch')",
        "SELECT date('2026-01-01','weekday 2'), date('2026-01-06','weekday -5'), date('2020-02-30'), date('2020-01-01 24:00')",
        "SELECT strftime('%Y-%m-%d %H:%M:%S','2000-01-01 12:34:56'), strftime('%j','2024-03-01'), strftime('%w|%u','2000-01-01')",
        "SELECT strftime('%V-%G-%g','2021-01-01'), strftime('%U|%W','2000-01-03'), strftime('%U|%W','2000-01-01')",
        "SELECT strftime('%f','2000-01-01 12:34:56.789'), strftime('%s','1970-01-01 00:00:01'), strftime('%s','1970-01-01 00:00:01.500','subsec')",
        "SELECT timediff('2023-02-15','2023-03-15'), timediff('2023-03-15','2023-04-15'), timediff('2000-01-02','2000-01-01'), timediff('2000-01-01','2000-01-01')",
        "SELECT datetime('2000-01-01', timediff('2000-01-02','2000-01-01'))",
    ];
    for sql in queries {
        assert_eq!(disk_rows(&disk, sql), mem_rows(&mut memory, sql), "{sql}");
    }

    assert_eq!(
        disk_rows(
            &disk,
            "SELECT date('2024-02-29'), date('2024-02-29','+1 day'), date('2024-02-29','+1 year'), date('2024-02-29','+1 year','floor')"
        ),
        vec![vec![
            t("2024-02-29"),
            t("2024-03-01"),
            t("2025-03-01"),
            t("2025-02-28"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT datetime('2013-10-07 04:23:19.120-04:00'), datetime('2013-10-07T08:23:19.120Z'), datetime('2013-10-07 08:23:19.120'), datetime('2013-10-07 04:23:19.120-04:00','subsec')"
        ),
        vec![vec![
            t("2013-10-07 08:23:19"),
            t("2013-10-07 08:23:19"),
            t("2013-10-07 08:23:19"),
            t("2013-10-07 08:23:19.120"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT julianday('2000-01-01 12:00:00'), julianday('2000-01-01'), unixepoch('1970-01-01'), unixepoch('1970-01-01 00:00:01')"
        ),
        vec![vec![r(2_451_545.0), r(2_451_544.5), i(0), i(1)]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT unixepoch('1970-01-01 00:00:01.500','subsec'), datetime(1092941466,'unixepoch')"
        ),
        vec![vec![r(1.5), t("2004-08-19 18:51:06")]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT timediff('2023-02-15','2023-03-15'), timediff('2023-03-15','2023-04-15'), timediff('2000-01-02','2000-01-01'), timediff('2000-01-01','2000-01-01')"
        ),
        vec![vec![
            t("-0000-01-00 00:00:00.000"),
            t("-0000-01-00 00:00:00.000"),
            t("+0000-00-01 00:00:00.000"),
            t("+0000-00-00 00:00:00.000"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT datetime('2023-03-03', timediff('2023-01-31','2023-03-03')), timediff('2023-01-31','2023-03-03')"
        ),
        vec![vec![
            t("2023-01-31 00:00:00"),
            t("-0000-01-03 00:00:00.000"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT strftime('%V-%G-%g','2021-01-01'), strftime('%U|%W','2000-01-03'), strftime('%U|%W','2000-01-01')"
        ),
        vec![vec![t("53-2020-20"), t("01|01"), t("00|00")]]
    );

    for sql in [
        "SELECT date('not-a-date')",
        "SELECT date(NULL)",
        "SELECT date('2020-01-01','bogus')",
        "SELECT date('2020-01-01','SUBSECOND')",
        "SELECT date('2020-01-01','weekday 7')",
        "SELECT time('2020-01-01','+99:00')",
        "SELECT strftime('%Q','2000-01-01')",
        "SELECT strftime('%Y',NULL)",
        "SELECT date('2020-13-01')",
        "SELECT date('2020-01-32')",
        "SELECT date(x'323032302d30312d3031')",
        "SELECT timediff('not-a-date','2000-01-01')",
        "SELECT timediff(NULL,'2000-01-01')",
    ] {
        assert_eq!(disk_rows(&disk, sql), vec![vec![Value::Null]], "{sql}");
        assert_eq!(mem_rows(&mut memory, sql), vec![vec![Value::Null]], "{sql}");
    }

    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn json_scalar_functions_match_between_engines() {
    let dir = temp_dir("json");
    let disk = Database::open(dir.join("app.db")).unwrap();
    let mut memory = MemoryDatabase::new();

    let queries = [
        "SELECT json(' { \"this\" : \"is\", \"a\": [ \"test\" ] } ')",
        "SELECT json('{x:35}')",
        "SELECT json_array(1,2,'3',4), json_array('[1,2]'), json_array(json_array(1,2))",
        "SELECT json_array(1,null,'3','[4,5]','{\"six\":7.7}')",
        "SELECT json_array(1,null,'3',json('[4,5]'),json('{\"six\":7.7}'))",
        "SELECT json_object('a',2,'c',4), json_object('a',2,'c',json_object('e',5)), json_object()",
        "SELECT json_quote(3.14159), json_quote('verdant'), json_quote(NULL), json_quote('[1]'), json_quote(json('[1]'))",
        "SELECT json_valid('{\"x\":35}'), json_valid('{x:35}'), json_valid('{x:35}',6), json_valid('{\"x\":35')",
        "SELECT json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[0]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[1]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[2]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[4]')",
        "SELECT json_array_length('[1,2,3,4]'), json_array_length('[1,2,3,4]','$'), json_array_length('[1,2,3,4]','$[2]'), json_array_length('{\"one\":[1,2,3]}'), json_array_length('{\"one\":[1,2,3]}','$.one'), json_array_length('{\"one\":[1,2,3]}','$.two')",
        "SELECT json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$'), json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$.c'), json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$.c[2].f'), json_extract('{\"a\":2,\"c\":[4,5],\"f\":7}','$.c','$.a'), json_extract('{\"a\":2,\"c\":[4,5],\"f\":7}','$.x','$.a')",
        "SELECT json_extract('{\"a\":\"xyz\"}','$.a'), json_extract('{\"a\":null}','$.a'), json_extract('true','$'), json_extract('false','$'), json_extract('null','$'), json_extract('[1,2,3]','$[#-1]')",
        "SELECT json_insert('{\"a\":2,\"c\":4}','$.a',99), json_insert('{\"a\":2,\"c\":4}','$.e',99), json_insert('[1,2,3,4]','$[#]',99), json_insert('[1,[2,3],4]','$[1][#]',99)",
        "SELECT json_replace('{\"a\":2,\"c\":4}','$.a',99), json_replace('{\"a\":2,\"c\":4}','$.e',99), json_set('{\"a\":2,\"c\":4}','$.e',99), json_set('{\"a\":2,\"c\":4}','$.c','[97,96]'), json_set('{\"a\":2,\"c\":4}','$.c',json('[97,96]'))",
        "SELECT json_array_insert('[1,2,3]','$[1]','new'), json_array_insert('{\"a\":[1,2,3]}','$.a[0]','new')",
        "SELECT json_remove('[0,1,2,3,4]','$[2]'), json_remove('[0,1,2,3,4]','$[2]','$[0]'), json_remove('[0,1,2,3,4]','$[#-1]','$[0]'), json_remove('{\"x\":25,\"y\":42}'), json_remove('{\"x\":25,\"y\":42}','$.y')",
        "SELECT json_patch('{\"a\":1,\"b\":2}','{\"c\":3,\"d\":4}'), json_patch('{\"a\":[1,2],\"b\":2}','{\"a\":9}'), json_patch('{\"a\":1,\"b\":2}','{\"a\":9,\"b\":null,\"c\":8}'), json_patch('{\"a\":{\"x\":1,\"y\":2},\"b\":3}','{\"a\":{\"y\":9},\"c\":8}')",
        "SELECT json_pretty('{\"a\":1,\"b\":[1,2]}')",
        "SELECT json_error_position('{\"x\":35}'), json_error_position('{\"x\":\"}'), json_error_position('{x:35}')",
        "SELECT json_valid('{\"a\":1}'), json_valid('{''a'':1}'), json_valid('{''a'':1}',2), json_valid('{a:1,}',2), json_valid('{a:1}',1), json_valid('{}','6')",
        "SELECT json('{''a'':1,/*c*/b:[1,2,]}'), json('{a:.5,b:5.}')",
        "SELECT json_valid(jsonb('{\"a\":1}')), json_valid(jsonb('{\"a\":1}'),8), json_valid(jsonb('{\"a\":1}'),6), json(jsonb('{\"a\":1}')), typeof(jsonb('{\"a\":1}'))",
        "SELECT typeof(jsonb_extract(jsonb('{\"a\":[1,2]}'),'$.a')), json(jsonb_extract(jsonb('{\"a\":[1,2]}'),'$.a')), json_extract(jsonb('{\"a\":2}'),'$.a'), json_type(jsonb('[1]'))",
    ];
    for sql in queries {
        assert_eq!(disk_rows(&disk, sql), mem_rows(&mut memory, sql), "{sql}");
    }

    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json(' { \"this\" : \"is\", \"a\": [ \"test\" ] } '), json('{x:35}')"
        ),
        vec![vec![
            t("{\"this\":\"is\",\"a\":[\"test\"]}"),
            t("{\"x\":35}")
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_array(1,null,'3','[4,5]','{\"six\":7.7}'), json_array(1,null,'3',json('[4,5]'),json('{\"six\":7.7}'))"
        ),
        vec![vec![
            t("[1,null,\"3\",\"[4,5]\",\"{\\\"six\\\":7.7}\"]"),
            t("[1,null,\"3\",[4,5],{\"six\":7.7}]"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[0]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[1]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[2]'), json_type('{\"a\":[2,3.5,true,false,null,\"x\"]}','$.a[4]')"
        ),
        vec![vec![
            t("object"),
            t("integer"),
            t("real"),
            t("true"),
            t("null"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$'), json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$.c'), json_extract('{\"a\":2,\"c\":[4,5,{\"f\":7}]}','$.c[2].f'), json_extract('{\"a\":2,\"c\":[4,5],\"f\":7}','$.c','$.a'), json_extract('{\"a\":2,\"c\":[4,5],\"f\":7}','$.x','$.a')"
        ),
        vec![vec![
            t("{\"a\":2,\"c\":[4,5,{\"f\":7}]}"),
            t("[4,5,{\"f\":7}]"),
            i(7),
            t("[[4,5],2]"),
            t("[null,2]"),
        ]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_extract('{\"a\":\"xyz\"}','$.a'), json_extract('{\"a\":null}','$.a'), json_extract('true','$'), json_extract('false','$'), json_extract('null','$'), json_extract('[1,2,3]','$[#-1]')"
        ),
        vec![vec![t("xyz"), Value::Null, i(1), i(0), Value::Null, i(3)]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_patch('{\"a\":1,\"b\":2}','{\"c\":3,\"d\":4}'), json_patch('{\"a\":[1,2],\"b\":2}','{\"a\":9}'), json_patch('{\"a\":1,\"b\":2}','{\"a\":9,\"b\":null,\"c\":8}'), json_patch('{\"a\":{\"x\":1,\"y\":2},\"b\":3}','{\"a\":{\"y\":9},\"c\":8}')"
        ),
        vec![vec![
            t("{\"a\":1,\"b\":2,\"c\":3,\"d\":4}"),
            t("{\"a\":9,\"b\":2}"),
            t("{\"a\":9,\"c\":8}"),
            t("{\"a\":{\"x\":1,\"y\":9},\"b\":3,\"c\":8}"),
        ]]
    );
    assert_eq!(
        disk_rows(&disk, "SELECT json_pretty('{\"a\":1,\"b\":[1,2]}')"),
        vec![vec![t(
            "{\n    \"a\": 1,\n    \"b\": [\n        1,\n        2\n    ]\n}"
        )]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_valid('{\"a\":1}'), json_valid('{''a'':1}'), json_valid('{''a'':1}',2), json_valid('{a:1,}',2), json_valid('{a:1}',1), json_valid('{}','6')"
        ),
        vec![vec![i(1), i(0), i(1), i(1), i(0), i(1)]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json('{''a'':1,/*c*/b:[1,2,]}'), json('{a:.5,b:5.}')"
        ),
        vec![vec![t("{\"a\":1,\"b\":[1,2]}"), t("{\"a\":0.5,\"b\":5.0}")]]
    );
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_valid(jsonb('{\"a\":1}')), json_valid(jsonb('{\"a\":1}'),8), json_valid(jsonb('{\"a\":1}'),6), json(jsonb('{\"a\":1}')), typeof(jsonb('{\"a\":1}'))"
        ),
        vec![vec![i(0), i(1), i(1), t("{\"a\":1}"), t("blob")]]
    );

    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn json_errors_nulls_and_empty_inputs_match_between_engines() {
    let dir = temp_dir("json-edges");
    let disk = Database::open(dir.join("app.db")).unwrap();
    let mut memory = MemoryDatabase::new();

    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json(NULL), json_array(NULL), json_object('a',NULL), json_extract(NULL,'$'), json_type(NULL), json_array_length(NULL), json_valid(NULL), json_quote(NULL), json_patch('{\"a\":1}',NULL)"
        ),
        vec![vec![
            t("null"),
            t("[null]"),
            t("{\"a\":null}"),
            Value::Null,
            t("null"),
            i(0),
            Value::Null,
            t("null"),
            t("null"),
        ]]
    );
    for sql in [
        "SELECT json_valid('')",
        "SELECT json_error_position('')",
        "SELECT json_extract('[]','$[0]')",
        "SELECT json_array_length('[]')",
        "SELECT json_patch('{}','{}')",
        "SELECT json_pretty('[]')",
        "SELECT json_array()",
        "SELECT json_object()",
        "SELECT json_type('{}','$.x')",
    ] {
        assert_eq!(disk_rows(&disk, sql), mem_rows(&mut memory, sql), "{sql}");
    }
    assert_eq!(
        disk_rows(
            &disk,
            "SELECT json_valid(''), json_error_position(''), json_extract('[]','$[0]'), json_array_length('[]'), json_patch('{}','{}'), json_pretty('[]'), json_array(), json_object(), json_type('{}','$.x')"
        ),
        vec![vec![
            i(0),
            i(1),
            Value::Null,
            i(0),
            t("{}"),
            t("[]"),
            t("[]"),
            t("{}"),
            Value::Null,
        ]]
    );

    for sql in [
        "SELECT json('not json')",
        "SELECT json_extract('{\"a\":1}','a')",
        "SELECT json_extract('{\"a\":1}','$.a[')",
        // 0x01 is a valid SQLite JSONB true value.
        "SELECT json_array(x'ff')",
        "SELECT json(x'ff')",
        "SELECT json_object('a')",
        "SELECT json_set('{}','$.a')",
        "SELECT json_patch('{\"a\":1}','not json')",
        "SELECT json_valid('{}',0)",
        "SELECT json_valid('{}',16)",
        "SELECT json_valid('{}','x')",
    ] {
        assert!(disk.query(sql).is_err(), "{sql}");
        assert!(memory.execute_sql(sql).is_err(), "{sql}");
    }

    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}
#[test]
fn json_arrows_distinguish_sql_from_json_and_survive_expression_indexes() {
    let dir = temp_dir("arrows");
    let mut disk = Database::open(dir.join("app.db")).unwrap();
    let mut memory = MemoryDatabase::new();
    let mut v2 = rusql::v2::MemoryDatabase::new();
    for (sql, expected) in [
        (
            r#"SELECT '{"a":["x",false,7,null]}'->'a'->0, '[true]' ->> 0, '[1,2]' ->> -1, '[null]'->0, '[null]'->>0, '[0]'->4"#,
            vec![t(r#""x""#), i(1), i(2), t("null"), Value::Null, Value::Null],
        ),
        (
            r#"SELECT '{"a.b":4}' ->> 'a.b', '{"0":6}' ->> '0', '{"a":[1,2]}'->>'$.a[#-1]', jsonb('[1,2]')->'[0]', '[123]'->>NULL, NULL->>1"#,
            vec![i(4), i(6), i(2), t("1"), Value::Null, Value::Null],
        ),
        (
            r#"SELECT json_array('[{"x":2}]'->0,'[{"x":2}]'->>0,'["v"]'->0), json_set('{}','$.k','[true]'->0), 2*'[3]'->>0+1, 4-2 -- comment ->
        "#,
            vec![
                t(r#"[{"x":2},"{\"x\":2}","v"]"#),
                t(r#"{"k":true}"#),
                i(7),
                i(2),
            ],
        ),
    ] {
        assert_eq!(mem_rows(&mut memory, sql), vec![expected.clone()]);
        assert_eq!(disk_rows(&disk, sql), vec![expected.clone()]);
        let QueryResult::Select { rows, .. } = v2.execute_sql(sql).unwrap().pop().unwrap() else {
            panic!()
        };
        assert_eq!(rows, vec![expected]);
    }
    for sql in [
        "SELECT 'oops'->0",
        "SELECT '{}'->'$.['",
        "SELECT '{}'->",
        "SELECT '[1]'->'[-1]'",
    ] {
        assert!(disk.query(sql).is_err(), "{sql}");
    }
    disk.execute_atomic(r#"CREATE TABLE t(id INT PRIMARY KEY, doc TEXT CHECK((doc->>'k')>0)); CREATE INDEX js ON t(doc->>'k'); INSERT INTO t VALUES(1,'{"k":2}'),(2,'{"k":7}')"#).unwrap();
    drop(disk);
    let mut disk = Database::open(dir.join("app.db")).unwrap();
    assert_eq!(
        disk_rows(&disk, "SELECT id FROM t WHERE doc->>'k'=7"),
        vec![vec![i(2)]]
    );
    assert!(disk
        .execute_sql(r#"INSERT INTO t VALUES(3,'{"k":0}')"#)
        .is_err());
    assert_eq!(
        disk_rows(&disk, "PRAGMA integrity_check"),
        vec![vec![t("ok")]]
    );
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn aggregates_keep_input_order_and_json_types_across_spills() {
    let dir = temp_dir("groups");
    let mut disk = Database::open(dir.join("app.db")).unwrap();
    disk.set_spill_config(rusql::v2::spill::Config {
        run_bytes: 1,
        merge_fan_in: 2,
        ..Default::default()
    });
    let mut memory = MemoryDatabase::new();
    let mut v2 = rusql::v2::MemoryDatabase::new();
    let setup = r#"CREATE TABLE t(id INT,k TEXT COLLATE NOCASE,v INT, doc TEXT);
        INSERT INTO t VALUES (1,'a',7,'{"a":[0]}'),(2,'B',NULL,'{"a":null}'),
        (3,'A',7,'{"a":"str"}'),(4,NULL,4,'{}')"#;
    disk.execute_atomic(setup).unwrap();
    memory.execute_sql(setup).unwrap();
    v2.execute_sql(setup).unwrap();
    for (sql, expected) in [
        ("SELECT json_group_array(v), json_group_array(DISTINCT v), json_group_object(k,v), json_group_array(v) FILTER (WHERE id<3) FROM t",
         vec![vec![t("[7,null,7,4]"), t("[7,null,4]"), t(r#"{"a":7,"B":null,"A":7}"#), t("[7,null]")]]),
        ("SELECT json_group_array(doc->'a'), json_group_array(doc->>'a'), json_array(json_group_array(v)),json(jsonb_group_object(k,json_array(v))) FROM t",
         vec![vec![t(r#"[[0],null,"str",null]"#),t(r#"["[0]",null,"str",null]"#),t("[[7,null,7,4]]"),t(r#"{"a":[7],"B":[null],"A":[7]}"#)]]),
        ("SELECT json_group_array(DISTINCT k), count(DISTINCT k),group_concat(DISTINCT k), min(k),max(k), string_agg(k,'-'),group_concat(v,NULL),total(v) FROM t",
         vec![vec![t(r#"["a","B",null]"#),i(2),t("a,B"),t("a"),t("B"),t("a-B-A"),t("774"),r(18.)]]),
        ("SELECT json(jsonb_group_array(v)), json_group_object(k,v), group_concat(k), total(v), string_agg(v,',') FROM t WHERE 0",
         vec![vec![t("[]"),t("{}"),Value::Null,r(0.),Value::Null]]),
        ("SELECT json_group_array(v) FILTER(WHERE id<4) OVER(ORDER BY id ROWS 1 PRECEDING), group_concat(k,id) OVER(ORDER BY id), max(k) OVER(ORDER BY id), total(v) OVER(ORDER BY id), json(jsonb_group_object(k,v) OVER (ORDER BY id ROWS CURRENT ROW)) FROM t ORDER BY id",
         vec![vec![t("[7]"),t("a"),t("a"),r(7.),t(r#"{"a":7}"#)],vec![t("[7,null]"),t("a2B"),t("B"),r(7.),t(r#"{"B":null}"#)],vec![t("[null,7]"),t("a2B3A"),t("B"),r(14.),t(r#"{"A":7}"#)],vec![t("[7]"),t("a2B3A"),t("B"),r(18.),t("{}")]]),
        ("SELECT json_group_array(json('bad')) FILTER (WHERE 0), group_concat(k) FILTER (WHERE id=4), json_group_array('é' || k) FROM t",
         vec![vec![t("[]"), Value::Null,t(r#"["éa","éB","éA",null]"#)]]),
    ] {
        assert_eq!(disk_rows(&disk, sql), expected, "{sql}");
        assert_eq!(mem_rows(&mut memory, sql), expected, "{sql}");
        let QueryResult::Select {rows, ..} = v2.execute_sql(sql).unwrap().pop().unwrap() else { panic!() };
        assert_eq!(rows, expected, "{sql}");
    }
    for sql in [
        "SELECT json_group_array() FROM t WHERE 0",
        "SELECT json_group_object(k) FROM t",
        "SELECT json_group_object(DISTINCT k,v) FROM t",
        "SELECT jsonb_group_array(*) FROM t",
        "SELECT json_group_array(x'ff') FROM t",
        "SELECT json_group_array(sum(v)) FROM t",
        "SELECT string_agg(k) FROM t",
        "SELECT group_concat(DISTINCT k,',') FROM t",
        "SELECT json_group_array(DISTINCT k) OVER() FROM t",
    ] {
        assert!(disk.query(sql).is_err(), "{sql}");
        assert!(memory.execute_sql(sql).is_err(), "{sql}");
    }
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn aggregate_strings_obey_byte_limits_even_inside_scalars() {
    let dir = temp_dir("group-bytes");
    let limits = rusql::ExecutionLimits {
        max_output_bytes: 20,
        ..Default::default()
    };
    let mut memory = MemoryDatabase::new();
    memory.set_execution_limits(limits);
    let mut disk = Database::open_with_options(
        dir.join("a.db"),
        rusql::v2::Options {
            execution_limits: limits,
            ..Default::default()
        },
    )
    .unwrap();
    let setup = "CREATE TABLE s(x INT); INSERT INTO s VALUES (1),(2),(3)";
    disk.execute_atomic(setup).unwrap();
    memory.execute_sql(setup).unwrap();
    for sql in [
        "SELECT length(group_concat('1234567')) FROM s",
        "SELECT length(json_group_array('1234567')) FROM s",
        "SELECT length(json_group_object('abcd',x)) FROM s",
        "SELECT length(jsonb_group_array('1234567')) FROM s",
        "SELECT length(jsonb_group_object('abcd',x)) FROM s",
    ] {
        assert!(
            memory
                .execute_sql(sql)
                .unwrap_err()
                .to_string()
                .contains("byte limit"),
            "{sql}"
        );
        assert!(
            disk.query(sql)
                .err()
                .unwrap()
                .to_string()
                .contains("byte limit"),
            "{sql}"
        );
    }
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_unicode_identifiers_remain_json_parse_errors() {
    let mut db = MemoryDatabase::new();
    for bad in [
        "n💡",
        "N💡",
        "I🐘",
        "-i⭐",
        "+n🐕",
        "infi😀x",
        "S中華",
        "q\u{10000}nan",
    ] {
        let sql = format!("SELECT json_valid('{bad}',2),json_error_position('{bad}')>0");
        assert_eq!(
            mem_rows(&mut db, &sql),
            [vec![i(0), Value::Boolean(true)]],
            "{bad}"
        );
    }
}

#[test]
fn sqlite_binary_json_interoperates_and_still_reads_legacy_envelopes() {
    let dir = temp_dir("binary-json");
    let disk = Database::open(dir.join("db")).unwrap();
    let mut memory = MemoryDatabase::new();
    for (text, hex) in [
        ("null", "00"),
        ("true", "01"),
        ("false", "02"),
        ("123", "33313233"),
        ("-44", "332D3434"),
        ("1.25", "45312E3235"),
        (r#""Hello""#, "5748656C6C6F"),
        ("[]", "0B"),
        ("{}", "0C"),
        (r#"{"a":1}"#, "4C17611331"),
        (
            r#"[true,false,null,123,1.25,"hello"]"#,
            "CB120102003331323345312E32355768656C6C6F",
        ),
    ] {
        let sql=format!("SELECT upper(hex(jsonb('{text}'))), json(x'{hex}'),json_valid(x'{hex}',8),json_error_position(x'{hex}')");
        let expected = vec![vec![t(hex), t(text), i(1), i(0)]];
        assert_eq!(mem_rows(&mut memory, &sql), expected, "{sql}");
        assert_eq!(disk_rows(&disk, &sql), expected, "{sql}");
    }
    for (hex,expected) in [
        ("EB000000021331","[1]"),("FB00000000000000021331","[1]"),
        ("CC3E3773747248615C746287756E71756F746564343078461768262E3517673631322E6773696E676C653961226237657363495C783631376172794B13311332",r#"{"str":"a\tb","unquoted":15,"h":0.5,"g":12.0,"single":"a\"b","esc":"a","ary":[1,2]}"#),
        ("CC211771C80E5C2248695C225C6E5C753033613347646565709B8C376162633778797A",r#"{"q":"\"Hi\"\nΣ","deep":[{"abc":"xyz"}]}"#),
        ("3A0A225C",r#""\n\"\\""#),
        ("24525553514c2d4a534f4e422d31245b315d","[1]"),
    ] {
        let sql=format!("SELECT json(x'{hex}'), json_valid(x'{hex}',8), json(jsonb(x'{hex}'))");
        let expected=vec![vec![t(expected),i(1),t(expected)]];
        assert_eq!(mem_rows(&mut memory,&sql),expected,"{hex}");
        assert_eq!(disk_rows(&disk,&sql),expected,"{hex}");
    }
    for hex in [
        "",
        "1C00",
        "3B1301FF",
        "1378",
        "CC00FF",
        "2C1761",
        "3C000102",
        "FF",
        "0D",
        "FBFFFFFFFFFFFFFFFF",
        "7B0000",
        "1780",
        "CB0201",
    ] {
        let sql = format!("SELECT json_valid(x'{hex}',8), json_error_position(x'{hex}')>0");
        assert_eq!(
            disk_rows(&disk, &sql),
            [vec![i(0), Value::Boolean(true)]],
            "{hex}"
        );
        assert!(
            disk.query(&format!("SELECT json(x'{hex}')")).is_err(),
            "{hex}"
        );
    }
    assert_eq!(disk_rows(&disk,"SELECT json_valid(x'1C00',4),json_valid(x'1C00',8), json_error_position(x'1C00'), json_array(x'01'), json(jsonb_set(x'4C17611331','$.a',jsonb('[1,2]')))"),[vec![i(1),i(0),i(2),t("[true]"),t(r#"{"a":[1,2]}"#)]]);
    drop(disk);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn jsonb_keeps_numeric_tokens_until_sql_extraction() {
    let mut mem = MemoryDatabase::new();
    for (input, expected) in [
        (
            "[18446744073709551617,-0,-9223372036854775809,1.234567890123456789,9e999]",
            "[18446744073709551617,-0,-9223372036854775809,1.234567890123456789,9e999]",
        ),
        (
            "[1.e3,.5,+.2,-.3,-0x8000000000000000,0xffffffffffffffff,Inf,-Infinity]",
            "[1.0e3,0.5,0.2,-0.3,-9223372036854775808,18446744073709551615,9e999,-9e999]",
        ),
    ] {
        let sql =
            format!("SELECT json('{input}'),json(jsonb('{input}')),json_valid(jsonb('{input}'),8)");
        assert_eq!(
            mem_rows(&mut mem, &sql),
            [vec![t(expected), t(expected), i(1)]]
        );
    }
    assert_eq!(mem_rows(&mut mem,"SELECT json_type(jsonb('18446744073709551617')),jsonb_extract(jsonb('1.2500000'),'$'),json_valid('9e999'),json_valid('-.',2),json_valid('01',2),json_valid(x'362B2E31',8),json_valid(x'36496E66',8),json_valid(x'152E',8)"),[vec![t("integer"),Value::Real(1.25),i(1),i(0),i(0),i(0),i(0),i(0)]]);
}

#[test]
fn json_depth_bound_applies_to_empty_containers_text_binary_and_paths() {
    let mut db = MemoryDatabase::new();
    for (open, close, step) in [("[", "]", "[0]"), (r#"{"k":"#, "}", ".k")] {
        let at_limit = format!("{}0{}", open.repeat(1000), close.repeat(1000));
        let path = format!("{}{}", "$", step.repeat(1000));
        let sql=format!("SELECT json_valid('{at_limit}'),json_valid(jsonb('{at_limit}'),8),json_extract(jsonb('{at_limit}'),'{path}')");
        assert_eq!(mem_rows(&mut db, &sql), [vec![i(1), i(1), i(0)]]);
        let sql=format!("SELECT json_extract(json_set('{at_limit}','{path}',5),'{path}'),json_valid(json_remove('{at_limit}','{path}'))");
        assert_eq!(mem_rows(&mut db, &sql), [vec![i(5), i(1)]]);
        for middle in ["[]", "{}", "1"] {
            let invalid = format!("{}{}{}", open.repeat(1001), middle, close.repeat(1001));
            let sql = format!("SELECT json_valid('{invalid}'),json_valid('{invalid}',2)");
            assert_eq!(mem_rows(&mut db, &sql), [vec![i(0), i(0)]]);
        }
        let sql = format!("SELECT json_set('{{}}','{path}{step}',5)");
        assert!(db.execute_sql(&sql).is_err());
    }
    let empty = format!("{}{}", "[".repeat(1001), "]".repeat(1001));
    assert_eq!(
        mem_rows(&mut db, &format!("SELECT json_valid('{empty}')")),
        [vec![i(0)]]
    );
}

#[test]
fn json_edits_never_create_partial_paths_or_replace_json_null_ancestors() {
    let mut db = MemoryDatabase::new();
    for (input, path, expected) in [
        ("{}", "$.a[5]", "{}"),
        ("{}", "$.a[#-1]", "{}"),
        ("null", "$.a", "null"),
        ("[null]", "$[0].a", "[null]"),
        ("[]", "$[0][2]", "[]"),
        ("[]", "$[#-0]", "[1]"),
        ("{}", "$.a[#]", r#"{"a":[1]}"#),
        ("{}", "$.a[0].b", r#"{"a":[{"b":1}]}"#),
    ] {
        let sql = format!("SELECT json_set('{input}','{path}',1),json(jsonb_insert('{input}','{path}',1)),json_replace('{input}','{path}',1)");
        assert_eq!(
            mem_rows(&mut db, &sql),
            [vec![t(expected), t(expected), t(input)]],
            "{sql}"
        );
    }
}

#[test]
fn deep_json_round_trip_patch_and_extraction() {
    let mut db = MemoryDatabase::new();
    let doc = format!("{}0{}", r#"{"k":"#.repeat(1000), "}".repeat(1000));
    for expression in [
        format!("json_extract('{doc}','$')"),
        format!("json(jsonb_extract('{doc}','$'))"),
        format!("json_patch('{doc}','{doc}')"),
        format!("json_patch('{{}}','{doc}')"),
    ] {
        assert_eq!(
            mem_rows(&mut db, &format!("SELECT {expression}")),
            [vec![t(&doc)]]
        );
    }
    for sql in [
        format!("SELECT json_set('{{}}','$.nested',json('{doc}'))"),
        format!("SELECT jsonb_array(json('{doc}'))"),
        format!("SELECT jsonb_extract('{doc}','$','$.k')"),
        format!("SELECT json_group_array(json('{doc}'))"),
    ] {
        assert!(db.execute_sql(&sql).is_err(), "{}", &sql[..35]);
    }
}
