use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rusql::catalog::Catalog;
use rusql::{MemoryDatabase as Database, QueryResult, Value};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql_recovery_{}_{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.join("database.db")
    }

    fn journal(&self) -> PathBuf {
        self.0.join("database.db.journal")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const LEGACY: &str = "RUSQL\nTABLE\tta\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti1\nENDTABLE\nTABLE\ttb\nCOL\ttn\tTEXT\t0\t0\t0\t-\nROW\ttkept\nENDTABLE\n";

#[test]
fn saved_files_detect_valid_row_mutations_and_complete_table_truncation() {
    let dir = TempDir::new();
    Catalog::from_storage_string(LEGACY)
        .unwrap()
        .save_to(&dir.path())
        .unwrap();
    let original = std::fs::read_to_string(dir.path()).unwrap();
    assert_eq!(original.lines().next(), Some("RUSQL"));
    assert!(Catalog::from_storage_string(&original).is_ok());
    let mutation = original.replace("ROW\ti1\n", "ROW\ti2\n");
    assert!(Catalog::from_storage_string(&mutation).is_err());
    let first_table_end = original.find("ENDTABLE\n").unwrap() + "ENDTABLE\n".len();
    assert!(Catalog::from_storage_string(&original[..first_table_end]).is_err());
    assert!(Catalog::from_storage_string(&(original + "garbage\n")).is_err());
}

#[test]
fn legacy_files_remain_readable_and_save_with_integrity_metadata() {
    let dir = TempDir::new();
    std::fs::write(dir.path(), LEGACY).unwrap();
    let cat = Catalog::load_from(&dir.path()).unwrap();
    assert_eq!(cat.to_storage_string(), LEGACY);
    cat.save_to(&dir.path()).unwrap();
    let saved = std::fs::read_to_string(dir.path()).unwrap();
    assert!(saved.starts_with("RUSQL\nSTORAGE\t1\t"));
    assert_eq!(
        Catalog::load_from(&dir.path()).unwrap().to_storage_string(),
        LEGACY
    );
    assert!(!dir.journal().exists());
}

#[test]
fn reopening_replays_a_committed_journal_and_recovery_is_repeatable() {
    let dir = TempDir::new();
    let old = Catalog::from_storage_string(LEGACY).unwrap();
    old.save_to(&dir.path()).unwrap();
    let old_file = std::fs::read(dir.path()).unwrap();
    let new = Catalog::from_storage_string(&LEGACY.replace("ROW\ti1\n", "ROW\ti9\n")).unwrap();
    new.save_to(&dir.path()).unwrap();
    let committed = std::fs::read(dir.path()).unwrap();
    std::fs::write(dir.journal(), &committed).unwrap();
    std::fs::write(dir.path(), &old_file).unwrap();
    for _ in 0..2 {
        let mut reopened = Database::open(dir.path()).unwrap();
        assert_eq!(
            reopened.execute_sql("SELECT n FROM a").unwrap(),
            vec![QueryResult::Select {
                columns: vec!["n".into()],
                rows: vec![vec![Value::Integer(9)]],
            }]
        );
        drop(reopened);
        assert!(!dir.journal().exists());
        assert_eq!(std::fs::read(dir.path()).unwrap(), committed);
    }
}

#[test]
fn invalid_journal_is_preserved_and_never_overwrites_the_main_file() {
    let dir = TempDir::new();
    Catalog::from_storage_string(LEGACY)
        .unwrap()
        .save_to(&dir.path())
        .unwrap();
    let old = std::fs::read(dir.path()).unwrap();
    std::fs::write(dir.journal(), b"RUSQL\nSTORAGE\t1\t2\t").unwrap();
    assert!(Database::open(dir.path()).is_err());
    assert_eq!(std::fs::read(dir.path()).unwrap(), old);
    assert!(dir.journal().exists());
}

#[cfg(unix)]
#[test]
fn symlinked_journal_is_rejected_without_touching_its_target() {
    let dir = TempDir::new();
    std::fs::write(dir.path(), LEGACY).unwrap();
    let target = dir.0.join("unrelated");
    std::fs::write(&target, LEGACY).unwrap();
    std::os::unix::fs::symlink(&target, dir.journal()).unwrap();
    assert!(Database::open(dir.path()).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), LEGACY);
    assert!(Catalog::from_storage_string(LEGACY)
        .unwrap()
        .save_to(&dir.path())
        .is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), LEGACY);
}

#[test]
fn save_as_failure_preserves_current_database_and_existing_destination() {
    let dir = TempDir::new();
    let mut db = Database::open(dir.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
        .unwrap();
    let original = std::fs::read(dir.path()).unwrap();
    let target = dir.0.join("copy.db");
    std::fs::write(&target, b"old destination").unwrap();
    let journal = dir.0.join("copy.db.journal");
    std::fs::write(&journal, b"RUSQL\nSTORAGE\t1\t").unwrap();
    assert!(db.save_as(&target).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"old destination");
    assert_eq!(std::fs::read(&journal).unwrap(), b"RUSQL\nSTORAGE\t1\t");
    assert_eq!(std::fs::read(dir.path()).unwrap(), original);
    db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
    drop(db);
    let mut reopened = Database::open(dir.path()).unwrap();
    assert_eq!(
        reopened.execute_sql("SELECT n FROM t ORDER BY n").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(1)], vec![Value::Integer(2)]],
        }]
    );
}
