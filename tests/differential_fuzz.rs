#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{
    cases, diagnostic, fixture, seed, Rng, TempDir, SQLITE_FIXTURE_SEED, SQL_EVAL_SEED,
    TRANSACTION_SEED,
};
use rusql::v2::disk::Database as DiskDatabase;
use rusql::{MemoryDatabase, QueryResult, Value};

const SETUP: &str = "
CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT, s TEXT);
INSERT INTO t VALUES
  (1, 1, 2, 'alpha'), (2, NULL, 3, 'Beta'), (3, 1, NULL, NULL),
  (4, -5, 0, ''), (5, 10, 10, 'سلام'), (6, 2, 2, 'a_b%');
CREATE TABLE u(id INTEGER PRIMARY KEY, a INT, s TEXT);
INSERT INTO u VALUES (1, 1, 'one'), (2, 2, 'two'), (3, NULL, 'three'), (4, 1, NULL);
";

fn legacy_outcome(
    db: &mut MemoryDatabase,
    sql: &str,
) -> std::result::Result<Vec<QueryResult>, String> {
    db.execute_sql(sql).map_err(|error| error.to_string())
}

fn resident_outcome(
    db: &mut rusql::v2::MemoryDatabase,
    sql: &str,
) -> std::result::Result<Vec<QueryResult>, String> {
    db.execute_sql(sql).map_err(|error| error.to_string())
}

fn disk_outcome(db: &mut DiskDatabase, sql: &str) -> std::result::Result<Vec<QueryResult>, String> {
    db.execute_sql(sql).map_err(|error| error.to_string())
}

fn num_atom(rng: &mut Rng) -> String {
    let atoms = [
        "a",
        "b",
        "id",
        "0",
        "1",
        "2",
        "-1",
        "3",
        "7",
        "NULL",
        "ABS(a)",
        "COALESCE(a, 0)",
        "IFNULL(b, 1)",
        "NULLIF(a, b)",
        "LENGTH(s)",
        "IIF(a IS NULL, 0, a)",
    ];
    (*rng.pick(&atoms)).to_string()
}

fn num_expr(rng: &mut Rng, depth: u8) -> String {
    if depth == 0 {
        return num_atom(rng);
    }
    match rng.below(7) {
        0 => format!("(-{})", num_expr(rng, depth - 1)),
        1 => format!(
            "({} + {})",
            num_expr(rng, depth - 1),
            num_expr(rng, depth - 1)
        ),
        2 => format!(
            "({} - {})",
            num_expr(rng, depth - 1),
            num_expr(rng, depth - 1)
        ),
        3 => format!(
            "({} * {})",
            num_expr(rng, depth - 1),
            num_expr(rng, depth - 1)
        ),
        4 => format!("({} / 2)", num_expr(rng, depth - 1)),
        5 => format!("({} % 2)", num_expr(rng, depth - 1)),
        _ => num_atom(rng),
    }
}

fn text_atom(rng: &mut Rng) -> String {
    let atoms = [
        "s",
        "'alpha'",
        "'Beta'",
        "''",
        "'سلام'",
        "NULL",
        "LOWER(s)",
        "UPPER(s)",
        "TRIM(s)",
        "COALESCE(s, 'x')",
        "IFNULL(s, 'x')",
        "REPLACE(s, 'a', 'b')",
        "SUBSTR(s, 1, 2)",
        "TYPEOF(a)",
        "QUOTE(s)",
    ];
    (*rng.pick(&atoms)).to_string()
}

fn text_expr(rng: &mut Rng, depth: u8) -> String {
    if depth == 0 {
        return text_atom(rng);
    }
    match rng.below(4) {
        0 => format!(
            "({} || {})",
            text_expr(rng, depth - 1),
            text_expr(rng, depth - 1)
        ),
        1 => format!("UPPER({})", text_expr(rng, depth - 1)),
        2 => format!("COALESCE({}, 'x')", text_expr(rng, depth - 1)),
        _ => text_atom(rng),
    }
}

fn predicate(rng: &mut Rng, depth: u8) -> String {
    if depth > 0 && rng.below(3) != 0 {
        return match rng.below(4) {
            0 => format!(
                "({} AND {})",
                predicate(rng, depth - 1),
                predicate(rng, depth - 1)
            ),
            1 => format!(
                "({} OR {})",
                predicate(rng, depth - 1),
                predicate(rng, depth - 1)
            ),
            2 => format!("(NOT {})", predicate(rng, depth - 1)),
            _ => format!(
                "({} AND ({} = {}))",
                predicate(rng, depth - 1),
                num_expr(rng, 0),
                num_expr(rng, 0)
            ),
        };
    }
    let left = num_expr(rng, 0);
    let right = num_expr(rng, 0);
    match rng.below(9) {
        0 => format!("({left} = {right})"),
        1 => format!("({left} <> {right})"),
        2 => format!("({left} < {right})"),
        3 => format!("({left} <= {right})"),
        4 => format!(
            "({left} BETWEEN {} AND {})",
            num_expr(rng, 0),
            num_expr(rng, 0)
        ),
        5 => format!("({left} IN (0, 1, 2, NULL))"),
        6 => format!("({} LIKE 'a%')", text_expr(rng, 0)),
        7 => format!("({} IS NULL)", text_expr(rng, 0)),
        _ => format!("({} IS NOT NULL)", text_expr(rng, 0)),
    }
}

fn generate_query(rng: &mut Rng) -> String {
    let first = num_expr(rng, 1);
    let second = num_expr(rng, 1);
    let text = text_expr(rng, 1);
    let left = predicate(rng, 1);
    let right = predicate(rng, 1);
    let limit = rng.below(5);
    let offset = rng.below(4);
    match rng.below(10) {
        0 => format!("SELECT {first}, {second}, {text} FROM t WHERE {left} ORDER BY id"),
        1 => format!("SELECT id, {first} AS v FROM t WHERE {left} ORDER BY v, id"),
        2 => format!(
            "SELECT {text} AS label, COUNT(*) AS c FROM t WHERE {left} GROUP BY {text} HAVING COUNT(*) > {} ORDER BY label",
            rng.below(2)
        ),
        3 => format!(
            "SELECT DISTINCT {first} AS v FROM t WHERE {left} ORDER BY 1 DESC LIMIT {limit} OFFSET {offset}"
        ),
        4 => format!(
            "SELECT COUNT(*), SUM({first}), AVG({first}), MIN({text}), MAX({text}) FROM t WHERE {left}"
        ),
        5 => format!(
            "SELECT t.id, u.id FROM t JOIN u ON t.a = u.a WHERE {left} ORDER BY t.id, u.id"
        ),
        6 => format!(
            "SELECT t.id, u.id FROM t LEFT JOIN u ON t.a = u.a WHERE {left} ORDER BY t.id, u.id"
        ),
        7 => format!(
            "SELECT {first} AS v FROM t WHERE {left} UNION SELECT {second} AS v FROM t WHERE {right} ORDER BY v"
        ),
        8 => format!(
            "SELECT a AS k, COUNT(*) AS c FROM t WHERE {left} GROUP BY a ORDER BY k"
        ),
        _ => format!(
            "SELECT {first} AS n FROM t WHERE {left} ORDER BY n LIMIT {limit} OFFSET {offset}"
        ),
    }
}

fn invalid_query(rng: &mut Rng) -> String {
    let templates = [
        "SELECT missing FROM t",
        "SELECT a / 0 FROM t",
        "SELECT SUM(s) FROM t",
        "SELECT * FROM missing_table",
        "SELECT a FROM t ORDER BY missing",
        "SELECT a FROM t WHERE a =",
    ];
    (*rng.pick(&templates)).to_string()
}

#[test]
fn sql_evaluation_fuzz_target() {
    let target = "sql_evaluation";
    let seed = seed(SQL_EVAL_SEED);
    let mut rng = Rng::new(seed);
    let temp = TempDir::new("sql-eval");
    let mut legacy = MemoryDatabase::new();
    let mut resident = rusql::v2::MemoryDatabase::new();
    let mut disk = DiskDatabase::open(temp.path("eval.db")).unwrap();
    legacy.execute_sql(SETUP).unwrap();
    resident.execute_sql(SETUP).unwrap();
    disk.execute_sql(SETUP).unwrap();
    let count = cases(120);
    for case in 0..count {
        let query = if rng.below(8) == 0 {
            invalid_query(&mut rng)
        } else {
            generate_query(&mut rng)
        };
        let diag = diagnostic(seed, target, case, &format!("query={query:?}"));
        let legacy_result = legacy_outcome(&mut legacy, &query);
        let resident_result = resident_outcome(&mut resident, &query);
        let disk_result = disk_outcome(&mut disk, &query);
        assert_eq!(
            legacy_result, resident_result,
            "legacy memory and v2 memory diverged; {diag}"
        );
        assert_eq!(
            resident_result, disk_result,
            "v2 memory and disk diverged; {diag}"
        );
        if let Err(error) = &legacy_result {
            assert!(!error.is_empty(), "empty error message; {diag}");
        }
    }
}

const FIXTURE_QUERIES: &[(&str, &[&str])] = &[
    (
        "basic.sqlite",
        &[
            "SELECT id, name, score, active, data FROM users ORDER BY id",
            "SELECT id, user_id, body, created FROM notes ORDER BY id",
            "SELECT name, body FROM user_notes ORDER BY body",
            "SELECT COUNT(*) FROM users",
        ],
    ),
    (
        "overflow.sqlite",
        &[
            "SELECT COUNT(*), MIN(id), MAX(id) FROM big",
            "SELECT id, label FROM big WHERE id <= 15 ORDER BY id",
            "SELECT id, payload FROM big WHERE id IN (1, 3, 13, 215) ORDER BY id",
            "SELECT id, x, y, z, w, q FROM nums ORDER BY id",
            "SELECT a, b, c FROM pairs ORDER BY a, b",
        ],
    ),
    ("utf16le.sqlite", &["SELECT id, txt FROM t ORDER BY id"]),
    ("utf16be.sqlite", &["SELECT id, txt FROM t ORDER BY id"]),
    ("wal.sqlite", &["SELECT id, v FROM w ORDER BY id"]),
    ("empty.sqlite", &["SELECT 1"]),
];

#[test]
fn sqlite_fixture_differential() {
    let target = "sqlite_fixture_differential";
    let seed = seed(SQLITE_FIXTURE_SEED);
    let mut rng = Rng::new(seed);
    let mut fixtures = FIXTURE_QUERIES.to_vec();
    rng.shuffle(&mut fixtures);
    for (name, queries) in fixtures {
        let original = std::fs::read(fixture(name)).unwrap();
        let temp = TempDir::new("sqlite-diff");
        let source = temp.path("source.sqlite");
        let destination = temp.path("imported.db");
        std::fs::copy(fixture(name), &source).unwrap();
        let diag = diagnostic(seed, target, 0, &format!("fixture={name}"));
        let mut disk = DiskDatabase::import(&source, &destination).unwrap_or_else(|error| {
            panic!("{diag}: import failed: {error}");
        });
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "import modified its source; {diag}"
        );
        let mut dump = Vec::new();
        disk.dump_sql(&mut dump)
            .unwrap_or_else(|error| panic!("{diag}: dump failed: {error}"));
        let dump = String::from_utf8(dump).unwrap();
        let mut reference = MemoryDatabase::new();
        if !dump.trim().is_empty() {
            reference
                .restore_sql(&dump)
                .unwrap_or_else(|error| panic!("{diag}: reference restore failed: {error}"));
        }
        for query in queries {
            let diag = diagnostic(
                seed,
                target,
                0,
                &format!("fixture={name} query={query:?} dump_bytes={}", dump.len()),
            );
            let expected = legacy_outcome(&mut reference, query);
            let actual = disk_outcome(&mut disk, query);
            assert_eq!(expected, actual, "SQLite fixture diverged; {diag}");
        }
    }
}

fn state(
    disk: &mut DiskDatabase,
    resident: &mut rusql::v2::MemoryDatabase,
    diag: &str,
) -> Vec<Vec<Value>> {
    let sql = "SELECT id, v FROM t ORDER BY id";
    let disk_result = disk.execute_sql(sql).map_err(|e| e.to_string());
    let resident_result = resident.execute_sql(sql).map_err(|e| e.to_string());
    assert_eq!(resident_result, disk_result, "state mismatch; {diag}");
    let results = disk_result.unwrap_or_else(|error| panic!("{diag}: {error}"));
    match results.into_iter().last() {
        Some(QueryResult::Select { rows, .. }) => rows,
        other => panic!("expected SELECT state, got {other:?}; {diag}"),
    }
}

fn value_literal(rng: &mut Rng) -> String {
    match rng.below(5) {
        0 => "NULL".to_string(),
        1 => "''".to_string(),
        2 => "'alpha'".to_string(),
        3 => "'سلام'".to_string(),
        _ => format!("'v{}'", rng.below(100)),
    }
}

#[test]
fn randomized_transaction_sequences_match_resident_reference() {
    let target = "randomized_transactions";
    let seed = seed(TRANSACTION_SEED);
    let sequences = cases(4);
    for sequence in 0..sequences {
        let sequence_seed = seed ^ (sequence as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut rng = Rng::new(sequence_seed);
        let temp = TempDir::new("transactions");
        let path = temp.path("tx.db");
        let mut disk = DiskDatabase::open(&path).unwrap();
        let mut resident = rusql::v2::MemoryDatabase::new();
        let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)";
        disk.execute_sql(setup).unwrap();
        resident.execute_sql(setup).unwrap();
        let mut in_transaction = false;
        let mut savepoints: Vec<String> = Vec::new();
        let steps = 20 + rng.below(20);
        for step in 0..steps {
            let diag = diagnostic(
                seed,
                target,
                sequence,
                &format!("sequence_seed={sequence_seed} step={step} in_transaction={in_transaction} savepoints={savepoints:?}"),
            );
            let choice = if !in_transaction {
                match rng.below(4) {
                    0 => 0, // begin
                    1 => 3, // savepoint starts a transaction
                    2 => 6, // INSERT OR REPLACE autocommit
                    _ => 7, // UPDATE autocommit
                }
            } else {
                match rng.below(10) {
                    0 => 1,                           // commit
                    1 => 2,                           // rollback
                    2 => 3,                           // savepoint
                    3 if !savepoints.is_empty() => 4, // release
                    4 if !savepoints.is_empty() => 5, // rollback to
                    5 => 6,                           // insert or replace
                    6 => 7,                           // update
                    7 => 9,                           // delete
                    _ => 6,
                }
            };
            match choice {
                0 => {
                    let first = disk.begin().map_err(|e| e.to_string());
                    let second = resident.begin().map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    in_transaction = true;
                }
                1 => {
                    let first = disk.commit().map(|_| ()).map_err(|e| e.to_string());
                    let second = resident.commit().map(|_| ()).map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    in_transaction = false;
                    savepoints.clear();
                }
                2 => {
                    let first = disk.rollback().map_err(|e| e.to_string());
                    let second = resident.rollback().map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    in_transaction = false;
                    savepoints.clear();
                }
                3 => {
                    let name = format!("s{}", savepoints.len());
                    let first = disk.savepoint(&name).map_err(|e| e.to_string());
                    let second = resident.savepoint(&name).map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    in_transaction = true;
                    savepoints.push(name);
                }
                4 => {
                    let name = savepoints[rng.below(savepoints.len())].clone();
                    let first = disk.release_savepoint(&name).map_err(|e| e.to_string());
                    let second = resident.release_savepoint(&name).map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    let index = savepoints.iter().rposition(|saved| saved == &name).unwrap();
                    savepoints.truncate(index);
                }
                5 => {
                    let name = savepoints[rng.below(savepoints.len())].clone();
                    let first = disk.rollback_to_savepoint(&name).map_err(|e| e.to_string());
                    let second = resident
                        .rollback_to_savepoint(&name)
                        .map_err(|e| e.to_string());
                    assert_eq!(second, first, "{diag}");
                    assert!(first.is_ok(), "{diag}");
                    let index = savepoints.iter().rposition(|saved| saved == &name).unwrap();
                    savepoints.truncate(index + 1);
                }
                6 | 7 | 9 => {
                    let id = rng.range(1, 7);
                    let value = value_literal(&mut rng);
                    let sql = match choice {
                        7 => format!("UPDATE t SET v = {value} WHERE id = {id}"),
                        9 => format!("DELETE FROM t WHERE id = {id}"),
                        _ => format!("INSERT OR REPLACE INTO t VALUES ({id}, {value})"),
                    };
                    let first = disk_outcome(&mut disk, &sql);
                    let second = resident_outcome(&mut resident, &sql);
                    assert_eq!(second, first, "DML diverged: {sql}; {diag}");
                    assert!(first.is_ok(), "DML failed: {sql}; {diag}");
                }
                other => panic!("unexpected transaction choice {other}; {diag}"),
            }
            assert_eq!(
                disk.in_transaction(),
                resident.in_transaction(),
                "transaction flag mismatch; {diag}"
            );
            state(&mut disk, &mut resident, &diag);
        }
        let diag = diagnostic(
            seed,
            target,
            sequence,
            &format!("sequence end sequence_seed={sequence_seed}"),
        );
        if in_transaction {
            if rng.below(2) == 0 {
                assert!(disk.commit().is_ok(), "{diag}");
                assert!(resident.commit().is_ok(), "{diag}");
            } else {
                assert!(disk.rollback().is_ok(), "{diag}");
                assert!(resident.rollback().is_ok(), "{diag}");
            }
        }
        let expected = state(&mut disk, &mut resident, &diag);
        drop(disk);
        let mut reopened = DiskDatabase::open(&path).unwrap();
        let reopened_rows = match reopened
            .execute_sql("SELECT id, v FROM t ORDER BY id")
            .unwrap_or_else(|error| panic!("{diag}: {error}"))
            .into_iter()
            .last()
        {
            Some(QueryResult::Select { rows, .. }) => rows,
            other => panic!("expected SELECT after reopen, got {other:?}; {diag}"),
        };
        assert_eq!(reopened_rows, expected, "reopen mismatch; {diag}");
    }
}
