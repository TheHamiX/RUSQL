# rusql

[![CI](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml)

Current version: **0.2.0**.

A small SQL database engine built from scratch in safe Rust, with **no external dependencies**. Use it as an embedded library, an interactive shell, or a script runner. Tables live in memory and can be persisted to one local file.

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

## Persistence and limits

The file header is exactly `RUSQL`, followed by text records with encoded values and identifiers. Other file headers are rejected. Index maps are derived from rows and rebuilt on load. Invalid records, duplicate metadata and constraint violations are rejected. Files from earlier experimental formats need to be exported with their original executable before importing into this format.

Saves create an exclusive temporary file in the same directory, sync its contents and rename it over the target. New Unix files have mode `0600`; existing file permissions are retained. Parent-directory syncing is best effort after rename. `Database::open` holds an exclusive OS lock on a persistent `.lock` sidecar; competing opens fail immediately. Locks release when the connection drops or its process exits. Do not delete live lock sidecars. There is no WAL or MVCC.

The database and query intermediates fit in memory. BEGIN shares a snapshot until the first write; atomic write batches use copy-on-write catalogs; file-backed autocommit stages a clone and rewrites the entire file for each write. Batch writes in a transaction for better throughput. Joins are nested loops, and ORDER BY sorts materialized results before LIMIT. These limits are described further in [the architecture notes](docs/ARCHITECTURE.md).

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

Licensed under GPL-3.0-only; see [LICENSE](LICENSE).

See [Security, performance and concurrency](docs/HARDENING.md) for configurable input limits, file ownership, thread sharing and remaining resource limits.
