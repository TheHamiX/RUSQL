# 🦀 rusql

A relational SQL database built from scratch in safe Rust, with **zero core dependencies**. Version **0.3.0**, Rust **1.89+**, GPL-3.0-only.

`rusql::Database` and the default `rusql` CLI execute directly from disk pages. Rows, indexes, transaction changes and blocking query results do not need to fit in RAM. Immutable roots provide snapshot readers; bounded caches and external operators handle larger datasets. See [disk architecture and operational bounds](docs/DISK.md).

## Install

The [0.3.0 GitHub release](https://github.com/TheHamiX/RUSQL/releases/tag/v0.3.0)
provides a prebuilt archive for **Linux x86_64 GNU**. Download the archive and
`SHA256SUMS` from that release, then verify and unpack it:

```sh
gh release download v0.3.0 --repo TheHamiX/RUSQL \
  --pattern 'rusql-v0.3.0-x86_64-unknown-linux-gnu.tar.gz' \
  --pattern SHA256SUMS
sha256sum -c SHA256SUMS
tar -xzf rusql-v0.3.0-x86_64-unknown-linux-gnu.tar.gz
./rusql-v0.3.0-x86_64-unknown-linux-gnu/rusql --help
```

To build and install from the tagged source on another target, use Rust 1.89 or
newer:

```sh
cargo install --git https://github.com/TheHamiX/RUSQL.git --tag v0.3.0 --bin rusql
```

The prebuilt archive is Linux-only. The source and tests also build on Windows,
but persistent database execution requires Unix directory sync and is currently
unsupported on Windows.

```sh
cargo run --release -- app.db --atomic -f examples/embedded.sql
cargo run --release -- app.db -e "SELECT COUNT(*) FROM projects"
cargo run --example disk -- example.db
```

## Build and run

```sh
cargo build --release
cargo run -- --help
cargo install --path . --bin rusql
```

A database path is required. Persistent storage currently requires Unix directory sync. Windows builds retain parser, value, reference-engine and storage-format tests; persistent execution there is explicitly unsupported.

Run UTF-8 SQL with `-e`, `-f FILE`, `-f -` or piped stdin:

```sh
printf 'SELECT 2 + 3 AS answer;\n' | target/release/rusql app.db
target/release/rusql app.db --cache-pages 32 --sort-bytes 1048576 -f workload.sql
```

The runner buffers one bounded statement at a time and streams SELECT output. A script can exceed the statement byte limit. It stops on the first error and returns a nonzero status. Prior committed statements remain committed. `--atomic` stages the entire script in one disk transaction and withholds output in a disk spool until commit; transaction-control statements are rejected in that mode. An unclosed explicit transaction rolls back at EOF.

`rusql-disk` and `rusql-v2` select the same disk engine. The explicitly named `rusql-memory` and `rusql-memory-v2` runners exercise resident reference implementations.

`examples/disk.rs` demonstrates the persistent disk engine. `examples/embedded.rs`
and `examples/prepared.rs` deliberately use `MemoryDatabase` as resident reference
examples; they are not the persistence path. `examples/v2.rs` demonstrates the
separate WAL-backed resident reference engine and its optional page view.

## Embedded library

```rust,no_run
use rusql::{Database, DatabaseResult, Value};

fn main() -> DatabaseResult<()> {
    let mut db = Database::open("app.db")?;
    db.execute_atomic(
        "CREATE TABLE readings(id INT PRIMARY KEY, note TEXT);
         INSERT INTO readings VALUES(1, 'Ada');"
    )?;
    let insert = db.prepare("INSERT INTO readings VALUES(?,?)")?;
    db.execute_prepared(&insert, &[Value::Integer(2), Value::Text("Linus".into())])?;
    for row in db.query_params("SELECT note FROM readings WHERE id >= ? ORDER BY id", &[Value::Integer(1)])? {
        println!("{:?}", row?);
    }
    let before = db.snapshot()?;
    db.execute_sql("UPDATE readings SET note='updated' WHERE id=1")?;
    // This snapshot still reads the earlier committed root.
    assert_eq!(before.resident_row_count(), 0);
    db.checkpoint()?;
    Ok(())
}
```

`Database`, `DiskDatabase` and `v2::Database` name the same disk engine. `DatabaseOptions`, `DatabaseError` and `DatabaseResult` expose its configuration and error types. `MemoryDatabase` and `v2::MemoryDatabase` are explicit resident reference engines used by SQL equivalence and format tests; disk execution never falls back to them.

`Database::default_options()` returns `DatabaseOptions`. Use
`Database::open_with_options(path, options)` to tune page-cache capacity and
maximum page-value size (`options.pager_options`), SQL/storage/value bounds
(`options.limits`), intermediate-row/byte and join-work limits
(`options.query_limits`), output/work/cancellation limits
(`options.execution_limits`), and WAL/metadata/snapshot-retention limits.
These are separate controls: a SQL work ceiling is not a wall-clock deadline,
and an intermediate/output ceiling does not cap total process RSS. Disk defaults
remove aggregate intermediate-result quotas while retaining other limits; set
smaller explicit quotas when the workload needs a deterministic logical ceiling.

```rust,no_run
use rusql::Database;

let mut options = Database::default_options();
options.pager_options.cache_pages = 128;
options.query_limits.max_join_pairs = 500_000;
options.execution_limits.max_work_steps = 20_000_000;
let mut db = Database::open_with_options("app.db", options)?;
db.execute_sql("CREATE TABLE events(id INT PRIMARY KEY, name TEXT)")?;
# Ok::<(), rusql::DatabaseError>(())
```

`connect()` shares the coordinator with another connection. One writer operates on a private copy-on-write root while immutable snapshots keep their earlier roots. `begin`, `commit`, `rollback` and `execute_atomic` use root savepoints instead of copying table rows. `bulk_insert` consumes a fallible row iterator. Table, column and row identities survive updates, schema changes, checkpoint and reopen.

`query`, `query_params`, `query_named`, `query_prepared` and `query_prepared_named` return owned fallible row iterators. A blocking query can spool before its first row, while keeping RAM bounded. `Snapshot::query_cursor` adapts these rows to the bounded column-batch interface. Cancellation remains shared during execution and cursor consumption.

`execute_sql`, `execute_prepared`, `execute_atomic` and `row_ids` deliberately collect their **returned output**. Use cursors when output itself is large. SQL source tables and intermediate relations still stay on disk.

The separate `v2::MemoryDatabase` exposes an optional page projection through
`snapshot().paged_snapshot()`. `PagedSqlSnapshot::scan_table` reads that view by
stable row identity; `execute_sql(sql, PagedReadLimits)` is a read-only adapter
that first materializes every live table into a bounded catalog, then runs the
full dialect. Its default materialization ceiling is 100,000 rows and 64 MiB of
row payload; unrelated large tables can therefore make this adapter fail. This
path is for explicit comparison and page-view use, not for the primary
disk-backed SQL API and not a beyond-RAM query guarantee. The WAL remains
authoritative; projection failures are reported by `paged_snapshot()` and do
not change an acknowledged WAL commit or disable ordinary reference-engine SQL.

## Parameters

Prepare one statement, then supply Rust `Value`s without SQL interpolation. Handles own immutable syntax and can be reused across connections. Names and constraints bind against the current snapshot on every execution.

- `?` allocates the next slot; `?NNN` selects a 1-based slot through 32,766. Positional bindings fill sparse gaps with a supplied value, such as `Value::Null`.
- `:name`, `@name` and `$name` use exact, case-sensitive prefixed names. Repeated identical names share a slot.
- `execute_prepared_named` and `query_prepared_named` take `&[(&str, Value)]`. Missing, duplicate, unknown and extra parameters fail before mutation.
- `parameter_count`, `parameter_name` and `parameter_index` describe slots. Parameters replace values, including LIMIT/OFFSET expressions; they cannot replace identifiers or DDL defaults.
- `execute_sql` and `execute_atomic` preflight unbound parameters across the complete supplied batch before its first statement.

## Supported dialect

| Area | Supported |
| --- | --- |
| Types | signed 64-bit INTEGER, 64-bit REAL, TEXT, BOOLEAN, BLOB, NULL |
| Schema | CREATE/DROP TABLE, IF [NOT] EXISTS; ALTER RENAME, ADD/DROP COLUMN or named CONSTRAINT |
| Constraints | column/composite PRIMARY KEY and UNIQUE; NOT NULL, constant DEFAULT, CHECK, FOREIGN KEY |
| Indexes | CREATE [UNIQUE] INDEX, DROP INDEX [IF EXISTS], composite equality keys |
| Writes | multirow INSERT VALUES, INSERT SELECT, UPDATE, DELETE; correlated subqueries and WITH |
| Queries | SELECT, aliases, `*` / `table.*`, DISTINCT, WHERE, INNER/LEFT/CROSS JOIN, GROUP BY/HAVING, ORDER BY, LIMIT/OFFSET |
| Composition | UNION / UNION ALL, nonrecursive CTEs, nonlateral derived sources, scalar / EXISTS / IN subqueries with correlation |
| Expressions | arithmetic, comparison, three-valued AND/OR/NOT, concatenation, IS NULL, BETWEEN/IN/LIKE, CASE, CAST |
| Aggregates | COUNT, SUM, AVG, MIN, MAX; DISTINCT arguments and COUNT(*) |
| Functions | COALESCE/IFNULL/NULLIF/TYPEOF; text case/length/trim/substring/replace/concat; ABS/FLOOR/CEIL/ROUND/SQRT/POWER |
| Transactions | BEGIN / START TRANSACTION, COMMIT / END, ROLLBACK |
| Comments | line comments and nested block comments |

Names are ASCII case-insensitive, including quoted names. Strings use single quotes with doubled quotes for escaping; identifiers use double quotes or backticks. NULL comparisons remain unknown; WHERE keeps true values. Lazy boolean/CASE/NULL functions evaluate necessary branches. Binding errors still surface on empty inputs. Results require ORDER BY for a defined order. Numeric comparisons preserve large integers, signed-zero equality and consistent NaN collection keys.

```sql
CREATE TABLE users(id INT PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE notes(id INT PRIMARY KEY, user_id INT REFERENCES users(id) ON DELETE CASCADE);
BEGIN;
INSERT INTO users VALUES(1,'Ada');
INSERT INTO notes VALUES(10,1);
COMMIT;
SELECT u.name,COUNT(n.id) FROM users u LEFT JOIN notes n ON u.id=n.user_id GROUP BY u.name;
```

Foreign-key actions support NO ACTION, RESTRICT, CASCADE, SET NULL and SET DEFAULT. Cascades are bounded to 64 rounds. Atomic batches defer NO ACTION checking to the final batch state; RESTRICT stays immediate. Statement failures restore their private savepoint. Renames preserve constraint references and stable identities. Cyclic references roundtrip through SQL dump/restore.

Disk indexes use bounded hashed keys plus residual row comparison, including long TEXT/BLOB values. Equality predicates and complete composite keys can use them. General joins and foreign-key checks can perform repeated scans: bounded RAM does not imply constant runtime. The reference engine's range/hash-join/top-k optimizations are separate implementations.

Unsupported syntax returns an error: recursive CTEs, INTERSECT/EXCEPT, window functions, autoincrement, type precision/length, ORDER BY ordinals, GROUP BY aliases and DISTINCT ordering outside its select list. This is an independently developed dialect, API and file format.

## Binary values and interchange

Use `Value::Blob(Vec<u8>)` or `X'00FF'` literals. BLOB, TEXT, NULL and empty values remain distinct. Binary assignment requires BLOB or NULL; explicit text casts validate UTF-8. Comparisons, grouping, constraints and index candidates support blobs.

```sh
rusql app.db --export-csv users users.csv
rusql app.db --import-csv users input.csv
rusql app.db --dump backup.sql
rusql restored.db --restore backup.sql
rusql app.db --export exact.snapshot
rusql copied.db --import exact.snapshot
```

CSV and SQL APIs accept `Read`/`Write`, process bounded records/statements and allow larger aggregate streams. CSV headers permit reordered/omitted columns; unquoted `\N` means NULL, quoted text preserves that spelling, and blobs use `X'HEX'`. Import and restore roll back on late data or I/O errors. `-` selects stdin/stdout. CLI exports create fresh files and propagate output failures.

Exact portable export preserves schema, identities, metadata, sequence and REAL bits. SQL/CSV are readable interchange formats with their documented value representation. The explicit streaming importer can also read the project's earlier development formats into a fresh destination. It preserves the source and marks interrupted destinations incomplete. See [formats and migration](docs/DISK.md#migration-and-export).

## Persistence and resource bounds

Private pages are synced before a fixed-size root journal record is appended and synced. Journal sync decides commit. A later redundant-manifest failure preserves the committed receipt and fences writes until reopen. Ambiguous journal failures report `OutcomeUnknown`; callers must reopen and reconcile instead of assuming rollback. Recovery streams descriptors without reconstructing all rows. Checkpoint rotates root metadata instead of serializing the database.

Keep the root journal, `.pages` and `.checkpoint` files together. Use export for a consistent backup. The page file is append-only; rollback, update and delete can leave unreachable pages. Online reclamation is future work; export/import copies live data to a fresh destination with bounded RAM.

RAM contains bounded schema/metadata, configured cache pages, sort runs/merge readers and individual decoded records. A single record must fit its record limit. Aggregate database size does not determine resident memory. `Database::default_options()` lifts total intermediate relation quotas for disk execution; explicitly lower logical quotas still apply. Work, output, SQL, metadata and per-value limits remain independent. Query collectors enforce output limits; streaming APIs permit larger output.

Set `RUSQL_TEMP_DIR` to an existing trusted directory on a disk filesystem if the host default is tmpfs. Scratch leases clean up on normal completion/error/drop; abrupt process exit may leave scratch for offline cleanup. Files are not encrypted; advisory locking assumes cooperating processes and trusted paths. Connected snapshots and writers share one coordinator; independent processes cannot concurrently open the same database for writing.

## Source map and development

| Module | Responsibility |
| --- | --- |
| `v2/disk` | primary SQL API, schema-only state, private roots, DML and constraints |
| `v2/disk_store` | durable root descriptors, lazy reopen, checkpoint and commit outcomes |
| `storage/pager` | immutable pages, overflow values, cache and range cursors |
| `v2/disk_query`, `v2/spill` | disk relations, joins, grouping, sorting and deduplication |
| `v2/disk_migration`, `v2/disk_interchange` | streamed portable/format import, CSV and SQL |
| `lexer`, `parser`, `ast`, `statement`, `params` | bounded parsing and reusable bound syntax |
| `eval`, `validate`, `schema`, `value` | shared SQL semantics and schema rules |
| `db`, `query`, resident v2 adapter | explicit reference engines and shared batch tools |

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo +1.89.0 check --all-targets
```

[VALIDATION.md](docs/VALIDATION.md) and [the delivery ledger](docs/orchestration/STATE.md) distinguish fresh combined checks from historical evidence. [The disk acceptance contract](docs/orchestration/disk-acceptance.md) defines hard-memory, crash and correctness requirements. Optional crates under `experimental/` cover bounded acceleration, durable BwTree, Linux io_uring and constrained replication; their evidence and scope are separate from the core's zero-dependency claim.

Historical reference-engine timing records remain under [docs/benchmarks](docs/benchmarks/2026-12-07-topk.md); they do not establish disk-engine performance. [ROADMAP.md](docs/ROADMAP.md), [CHANGELOG.md](CHANGELOG.md) and [architecture notes](docs/ARCHITECTURE.md) track implementation and remaining operational limits.

Bug reports and reproducible test cases are welcome through [issues](https://github.com/TheHamiX/RUSQL/issues) and pull requests. Licensed under [GPL-3.0-only](LICENSE).

---

<h3 align="center">☕ Support my work</h3>

<p align="center">
  If you find this project useful, you can support me with crypto. Thank you!
</p>

<p align="center">
  <b>USDT (TRC20) — Tron</b><br/>
  <code>TLtZ3MzfBxE9eE9C9XafMjArRSZ7jjrbCK</code>
</p>

<p align="center">
  <b>USDT (BEP20) — BNB Smart Chain</b><br/>
  <code>0xAA1Ecc4985f8b5060116E1438014B3fe4640d3Be</code>
</p>

<p align="center">
  <b>USDT (ERC20) — Ethereum</b><br/>
  <code>0xAA1Ecc4985f8b5060116E1438014B3fe4640d3Be</code>
</p>
