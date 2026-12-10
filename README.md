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
| ⚡ Indexed execution | Equality and range candidates plus incremental row/index mutations |
| 💾 Durable file updates | Staged writes, file synchronization and atomic rename |
| 🤝 Coordinated access | Exclusive connection locks and shared transaction snapshots |

## 📑 Contents

- [Build and run](#build-and-run)
- [SQL example](#sql-example)
- [Embedded library](#embedded-library)
- [Parameters and prepared statements](#parameters-and-prepared-statements)
- [Binary values](#binary-values)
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

## Parameters and prepared statements

Bind Rust `Value`s without interpolating them into SQL. A prepared handle owns
shared, immutable syntax; it does not borrow a database and can be cloned or used
with another database. Schema names and constraints are resolved on every
execution, including after DDL and rollback. Preparation accepts exactly one
nonempty statement (a trailing semicolon is allowed); it does not validate schema.

```rust
use rusql::{Database, QueryResult, Value};

fn main() -> rusql::Result<()> {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE files (id INTEGER PRIMARY KEY, payload BLOB);")?;
    let insert = db.prepare("INSERT INTO files VALUES (?1, ?2)")?;
    db.execute_prepared(&insert, &[Value::Integer(1), Value::Blob(vec![0, 255])])?;
    let find = db.prepare_cached("SELECT payload FROM files WHERE id = :id")?;
    assert_eq!(find.parameter_count(), 1);
    assert_eq!(find.parameter_name(1), Some(":id"));
    assert_eq!(find.parameter_index(":id"), Some(1));
    let QueryResult::Select { rows, .. } =
        db.execute_prepared_named(&find, &[(":id", Value::Integer(1))])?
    else { panic!("expected SELECT") };
    assert_eq!(rows, vec![vec![Value::Blob(vec![0, 255])]]);
    Ok(())
}
```

For repeated INSERT and SELECT with changing positional/named values and binary
data, run `cargo run --example prepared` ([source](examples/prepared.rs)).

| Method | Behavior |
| --- | --- |
| `prepare(&self, sql)` | Parse one statement without populating the cache |
| `prepare_cached(&mut self, sql)` | Reuse or cache parsed syntax for exact SQL text |
| `execute_prepared(&mut self, &handle, &[Value])` | Execute using positional slots; returns one `QueryResult` |
| `execute_prepared_named(&mut self, &handle, &[(&str, Value)])` | Execute using exact parameter names; returns one `QueryResult` |
| `execute_params(&mut self, sql, &[Value])` / `execute_named(&mut self, sql, &[(&str, Value)])` | Cached preparation followed by bound execution of one statement |
| `set_statement_cache_capacity(&mut self, usize)` | Change entry limit and immediately evict excess entries; zero disables caching |
| `clear_statement_cache(&mut self)` | Remove all cached entries |

Placeholder rules:

- `?` allocates the next slot after the highest allocated index. `?NNN` selects
  that explicit 1-based slot, with leading zeroes allowed. Indices must be
  1 through 32,766; zero, overflow and larger indices are errors.
- `:name`, `@name`, `$name` allocate the next slot; repeated identical names share
  it. Names are case-sensitive and include the prefix: `:x`, `@x`, `$x` and `:X`
  are distinct. A name starts with an alphabetic character or `_`, followed by
  alphanumeric characters, `_` or `$` (Unicode letters/digits are accepted).
- `parameter_count()` is the highest slot index, including unused sparse gaps.
  Positional values must fill every slot through that index, including gaps
  (use `Value::Null` for unused gaps). Named execution requires every **used**
  slot to have a name; an anonymous/numbered-only slot requires positional use.
- `parameter_name(index)` and `parameter_index(name)` are 1-based and return
  `None` for invalid/unknown indices or names. Anonymous, numbered-only and gap
  slots have no name. A later numbered alias preserves an existing name:
  `:x, ?1` has count 1 and name `:x`; `?1, ?01` has count 1 and no name.
  Name lookup includes exact prefix and case; numbered tokens are not names.
- Missing, extra, unknown and duplicate bindings fail before execution or
  mutation. Explicit NULL is a supplied value. Quoted text and comments do not
  allocate slots. All parameters are checked, including skipped branches and
  empty-table queries. Legacy `execute_sql`/`execute_atomic` reject unbound
  parameters across the entire batch before running its first statement.
- Parameters are value expressions, including predicates, projections,
  arithmetic, JOIN ON, aggregate arguments, INSERT/UPDATE values and LIMIT/OFFSET.
  They cannot replace identifiers, types or DDL defaults. Slot identity governs
  expression equality (`?1` equals `?01`); projection labels retain their SQL
  spelling across executions. An integer bound to `ORDER BY ?` stays a value
  expression, rather than becoming an ordinal position.

The per-database LRU cache defaults to **32 entries** and has a fixed **1 MiB
aggregate SQL-text byte budget**, even if the entry capacity is raised. Larger
valid statements execute uncached, subject to `Limits.max_sql_bytes`. SQL text is
an exact key (including whitespace/case/comments). Only the AST and metadata are
cached: no bound values, schema bindings, executable plans or results. Schema or
binding errors are checked on execution, so a cached AST is no guarantee of a
successful execution. Eviction/clearing does not invalidate live handles. The SQL
byte budget does not bound all AST memory or handles retained by callers.

## Binary values

Declare `BLOB`, use `Value::Blob(Vec<u8>)`, or write an adjacent `X'...'`/`x'...'`
hex literal. Hex digits are case-insensitive; odd-length and nonhex literals fail
before execution. `X''`, NULL and empty TEXT are distinct.

```sql
CREATE TABLE assets (id INTEGER PRIMARY KEY, data BLOB DEFAULT X'00FF');
INSERT INTO assets (id) VALUES (1);
SELECT TYPEOF(data), LENGTH(data), SUBSTR(data, 2, 1) FROM assets;
-- blob, 2, X'FF'
SELECT CAST('hello' AS BLOB), CAST(X'6869' AS TEXT);
```

BLOB column assignment accepts only BLOB or NULL; implicit text/numeric/boolean
conversion is rejected. TEXT columns also reject BLOB without an explicit CAST.
`CAST(TEXT AS BLOB)` encodes UTF-8; `CAST(BLOB AS TEXT)` validates UTF-8 and errors
on invalid bytes. BLOB-to-numeric/boolean casts are errors. `TYPEOF` returns
`blob`; `LENGTH` (and its aliases) counts bytes; `SUBSTR`/`SUBSTRING` slices bytes
using the same 1-based/negative-start rules as text. Text transformations, LIKE,
concatenation and arithmetic reject binary operands. Comparisons, grouping,
DISTINCT, MIN/MAX, NULL-handling functions, defaults, constraints and indexes
support binary values. Binary ordering is lexicographic by byte, with its own
type rank after TEXT; equality, ordering and hashing agree.

Shell/schema output and the infallible `Value::to_text()` render canonical
uppercase `X'HEX'` diagnostic literals. This rendering is not an implicit SQL
text cast. Storage retains the exact `RUSQL` header and existing records, adding
an `x` value tag with validated hex (written lowercase). Existing files remain
readable; binary data including zero bytes and invalid UTF-8 round trips exactly.
Schema export emits replayable BLOB declarations and hex defaults. **Older readers
cannot read files containing BLOB column types or `x` values** and reject them;
this is not SQLite file compatibility. New `Value::Blob`, `DataType::Blob`,
parameter AST/token and BLOB token variants may require downstream exhaustive
matches to be updated.

## Supported dialect

| Area | Supported |
| --- | --- |
| Types | INTEGER (signed 64-bit), REAL (64-bit float), TEXT, BOOLEAN, BLOB, NULL |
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

Indexes accelerate equality predicates, including conjunctions and full composite keys. Single-column indexes also restrict `<`, `<=`, `>` and `>=` predicates (either operand order, literals or bound parameters) to their key range. OR can use index candidates when both branches are indexable; complete predicates are still checked. Eligible INNER/LEFT joins whose entire ON clause is a conjunction of equalities between base-table and right-table columns can use a hash join; other joins use nested loops. Hash keys preserve exact numeric comparison and duplicate rows; NULL keys never match. ORDER BY with LIMIT selects a stable best subset before sorting it, retaining at most OFFSET + LIMIT sort entries. Join indexes and a cost-based optimizer are not implemented. Results have no guaranteed ordering without ORDER BY. NULL sorts first ascending, last descending. Numeric equality avoids rounding large INTEGER values to REAL; signed zero compares equal, and NaN values form one stable collection key.

Unsupported syntax returns an error: subqueries, UNION, CTEs, foreign keys, CHECK, table-level/composite PRIMARY KEY, autoincrement, type lengths/precision (such as VARCHAR(20)), window functions, ORDER BY ordinal positions, GROUP BY aliases and ORDER BY expressions outside a DISTINCT select list. This is a deliberately bounded dialect, not a SQLite/PostgreSQL replacement or a claim of Turso parity.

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
| `src/statement.rs` | Owned prepared handles and 1-based parameter metadata |
| `src/params.rs` | Binding validation and per-execution values |
| `src/statement_cache.rs` | Exact-text bounded LRU of shared syntax |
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

Saves create an exclusive temporary file in the same directory, sync its contents and rename it over the target. New Unix files have mode `0600`; existing file permissions are retained. Parent-directory syncing is best effort after rename. `Database::open` holds an exclusive OS lock on a persistent `.lock` sidecar; competing opens fail immediately. Locks release when the connection drops or its process exits. Do not delete live lock sidecars. There is no pager, WAL or MVCC.

The database and query intermediates fit in memory. BEGIN shares a snapshot until the first write; atomic write batches use copy-on-write catalogs; file-backed autocommit stages a clone and rewrites the entire file for each write. Batch writes in a transaction for better throughput. Eligible equality joins use a hash table; other joins use nested loops. ORDER BY with LIMIT uses a bounded heap, while source and projected rows remain materialized and all expressions still run. These limits are described further in [the architecture notes](docs/ARCHITECTURE.md).

## Security and concurrency

File-backed connections acquire an exclusive OS sidecar lock before loading the
catalog. A competing open returns an error; dropping the connection or exiting
the process releases its lock. Keep database files in a trusted directory and
never delete a sidecar while connections may be active.

`Limits` configures SQL and storage input bounds. Defaults are **16 MiB per SQL
batch** and **256 MiB per storage load**. These do not cap total query memory,
execution time or row count. Files are not encrypted and there is no built-in
authentication. Multiple concurrent writers and MVCC are not implemented.

`QueryLimits` separately bounds SELECT source growth: defaults allow **100,000
rows and 64 MiB of value payload per source/join stage**, plus **1,000,000
attempted join pairs per SELECT**, including pairs rejected by ON. Set limits with
`db.set_query_limits(QueryLimits { max_intermediate_bytes: 8 * 1024 * 1024, ..Default::default() })`.
They apply to SQL, direct ASTs, prepared statements and atomic batches; exhaustion
returns an error and preserves existing atomic-batch rollback. Each SELECT gets
a fresh budget. Rows, join pairs and materialized value bytes are bounded;
elapsed execution time and projected/grouped output are not. See the
[precise budget contract](docs/HARDENING.md#query-source-budgets).

For thread sharing, use one `Database` behind `Arc<Mutex<Database>>` and retain
the guard for the complete transaction. See the [security, performance and
concurrency guide](docs/HARDENING.md) for configuration and the locking contract.

## Benchmarks

Run the included workload on your own machine:

```sh
cargo run --release --example bench
cargo run --release --example bench_topk
```

It exercises inserts, indexed and scanned point lookups, updates, deletes,
aggregation, sorting, a nested-loop join and file-backed writes. It also compares 2,000 identical
parameterized PK queries with caching disabled (parse included) against one
reusable prepared handle on the same 22,000-row dataset. SQL/data generation and
preparation are outside timing; both loops check every returned row and assert
identical expected checksums. This is a single elapsed-time observation per path,
not a distribution, a Turso comparison or a guaranteed prepared speedup. Timing
depends on the machine, build and workload; historical numbers are not a promise
of current performance. BEGIN and read-only transactions share catalog snapshots;
the first write to shared data still copies the catalog. Group file-backed writes
in one transaction or atomic batch to avoid saving the whole file per statement.

`bench_topk` checks the same first ten rows for full ORDER BY and ORDER BY LIMIT
10 on 20,000 prebuilt rows. It warms both paths, alternates their execution order,
reports 21 samples plus median/p95, and asserts identical checksums. Query result
destruction is timed for both paths. This compares execution paths within rusql;
it does not establish performance against other databases.

Measured on **2026-12-07**, in memory, on Linux x86_64 with an **Intel Core
i5-1145G7** (8 logical CPUs available), Rust **1.100.1**, and the release profile
(`opt-level=3`, LTO, one codegen unit). Both builds ran the same benchmark with
6 warmup pairs and 21 measured pairs; lower times are better.

| Query on 20,000 rows | Before median | Before p95 | After median | After p95 |
| --- | ---: | ---: | ---: | ---: |
| Full ORDER BY, control | 18.175 ms | 18.882 ms | 18.073 ms | 19.554 ms |
| Same ORDER BY with LIMIT 10 | 16.074 ms | 17.229 ms | **9.160 ms** | **9.780 ms** |

For the **same LIMIT 10 query**, median latency fell **43.0%** in this run
(before/after ratio **1.75×**). The baseline is `13d53bd`; the optimized engine is
`b8773fc`. Both produced identical first-ten results and accumulated checksums
(`11840266464162558918`). The baseline uses the same benchmark source as the
optimized revision. These are single-host observations without CPU pinning;
performance depends on the workload and environment.

See the [benchmark record and raw samples](docs/benchmarks/2026-12-07-topk.md)
for exact revisions, timing boundaries and reproduction instructions.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo +1.89.0 check --all-targets
cargo run --example prepared
cargo run --release --example bench
```

The published source includes unit tests for bounded ordering, statement caching,
transaction snapshots and shell parsing, plus executable documentation examples.
CI runs formatting, Clippy and these tests on Linux, macOS and Windows.

[CHANGELOG.md](CHANGELOG.md) records the improvements, and [the roadmap](docs/ROADMAP.md) describes the remaining work.

## Roadmap and contributions

See the [embedded database readiness criteria](docs/READINESS.md) for the proposed
completion target and remaining acceptance gates, the [roadmap](docs/ROADMAP.md)
for delivery order and current boundaries, and
[CHANGELOG.md](CHANGELOG.md) for changes already delivered.

The next-generation experiment is additive: use `rusql-v2` for the checksummed
WAL format, explicit migration, checkpointing and bounded cursor API. Its detailed
current behavior and experimental component limits are in the [implementation
report](docs/NEXTGEN_IMPLEMENTATION.fa.md), with the original [architecture
proposal](docs/NEXTGEN_ARCHITECTURE.fa.md) and [delivery plan](docs/NEXTGEN_ROADMAP.fa.md).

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
