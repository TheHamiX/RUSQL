#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{cases, diagnostic, fixture, seed, Rng, TempDir, PATH_SEED};
use rusql::v2::disk::Database as DiskDatabase;
use rusql::{QueryResult, Value};

fn disk_rows(db: &mut DiskDatabase, sql: &str) -> Vec<Vec<Value>> {
    let results = db
        .execute_sql(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    match results.into_iter().last() {
        Some(QueryResult::Select { rows, .. }) => rows,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

#[test]
fn path_security_fuzz_target() {
    let target = "path_security";
    let seed = seed(PATH_SEED);
    let mut rng = Rng::new(seed);
    let count = cases(6);
    for case in 0..count {
        let temp = TempDir::new("paths");
        let diag = diagnostic(seed, target, case, "path cases");
        let directory = temp.path("a-directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(
            DiskDatabase::open(&directory).is_err(),
            "directory accepted as database; {diag}"
        );
        let missing = temp.path("missing").join("nested").join("db");
        assert!(
            DiskDatabase::open(&missing).is_err(),
            "missing parent accepted; {diag}"
        );
        let nested = temp.path("nested");
        std::fs::create_dir(&nested).unwrap();
        let dotted = nested.join("..").join("normal.db");
        {
            let mut db = DiskDatabase::open(&dotted)
                .unwrap_or_else(|error| panic!("{diag}: dotted path failed: {error}"));
            db.execute_sql(&format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES ({}, 'ok')",
                case + 1
            ))
            .unwrap_or_else(|error| panic!("{diag}: {error}"));
        }
        assert!(
            temp.path("normal.db").exists(),
            "dotted path escaped; {diag}"
        );
        {
            let mut reopened = DiskDatabase::open(temp.path("normal.db")).unwrap();
            assert_eq!(
                disk_rows(&mut reopened, "SELECT id, v FROM t ORDER BY id"),
                vec![vec![
                    Value::Integer(case as i64 + 1),
                    Value::Text("ok".into())
                ]],
                "{diag}"
            );
        }
        let names = ["پایگاه داده.db", "with space.db", "a.b.c.db", "dot.name.db"];
        let name = names[rng.below(names.len())];
        let unicode_path = temp.path(name);
        {
            let mut db = DiskDatabase::open(&unicode_path)
                .unwrap_or_else(|error| panic!("{diag}: filename {name:?} failed: {error}"));
            db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (7)")
                .unwrap_or_else(|error| panic!("{diag}: {name:?}: {error}"));
            assert_eq!(
                disk_rows(&mut db, "SELECT n FROM t"),
                vec![vec![Value::Integer(7)]],
                "{diag}"
            );
        }
        let mut reopened = DiskDatabase::open(&unicode_path).unwrap();
        assert_eq!(
            disk_rows(&mut reopened, "SELECT n FROM t"),
            vec![vec![Value::Integer(7)]],
            "{diag}"
        );
    }
}

#[test]
fn malformed_sqlite_security_fuzz_target() {
    let target = "malformed_sqlite_security";
    let seed = seed(PATH_SEED);
    let mut rng = Rng::new(seed);
    let fixed: [&[u8]; 4] = [
        b"",
        b"SQLite format 3\0",
        b"SQLite format 3\0short",
        b"not a sqlite database",
    ];
    let count = cases(8);
    for case in 0..count {
        let temp = TempDir::new("malformed-sqlite");
        let source = temp.path("source.sqlite");
        let destination = temp.path("imported.db");
        let bytes = if case < fixed.len() {
            fixed[case].to_vec()
        } else {
            let length = rng.below(1024);
            (0..length).map(|_| rng.byte()).collect()
        };
        std::fs::write(&source, &bytes).unwrap();
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!(
                "len={} head={:?}",
                bytes.len(),
                &bytes[..bytes.len().min(16)]
            ),
        );
        match DiskDatabase::import(&source, &destination) {
            Ok(_) => panic!("malformed SQLite accepted; {diag}"),
            Err(error) => assert!(!error.to_string().is_empty(), "empty import error; {diag}"),
        }
        assert_eq!(
            std::fs::read(&source).unwrap(),
            bytes,
            "malformed import changed source; {diag}"
        );
    }
    let temp = TempDir::new("sqlite-source-dir");
    let directory = temp.path("source-dir");
    std::fs::create_dir(&directory).unwrap();
    let destination = temp.path("imported.db");
    assert!(
        DiskDatabase::import(&directory, &destination).is_err(),
        "directory accepted as SQLite source"
    );
    let source = temp.path("source.sqlite");
    std::fs::copy(fixture("basic.sqlite"), &source).unwrap();
    let original = std::fs::read(&source).unwrap();
    let existing = temp.path("existing.db");
    std::fs::write(&existing, b"keep").unwrap();
    assert!(
        DiskDatabase::import(&source, &existing).is_err(),
        "existing destination overwritten"
    );
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep");
    assert_eq!(std::fs::read(&source).unwrap(), original);
}

#[cfg(unix)]
fn symlink_path(target: &std::path::Path, link: &std::path::Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(unix)]
#[test]
fn symlink_and_hardlink_security_fuzz_target() {
    use rusql::storage::wal::sidecar;
    let temp = TempDir::new("symlinks");
    let target = temp.path("real.db");
    {
        let mut db = DiskDatabase::open(&target).unwrap();
        db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1)")
            .unwrap();
    }
    let before = std::fs::read(&target).unwrap();
    let alias = temp.path("alias.db");
    symlink_path(&target, &alias);
    assert!(
        DiskDatabase::open(&alias).is_err(),
        "symlinked database path accepted"
    );
    assert_eq!(std::fs::read(&target).unwrap(), before);
    std::fs::remove_file(&alias).unwrap();
    assert!(DiskDatabase::open(&target).is_ok());

    let lock_path = temp.path("lock.db");
    let unrelated = temp.path("unrelated");
    std::fs::write(&unrelated, b"keep").unwrap();
    symlink_path(&unrelated, &sidecar(&lock_path, ".lock"));
    assert!(
        DiskDatabase::open(&lock_path).is_err(),
        "symlinked lock sidecar accepted"
    );
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");

    let pages_path = temp.path("pages.db");
    {
        let mut db = DiskDatabase::open(&pages_path).unwrap();
        db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1)")
            .unwrap();
    }
    let pages = sidecar(&pages_path, ".pages");
    let pages_target = temp.path("pages-target");
    std::fs::rename(&pages, &pages_target).unwrap();
    let pages_before = std::fs::read(&pages_target).unwrap();
    symlink_path(&pages_target, &pages);
    assert!(
        DiskDatabase::open(&pages_path).is_err(),
        "symlinked page sidecar accepted"
    );
    assert_eq!(std::fs::read(&pages_target).unwrap(), pages_before);

    let sqlite_source = temp.path("sqlite-source.sqlite");
    std::fs::copy(fixture("basic.sqlite"), &sqlite_source).unwrap();
    let sqlite_before = std::fs::read(&sqlite_source).unwrap();
    let sqlite_link = temp.path("sqlite-link.sqlite");
    symlink_path(&sqlite_source, &sqlite_link);
    let destination = temp.path("imported.db");
    assert!(
        DiskDatabase::import(&sqlite_link, &destination).is_err(),
        "symlinked SQLite source accepted"
    );
    assert_eq!(std::fs::read(&sqlite_source).unwrap(), sqlite_before);
    let dest_target = temp.path("dest-target");
    std::fs::write(&dest_target, b"keep").unwrap();
    let dest_link = temp.path("dest-link");
    symlink_path(&dest_target, &dest_link);
    assert!(
        DiskDatabase::import(&sqlite_source, &dest_link).is_err(),
        "symlinked import destination accepted"
    );
    assert_eq!(std::fs::read(&dest_target).unwrap(), b"keep");
    assert_eq!(std::fs::read(&sqlite_source).unwrap(), sqlite_before);

    let hard_target = temp.path("hard-real.db");
    {
        let mut db = DiskDatabase::open(&hard_target).unwrap();
        db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
    }
    let hard_before = std::fs::read(&hard_target).unwrap();
    let hard_alias = temp.path("hard-alias.db");
    std::fs::hard_link(&hard_target, &hard_alias).unwrap();
    assert!(
        DiskDatabase::open(&hard_alias).is_err(),
        "hardlinked database alias accepted"
    );
    assert_eq!(std::fs::read(&hard_target).unwrap(), hard_before);
    std::fs::remove_file(&hard_alias).unwrap();
    assert!(DiskDatabase::open(&hard_target).is_ok());
}
