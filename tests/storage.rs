use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusql::catalog::{Catalog, Table};
use rusql::{MemoryDatabase as Database, QueryResult, Value};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql_storage_{}_{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> &'static str {
    "RUSQL\nTABLE\ttold\nCOL\ttid\tINTEGER\t1\t1\t0\t-\nCOL\ttname\tTEXT\t0\t0\t0\ttdefault\nIDX\ttold_id_uniq\t1\ttid\nROW\ti1\tthello\nENDTABLE\n"
}

fn table() -> Table {
    Catalog::from_storage_string(fixture())
        .unwrap()
        .get_table("old")
        .unwrap()
        .clone()
}

#[test]
fn storage_roundtrip_preserves_schema_and_rows() {
    let cat = Catalog::from_storage_string(fixture()).unwrap();
    let encoded = cat.to_storage_string();
    assert!(encoded.starts_with("RUSQL\n"));
    let loaded = Catalog::from_storage_string(&encoded).unwrap();
    assert_eq!(loaded.to_storage_string(), encoded);
    let t = loaded.get_table("OLD").unwrap();
    assert_eq!(
        t.rows,
        vec![vec![Value::Integer(1), Value::Text("hello".into())]]
    );
    assert_eq!(
        t.indexes["old_id_uniq"].map[&vec![Value::Integer(1)]],
        vec![0]
    );
}

#[test]
fn storage_header_must_match_exactly() {
    assert_eq!(Catalog::default().to_storage_string(), "RUSQL\n");
    assert!(Catalog::from_storage_string("RUSQL\n").is_ok());
    for header in [
        "OTHER", "RUSQL 1", "RUSQL 2", "rusql", " RUSQL", "RUSQL ", "",
    ] {
        let data = format!("{header}\n");
        assert!(
            Catalog::from_storage_string(&data).is_err(),
            "accepted header {header:?}"
        );
    }
}

#[test]
fn quoted_identifiers_and_text_roundtrip_through_disk() {
    let dir = TempDir::new();
    let path = dir.path().join("quoted.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE \"table,\tline\nname\" (\"key,\tline\nname\" INTEGER PRIMARY KEY, \"value\\name\" TEXT);").unwrap();
    db.execute_sql("INSERT INTO \"table,\tline\nname\" VALUES (1, 'line\nnext\tvalue\\');")
        .unwrap();
    db.execute_sql(
        "CREATE INDEX \"index,\tline\nname\" ON \"table,\tline\nname\" (\"value\\name\");",
    )
    .unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    let results = reopened
        .execute_sql(
            "SELECT \"value\\name\" FROM \"table,\tline\nname\" WHERE \"key,\tline\nname\" = 1;",
        )
        .unwrap();
    assert_eq!(
        results,
        vec![QueryResult::Select {
            columns: vec!["value\\name".into()],
            rows: vec![vec![Value::Text("line\nnext\tvalue\\".into())]],
        }]
    );
}

#[test]
fn malformed_storage_records_are_rejected() {
    let cases = [
        "RUSQL\nTABLE\tta\nTABLE\ttb\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nENDTABLE\nTABLE\ttA\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nCOL\ttX\tINTEGER\t0\t0\t0\t-\nENDTABLE\n",
        "RUSQL\nTABLE\tta\textra\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t2\t0\t0\t-\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nROW\ti1\nCOL\tty\tINTEGER\t0\t0\t0\t-\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nIDX\tti\t0\ttx\nIDX\ttI\t0\ttx\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nIDX\tti\t0\ttmissing\nENDTABLE\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nIDX\tti\t0\ttx\ttx\nENDTABLE\n",
        "RUSQL\nTABLE\ti1\n",
        "RUSQL\nTABLE\tt\n",
        "RUSQL\nTABLE\tta\nCOL\ttx\tINTEGER\t0\t0\t0\t-\nROW\ti1\n",
    ];
    for data in cases {
        assert!(
            Catalog::from_storage_string(data).is_err(),
            "accepted malformed file: {data:?}"
        );
    }
}

#[test]
fn loading_revalidates_types_and_constraints() {
    for bad in [
        fixture().replace("ROW\ti1\tthello", "ROW\ttwrong\tthello"),
        fixture().replace("ROW\ti1\tthello", "ROW\t~\tthello"),
        fixture().replace("ROW\ti1\tthello", "ROW\ti1\tthello\nROW\ti1\ttother"),
        fixture().replace("IDX\ttold_id_uniq\t1\ttid\n", ""),
        fixture().replace("COL\ttid\tINTEGER\t1\t1", "COL\ttid\tINTEGER\t0\t1"),
        fixture().replace("ROW\ti1\tthello", "ROW\ti1"),
    ] {
        assert!(
            Catalog::from_storage_string(&bad).is_err(),
            "accepted: {bad}"
        );
    }
    // Defaults are coerced to the declared column type when loading.
    let converted_default = fixture().replace("INTEGER\t1\t1\t0\t-", "INTEGER\t1\t1\t0\tt42");
    assert_eq!(
        Catalog::from_storage_string(&converted_default)
            .unwrap()
            .get_table("old")
            .unwrap()
            .columns[0]
            .default,
        Some(Value::Integer(42))
    );
}

#[test]
fn invalid_public_mutations_are_errors_and_leave_rows_and_indexes_unchanged() {
    let mut t = table();
    let before = format!("{t:?}");
    for rows in [
        vec![vec![]],
        vec![vec![Value::Integer(2)]],
        vec![vec![Value::Text("wrong".into()), Value::Null]],
        vec![vec![Value::Null, Value::Null]],
        vec![
            vec![Value::Integer(2), Value::Null],
            vec![Value::Integer(1), Value::Null],
        ],
    ] {
        assert!(t.append_rows(rows).is_err());
        assert_eq!(format!("{t:?}"), before);
    }
    for updates in [
        vec![(5, vec![Value::Integer(2), Value::Null])],
        vec![(0, vec![])],
        vec![(0, vec![Value::Null, Value::Null])],
        vec![
            (0, vec![Value::Integer(2), Value::Null]),
            (0, vec![Value::Integer(3), Value::Null]),
        ],
    ] {
        assert!(t.apply_updates(updates).is_err());
        assert_eq!(format!("{t:?}"), before);
    }
    assert!(t.remove_rows(&HashSet::from([0, 1])).is_err());
    assert_eq!(format!("{t:?}"), before);
}

#[test]
fn failed_index_rebuild_preserves_existing_maps() {
    let mut t = table();
    t.rows.push(t.rows[0].clone());
    let before = format!("{:?}", t.indexes);
    assert!(t.rebuild_indexes().is_err());
    assert_eq!(format!("{:?}", t.indexes), before);
    t.rows[1].clear();
    assert!(t.rebuild_indexes().is_err());
    assert_eq!(format!("{:?}", t.indexes), before);
}

#[test]
fn saves_do_not_truncate_neighboring_tmp_files_or_the_target() {
    let dir = TempDir::new();
    let cat = Catalog::from_storage_string(fixture()).unwrap();
    let path = dir.path().join("database.db");
    let unrelated = dir.path().join("database.tmp");
    std::fs::write(&unrelated, "unrelated data").unwrap();
    cat.save_to(&path).unwrap();
    assert_eq!(
        std::fs::read_to_string(&unrelated).unwrap(),
        "unrelated data"
    );
    cat.save_to(&unrelated).unwrap();
    assert_eq!(
        Catalog::load_from(&unrelated).unwrap().to_storage_string(),
        cat.to_storage_string()
    );
    assert_eq!(
        Catalog::load_from(&path).unwrap().to_storage_string(),
        cat.to_storage_string()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn failed_rename_cleans_up_only_its_own_temporary_file() {
    let dir = TempDir::new();
    let target = dir.path().join("database.db");
    std::fs::create_dir(&target).unwrap();
    let unrelated = dir.path().join("database.tmp");
    std::fs::write(&unrelated, "keep").unwrap();
    let cat = Catalog::from_storage_string(fixture()).unwrap();
    assert!(cat.save_to(&target).is_err());
    assert!(target.is_dir());
    assert_eq!(std::fs::read_to_string(&unrelated).unwrap(), "keep");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn replacement_preserves_database_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let path = dir.path().join("database.db");
    let cat = Catalog::from_storage_string(fixture()).unwrap();
    cat.save_to(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    cat.save_to(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn loading_rejects_not_null_default_null_metadata() {
    let data = "RUSQL\nTABLE\ttt\nCOL\ttid\tINTEGER\t1\t0\t0\t~\nENDTABLE\n";
    assert!(Catalog::from_storage_string(data).is_err());
}

#[cfg(unix)]
#[test]
fn symlinked_lock_sidecar_is_rejected() {
    let dir = TempDir::new();
    let path = dir.path().join("database.db");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, b"").unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("database.db.lock")).unwrap();
    assert!(Database::open(&path).is_err());
}

#[test]
fn save_as_reuses_the_lock_for_another_spelling_of_the_open_file() {
    let dir = TempDir::new();
    let path = dir.path().join("database.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    // `..` makes this a different spelling of the file this connection already
    // locks. Saving must reuse that lock instead of acquiring it a second time.
    let spelled = dir
        .path()
        .join("..")
        .join(dir.path().file_name().unwrap())
        .join("database.db");
    assert_ne!(spelled, path);
    db.save_as(&spelled).unwrap();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        reopened.execute_sql("SELECT n FROM t ORDER BY n").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(1)], vec![Value::Integer(2)]],
        }]
    );
}
