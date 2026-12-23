use rusql::catalog::Catalog;
use rusql::v2::disk_query::{query, DiskRead, RowScan};
use rusql::v2::spill::Config;
use rusql::{QueryLimits, QueryResult, Result, Row, Value};
use std::collections::BTreeMap;

struct Source {
    schema: Catalog,
    rows: BTreeMap<String, Vec<Row>>,
}
impl Source {
    fn from_catalog(mut catalog: Catalog) -> Self {
        let rows = catalog
            .tables
            .iter_mut()
            .map(|(name, table)| {
                for index in table.indexes.values_mut() {
                    index.map.clear();
                }
                (name.clone(), std::mem::take(&mut table.rows))
            })
            .collect();
        Self {
            schema: catalog,
            rows,
        }
    }
}
impl DiskRead for Source {
    fn catalog(&self) -> &Catalog {
        &self.schema
    }
    fn scan(&self, table: &str) -> Result<Box<dyn Iterator<Item = Result<(u64, Row)>> + '_>> {
        let rows = self.rows.get(&table.to_ascii_lowercase()).unwrap();
        Ok(Box::new(
            rows.iter()
                .enumerate()
                .map(|(id, row)| Ok((id as u64, row.clone()))),
        ))
    }
}
fn config() -> Config {
    Config {
        run_bytes: 1024,
        max_row_bytes: 1024 * 1024,
        merge_fan_in: 3,
    }
}
fn setup() -> Catalog {
    let mut catalog = Catalog::default();
    for statement in rusql::parser::parse_statements("CREATE TABLE p(id INT PRIMARY KEY,name TEXT); CREATE TABLE c(parent INT,n INT,tag TEXT); CREATE TABLE empty(n INT); INSERT INTO p VALUES(1,'a'),(2,'b'),(3,'c'); INSERT INTO c VALUES(1,10,'x'),(1,20,'x'),(2,30,'y'),(NULL,NULL,NULL)").unwrap() {
        rusql::exec::execute_stmt(&mut catalog, statement).unwrap();
    }
    catalog
}
fn equivalent(sql: &str) {
    let catalog = setup();
    let stmt = rusql::parser::parse_statements(sql).unwrap().pop().unwrap();
    let expected = rusql::exec::execute_stmt(&mut catalog.clone(), stmt).unwrap();
    let source = Source::from_catalog(catalog);
    assert!(source
        .schema
        .tables
        .values()
        .all(|table| table.rows.is_empty()));
    let result = query(&source, sql, &[], QueryLimits::default(), config()).unwrap();
    let actual = QueryResult::Select {
        columns: result.columns,
        rows: result
            .rows
            .iter()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap(),
    };
    assert_eq!(actual, expected, "{sql}");
}

#[test]
fn disk_reads_match_scalar_join_group_and_compound_dialect() {
    for sql in [
        "SELECT p.id,COALESCE(c.n,0),UPPER(p.name) FROM p LEFT JOIN c ON p.id=c.parent WHERE p.id>0 ORDER BY p.id,c.n DESC LIMIT 5 OFFSET 1",
        "SELECT p.id,COUNT(c.n),SUM(c.n),AVG(c.n),MIN(c.n),MAX(c.n) FROM p LEFT JOIN c ON p.id=c.parent GROUP BY p.id HAVING COUNT(*)>0 ORDER BY p.id DESC",
        "SELECT COUNT(*),COUNT(DISTINCT tag),SUM(DISTINCT n),AVG(DISTINCT n),MIN(n),MAX(n) FROM c",
        "SELECT COUNT(*),SUM(n),AVG(n),MIN(n),MAX(n) FROM empty",
        "SELECT DISTINCT tag FROM c ORDER BY tag DESC",
        "SELECT n AS value FROM c UNION ALL SELECT id FROM p UNION SELECT n FROM c ORDER BY value LIMIT 4 OFFSET 1",
        "SELECT CASE WHEN COUNT(*)>2 THEN SUM(n)+1 ELSE 1/0 END FROM c",
        "SELECT parent,(SELECT SUM(n) FROM c) FROM c GROUP BY parent ORDER BY parent",
        "SELECT parent,(SELECT COUNT(*) FROM empty) FROM c GROUP BY parent ORDER BY parent",
        "SELECT parent,CASE WHEN FALSE THEN SUM(1/0) ELSE COUNT(*) END FROM c GROUP BY parent ORDER BY parent",
        "SELECT COALESCE(1,SUM(1/0)),IFNULL(2,SUM(1/0)),SUM(CASE WHEN n>10 THEN n ELSE 0 END) FROM c",
        "SELECT COUNT(DISTINCT n),SUM(DISTINCT n),AVG(DISTINCT n) FROM c CROSS JOIN p",
        "SELECT EXISTS(SELECT 1,2 UNION ALL SELECT 3,4),EXISTS(SELECT 1,2 UNION SELECT 3,4 LIMIT 0)",
    ] { equivalent(sql); }
}

#[test]
fn disk_queries_keep_cte_scopes_derived_barriers_and_correlations() {
    for sql in [
        "WITH a(x) AS (SELECT id FROM p), b AS (SELECT x*2 AS n FROM a) SELECT a.n,b.n FROM b a JOIN b b ON a.n=b.n ORDER BY a.n",
        "SELECT p.id,(SELECT SUM(c.n) FROM c WHERE c.parent=p.id) AS total FROM p WHERE EXISTS(SELECT 1/0 FROM c WHERE c.parent=p.id) ORDER BY p.id",
        "SELECT p.id FROM p WHERE p.id IN (SELECT c.parent FROM c WHERE EXISTS(SELECT 1 WHERE c.parent=p.id)) ORDER BY p.id",
        "SELECT d.n,r.b FROM (SELECT 1 AS n UNION ALL SELECT 'text') d LEFT JOIN (SELECT 1 AS n,X'00FF' AS b) r ON d.n=r.n ORDER BY d.n",
        "SELECT (WITH z AS (SELECT p.id AS n) SELECT n FROM z) FROM p ORDER BY p.id",
        "WITH p(n) AS (SELECT 7) SELECT n,(WITH p(n) AS (SELECT 8) SELECT n FROM p) FROM p",
    ] { equivalent(sql); }
    let source = Source::from_catalog(setup());
    for sql in [
        "SELECT (SELECT d.n FROM (SELECT p.id AS n) d) FROM p",
        "SELECT (SELECT missing FROM c) FROM empty",
        "WITH a AS (SELECT * FROM b),b(n) AS (SELECT 1) SELECT 1",
        "SELECT (SELECT n FROM c)",
        "SELECT n FROM empty WHERE EXISTS(SELECT missing FROM c)",
    ] {
        assert!(
            query(&source, sql, &[], QueryLimits::default(), config()).is_err(),
            "{sql}"
        );
    }
}

#[test]
fn disk_parameters_and_distinct_retain_binary_and_null_values() {
    let source = Source::from_catalog(setup());
    let result = query(
        &source,
        "WITH c(n) AS (SELECT ?1 UNION ALL SELECT ?2) SELECT n FROM c UNION SELECT ?1 ORDER BY n",
        &[Value::Blob(vec![0, 255]), Value::Null],
        QueryLimits::default(),
        config(),
    )
    .unwrap();
    assert_eq!(
        result
            .rows
            .iter()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap(),
        vec![vec![Value::Null], vec![Value::Blob(vec![0, 255])]]
    );
}

#[test]
fn synthetic_large_source_aggregates_and_sorts_with_small_spill_runs() {
    struct Generated {
        schema: Catalog,
    }
    impl DiskRead for Generated {
        fn catalog(&self) -> &Catalog {
            &self.schema
        }
        fn scan(&self, _: &str) -> Result<Box<dyn Iterator<Item = Result<(u64, Row)>> + '_>> {
            Ok(Box::new((0..10_000u64).map(|id| {
                Ok((id, vec![Value::Integer((id % 97) as i64)]))
            })))
        }
    }
    let mut schema = Catalog::default();
    rusql::exec::execute_stmt(
        &mut schema,
        rusql::parser::parse_statements("CREATE TABLE t(n INT)")
            .unwrap()
            .pop()
            .unwrap(),
    )
    .unwrap();
    let source = Generated { schema };
    let result=query(&source,"WITH c AS (SELECT n FROM t) SELECT n,COUNT(*) AS count FROM c GROUP BY n ORDER BY n DESC LIMIT 2",&[],QueryLimits::default(),config()).unwrap();
    assert_eq!(
        result
            .rows
            .iter()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap(),
        vec![
            vec![Value::Integer(96), Value::Integer(103)],
            vec![Value::Integer(95), Value::Integer(103)]
        ]
    );
}

#[cfg(unix)]
#[test]
fn with_insert_select_keeps_disk_lexical_definitions() {
    let path = std::env::temp_dir().join(format!(
        "rusql-disk-query-with-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    {
        let mut db = rusql::v2::disk::Database::open(path.join("db")).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); WITH c(n) AS (SELECT 7 UNION ALL SELECT 8) INSERT INTO t SELECT n FROM c").unwrap();
        assert!(
            matches!(db.execute_sql("SELECT SUM(n) FROM t").unwrap().pop().unwrap(),QueryResult::Select{rows,..} if rows==vec![vec![Value::Integer(15)]])
        );
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn disk_query_limits_count_payload_and_pre_slice_compound_rows() {
    let source = Source::from_catalog(setup());
    let limits = QueryLimits {
        max_intermediate_bytes: 0,
        ..Default::default()
    };
    assert!(query(
        &source,
        "WITH c(n) AS (SELECT NULL) SELECT n FROM c",
        &[],
        limits,
        config()
    )
    .is_ok());
    let limits = QueryLimits {
        max_intermediate_rows: 1,
        ..Default::default()
    };
    assert!(query(
        &source,
        "SELECT 1 AS n UNION ALL SELECT 2 LIMIT 1",
        &[],
        limits,
        config()
    )
    .is_err());
}

#[test]
fn declared_index_probe_keeps_residual_predicates_and_parameter_values() {
    struct Indexed(Source);
    impl DiskRead for Indexed {
        fn catalog(&self) -> &Catalog {
            self.0.catalog()
        }
        fn scan(&self, _: &str) -> Result<RowScan<'_>> {
            Err(rusql::Error::new("full scan was used"))
        }
        fn probe(
            &self,
            table: &str,
            columns: &[String],
            key: &[Value],
        ) -> Result<Option<RowScan<'_>>> {
            assert_eq!(table, "p");
            assert_eq!(columns, ["id"]);
            assert_eq!(key, [Value::Integer(1)]);
            Ok(Some(Box::new(std::iter::once(Ok((
                1,
                vec![Value::Integer(1), Value::Text("a".into())],
            ))))))
        }
    }
    let source = Indexed(Source::from_catalog(setup()));
    for (sql, expected) in [
        (
            "SELECT name FROM p WHERE id=?1 AND name='a'",
            vec![vec![Value::Text("a".into())]],
        ),
        ("SELECT name FROM p q WHERE ?1=q.id AND q.name='b'", vec![]),
    ] {
        assert_eq!(
            query(
                &source,
                sql,
                &[Value::Integer(1)],
                QueryLimits::default(),
                config()
            )
            .unwrap()
            .rows
            .iter()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap(),
            expected
        );
    }
}

#[test]
fn disk_error_phases_preserve_where_projection_slice_and_order_precedence() {
    for sql in [
        "SELECT 1/0 FROM c WHERE 1/(n-20)>0",
        "SELECT 1/(n-20) FROM c ORDER BY 1/(n-10)",
        "SELECT n FROM c ORDER BY 1/(n-10) LIMIT -1",
        "SELECT 1/0 AS n UNION ALL SELECT 2 LIMIT -1",
        "SELECT SUM(name) FROM p",
    ] {
        let catalog = setup();
        let stmt = rusql::parser::parse_statements(sql).unwrap().pop().unwrap();
        let expected = rusql::exec::execute_stmt(&mut catalog.clone(), stmt).unwrap_err();
        let actual = query(
            &Source::from_catalog(catalog),
            sql,
            &[],
            QueryLimits::default(),
            config(),
        )
        .err()
        .expect("expected disk error");
        assert_eq!(actual.message, expected.message, "{sql}");
    }
}

#[test]
fn narrow_columns_and_scalar_aggregates_stream_past_wide_input_rows() {
    let path = std::env::temp_dir().join(format!("rusql-narrow-stream-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let mut db = rusql::Database::open(path.join("db")).unwrap();
    db.execute_batch("CREATE TABLE t(id INT, name TEXT COLLATE NOCASE, payload BLOB)")
        .unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..40).map(|id| {
            Ok(vec![
                Value::Integer(id),
                Value::Text(if id % 2 == 0 { "z" } else { "Y" }.into()),
                Value::Blob(vec![id as u8; 4096]),
            ])
        }),
    )
    .unwrap();
    db.set_spill_config(Config {
        run_bytes: 128,
        max_row_bytes: 384,
        merge_fan_in: 2,
    });
    let rows = |sql: &str| {
        db.query(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows("SELECT n.name, n.id, n.id FROM t AS n WHERE id>=37"),
        (37..40)
            .map(|id| vec![
                Value::Text(if id % 2 == 0 { "z" } else { "Y" }.into()),
                Value::Integer(id),
                Value::Integer(id)
            ])
            .collect::<Vec<_>>()
    );
    assert_eq!(rows("SELECT count(*),min(name),max(name),sum(id),avg(id),count(name) FILTER(WHERE id>9) FROM t"),[vec![Value::Integer(40),Value::Text("Y".into()),Value::Text("z".into()),Value::Integer(780),Value::Real(19.5),Value::Integer(30)]]);
    assert_eq!(
        rows("SELECT sum(id),count(*) FROM t WHERE id<0"),
        [vec![Value::Null, Value::Integer(0)]]
    );
    assert_eq!(
        rows("SELECT sum(id) FROM t WHERE length(payload)>0"),
        [vec![Value::Integer(780)]]
    );
    assert!(db.query("SELECT payload FROM t").is_err());
    assert!(db.query("SELECT sum(1/0) FROM t WHERE 0").is_ok());
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}
