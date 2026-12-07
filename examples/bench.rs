//! Release-mode benchmark: `cargo run --release --example bench`.
//!
//! Reports wall-clock time for the operations that dominate real use:
//! inserts, point lookups with and without an index, and updates.

use std::time::{Duration, Instant};

use rusql::Database;

const ROWS: usize = 20_000;
const GROUPS: i64 = 100;

fn report(label: &str, elapsed: Duration, ops: usize) {
    let total_ms = elapsed.as_secs_f64() * 1e3;
    println!(
        "{label:<52} {total_ms:>9.2} ms   {:>9.2} µs/op",
        total_ms * 1e3 / ops as f64
    );
}

fn timed<F: FnMut()>(label: &str, ops: usize, mut f: F) {
    let start = Instant::now();
    for _ in 0..ops {
        f();
    }
    report(label, start.elapsed(), ops);
}

fn main() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE bench (id INTEGER PRIMARY KEY, grp INTEGER, name TEXT, amount REAL);",
    )
    .unwrap();

    // --- inserts, 200 rows per statement, SQL built up front ---
    let batch = 200;
    let mut batches = Vec::new();
    for start in (0..ROWS).step_by(batch) {
        let mut sql = String::from("INSERT INTO bench VALUES ");
        for i in start..(start + batch).min(ROWS) {
            if i > start {
                sql.push(',');
            }
            sql.push_str(&format!(
                "({}, {}, 'n{}', {}.5)",
                i + 1,
                i as i64 % GROUPS,
                i,
                i
            ));
        }
        sql.push(';');
        batches.push(sql);
    }
    let mut i = 0;
    timed(
        "INSERT 20k rows (200-row statements)",
        batches.len(),
        || {
            db.execute_sql(&batches[i]).unwrap();
            i += 1;
        },
    );

    // --- inserts, one row per statement ---
    let singles: Vec<String> = (ROWS..ROWS + 2_000)
        .map(|n| {
            format!(
                "INSERT INTO bench VALUES ({}, {}, 'n{}', {}.5);",
                n + 1,
                n as i64 % GROUPS,
                n,
                n
            )
        })
        .collect();
    let mut i = 0;
    timed("INSERT 2k rows (1-row statements)", singles.len(), || {
        db.execute_sql(&singles[i]).unwrap();
        i += 1;
    });

    // --- point lookup via PRIMARY KEY index ---
    let pk_queries: Vec<String> = (0..2_000)
        .map(|n| format!("SELECT amount FROM bench WHERE id = {};", n * 7 + 1))
        .collect();
    let mut i = 0;
    timed(
        "SELECT by PK index (2k point lookups)",
        pk_queries.len(),
        || {
            db.execute_sql(&pk_queries[i]).unwrap();
            i += 1;
        },
    );

    // --- same lookup on an unindexed TEXT column: full scan ---
    let name_queries: Vec<String> = (0..20)
        .map(|n| format!("SELECT amount FROM bench WHERE name = 'n{}';", n * 997))
        .collect();
    let mut i = 0;
    timed(
        "SELECT by unindexed TEXT (20 full scans)",
        name_queries.len(),
        || {
            db.execute_sql(&name_queries[i]).unwrap();
            i += 1;
        },
    );

    let start = Instant::now();
    db.execute_sql("CREATE INDEX idx_name ON bench (name);")
        .unwrap();
    report("CREATE INDEX on 22k rows", start.elapsed(), 1);

    let mut i = 0;
    timed(
        "SELECT by indexed TEXT (2k point lookups)",
        pk_queries.len(),
        || {
            db.execute_sql(&name_queries[i % name_queries.len()])
                .unwrap();
            i += 1;
        },
    );

    // --- updates ---
    let updates: Vec<String> = (0..200)
        .map(|n| {
            format!(
                "UPDATE bench SET amount = amount + 1 WHERE id = {};",
                n * 101 + 1
            )
        })
        .collect();
    let mut i = 0;
    timed("UPDATE 1 row by PK (200 statements)", updates.len(), || {
        db.execute_sql(&updates[i]).unwrap();
        i += 1;
    });

    let deletes: Vec<String> = (0..200)
        .map(|n| format!("DELETE FROM bench WHERE id = {};", n * 97 + 2))
        .collect();
    let mut i = 0;
    timed("DELETE 1 row by PK (200 statements)", deletes.len(), || {
        db.execute_sql(&deletes[i]).unwrap();
        i += 1;
    });

    let start = Instant::now();
    db.execute_sql("UPDATE bench SET amount = amount + 0.5;")
        .unwrap();
    report("UPDATE all 22k rows", start.elapsed(), 1);

    // --- scans, aggregation, sorting ---
    let start = Instant::now();
    let r = db
        .execute_sql("SELECT COUNT(*), SUM(amount) FROM bench;")
        .unwrap();
    report("SELECT COUNT(*), SUM(amount) full scan", start.elapsed(), 1);
    println!("    -> {r:?}");

    let start = Instant::now();
    let r = db
        .execute_sql("SELECT grp, COUNT(*) AS n, AVG(amount) FROM bench GROUP BY grp;")
        .unwrap();
    report("GROUP BY 100 groups", start.elapsed(), 1);
    println!(
        "    -> {} groups",
        match &r[0] {
            rusql::QueryResult::Select { rows, .. } => rows.len(),
            _ => 0,
        }
    );

    let start = Instant::now();
    db.execute_sql("SELECT id FROM bench ORDER BY amount DESC LIMIT 10;")
        .unwrap();
    report("ORDER BY amount (22k rows, LIMIT 10)", start.elapsed(), 1);

    // --- file-backed autocommit: every statement rewrites the whole file ---
    let path = std::env::temp_dir().join(format!("rusql_bench_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut fdb = Database::open(&path).unwrap();
        fdb.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
            .unwrap();
        for n in 0..1_000 {
            fdb.execute_sql(&format!("INSERT INTO t VALUES ({n}, 'v{n}');"))
                .unwrap();
        }
        let start = Instant::now();
        for n in 1_000..1_500 {
            fdb.execute_sql(&format!("INSERT INTO t VALUES ({n}, 'v{n}');"))
                .unwrap();
        }
        report(
            "INSERT file DB, 1-row stmts (1.5k rows on disk)",
            start.elapsed(),
            500,
        );
    }
    let _ = std::fs::remove_file(&path);
}
