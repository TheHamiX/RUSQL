<div align="center">

# 🦀 rusql

### A hand-built relational SQL engine, written from scratch in Rust

*Zero dependencies. Safe Rust. Follow SQL from text to results.*

[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Dependencies](https://img.shields.io/badge/dependencies-0-brightgreen)](Cargo.toml)
[![Safe Rust](https://img.shields.io/badge/unsafe-forbidden-red)](src/lib.rs)

**Lexer · Parser · AST · Catalog · Executor · Indexes · Transactions · Persistence**

</div>

[![CI](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml)

Current version: **0.2.0**.

A small SQL database engine built from scratch in safe Rust, with **no external dependencies**. Use it as an embedded library, an interactive shell, or a script runner. Tables live in memory and can be persisted to one local file.

## ✨ Why rusql?

A readable engine for exploring how SQL parsing, query execution, indexes and
transactions fit together. The implementation uses only the Rust standard
library, with `#![forbid(unsafe_code)]` enforced at compile time.

| Principle | Implementation |
| --- | --- |
| 🧩 Built from scratch | A handwritten lexer, parser and execution engine |
| 🔒 Safe by construction | No unsafe code or external dependencies |
| 📖 Easy to explore | Separate parsing, evaluation, schema and storage modules |
| ⚡ Indexed execution | Equality candidates and incremental row/index mutations |
| 💾 Durable file updates | Staged writes, file synchronization and atomic rename |
| 🤝 Coordinated access | Exclusive connection locks and shared transaction snapshots |

## 📑 Contents

- [Build and run](#build-and-run)
- [SQL example](#sql-example)
- [Embedded library](#embedded-library)
- [Supported dialect](#supported-dialect)
- [Schema changes](#schema-changes)
- [Interactive shell](#interactive-shell)
- [Architecture](#architecture)
- [Data model and indexes](#data-model-and-indexes)
- [Persistence and limits](#persistence-and-limits)
- [Security and concurrency](#security-and-concurrency)
- [Benchmarks](#benchmarks)
- [Development](#development)
- [Roadmap and contributions](#roadmap-and-contributions)
- [License](#license)

## Build and run

Requires Rust 1.89 or newer and Cargo.

```sh
cargo build --release
cargo run --release -- --help
cargo run --release -- app.db
```

The compiled program is `target/release/rusql`. Omitting the database path creates an in-memory database. Install locally with `cargo install --path .`.

Run SQL directly, from a file, or from stdin:

```sh
cargo run --release -- -e "SELECT 2 + 3 AS answer;"
cargo run --release -- app.db -f examples/demo.sql
printf 'SELECT COUNT(*) FROM users;\n' | target/release/rusql app.db
```

`-f -` reads stdin. Scripts print results without prompts, stop on the first error, and return a nonzero exit code. Separate statements with `;`; the final semicolon is optional. A script that leaves a transaction open fails instead of reporting success. Prior committed statements remain committed; wrap writes in `BEGIN`/`COMMIT` for one transaction.

## SQL example

```sql
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    active BOOLEAN DEFAULT TRUE
);
BEGIN;
INSERT INTO users (id, name) VALUES (1, 'Ada'), (2, 'Linus');
UPDATE users SET active = FALSE WHERE id = 2;
COMMIT;
SELECT name FROM users WHERE active = TRUE ORDER BY name;
```

## Embedded library

```rust
use rusql::{Database, QueryResult, Value};

fn main() -> rusql::Result<()> {
    let mut db = Database::new(); // or Database::open("app.db")?
    let results = db.execute_atomic(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
         INSERT INTO t VALUES (1, 'Ada');
         SELECT name FROM t WHERE id = 1;"
    )?;
    if let Some(QueryResult::Select { rows, .. }) = results.last() {
        assert_eq!(rows[0][0], Value::Text("Ada".into()));
    }
    Ok(())
}
```

`execute_sql` executes a parsed batch sequentially. `execute_atomic` either publishes the entire batch or leaves the prior state intact, writes the file once, and rejects transaction-control statements. Inside an existing transaction it restores the prior transaction state if the batch fails. `begin`, `commit`, and `rollback` are also available as Rust methods.

A failed file-backed autocommit write leaves memory and the previous file unchanged. A failed commit keeps the transaction active for retry or rollback. `SELECT` and read-only commits perform no writes. Explicit `save` and `save_as` save the **committed** catalog; pending transaction changes require `commit`.

## Supported dialect

| Area | Supported |
| --- | --- |
| Types | INTEGER (signed 64-bit), REAL (64-bit float), TEXT, BOOLEAN, NULL |
| Schema | CREATE/DROP TABLE, IF [NOT] EXISTS, ALTER TABLE RENAME / ADD COLUMN / DROP COLUMN, column PRIMARY KEY / UNIQUE / NOT NULL / constant DEFAULT |
| Indexes | CREATE [UNIQUE] INDEX, DROP INDEX [IF EXISTS], multiple columns, automatic PK/UNIQUE indexes |
| Writes | Multirow INSERT VALUES, UPDATE, DELETE; constraints checked before mutation |
| Queries | SELECT, aliases, `*` / `table.*`, DISTINCT, WHERE, INNER/LEFT/CROSS JOIN, GROUP BY, HAVING, ORDER BY ASC/DESC, LIMIT/OFFSET |
| Expressions | Arithmetic, comparison, AND/OR/NOT with three-valued NULL logic, concatenation `\|\|`, IS [NOT] NULL, [NOT] BETWEEN/IN/LIKE, CASE, CAST |
| Aggregates | COUNT, SUM, AVG, MIN, MAX; DISTINCT arguments, COUNT(*) |
| Functions | COALESCE, IFNULL, NULLIF, TYPEOF; LOWER/UPPER/LENGTH/CHAR_LENGTH/LEN, TRIM/LTRIM/RTRIM, SUBSTR/SUBSTRING, REPLACE, CONCAT; ABS, FLOOR/CEIL/CEILING, ROUND, SQRT, POWER/POW |
| Comments | `--` line comments, nested `/* block comments */` |
| Transactions | BEGIN / START TRANSACTION, COMMIT / END, ROLLBACK |

Parser recursion is limited to 64 levels and expression trees to depth 128; larger expressions return an error. SQL batches default to a 16 MiB byte limit; row count is not limited by these depth guards.

Names are ASCII case-insensitive, including quoted names; double quotes and backticks quote identifiers. Strings use single quotes, with doubled quotes for escaping (`'it''s'`). SQL NULL propagates through comparisons; WHERE keeps only true results. Boolean contexts also accept numeric/text truthiness. AND/OR, CASE, COALESCE and IFNULL evaluate only necessary branches. Unknown columns, invalid functions, nested aggregates and ungrouped aggregate projections fail even when input tables are empty.

Indexes accelerate equality predicates, including conjunctions and full composite keys. OR can use index candidates when both branches are indexable; complete predicates are still checked. Range scans, join indexes and a cost-based optimizer are not implemented. Results have no guaranteed ordering without ORDER BY. NULL sorts first ascending, last descending. Numeric equality avoids rounding large INTEGER values to REAL; signed zero compares equal, and NaN values form one stable collection key.

Unsupported syntax returns an error: subqueries, UNION, CTEs, foreign keys, CHECK, table-level/composite PRIMARY KEY, autoincrement, SQL parameters, type lengths/precision (such as VARCHAR(20)), window functions, ORDER BY ordinal positions and GROUP BY aliases. This is a deliberately bounded dialect, not a SQLite/PostgreSQL replacement.

## Schema changes

```sql
ALTER TABLE users ADD COLUMN email TEXT;
CREATE UNIQUE INDEX users_email ON users (email);
ALTER TABLE users RENAME COLUMN name TO full_name;
ALTER TABLE users RENAME TO customers;
DROP INDEX users_email ON customers;
ALTER TABLE customers DROP COLUMN email;
```

`COLUMN` is optional in ADD, DROP and RENAME COLUMN. Each ALTER statement performs one action. Names and typed constant defaults follow CREATE TABLE rules. Adding a column fills all existing rows with its default, or NULL if absent. A nonempty table needs a non-NULL default for a new NOT NULL column; UNIQUE/PRIMARY KEY backfills must satisfy uniqueness. Only one PRIMARY KEY column is supported.

You cannot drop the last column, a PRIMARY KEY/UNIQUE column, or a column referenced by any index. Drop user indexes first; constraint removal and CASCADE are not supported. Renames update every indexed column reference. Canonical constraint index names (`table_column_uniq`) follow the renamed table/column; custom index names remain unchanged. A conflicting index name rejects the whole rename.

Index names are local to their table. Bare `DROP INDEX name` works when that name resolves to one table; use `ON table` to disambiguate duplicates. `IF EXISTS` tolerates a missing index, but ambiguity and an explicitly missing table remain errors. Dropping an index cannot remove the last single-column unique index backing a PRIMARY KEY/UNIQUE column; a redundant unique backing index permits the drop.

Schema changes participate in BEGIN/COMMIT/ROLLBACK and `execute_atomic`, and use the existing staged file-write guarantees. `schema_text` preserves custom index definitions on replay, including indexes that replace generated constraint indexes. Schema operations stage a copy of the affected table and rebuild its indexes; they are not constant-time on large tables. The file header remains exactly `RUSQL`, with the existing record layout.

## Interactive shell

Statements can span lines; quoted/comment semicolons do not terminate them. Completed statements can be pasted together. Pending SQL is executed at EOF. Exiting with an active transaction warns and rolls it back.

| Command | Action |
| --- | --- |
| `\help` | Show usage |
| `\tables` | List tables |
| `\schema` | Print replayable table/default/index definitions |
| `\open path` | Open a different database; requires no active transaction |
| `\save [path]` | Save the committed catalog, optionally change its file path |
| `\reset` | Clear unfinished SQL |
| `\q` | Quit |

## Architecture

The database facade coordinates transactions and persistence around the SQL
execution pipeline:

```mermaid
flowchart LR
    SQL["SQL text"] --> Lexer["Lexer"]
    Lexer --> Parser["Parser"]
    Parser --> AST["AST"]
    AST --> Executor["Executor"]
    Executor --> Results["Query results"]
    Executor --> Eval["Expression evaluation"]
    Executor --> Catalog["Catalog and indexes"]
    Database["Database facade"] --> Executor
    Database --> Storage["Persistence and file lock"]
```

### Source map

| File | Responsibility |
| --- | --- |
| `src/lib.rs` | Public API and compile-time safety policy |
| `src/main.rs` | CLI, scripts and interactive shell |
| `src/lexer.rs` | Tokens, quoted text and comments |
| `src/parser.rs` | SQL grammar and nesting guards |
| `src/ast.rs` | Statements and expression nodes |
| `src/validate.rs` | Query binding and aggregate validation |
| `src/exec.rs` | DDL, DML and SELECT execution |
| `src/eval.rs` | Expressions, functions and SQL NULL semantics |
| `src/catalog.rs` | Tables, indexes, constraints and file format |
| `src/schema.rs` | Table migrations and index removal |
| `src/value.rs` | Values, coercion, ordering and encoding |
| `src/db.rs` | Transactions, atomic batches, input limits and locks |

Read the [architecture notes](docs/ARCHITECTURE.md) for execution details and
trade-offs.

## Data model and indexes

- A table stores rows in `Vec<Row>`, with each row a `Vec<Value>`.
- Indexes map keys to row positions using `BTreeMap<Vec<Value>, Vec<usize>>`.
- PRIMARY KEY and UNIQUE constraints have backing single-column unique indexes.
- Unique indexes permit repeated NULL values; PRIMARY KEY also requires NOT NULL.
- Index maps are derived from table rows and rebuilt when storage is loaded.
- INSERT and UPDATE maintain changed index entries; DELETE must also maintain row
  positions as rows are compacted.
- Indexed candidates always pass through the full predicate, preserving query
  correctness when only part of a condition is covered by an index.

## Persistence and limits

The file header is exactly `RUSQL`, followed by text records with encoded values and identifiers. Other file headers are rejected. Index maps are derived from rows and rebuilt on load. Invalid records, duplicate metadata and constraint violations are rejected. Files from earlier experimental formats need to be exported with their original executable before importing into this format.

Saves create an exclusive temporary file in the same directory, sync its contents and rename it over the target. New Unix files have mode `0600`; existing file permissions are retained. Parent-directory syncing is best effort after rename. `Database::open` holds an exclusive OS lock on a persistent `.lock` sidecar; competing opens fail immediately. Locks release when the connection drops or its process exits. Do not delete live lock sidecars. There is no WAL or MVCC.

The database and query intermediates fit in memory. BEGIN shares a snapshot until the first write; atomic write batches use copy-on-write catalogs; file-backed autocommit stages a clone and rewrites the entire file for each write. Batch writes in a transaction for better throughput. Joins are nested loops, and ORDER BY sorts materialized results before LIMIT. These limits are described further in [the architecture notes](docs/ARCHITECTURE.md).

## Security and concurrency

File-backed connections acquire an exclusive OS sidecar lock before loading the
catalog. A competing open returns an error; dropping the connection or exiting
the process releases its lock. Keep database files in a trusted directory and
never delete a sidecar while connections may be active.

`Limits` configures SQL and storage input bounds. Defaults are **16 MiB per SQL
batch** and **256 MiB per storage load**. These do not cap total query memory,
execution time or row count. Files are not encrypted and there is no built-in
authentication. Multiple concurrent writers and MVCC are not implemented.

For thread sharing, use one `Database` behind `Arc<Mutex<Database>>` and retain
the guard for the complete transaction. See the [security, performance and
concurrency guide](docs/HARDENING.md) for configuration and the locking contract.

## Benchmarks

Run the included workload on your own machine:

```sh
cargo run --release --example bench
```

It exercises inserts, indexed and scanned point lookups, and updates. Timing
depends on the machine, build and workload; historical numbers are not a promise
of current performance. BEGIN and read-only transactions share catalog snapshots;
the first write to shared data still copies the catalog. Group file-backed writes
in one transaction or atomic batch to avoid saving the whole file per statement.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo run --release --example bench
```

Regression tests cover NULL/numeric semantics, parser and CLI errors, schema binding, grouped queries, indexed/scanned equivalence, mutation atomicity, failed persistence, malformed storage and format validation. CI runs formatting, Clippy and tests on Linux, macOS and Windows.

[CHANGELOG.md](CHANGELOG.md) records the improvements, and [the roadmap](docs/ROADMAP.md) describes the remaining work. Local Graphify outputs live in `graphify-out/`; they and Cargo build artifacts are ignored by Git and are not included in the repository.

## Roadmap and contributions

See the [roadmap](docs/ROADMAP.md) for planned work and current boundaries, and
[CHANGELOG.md](CHANGELOG.md) for changes already delivered.

Bug reports, regression tests, SQL improvements, benchmarks and documentation
contributions are welcome through [issues](https://github.com/TheHamiX/RUSQL/issues)
and pull requests. Include a reproducible SQL example and expected behavior when
reporting a bug. You can also [sponsor the project](https://github.com/sponsors/TheHamiX).

## License

Licensed under GPL-3.0-only; see [LICENSE](LICENSE).

---

<div align="center">

*Built with 🦀 in Rust, from SQL text to durable data.*

</div>

See [Security, performance and concurrency](docs/HARDENING.md) for configurable input limits, file ownership, thread sharing and remaining resource limits.
