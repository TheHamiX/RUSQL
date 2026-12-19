use rusql::catalog::Catalog;
use rusql::storage::wal::sidecar;
use rusql::v2::disk::Database;
use rusql::v2::disk_query::{query, DiskRead, RowScan};
use rusql::v2::spill::Config;
use rusql::{MemoryDatabase, QueryLimits, QueryResult, Result, Row, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusql-step4-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mem_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
        .unwrap()
    else {
        panic!("expected SELECT: {sql}");
    };
    rows
}

fn disk_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .map(|row| row.unwrap())
        .collect()
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

const INDEX_SEED: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT, c TEXT);
    CREATE INDEX ix_ab ON t(a, b);
    CREATE INDEX ix_c ON t(c);
    INSERT INTO t VALUES
        (1, 1, 10, 'x'), (2, 1, 20, 'y'), (3, 2, 10, 'z'), (4, 2, NULL, 'w'),
        (5, NULL, 5, 'n'), (6, 3, 30, 'q'), (7, 3, 30, 'r');";

#[test]
fn disk_planner_serves_composite_range_and_dml_queries_like_memory() {
    let dir = temp_dir("planner");
    let path = dir.join("app.disk");
    let mut mem = MemoryDatabase::new();
    mem.execute_sql(INDEX_SEED).unwrap();
    let mut disk = Database::open(&path).unwrap();
    disk.execute_atomic(INDEX_SEED).unwrap();
    for sql in [
        "SELECT id FROM t WHERE a = 1 AND b = 20 ORDER BY id",
        "SELECT id FROM t WHERE a = 1 ORDER BY id",
        "SELECT id FROM t WHERE a = 1 AND b > 10 ORDER BY id",
        "SELECT id FROM t WHERE a = 1 AND b >= 10 AND b < 30 ORDER BY id",
        "SELECT id FROM t WHERE a BETWEEN 2 AND 3 AND b <= 30 ORDER BY id",
        "SELECT id FROM t WHERE a > 1.5 AND a < 3 ORDER BY id",
        "SELECT id FROM t WHERE b = 10 ORDER BY id",
        "SELECT id FROM t WHERE a = 2 AND b IS NULL ORDER BY id",
        "SELECT id FROM t WHERE a <= 2 AND b >= 10 ORDER BY id",
        "SELECT id FROM t WHERE c = 'q' AND id > 0 ORDER BY id",
        "SELECT id FROM t WHERE id = 3",
        "SELECT id FROM t WHERE id >= 5 AND id < 7 ORDER BY id",
        "SELECT t.id, u.id FROM t JOIN t u ON t.a = u.a AND t.b = u.b WHERE t.a = 1 ORDER BY t.id, u.id",
        "SELECT t.id, u.id FROM t LEFT JOIN t u ON u.c = t.c AND u.id <> t.id ORDER BY t.id",
        "SELECT a, COUNT(*) FROM t WHERE a >= 1 GROUP BY a ORDER BY a",
    ] {
        assert_eq!(
            disk_rows(&disk, sql),
            mem_rows(&mut mem, sql),
            "read mismatch: {sql}"
        );
    }
    for sql in [
        "UPDATE t SET c = 'upd' WHERE a = 1 AND b >= 20",
        "DELETE FROM t WHERE a = 2 AND b = 10",
        "UPDATE t SET b = 31 WHERE id = 7",
        "DELETE FROM t WHERE b < 6 AND c = 'n'",
    ] {
        let expected = mem.execute_sql(sql).unwrap().pop().unwrap();
        let actual = disk.execute_sql(sql).unwrap().pop().unwrap();
        assert_eq!(actual, expected, "DML result mismatch: {sql}");
    }
    assert_eq!(
        disk_rows(&disk, "SELECT id, a, b, c FROM t ORDER BY id"),
        mem_rows(&mut mem, "SELECT id, a, b, c FROM t ORDER BY id")
    );
    drop(disk);
    std::fs::remove_dir_all(&dir).unwrap();
}

struct PanicScan {
    schema: Catalog,
    rows: BTreeMap<String, Vec<Row>>,
}
impl PanicScan {
    fn new(catalog: Catalog) -> Self {
        let rows = catalog
            .tables
            .iter()
            .map(|(name, table)| (name.clone(), table.rows.clone()))
            .collect();
        Self {
            schema: catalog,
            rows,
        }
    }
    fn positions(&self, table: &str, columns: &[String]) -> Vec<usize> {
        let definition = self.schema.get_table(table).unwrap();
        columns
            .iter()
            .map(|name| definition.column_index(name).unwrap())
            .collect()
    }
}
impl DiskRead for PanicScan {
    fn catalog(&self) -> &Catalog {
        &self.schema
    }
    fn scan(&self, _: &str) -> Result<RowScan<'_>> {
        Err(rusql::Error::new("full scan was used"))
    }
    fn probe(&self, table: &str, columns: &[String], key: &[Value]) -> Result<Option<RowScan<'_>>> {
        let positions = self.positions(table, columns);
        let key = key.to_vec();
        let rows = self.rows.get(&table.to_ascii_lowercase()).unwrap();
        Ok(Some(Box::new(rows.iter().enumerate().filter_map(
            move |(id, row)| {
                let ok = positions
                    .iter()
                    .zip(&key)
                    .all(|(&position, wanted)| &row[position] == wanted);
                ok.then(|| Ok((id as u64, row.clone())))
            },
        ))))
    }
    fn range_probe(
        &self,
        table: &str,
        columns: &[String],
        key: &[Value],
        range_column: &str,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> Result<Option<RowScan<'_>>> {
        let positions = self.positions(table, columns);
        let position = self.positions(table, std::slice::from_ref(&range_column.to_string()))[0];
        let key = key.to_vec();
        let lower = lower.cloned();
        let upper = upper.cloned();
        let rows = self.rows.get(&table.to_ascii_lowercase()).unwrap();
        Ok(Some(Box::new(rows.iter().enumerate().filter_map(
            move |(id, row)| {
                let ok = positions
                    .iter()
                    .zip(&key)
                    .all(|(&position, wanted)| &row[position] == wanted)
                    && lower.as_ref().is_none_or(|(value, inclusive)| {
                        let ordering = row[position].cmp(value);
                        ordering == std::cmp::Ordering::Greater
                            || (ordering == std::cmp::Ordering::Equal && *inclusive)
                    })
                    && upper.as_ref().is_none_or(|(value, inclusive)| {
                        let ordering = row[position].cmp(value);
                        ordering == std::cmp::Ordering::Less
                            || (ordering == std::cmp::Ordering::Equal && *inclusive)
                    });
                ok.then(|| Ok((id as u64, row.clone())))
            },
        ))))
    }
}
fn config() -> Config {
    Config {
        run_bytes: 1024,
        max_row_bytes: 1024 * 1024,
        merge_fan_in: 3,
    }
}

#[test]
fn disk_planner_uses_probe_and_range_probe_paths() {
    let mut catalog = Catalog::default();
    for statement in rusql::parser::parse_statements(
        "CREATE TABLE t(a INT, b INT); CREATE INDEX ix_ab ON t(a, b); INSERT INTO t VALUES (1, 10), (1, 20), (2, 10), (1, NULL);",
    )
    .unwrap()
    {
        rusql::exec::execute_stmt(&mut catalog, statement).unwrap();
    }
    let source = PanicScan::new(catalog);
    let rows = |sql: &str| -> Vec<Row> {
        query(&source, sql, &[], QueryLimits::default(), config())
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows
            .iter()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(
        rows("SELECT b FROM t WHERE a = 1 ORDER BY b"),
        vec![
            vec![Value::Null],
            vec![Value::Integer(10)],
            vec![Value::Integer(20)]
        ]
    );
    assert_eq!(
        rows("SELECT b FROM t WHERE a = 1 AND b > 10 ORDER BY b"),
        vec![vec![Value::Integer(20)]]
    );
    assert_eq!(
        rows("SELECT b FROM t WHERE a = 1 AND b BETWEEN 10 AND 20 ORDER BY b"),
        vec![vec![Value::Integer(10)], vec![Value::Integer(20)]]
    );
    // No usable leading index column: the planner must choose the full scan,
    // which this source deliberately rejects.
    assert!(query(
        &source,
        "SELECT b FROM t WHERE b = 10",
        &[],
        QueryLimits::default(),
        config()
    )
    .is_err());
}

fn page_file(path: &Path) -> PathBuf {
    sidecar(path, ".pages")
}

#[test]
fn disk_long_index_keys_use_digests_and_scanned_ranges() {
    let dir = temp_dir("long-keys");
    let path = dir.join("app.disk");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE big(id INTEGER PRIMARY KEY, payload BLOB);
         CREATE UNIQUE INDEX ix_payload ON big(payload);
         CREATE TABLE mix(id INT PRIMARY KEY, tag TEXT);
         CREATE INDEX ix_tag ON mix(tag);",
    )
    .unwrap();
    let long_blob = |tag: u8| Value::Blob(vec![tag; 400]);
    let long_text = Value::Text("z".repeat(100));
    for (id, tag) in [(1u8, 0x10u8), (2, 0x20), (3, 0x30)] {
        db.execute_params(
            "INSERT INTO big VALUES (?, ?)",
            &[Value::Integer(id as i64), long_blob(tag)],
        )
        .unwrap();
    }
    for (id, tag) in [
        (1i64, Value::Text("short".into())),
        (2, long_text.clone()),
        (3, Value::Text("alpha".into())),
    ] {
        db.execute_params("INSERT INTO mix VALUES (?, ?)", &[Value::Integer(id), tag])
            .unwrap();
    }
    let rows = |sql: &str, values: &[Value]| -> Vec<Row> {
        db.query_params(sql, values)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .map(|row| row.unwrap())
            .collect()
    };
    // Equality probes match digested long keys; the full predicate rechecks.
    assert_eq!(
        rows(
            "SELECT id FROM big WHERE payload = ? ORDER BY id",
            &[long_blob(0x20)]
        ),
        vec![vec![Value::Integer(2)]]
    );
    // Range scans on an index holding digests fall back to a full scan.
    assert_eq!(
        rows(
            "SELECT id FROM big WHERE payload >= ? ORDER BY id",
            &[long_blob(0x20)]
        ),
        vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        rows("SELECT id FROM mix WHERE tag = 'short'", &[]),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows("SELECT id FROM mix WHERE tag >= 'b' ORDER BY id", &[]),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id FROM mix WHERE tag = 'alpha'"),
        vec![vec![Value::Integer(3)]]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn disk_reuses_freed_pages_without_breaking_pinned_snapshots() {
    let dir = temp_dir("reuse");
    let path = dir.join("app.disk");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE r(id INTEGER PRIMARY KEY, v TEXT); CREATE INDEX ix_v ON r(v);
         INSERT INTO r VALUES (1, 'seed');",
    )
    .unwrap();
    for i in 0..15 {
        db.execute_params(
            "UPDATE r SET v = ? WHERE id = 1",
            &[t(&format!("value-{i:03}"))],
        )
        .unwrap();
    }
    let early = std::fs::metadata(page_file(&path)).unwrap().len();
    let snapshot = db.snapshot().unwrap();
    for i in 15..40 {
        db.execute_params(
            "UPDATE r SET v = ? WHERE id = 1",
            &[t(&format!("value-{i:03}"))],
        )
        .unwrap();
    }
    // A live snapshot pins the old pages; its data must stay intact.
    let old: Vec<Row> = snapshot
        .query("SELECT v FROM r")
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(old, vec![vec![t("value-014")]]);
    let pinned = std::fs::metadata(page_file(&path)).unwrap().len();
    assert!(pinned > early, "a pinned snapshot must prevent page reuse");
    drop(snapshot);
    for i in 40..80 {
        db.execute_params(
            "UPDATE r SET v = ? WHERE id = 1",
            &[t(&format!("value-{i:03}"))],
        )
        .unwrap();
    }
    let settled = std::fs::metadata(page_file(&path)).unwrap().len();
    for i in 80..200 {
        db.execute_params(
            "UPDATE r SET v = ? WHERE id = 1",
            &[t(&format!("value-{i:03}"))],
        )
        .unwrap();
    }
    let reused = std::fs::metadata(page_file(&path)).unwrap().len();
    // Tombstones left by indexed deletes/splits account for a few pages, but
    // reuse must stop the linear growth seen while the snapshot was pinned.
    assert!(
        reused <= settled + 16 * 4096,
        "released pages must be reused in place: early={early}, pinned={pinned}, settled={settled}, after={reused}"
    );
    assert_eq!(
        disk_rows(&db, "SELECT v FROM r WHERE id = 1"),
        vec![vec![t("value-199")]]
    );
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT v FROM r WHERE v = 'value-199'"),
        vec![vec![t("value-199")]]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn disk_incremental_commit_persists_metadata_and_rows() {
    let dir = temp_dir("commit");
    let path = dir.join("app.disk");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE k(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
         CREATE TABLE m(id INT PRIMARY KEY, v INT);
         INSERT INTO m VALUES (1, 1);",
    )
    .unwrap();
    db.set_metadata("step4-meta", b"kept".to_vec()).unwrap();
    for i in 0..25 {
        db.execute_sql("INSERT INTO k(v) VALUES ('r')").unwrap();
        db.execute_params("UPDATE m SET v = ? WHERE id = 1", &[Value::Integer(i)])
            .unwrap();
    }
    let receipt = db
        .execute_params("UPDATE m SET v = 99 WHERE id = 1", &[])
        .unwrap();
    assert!(matches!(receipt, QueryResult::Command { .. }));
    let seq_before = db.snapshot().unwrap().commit_seq();
    db.execute_sql("UPDATE m SET v = 100 WHERE id = 1").unwrap();
    assert!(db.snapshot().unwrap().commit_seq() > seq_before);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.metadata("step4-meta").unwrap(), Some(b"kept".to_vec()));
    assert_eq!(
        disk_rows(&db, "SELECT COUNT(*) FROM k"),
        vec![vec![Value::Integer(25)]]
    );
    assert_eq!(
        disk_rows(&db, "SELECT v FROM m WHERE id = 1"),
        vec![vec![Value::Integer(100)]]
    );
    // AUTOINCREMENT metadata still advances after row-only commits and reopen.
    db.execute_sql("INSERT INTO k(v) VALUES ('last')").unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id FROM k ORDER BY id DESC LIMIT 1"),
        vec![vec![Value::Integer(26)]]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
