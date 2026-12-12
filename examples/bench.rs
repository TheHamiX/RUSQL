//! Release-mode benchmark: `cargo run --release --example bench`.
//!
//! Reports wall-clock time for the operations that dominate real use:
//! inserts, point lookups with and without an index, and updates.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use rusql::{MemoryDatabase as Database, QueryResult, Value};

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

// Each loop performs the same exact row checks and checksum arithmetic.
fn checked_lookup(result: QueryResult, id: i64) -> u64 {
    let QueryResult::Select { rows, .. } = result else {
        panic!("expected SELECT");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), 2);
    assert_eq!(rows[0][0], Value::Integer(id));
    let amount = (id - 1) as f64 + 0.5;
    assert_eq!(rows[0][1], Value::Real(amount));
    (id as u64).wrapping_add(amount.to_bits())
}

fn compare_prepared(db: &mut Database) {
    // Same template, bindings, 22k-row database and 2k operations for both paths.
    // Data generation and parsing the reusable handle are outside both timers.
    let sql = "SELECT id, amount FROM bench WHERE id = ?1";
    let ids: Vec<i64> = (0..2_000).map(|n| n * 7 + 1).collect();
    let bindings: Vec<[Value; 1]> = ids.iter().map(|id| [Value::Integer(*id)]).collect();
    let expected = ids.iter().fold(0_u64, |sum, id| {
        sum.wrapping_add((*id as u64).wrapping_add(((*id - 1) as f64 + 0.5).to_bits()))
    });
    db.set_statement_cache_capacity(0);
    let prepared = db.prepare(sql).unwrap();
    let mut parsed_checksum = 0_u64;
    let start = Instant::now();
    for (id, values) in ids.iter().zip(&bindings) {
        let result = db.execute_params(sql, values).unwrap();
        parsed_checksum = parsed_checksum.wrapping_add(checked_lookup(result, *id));
    }
    report(
        "Bound PK, parse included (2k queries, cache off)",
        start.elapsed(),
        ids.len(),
    );
    let mut prepared_checksum = 0_u64;
    let start = Instant::now();
    for (id, values) in ids.iter().zip(&bindings) {
        let result = db.execute_prepared(&prepared, values).unwrap();
        prepared_checksum = prepared_checksum.wrapping_add(checked_lookup(result, *id));
    }
    report(
        "Bound PK, reusable prepared (same 2k queries)",
        start.elapsed(),
        ids.len(),
    );
    assert_eq!(parsed_checksum, expected);
    assert_eq!(prepared_checksum, expected);
    println!("    -> matching exact checksums: {parsed_checksum} / {prepared_checksum}");
    println!("    Single host observations; no distribution or guaranteed speedup.");
    db.set_statement_cache_capacity(32);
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

    compare_prepared(&mut db);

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

    // --- nested-loop join against a small dimension table ---
    db.execute_sql("CREATE TABLE tier (tier INTEGER PRIMARY KEY, label TEXT);")
        .unwrap();
    let mut tier_sql = String::from("INSERT INTO tier VALUES ");
    for n in 0..20 {
        if n > 0 {
            tier_sql.push(',');
        }
        tier_sql.push_str(&format!("({n}, 'tier {n}')"));
    }
    tier_sql.push(';');
    db.execute_sql(&tier_sql).unwrap();

    let start = Instant::now();
    let r = db
        .execute_sql("SELECT COUNT(*), SUM(b.amount) FROM bench b JOIN tier t ON b.grp = t.tier;")
        .unwrap();
    report(
        "JOIN 21.8k rows x 20 tiers (436k pair attempts)",
        start.elapsed(),
        1,
    );
    let QueryResult::Select { rows, .. } = &r[0] else {
        panic!("expected SELECT");
    };
    assert_eq!(rows[0][0], Value::Integer(4_360));
    println!("    -> {rows:?}");

    let start = Instant::now();
    db.execute_sql("SELECT id FROM bench ORDER BY amount DESC LIMIT 10;")
        .unwrap();
    report("ORDER BY amount (22k rows, LIMIT 10)", start.elapsed(), 1);

    let start = Instant::now();
    let r = db
        .execute_sql("SELECT COUNT(*) FROM bench WHERE id > 20000;")
        .unwrap();
    report("SELECT COUNT(*) PK range (> 20000)", start.elapsed(), 1);
    println!("    -> {r:?}");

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
        let inserts: Vec<String> = (1_000..1_500)
            .map(|n| format!("INSERT INTO t VALUES ({n}, 'v{n}');"))
            .collect();
        let start = Instant::now();
        for sql in &inserts {
            fdb.execute_sql(sql).unwrap();
        }
        report(
            "INSERT file DB, 1-row stmts (1.5k rows on disk)",
            start.elapsed(),
            500,
        );
    }
    let start = Instant::now();
    drop(Database::open(&path).unwrap());
    report("Open/reload file DB (1.5k rows)", start.elapsed(), 1);
    let _ = std::fs::remove_file(&path);
}
