<div align="center">

# 🦀 rusql

**A relational SQL database built from scratch in safe Rust — with zero core dependencies.**

[![CI](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/TheHamiX/RUSQL/actions/workflows/ci.yml)
[![Version](https://img.shields.io/badge/version-0.5.0-2ea44f)](CHANGELOG.md)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-GPL--3.0--only-blue)](LICENSE)
[![Core dependencies](https://img.shields.io/badge/core%20dependencies-0-8a2be2)](#highlights)
[![Website](https://img.shields.io/badge/website-thehamix.github.io%2FRUSQL-fb936f?logo=githubpages&logoColor=white)](https://thehamix.github.io/RUSQL/)

</div>

---

[Documentation site](https://thehamix.github.io/RUSQL/) · [Compatibility matrix](https://thehamix.github.io/RUSQL/compatibility.html) · [Architecture](https://thehamix.github.io/RUSQL/architecture.html) · [Validation evidence](https://github.com/TheHamiX/RUSQL/blob/main/docs/VALIDATION.md)

**rusql** is an embedded SQL database engine and SQLite-shaped alternative written from scratch in safe Rust. It is a pure-Rust, zero-dependency engine with its own file format, a disk-first pager/WAL and a bounded embedded API. The primary `rusql::Database` API and the default `rusql` CLI execute directly from disk pages: rows, indexes, transaction changes and blocking query results do not need to fit in RAM.

**Version 0.5.0** extends the 0.4.0 SQLite catch-up with `COLLATE` and expression/partial indexes, `RETURNING`, `INSERT OR ...` / `ON CONFLICT` upserts, `CREATE TABLE ... AS SELECT`, temporary tables, `UPDATE ... FROM`, and `INSTEAD OF` triggers on views — across the memory, v2 and disk engines. Unreleased work after it adds packed disk pages and batched writes, more efficient index probes, all eleven built-in window functions, JSON operators, JSON aggregates, table-valued JSON functions and SQLite JSONB interchange, real `integrity_check`/`quick_check`, `WITHOUT ROWID` import, an interactive shell and a local agent interface over JSON lines and MCP. See [CHANGELOG.md](CHANGELOG.md) for details.

**Before upgrading an existing database**, make a consistent backup with the previous binary. The new reader accepts legacy pages, but earlier binaries cannot read the packed pages written by the unreleased code. See [file compatibility and migration](docs/DISK.md#file-compatibility-and-migration).

## Contents

- [Highlights](#highlights)
- [Quick start](#quick-start)
- [Connect an AI agent over MCP or JSON lines](docs/AGENTS.md)
- [Install](#install)
- [Embedded library](#embedded-library)
- [Parameters](#parameters)
- [SQL dialect](#sql-dialect)
- [Interchange and CLI](#interchange-and-cli)
- [Persistence and resource bounds](#persistence-and-resource-bounds)
- [Source map](#source-map)
- [Development](#development)
- [Documentation](#documentation)
- [Support](#support)

## Highlights

- **Local agent interface (unreleased).** [Connect via MCP or JSON lines](docs/AGENTS.md) for schema discovery, parameterized queries and execution plans. The default session uses shared read-only locks with optional table restrictions and work limits. Hosts can opt into [transaction previews](docs/AGENTS.md#preview-and-publish-changes), limit [which tables can be changed](docs/AGENTS.md#give-an-agent-permission-to-append-tasks), allow inserts only and [require host approval](docs/AGENTS.md#require-host-approval-for-every-commit) before publishing changes.
- **Disk-first execution.** Pages, overflow values, indexes, root descriptors and external operators keep the working set bounded. Immutable roots provide snapshot readers, and the page file is append-only with in-place page reuse for unobserved pages.
- **Zero core dependencies.** The library and CLI build from scratch with no external crates. Optional crates under `experimental/` (acceleration, durable BwTree, Linux `io_uring`, constrained replication) keep their own scope and evidence.
- **Atomic commits and recovery.** WAL frames, checkpoint descriptors and 4096-byte pages are versioned and CRC-32C validated; a synced root journal decides commits; rollback, savepoints, `OutcomeUnknown` reconciliation and `vacuum` have documented bounds.
- **A practical SQLite-style dialect.** Views, row triggers and `INSTEAD OF` view triggers, CTEs, all eleven built-in window functions, upserts, `RETURNING`, `ATTACH`, expression and partial indexes, `COLLATE`, pragmas, date/time functions, JSON operators, JSON aggregates, table-valued JSON functions and real `integrity_check`/`quick_check`.
- **Bounded resources and work controls.** Page caches, spooling, external sort/group/join operators, query/output/work ceilings and shared cancellation are configurable and documented.
- **Interchange.** Atomic CSV and SQL dump/restore, portable snapshot export/import, compaction, and read-only import of SQLite 3 database files including `WITHOUT ROWID` tables.
- **Reference engines for comparison.** `MemoryDatabase` and `v2::MemoryDatabase` are explicit resident engines used by SQL equivalence and format tests; disk execution never falls back to them.

## Quick start

```sh
cargo run --release -- app.db -e "
CREATE TABLE readings(id INT PRIMARY KEY, note TEXT);
INSERT INTO readings VALUES (1, 'Ada');
SELECT * FROM readings;
"
```

```rust,no_run
use rusql::{Database, DatabaseResult, Value};

fn main() -> DatabaseResult<()> {
    let mut db = Database::open("app.db")?;
    db.execute_atomic(
        "CREATE TABLE readings(id INT PRIMARY KEY, note TEXT);
         INSERT INTO readings VALUES(1, 'Ada');",
    )?;
    let insert = db.prepare("INSERT INTO readings VALUES(?,?)")?;
    db.execute_prepared(&insert, &[Value::Integer(2), Value::Text("Linus".into())])?;
    for row in db.query_params("SELECT note FROM readings WHERE id >= ? ORDER BY id", &[Value::Integer(1)])? {
        println!("{:?}", row?);
    }
    Ok(())
}
```

More CLI examples:

```sh
cargo run --release -- app.db --atomic -f examples/embedded.sql
cargo run --release -- app.db -e "SELECT COUNT(*) FROM projects"
cargo run --example disk -- example.db
```

### Use RUSQL with an agent

```sh
cargo build --release --bin rusql
printf '%s\n' '{"op":"schema","names_only":true}' | target/release/rusql --agent app.db
target/release/rusql --mcp app.db --table readings --max-rows 20
```

The last command starts a local stdio server for an MCP client. It expects an
existing database and starts with shared read-only access. See the
[connection settings and write preview guide](docs/AGENTS.md).

## Install

Prebuilt archives are attached to tagged GitHub releases for **Linux x86_64 GNU**. Download the [v0.5.0 release](https://github.com/TheHamiX/RUSQL/releases/tag/v0.5.0) archive and `SHA256SUMS`, verify and unpack:

```sh
gh release download v0.5.0 --repo TheHamiX/RUSQL \
  --pattern 'rusql-v0.5.0-x86_64-unknown-linux-gnu.tar.gz' \
  --pattern SHA256SUMS
sha256sum -c SHA256SUMS
tar -xzf rusql-v0.5.0-x86_64-unknown-linux-gnu.tar.gz
./rusql-v0.5.0-x86_64-unknown-linux-gnu/rusql --help
```

Older releases such as [v0.3.0](https://github.com/TheHamiX/RUSQL/releases/tag/v0.3.0) stay available.

To build and install from the tagged source on any supported target, use Rust 1.89 or newer:

```sh
cargo install --git https://github.com/TheHamiX/RUSQL.git --tag v0.5.0 --bin rusql
```

The prebuilt archive is Linux-only. The source and tests build on Linux, macOS and Windows, and hosted CI runs fmt, Clippy, debug/release/doc tests and examples on all three platforms, plus the Rust 1.89 MSRV check; hard-memory acceptance runs remain Linux-only. On Unix, durable storage syncs the parent directory. On Windows, durable storage syncs files and relies on NTFS metadata journaling because the standard library cannot sync a directory.

### Build and run

```sh
cargo build --release
cargo run -- --help
cargo install --path . --bin rusql
```

A database path is required. Run UTF-8 SQL with `-e`, `-f FILE`, `-f -` or piped stdin:

```sh
printf 'SELECT 2 + 3 AS answer;\n' | target/release/rusql app.db
target/release/rusql app.db --cache-pages 32 --sort-bytes 1048576 -f workload.sql
```

The runner buffers one bounded statement at a time and streams SELECT output. A script can exceed the statement byte limit. It stops on the first error and returns a nonzero status; prior committed statements remain committed. `--atomic` stages the entire script in one disk transaction and withholds output in a disk spool until commit; transaction-control statements are rejected in that mode. An unclosed explicit transaction rolls back at EOF.

`rusql-disk` and `rusql-v2` select the same disk engine. The explicitly named `rusql-memory` and `rusql-memory-v2` runners exercise resident reference implementations.

`examples/disk.rs` demonstrates the persistent disk engine. `examples/embedded.rs` and `examples/prepared.rs` deliberately use `MemoryDatabase` as resident reference examples; they are not the persistence path. `examples/v2.rs` demonstrates the separate WAL-backed resident reference engine and its optional page view.

## Embedded library

`Database`, `DiskDatabase` and `v2::Database` name the same disk engine. `DatabaseOptions`, `DatabaseError` and `DatabaseResult` expose its configuration and error types. `MemoryDatabase` and `v2::MemoryDatabase` are explicit resident reference engines used by SQL equivalence and format tests; disk execution never falls back to them.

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

`Database::default_options()` returns `DatabaseOptions`. Use `Database::open_with_options(path, options)` to tune page-cache capacity and maximum page-value size (`options.pager_options`), SQL/storage/value bounds (`options.limits`), intermediate-row/byte and join-work limits (`options.query_limits`), output/work/cancellation limits (`options.execution_limits`), and WAL/metadata/snapshot-retention limits. These are separate controls: a SQL work ceiling is not a wall-clock deadline, and an intermediate/output ceiling does not cap total process RSS. Disk defaults remove aggregate intermediate-result quotas while retaining other limits; set smaller explicit quotas when the workload needs a deterministic logical ceiling.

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

The separate `v2::MemoryDatabase` exposes an optional page projection through `snapshot().paged_snapshot()`. `PagedSqlSnapshot::scan_table` reads that view by stable row identity; `execute_sql(sql, PagedReadLimits)` is a read-only adapter that first materializes every live table into a bounded catalog, then runs the full dialect. Its default materialization ceiling is 100,000 rows and 64 MiB of row payload; unrelated large tables can therefore make this adapter fail. This path is for explicit comparison and page-view use, not for the primary disk-backed SQL API and not a beyond-RAM query guarantee. The WAL remains authoritative; projection failures are reported by `paged_snapshot()` and do not change an acknowledged WAL commit or disable ordinary reference-engine SQL.

## Parameters

Prepare one statement, then supply Rust `Value`s without SQL interpolation. Handles own immutable syntax and can be reused across connections. Names and constraints bind against the current snapshot on every execution.

- `?` allocates the next slot; `?NNN` selects a 1-based slot through 32,766. Positional bindings fill sparse gaps with a supplied value, such as `Value::Null`.
- `:name`, `@name` and `$name` use exact, case-sensitive prefixed names. Repeated identical names share a slot.
- `execute_prepared_named` and `query_prepared_named` take `&[(&str, Value)]`. Missing, duplicate, unknown and extra parameters fail before mutation.
- `parameter_count`, `parameter_name` and `parameter_index` describe slots. Parameters replace values, including LIMIT/OFFSET expressions; they cannot replace identifiers or DDL defaults.
- `execute_sql` and `execute_atomic` preflight unbound parameters across the complete supplied batch before its first statement.

## SQL dialect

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

### Supported at a glance

| Area | Supported |
| --- | --- |
| Types | signed 64-bit INTEGER, 64-bit REAL, TEXT, BOOLEAN, BLOB, NULL |
| Schema | CREATE/DROP TABLE, IF [NOT] EXISTS; `CREATE TABLE ... AS SELECT`; connection-local `CREATE TEMP/TEMPORARY TABLE` with `temp.name` resolution and shadowing of unqualified main names (explicit `main.name` still names the main table); column `COLLATE BINARY\|NOCASE\|RTRIM`; ALTER RENAME, ADD/DROP COLUMN or named CONSTRAINT; CREATE/DROP VIEW (IF [NOT] EXISTS, optional column list) |
| Constraints | column/composite PRIMARY KEY and UNIQUE; NOT NULL, constant DEFAULT, CHECK, FOREIGN KEY; column-level `INTEGER PRIMARY KEY AUTOINCREMENT` |
| Indexes | CREATE [UNIQUE] INDEX, DROP INDEX [IF EXISTS], composite keys; expression keys, key `COLLATE`, optional partial `WHERE predicate`; cost planner uses leading equality prefixes, single-column range bounds, OR/IN index unions, covering index-only reads and cost-ordered joins with collation-safe equality probes |
| Statistics and plans | `ANALYZE [table]` persists table/index cardinalities; DDL/DML invalidates them; `EXPLAIN [QUERY PLAN]` reports the chosen access path without executing the inner statement |
| Writes | multirow INSERT VALUES, INSERT SELECT, INSERT OR REPLACE/IGNORE/FAIL/ABORT/ROLLBACK, ON CONFLICT DO NOTHING and DO UPDATE UPSERT, `RETURNING` (`*`, `table.*`, expressions, aliases), UPDATE and `UPDATE ... FROM` (joins, derived sources, target aliases, `RETURNING`), DELETE; ORDER BY and LIMIT/OFFSET on UPDATE and DELETE; correlated subqueries and WITH / WITH RECURSIVE |
| Queries | SELECT, aliases, `*` / `table.*`, DISTINCT, WHERE, INNER/LEFT/CROSS/NATURAL JOIN and JOIN ... USING, GROUP BY/HAVING (output aliases allowed), ORDER BY (column, alias, expression, `COLLATE` or 1-based ordinal), LIMIT/OFFSET; standalone `VALUES (...)` |
| Composition | UNION / UNION ALL / INTERSECT / INTERSECT ALL / EXCEPT / EXCEPT ALL (left-to-right fold), recursive and nonrecursive CTEs, nonlateral derived sources (including `(VALUES ...) AS v`), views in FROM/JOIN/subqueries/DML, scalar / EXISTS / IN subqueries with correlation |
| Views | CREATE/DROP VIEW (IF [NOT] EXISTS, optional column list); views in FROM/JOIN/subqueries/CTEs/DML predicates; view DML through matching `INSTEAD OF` triggers (`INSERT [column list or SELECT]`, `UPDATE`, `DELETE`, `RETURNING` view rows, ORDER BY/LIMIT/OFFSET); no view defaults, constraints or value coercion; `UPDATE ... FROM` and conflict clauses rejected on views |
| Triggers | `CREATE TRIGGER [IF NOT EXISTS] name [BEFORE\|AFTER\|INSTEAD OF] {INSERT\|UPDATE [OF cols]\|DELETE} ON table_or_view [FOR EACH ROW] [WHEN expr] BEGIN <DML>; ... END`, `DROP TRIGGER [IF EXISTS]`; BEFORE/AFTER on tables, INSTEAD OF on views; `OLD.col`/`NEW.col` scope; nesting and 64-level depth limit; persistent in catalog/WAL and included in schema and dumps |
| Pragmas | read-only introspection `PRAGMA table_info(t)`, `table_xinfo(t)`, `table_list`, `index_list(t)`, `index_info(i)`, `foreign_key_list(t)`, `foreign_key_check`, `integrity_check`, `quick_check`, `database_list`, `encoding`, `page_size`, `collation_list`; connection setters `foreign_keys`, `case_sensitive_like`, `busy_timeout`, `journal_mode`; transactional persisted `user_version` |
| Attach | `ATTACH [DATABASE] 'file' AS name`, `DETACH [DATABASE] name`; `name.table`, `name.table.col` and `name.table.*` references |
| Expressions | arithmetic, bitwise `&` `\|` `<<` `>>` `~`, comparison, three-valued AND/OR/NOT, concatenation, IS [NOT] NULL, IS / IS NOT, BETWEEN/IN/LIKE/GLOB, CASE, CAST, postfix `COLLATE BINARY\|NOCASE\|RTRIM` |
| Aggregates | COUNT, SUM, AVG, TOTAL, MIN, MAX, GROUP_CONCAT, STRING_AGG, JSON_GROUP_ARRAY, JSON_GROUP_OBJECT and their JSONB counterparts. Single-argument DISTINCT, FILTER and COUNT(*) are available. |
| Window functions | ROW_NUMBER, RANK, DENSE_RANK, PERCENT_RANK, CUME_DIST, NTILE, LAG, LEAD, FIRST_VALUE, LAST_VALUE, NTH_VALUE and aggregate windows. OVER ([PARTITION BY ...] [ORDER BY ...] [ROWS/RANGE/GROUPS frame] [EXCLUDE NO OTHERS\|CURRENT ROW\|GROUP\|TIES]); frames support BETWEEN with UNBOUNDED/N PRECEDING/FOLLOWING and CURRENT ROW; `FILTER (WHERE expr)` on aggregate calls and aggregate window functions (rejected on scalar and ranking calls); ranking ignores frames; aggregate windows use the whole partition without ORDER BY and a peers-inclusive running frame with ORDER BY |
| Functions | COALESCE/IFNULL/NULLIF/TYPEOF; text case/length/trim (optional character set)/substring/replace/instr/hex/unhex/quote/unicode/char/concat/concat_ws; ABS/FLOOR/CEIL/ROUND/SQRT/POWER/SIGN/MOD/LN/LOG/LOG2/LOG10/EXP; IIF/IF, LIKELY/UNLIKELY/LIKELIHOOD, LIKE/GLOB, PRINTF/FORMAT; scalar MIN/MAX with two or more arguments |
| Date/time | `date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime`, `timediff`; ISO-8601/Julian/Unix time values, timezone suffixes, field/start/end/weekday/subsec/unixepoch/julianday/auto/floor/ceiling and timediff output modifiers; NULL for invalid values or modifiers; `localtime`/`utc` treat UTC as local time |
| JSON | RFC-8259 and JSON5 input, `->` and `->>`, extraction, editing, patching, formatting, validation, array and object aggregates, `json_each`, `json_tree`, `jsonb_each`, `jsonb_tree` and SQLite JSONB input and output. See [examples](#json-and-jsonb). |
| Transactions | BEGIN / START TRANSACTION, COMMIT / END, ROLLBACK; SAVEPOINT name, RELEASE [SAVEPOINT] name, ROLLBACK [TRANSACTION] TO [SAVEPOINT] name |
| Comments | line comments and nested block comments |

### Constraints and foreign keys

Foreign-key actions support NO ACTION, RESTRICT, CASCADE, SET NULL and SET DEFAULT. Cascades are bounded to 64 rounds. Atomic batches defer NO ACTION checking to the final batch state; RESTRICT stays immediate. Statement failures restore their private savepoint. Renames preserve constraint references and stable identities. Cyclic references roundtrip through SQL dump/restore. `PRAGMA foreign_keys` is a connection-local switch (default `ON`): `OFF` skips foreign-key checks and cascades for that connection without rescanning existing rows; re-enabling affects later mutations and commits. Local keys, CHECK constraints and index uniqueness remain enforced.

Run `PRAGMA foreign_key_check` to list missing references, including rows
loaded with enforcement disabled. Use `PRAGMA foreign_key_check(child)` to
inspect one child table. Each row identifies the child table, row ID, parent
table and the matching `id` from `PRAGMA foreign_key_list(child)`. A single
INTEGER PRIMARY KEY supplies the row ID. Other tables use their internal disk
identity or the one-based row position in the memory engines. A key with any
NULL component needs no parent. Comparisons use the parent column collations.
A partial or expression index alone cannot qualify a referenced key.

### Compound queries, CTEs and windows

UNION, INTERSECT and EXCEPT (including the ALL forms) compare complete rows by Value equality, including NULL, and retain types without cross-arm coercion. Mixed chains fold left to right. Compound ORDER BY accepts unique unqualified first-arm output names; local tails and parenthesized compound arms are rejected. Recursive CTEs (`WITH RECURSIVE`) iterate a base arm and one or more UNION / UNION ALL recursive arms; recursive arms cannot use aggregates, GROUP BY, INTERSECT/EXCEPT or a global ORDER BY / LIMIT, and iteration stops after 1000 rounds with an error. `SAVEPOINT` outside a transaction starts one; `RELEASE` discards a savepoint and later ones without committing. `INTERSECT ALL` and `EXCEPT ALL` keep row multiplicities. GROUP BY accepts 1-based output ordinals and output aliases; ORDER BY accepts them in plain and compound SELECTs. Type length/precision/scale parameters (`VARCHAR(255)`, `DECIMAL(10,2)`) parse and are ignored. Window functions are allowed only in SELECT projections and ORDER BY of non-grouped queries. They support `ROWS`, `RANGE` and `GROUPS` frames (`BETWEEN ... AND ...` or a single start bound) with optional `EXCLUDE NO OTHERS`, `EXCLUDE CURRENT ROW`, `EXCLUDE GROUP` or `EXCLUDE TIES`; peers use all ORDER BY values and `GROUPS` offsets count peer groups. RANGE offsets need exactly one numeric ORDER BY term and treat NULLs as peers. `FILTER (WHERE expr)` applies to aggregate calls and aggregate window functions, skipping rows whose predicate is not true; scalar and ranking calls reject FILTER. Ranking functions ignore frames, and window functions reject DISTINCT arguments, nested aggregates and GROUP BY together with aggregates.

### AUTOINCREMENT, joins and row filtering

`INTEGER PRIMARY KEY AUTOINCREMENT` assigns the omitted or NULL key a fresh integer above the saved insertion counter and all live keys in all three engines. Explicit inserts advance the counter. An UPDATE that moves a key higher affects the next allocation while that key exists. The counter persists across reopen and is never reused after delete; it is not exposed as a `sqlite_sequence` table, and ALTER TABLE ADD cannot add an AUTOINCREMENT column. `NATURAL JOIN` and `JOIN ... USING (...)` derive equality conditions from shared or listed columns for INNER and LEFT joins; common columns stay separate in `*` output, so select them with table qualifiers (unqualified shared names are reported as ambiguous). `HAVING` resolves output aliases like `GROUP BY`. Standalone `VALUES (...)` accepts ORDER BY and LIMIT/OFFSET and works as a derived source or CTE body. `UPDATE` and `DELETE` accept `ORDER BY` and `LIMIT/OFFSET`; the disk engine sorts target identities and ordering keys in bounded runs and fetches matching rows from the statement snapshot.

### Upserts and conflict clauses

INSERT conflict clauses follow SQLite-style resolution: `INSERT OR REPLACE` deletes rows conflicting on any PRIMARY KEY/UNIQUE constraint (filling a NULL NOT NULL column from its default when present), `OR IGNORE` skips conflicting or locally invalid rows, `OR ABORT` (the default) rolls back the statement, `OR FAIL` keeps rows inserted before the conflict, and `OR ROLLBACK` rolls back the transaction and ends it. `ON CONFLICT [(columns)] DO NOTHING` skips matching uniqueness conflicts, while `DO UPDATE SET ... [WHERE ...]` updates the conflicting row using existing columns and the `excluded.*` row; DO UPDATE requires a plain-column target matching a PRIMARY KEY or UNIQUE constraint. NULL values do not conflict in UNIQUE keys, CHECK and NOT NULL constraints still apply, and unsupported expression, `COLLATE`, ordered or partial-index conflict targets are rejected explicitly. `INSERT ... SELECT` supports both forms in all three engines.

### RETURNING

`RETURNING` is supported on top-level `INSERT`, `INSERT ... SELECT`, `UPDATE` and `DELETE` in the memory, v2 and disk engines. It accepts `*`, `table.*`, expressions and optional `AS` aliases with the same output column names as SELECT; the target table is the only directly referenceable table, and top-level aggregate or window functions are rejected while subqueries may contain them. `INSERT` and `UPDATE` return the post-change row (including defaults, generated AUTOINCREMENT keys and the updated row for `ON CONFLICT DO UPDATE`), and `DELETE` returns the removed row. `INSERT OR IGNORE` and skipped `DO NOTHING`/`WHERE` upserts return no row, and empty inputs or zero-row matches return an empty result with the validated columns. Rows are accumulated in memory and returned only after all modifications, triggers and constraints succeed, with statement-start snapshot visibility for subqueries; AFTER triggers do not change returned values. `RETURNING` is rejected inside trigger bodies. Errors roll back the statement (with `OR FAIL`, earlier rows remain but no partial `RETURNING` rows are returned), prepared statements may bind positional or named parameters in `RETURNING` expressions, and output row/byte and work limits apply to returned rows. On the disk database, `changes()` and `last_insert_rowid()` reflect `RETURNING` statements normally.

### CREATE TABLE ... AS SELECT

`CREATE TABLE name AS SELECT ...` (with optional `IF NOT EXISTS`, `TEMP/TEMPORARY` and `temp.name`/`main.name`) creates the target only after the read query succeeds and every output value coerces. Output column names come from the query, must be non-empty and unique, and column types come from the source columns or expression inference (`INTEGER`, `REAL`, `TEXT` fallback); empty results still create the typed columns, and `NULL` values remain `NULL`. Duplicate output names, unknown columns, query errors, coercion failures and output row/byte limits leave no partial table. CTAS tables persist in catalog storage, dumps and schema export.

### Temporary tables and UPDATE ... FROM

Temporary tables are connection-local and shadow main tables for unqualified names; `temp.name`, `main.name` and their qualified columns/stars resolve the requested namespace, and `temp` is never serialized into the catalog, WAL checkpoints, schema export or dumps and does not persist across reopen. Temporary tables support the same CREATE/ALTER/DROP, DML, CTAS, indexes, AUTOINCREMENT, PRIMARY KEY/UNIQUE/NOT NULL/CHECK and rollback semantics within their connection; triggers on temporary tables are rejected. `PRAGMA table_info`/`index_list` and `table_list` resolve the temp shadow and report its `temp` schema.

`UPDATE ... FROM` follows SQLite's join rule: each target row is updated at most once using one arbitrary matching source row (the first matching row here), with joins, derived/aggregate sources, target aliases and joins, `WHERE`, `ORDER BY`/`LIMIT/OFFSET`, `RETURNING`, triggers and constraints. Duplicate target/source aliases are rejected; a self-join requires a distinct source alias. Unmatched rows and empty sources affect zero rows, `NULL` assignments remain `NULL`, and statement/transaction rollback restores rows on errors, constraint failures and output limits.

### COLLATE

`COLLATE BINARY` (byte order), `COLLATE NOCASE` (ASCII A-Z folding) and `COLLATE RTRIM` (ignores trailing spaces) apply to TEXT values in comparisons (`=`, `!=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, `IS`, `CASE` and join equality), `ORDER BY`, `GROUP BY` and index keys; non-TEXT values keep their normal order and NULLs remain distinct/unknown. A column's declared `COLLATE` is its default for comparisons, ordering and index definitions; postfix `expr COLLATE name` overrides it (explicit COLLATE wins, right explicit over column defaults, then left column collation, otherwise BINARY). Unknown collation names, duplicate column `COLLATE`, and `COLLATE` in `ON CONFLICT` targets fail explicitly. Unique/PK constraints and unique indexes compare under their effective collations while NULL keys stay distinct, and rollback restores index maps and row state.

### Indexes and query planning

`CREATE [UNIQUE] INDEX name ON table (expr [COLLATE name], ...) [WHERE predicate]` accepts deterministic scalar expressions over the target table's columns (no parameters, subqueries, aggregates, windows, `*` or other-table qualifiers) and partial predicates with the same restrictions. Expression and partial indexes are maintained by INSERT, UPDATE, DELETE, ALTER RENAME and rollback; partial indexes include only rows whose predicate is true, and unique partial indexes conflict only among included rows. `PRAGMA index_info` reports expression keys as cid -2/NULL, `ALTER TABLE DROP COLUMN` rejects columns used by index expressions/predicates, and RENAME updates those expressions. Catalog storage keeps legacy `COL`/`IDX` records readable and adds optional column-collation/AUTOINCREMENT fields, a `FORMAT 2` marker and `IDX2` expression/predicate records when needed; dumps/restores and schema export preserve column `COLLATE`, expression keys and partial `WHERE` clauses.

Disk indexes store ordered composite keys plus a row id, so leading equality prefixes and single-column range bounds (`<`, `<=`, `>`, `>=`, `BETWEEN`) scan only matching index entries; the full WHERE/ON predicate always decides every row. Key components longer than 32 encoded bytes are stored as fixed-size digests so long TEXT/BLOB keys still fit a page; equality probes and joins match digests, while range probes on an index that holds any digest fall back to a full scan. A small cost-based planner compares full-scan and index costs and chooses the cheapest access path for SELECT, UPDATE, DELETE and joins. Costs use persisted `ANALYZE` cardinalities when fresh and fixed selectivity estimates otherwise; columns that are not a leading index column cannot use the index.

Safe disjunctions and constant `IN` lists on indexed columns become unions of equality probes (flattened across nested `OR`), or a single range when every constant bound is short and that range costs less than the union. Each `OR` branch must plan to an index probe, range or IN union and the summed branch cost must stay below a full scan. `NULL` list entries are ignored and normalized values are sorted and deduplicated; `NOT IN`, empty or NULL-only lists, subquery or non-constant lists, and any scan-only `OR` branch fall back to a scan. Union candidates are merged by row id and deduplicated, and predicates are still rechecked in full.

For eligible single-table SELECTs whose projections, WHERE, GROUP BY, HAVING, ORDER BY and LIMIT/OFFSET (or `*`) reference only columns of a simple BINARY non-partial index, the disk snapshot reads index entries directly and rebuilds rows from the indexed keys, leaving uncovered columns `NULL` (`USING COVERING INDEX` in `EXPLAIN QUERY PLAN`). Callers only read covered columns; `COUNT(*)` can be answered from the covering entries. NOCASE/RTRIM, expression, partial and digest-marked indexes fall back to ordinary probes that fetch table rows.

Disk joins execute inner-join steps before the next `LEFT JOIN` barrier in estimated index-probe/scan cost order, choosing only steps whose qualified `ON` columns are already joined; a step with unqualified `ON` columns keeps original order in its segment. Joins use index equality probes only when the comparison uses binary collations (resolved columns or explicit `COLLATE`) and the equality pairs compare a right-table column; otherwise they scan. The complete ON predicate still decides every match, the join-pair budget still counts candidates, and final output columns are restored to SQL order (so `SELECT *` keeps the written column layout); without `ORDER BY`, row order follows execution order. Index layout marker `3` covers collated, expression and partial indexes: index keys are normalized by their effective collation, expression keys evaluate deterministic target-column expressions, and partial indexes omit rows whose predicate is false/NULL. Files with layout marker `2` are readable through scans and rebuild as `3` on their first write; files written with the older unmarked hashed index layout still read through it and are upgraded once on their first write. Other joins and foreign-key checks can perform repeated scans: bounded RAM does not imply constant runtime.

### Statistics and query plans

`ANALYZE` analyzes every main table and `ANALYZE table` analyzes one main table; temporary and attached tables are rejected explicitly. It stores the table row count and, for every declared or constraint-backed index, the number of indexed rows and the non-NULL row count and distinct normalized key count for each leading key prefix. Statistics persist in legacy catalog storage (`STATS` records with `FORMAT 3`) and in v2/disk WAL/checkpoint metadata (`stats:` keys); older files without `STATS` records load unchanged and use the fixed defaults. `ANALYZE` is transactional and rolls back with transactions and savepoints. Any table/index DDL removes statistics for the affected table; DML (`INSERT`, `INSERT ... SELECT`, `UPDATE`, `DELETE`, including triggers and cascades) clears table statistics in that catalog, so stale statistics are never used until `ANALYZE` runs again.

The cost planner estimates scan cost from the persisted row count and equality/range candidate rows from the leading prefix cardinalities; unique full-key probes stay at one row, union cost sums branch probes, and covering reads add no table fetch. Without fresh statistics, or for a missing prefix, it falls back to the previous fixed selectivity defaults. Plans still recheck the full predicate; indexable `OR`/`IN` predicates use index unions or ranges, while other disjunctions scan. `EXPLAIN QUERY PLAN` returns `(id, parent, notused, detail)` rows such as `SCAN t`, `SEARCH t USING INDEX ix (a=? AND b>?)`, `SEARCH t USING COVERING INDEX ix (a=?)`, an `OR`-joined union of `SEARCH ... USING INDEX (...)` branches, or `SCAN CONSTANT ROW`; `EXPLAIN` returns an eight-column plan trace (`addr`, `opcode`, `p1`, `p2`, `p3`, `p4`, `p5`, `comment`) using `Init`, `Rewind`, `SeekGE`, `Result` and `Halt` entries. It is a compact plan trace, not SQLite VM bytecode. EXPLAIN covers top-level FROM/JOIN loops, UPDATE/DELETE target access paths and command descriptions for other statements; scalar/IN/EXISTS subquery plans are not itemized. Neither form executes the inner statement, and errors such as a missing table or an invalid predicate still surface.

### Views and INSTEAD OF triggers

Views are named queries. `CREATE VIEW name [(columns)] AS SELECT ...` stores the rendered query in catalog storage and in WAL metadata; references expand to derived sources inside the enclosing statement, so views work in joins, subqueries, CTEs and DML predicates. Views can reference other views; cycles fail with `view cycle`. View definitions cannot use parameters. `DROP VIEW [IF EXISTS]` removes a view and its triggers; a view and a table cannot share a name. `SELECT *` on a view returns the view's output columns.

DML on a view requires a matching `INSTEAD OF` trigger; without one, `INSERT`, `UPDATE` and `DELETE` fail with `cannot modify view '...' because it is a view`. `INSERT` maps its column list onto the view's output columns (omitted columns are `NULL`), supports `INSERT ... SELECT`, and `RETURNING` returns the trigger's `NEW` view row; `UPDATE` supports `SET`, `WHERE`, `ORDER BY`, `LIMIT/OFFSET` and target aliases, and returns the `NEW` row; `DELETE` supports `WHERE`, `ORDER BY`, `LIMIT/OFFSET` and returns the `OLD` row. View values are not coerced to view column types, and views have no defaults or constraints. `UPDATE ... FROM` and `INSERT` conflict clauses (`OR ...` / `ON CONFLICT`) are rejected explicitly on views. Affected-row counts report the view rows processed, and a failed trigger or validation rolls back the statement. Triggers fire per view row with `INSERT` `OLD` and `DELETE` `NEW` columns as `NULL`; view columns are validated against the view's output columns for `UPDATE OF` and `WHEN`, and trigger targets are validated when catalog storage loads.

### Triggers

Triggers run per row in the memory, v2 and disk engines. `CREATE TRIGGER [IF NOT EXISTS] name [BEFORE|AFTER|INSTEAD OF] {INSERT|UPDATE [OF cols]|DELETE} ON table_or_view [FOR EACH ROW] [WHEN expr] BEGIN <DML>; ... END` and `DROP TRIGGER [IF EXISTS]` are supported; `BEFORE` and `AFTER` require a table, while `INSTEAD OF` requires a view. Impossible forms are rejected explicitly (`cannot create INSTEAD OF trigger on table '...'`, `cannot create BEFORE trigger on view '...'`, `cannot create AFTER trigger on view '...'`, `no such view: ...`, `no such table: ...`), and triggers on temporary tables remain rejected. Body statements must be `INSERT`, `INSERT ... SELECT`, `UPDATE` or `DELETE`; `OLD` and `NEW` are read-only. Body DML can fire triggers on other tables and views; a trigger that fires itself deeper than 64 levels fails with `trigger recursion depth exceeded`, and a failed trigger rolls back the whole statement. Dropping a table or view drops its triggers. Trigger definitions persist in catalog storage and WAL/checkpoint metadata; `schema_sql` and CLI `.schema` include them after views, while `dump_sql` and CLI `.dump` include them after the table rows so restore can load data before recreating triggers. Disk restore parses trigger bodies as single statements, and no disk format or metadata fields changed.

### Pragmas

Read-only introspection statements return rows: `PRAGMA table_info(table)` (cid, name, type, notnull, dflt_value, pk), `table_xinfo(table)`, `table_list`, `index_list(table)`, `index_info(index)`, `foreign_key_list(table)`, `foreign_key_check`, `integrity_check`, `quick_check`, `database_list`, `encoding`, `page_size` and `collation_list`. Unknown pragmas and missing/extra arguments are rejected.

Setters accept both `PRAGMA name = value` and `PRAGMA name(value)` forms in the memory, v2 and disk engines and the CLI; omitting the argument queries the current value of `foreign_keys`, `case_sensitive_like`, `busy_timeout`, `user_version` or `journal_mode`:

- `foreign_keys = ON|OFF` (connection-local, default `ON`) controls foreign-key checks and cascades. `OFF` allows unmatched child rows; existing rows are not rescanned when enabling, while later mutations and commits enforce references when `ON`. Reloads validate local/unique/CHECK constraints; foreign-key row links are checked by connection mutations and commits while enforcement is enabled.
- `case_sensitive_like = ON|OFF` (connection-local, default `OFF`) selects ASCII case-sensitive `LIKE` matching; the `like()` function follows it, while `GLOB` stays case-sensitive.
- `busy_timeout = milliseconds` (connection-local, default `0`) sets a non-negative integer timeout and returns the `timeout` row; on the legacy file connection it is used for file lock waits, and the other engines retain/report it. `NULL` leaves the current timeout unchanged.
- `user_version = integer` (32-bit signed, default `0`) is transactional and persists with `ROLLBACK`, savepoints and atomic batches. It survives reopen in writable legacy, v2 and disk files (legacy `USER_VERSION` record; v2/disk WAL/checkpoint metadata), and is shared by connections to the same database while in-memory engines retain it until dropped. `NULL` sets `0`.
- `journal_mode = wal` reports the fixed `wal` mode as a `journal_mode` row; only `wal` is accepted and `NULL` leaves it unchanged. Other modes fail clearly.

Boolean setters accept `ON`/`OFF`, `TRUE`/`FALSE`, `YES`/`NO` and `0`/`1`; `NULL` means `OFF` for the boolean setters. `foreign_keys`, `case_sensitive_like` and `user_version` setters return no rows; `busy_timeout` and `journal_mode` setters report their resulting row. Connection-local settings reset to defaults on `connect()` and reopen. Unsupported pragmas, wrong arity and unsupported values return explicit errors.

### ATTACH

`ATTACH` makes another database visible as `name.table` for SELECT, JOIN, INSERT, UPDATE and DELETE. A catalog-format file is read and written, and writes are saved back to its file. A paged disk-format file is readable but read-only (`attached database name is read-only`). Triggers cannot be created on attached tables, and DDL (`CREATE TABLE` etc.) on attached tables is not supported. Attached databases are not part of SQL dump. In the v2 and disk engines attachment state is kept in commit metadata, so it also survives reopening the main database; this differs from SQLite where ATTACH is per connection.

### Expressions and scalar functions

Bitwise operators work on 64-bit integers; REAL operands truncate, and TEXT/BLOB operands fail (unlike SQLite's implicit numeric conversion). A negative shift count reverses the direction, and counts of 64 or more yield zero or the sign fill. `IS` / `IS NOT` is null-safe value equality with RUSQL's typed values, so `1 IS '1'` is false. `LIKE` compares ASCII letters case-insensitively by default and honors `PRAGMA case_sensitive_like = ON`; `like(pattern, text)` follows the same setting. `GLOB` is case-sensitive and supports `*`, `?`, `[...]`, `^` negation and `a-z` ranges. `min(a, b, ...)` and `max(a, b, ...)` are scalar when given two or more arguments and aggregates with one; any NULL argument makes the scalar form NULL. `printf`/`format` supports flags `- + space 0 #`, width and precision (including `*`), and conversions `d i u o x X f e E g G s q Q w c %`; unknown conversions are emitted literally and missing arguments act as NULL or 0.

### Date and time functions

`date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime` and `timediff` accept ISO-8601 date/time strings, Julian day numbers and (with `unixepoch` or `auto`) Unix timestamps; `now` and omitted time values use the current UTC time. Supported modifiers include signed day/hour/minute/second/month/year shifts, `±HH:MM[:SS[.SSS]]`, `±YYYY-MM-DD[ HH:MM[:SS[.SSS]]]`, `start of`/`end of` month/year/day, `weekday N`, `subsec`/`subsecond`, `unixepoch`, `julianday`, `auto`, `floor`, `ceiling` and timediff output strings. Invalid time values, out-of-range components or unrecognized modifiers yield `NULL`; dates outside 0000-9999 yield `NULL`. `localtime` and `utc` assume the environment is already UTC.

### JSON and JSONB

```sql
SELECT '{"a":[1,true]}' -> 'a' ->> -1 AS last_item;
SELECT json(jsonb_set('{"visits":[]}', '$.visits[#]', 3));
SELECT json_group_array(json_object('id', id, 'name', name)) FROM users;
SELECT fullkey, atom FROM json_tree('{"a":[1,true,{"n":7}]}') WHERE atom IS NOT NULL;
SELECT d.id, j.value FROM docs AS d LEFT JOIN json_each(d.payload, '$.tags') AS j;
```

`->` returns JSON text and `->>` returns the SQL value. Paths, object labels and integer array positions are accepted. A negative integer counts from the end. Missing elements produce SQL NULL. JSON functions parse standard JSON and JSON5 input up to 1,000 levels deep. Validated numeric tokens retain their precision through JSON and JSONB serialization. Extracting a number as a SQL scalar uses INTEGER or REAL.

Use `json_array`, `json_object`, `json_quote`, `json_extract`, `json_type`, `json_array_length`, `json_pretty`, `json_valid` and `json_error_position` to construct and inspect values. `json_insert`, `json_replace`, `json_set`, `json_array_insert`, `json_remove` and `json_patch` apply edits in order. A SQL string stays a string unless it comes directly from a JSON-producing expression. Valid JSONB BLOBs can also be embedded. Other BLOBs produce an error in JSON constructors.

`jsonb` and the binary constructor, edit and group functions emit SQLite JSONB. The reader still accepts RUSQL's legacy `$RUSQL-JSONB-1$` envelope. `json_valid(value,4)` checks the outer binary framing and `json_valid(value,8)` checks the complete document. Use `jsonb(old_column)` to convert a legacy value explicitly. Encoding choices such as escape sequences and header width may differ between engines. Binary interchange does not imply compatibility of the database files.

Use `json_each` to read the immediate children of an object or array and `json_tree` to visit the selected root and its descendants in depth-first order. A scalar produces one row. SQL NULL or a missing path produces no rows. A malformed document or path raises an error. Arguments may reference earlier tables in the same FROM clause. An optional second argument selects a JSON path.

The eight columns are `key`, `value`, `type`, `atom`, `id`, `parent`, `fullkey` and `path`. Use `id` and `parent` within a traversal only. They depend on the document encoding. The `jsonb_each` and `jsonb_tree` variants return containers as JSONB and scalars as ordinary SQL values. SQLite's hidden `json` and `root` columns are unavailable.

### Unsupported syntax

The parser rejects `INTERSECT DISTINCT`, `EXCEPT DISTINCT` and `VALUES` as a compound arm. DISTINCT queries require ordering expressions in the select list. This is an independently developed dialect, API and file format.

## Interchange and CLI

Use `Value::Blob(Vec<u8>)` or `X'00FF'` literals. BLOB, TEXT, NULL and empty values remain distinct. Binary assignment requires BLOB or NULL; explicit text casts validate UTF-8. Comparisons, grouping, constraints and index candidates support blobs.

```sh
rusql app.db --export-csv users users.csv
rusql app.db --import-csv users input.csv
rusql app.db --dump backup.sql
rusql restored.db --restore backup.sql
rusql app.db --export exact.snapshot
rusql copied.db --import exact.snapshot
rusql app.db --vacuum compact.db
```

CSV and SQL APIs accept `Read`/`Write`, process bounded records/statements and allow larger aggregate streams. CSV headers permit reordered/omitted columns; unquoted `\N` means NULL, quoted text preserves that spelling, and blobs use `X'HEX'`. Import and restore roll back on late data or I/O errors. `-` selects stdin/stdout. CLI exports create fresh files and propagate output failures.

Exact portable export and legacy text export publish atomically to fresh destinations (sibling temporary file, file sync, create-only link and directory sync where supported), preserving existing destinations and cleaning temporary files on ordinary failure. Migration is gated by a synced `.migration-incomplete` marker and never rewrites existing source files. SQL/CSV are readable interchange formats with their documented value representation. The explicit streaming importer can also read the project's earlier development formats into a fresh destination. It preserves the source and marks interrupted destinations incomplete. See [formats and migration](docs/DISK.md#migration-and-export).

`Database::import` and CLI `--import` read SQLite 3 files without modifying them. The importer reads rowid and `WITHOUT ROWID` tables, overflow chains and UTF-8/UTF-16 text. It restores `user_version` and AUTOINCREMENT counters and rebuilds compatible tables, indexes, views and triggers in one validated transaction. Imported tables use RUSQL storage and type rules. Virtual tables, pending journal data, incompatible values and unsupported schema syntax fail explicitly. See [SQLite import](docs/DISK.md#sqlite-import) for the conversion rules.

SQLite-style API helpers are available on the disk `Database`: `execute_batch` runs a script and stops at the first error, `changes` reports rows changed by the last INSERT/UPDATE/DELETE, and `last_insert_rowid` reports the inserted INTEGER primary key (or the internal row id for other tables). `schema_sql` emits schema definitions only, including triggers.

### Interactive shell and scripts

Run `rusql app.db` from a terminal. End SQL with a semicolon. A continuation prompt appears for multiline input, including trigger bodies. Use `.help` for commands and `.quit` to exit. Prompts and diagnostics go to stderr, leaving stdout available for data. `--batch` disables prompts and `--interactive` forces them on stdin. Non-atomic interactive input continues after SQL errors. Scripts stop on the first error. `--atomic` stages output until commit and rolls back on failure. An unfinished explicit transaction rolls back on exit.

```sh
rusql app.db -e '.schema user%'
rusql app.db -e '.dump users orders' > selected.sql
rusql trial.db --restore selected.sql
```

`.tables [pattern]`, `.indexes [pattern]`, `.schema [pattern]` and `.dump [pattern ...]` match table or view names with ASCII case folding, `%` for any string and `_` for one character. Quote names containing spaces. Selected owners include their indexes, constraints and triggers. Include any other tables needed by views, foreign keys or trigger bodies when restoring a subset. `.read file` accepts up to eight nested files. `.import file table` reads typed CSV.

Use `.databases`, `.mode list|tabs|csv|column|insert [table]`, `.headers on|off`, `.footer on|off`, `.separator text` and `.nullvalue text` to inspect and format results. Flags `-header`, `-noheader`, `-list`, `-tabs`, `-csv`, `-separator`, `-nullvalue` and `-cmd command` configure the initial state. Default output includes tab-separated headers and a row count. Column mode aligns values using up to 1,000,000 rows and 64 MiB of cell text. Use list or CSV mode to stream larger results.

## Persistence and resource bounds

WAL frames, checkpoint descriptors and 4096-byte pages are versioned and CRC-32C validated. Private pages are synced before a fixed-size root journal record is appended and synced. Journal sync decides commit. A later redundant-manifest failure preserves the committed receipt and fences writes until reopen. Ambiguous journal failures report `OutcomeUnknown`; callers must reopen and reconcile instead of assuming rollback. Recovery streams descriptors without reconstructing all rows, truncates only an incomplete WAL tail and fails closed on corrupt, duplicate, gapped or oversized records. Checkpoint publication replaces `.checkpoint` before rotating the WAL header.

Disk commits are incremental: a row-only commit writes just its data pages and skips the unchanged catalog checkpoint record. Pages orphaned by a committed transaction (old copy-on-write path pages and replaced overflow values) return to an in-memory free list and are reused in place by later commits when no snapshot reader is alive. While any snapshot (including clones, cursors and pinned snapshots) is alive, pages freed by commits are kept and not reused. Rewriting a leaf drops deleted-key tombstones whenever a live entry remains; a fully deleted leaf keeps its tombstones until another live entry reuses it or `vacuum` compacts it. The free list is not persisted: after reopen those pages stay until `vacuum` copies only live rows, schema, indexes and metadata (preserving identities and REAL bits). Page-file headers and 4096-byte pages are CRC-32C checksummed and validated for type, layout, identity, generation and snapshot frontier; corrupt, truncated or stale pages fail closed.

Keep the root journal, `.pages` and `.checkpoint` files together. Use export for a consistent backup. The page file can grow when rollback, update or delete leaves unreachable pages. `Database::vacuum(DEST)` (CLI `--vacuum DEST`) writes a compacted fresh database that contains only live rows, schema, indexes and metadata with preserved identities and REAL bits, using bounded RAM while the source and its pinned snapshots stay intact. `DEST` must be fresh and must not alias the source or its reserved sidecars; the temporary snapshot and sidecars are removed on success, cancellation or error, and an interrupted destination migration keeps its documented incomplete marker. Open DEST instead of the old file to reclaim disk space.

RAM contains bounded schema/metadata, configured cache pages, sort runs/merge readers and individual decoded records. A single record must fit its record limit. Aggregate database size does not determine resident memory. `Database::default_options()` lifts total intermediate relation quotas for disk execution; explicitly lower logical quotas still apply. Work, output, SQL, metadata and per-value limits remain independent. Query collectors enforce output limits; streaming APIs permit larger output.

Set `RUSQL_TEMP_DIR` to an existing trusted directory on a disk filesystem if the host default is tmpfs. Scratch leases clean up on normal completion/error/drop; abrupt process exit may leave scratch for offline cleanup. Files are not encrypted; advisory locking assumes cooperating processes and trusted paths. Connected snapshots and writers share one coordinator; independent processes cannot concurrently open the same database for writing.

## Source map

| Module | Responsibility |
| --- | --- |
| `v2/disk` | primary SQL API, schema-only state, private roots, DML and constraints |
| `v2/disk_store` | durable root descriptors, lazy reopen, checkpoint and commit outcomes |
| `v2/disk_point`, `v2/disk_insert`, `v2/disk_window`, `v2/disk_stream`, `v2/disk_script`, `v2/disk_validate`, `v2/disk_integrity` | batched inserts, point probes, spilling windows, streamed scripts and validation, tree and index integrity checks |
| `storage/pager` | immutable pages, overflow values, cache and range cursors |
| `storage/packed`, `storage/pager/{batch,packed_nodes,search}` | packed page keys, batched page writes and page search |
| `v2/disk_query`, `v2/spill`, `v2/spill_index` | disk relations, joins, grouping, sorting, deduplication and spilling index unions |
| `v2/disk_migration`, `v2/disk_interchange`, `v2/disk_sqlite` | streamed portable/format import, CSV and SQL, SQLite 3 reading |
| `lexer`, `parser`, `ast`, `statement`, `params` | bounded parsing and reusable bound syntax |
| `eval`, `aggregate`, `window`, `validate`, `schema`, `value` | shared SQL semantics, aggregates, window frames and schema rules |
| `json`, `jsonb`, `json_table` | JSON functions, JSONB interchange and table-valued JSON |
| `foreign_key`, `constraints`, `conflict`, `index`, `stats`, `explain` | referential actions, constraints, conflict clauses, indexes and plan output |
| `agent`, `agent/mcp` | scoped JSON lines and stdio MCP sessions, write previews and host approval |
| `db`, `query`, resident v2 adapter | explicit reference engines and shared batch tools |

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo +1.89.0 check --all-targets
```

Deterministic fuzz, property and differential targets use fixed SplitMix64 seeds and no extra dependencies:

```sh
cargo test --test fuzz_targets --test fuzz_storage --test differential_fuzz \
  --test fuzz_stress --test fuzz_security --test fuzz_paths
RUSQL_FUZZ_SEED=20261222 cargo test --test fuzz_targets --test fuzz_storage \
  --test differential_fuzz --test fuzz_stress --test fuzz_security --test fuzz_paths
```

See [docs/FUZZING.md](docs/FUZZING.md) for default seeds, case scaling and reproducible failure messages.

Disk performance is measured by a reproducible suite rather than asserted:

```sh
cargo run --release --example bench_suite -- --profile ci --seed 20261222 \
  --sqlite-driver benchmarks/sqlite_driver.py \
  --report docs/benchmarks/2026-12-22-bench-suite-ci.md
```

It runs point, index, join, aggregate, sort and window reads plus insert, update, delete, durable commit, checkpoint, recovery, vacuum, import and export against the same seeded datasets, compares them with SQLite under the same workloads, and writes a dated report with throughput, P50/P95/P99 latency, write amplification, disk usage, cache hit ratio and cross-engine checksums. [docs/BENCHMARKS.md](docs/BENCHMARKS.md) documents the profiles, seeds, metric definitions and limits; published runs live under [docs/benchmarks](docs/benchmarks/).

[VALIDATION.md](docs/VALIDATION.md) and [the delivery ledger](docs/orchestration/STATE.md) distinguish fresh combined checks from historical evidence. [The disk acceptance contract](docs/orchestration/disk-acceptance.md) defines hard-memory, crash and correctness requirements. Optional crates under `experimental/` cover bounded acceleration, durable BwTree, Linux io_uring and constrained replication; their evidence and scope are separate from the core's zero-dependency claim.

Timing records under [docs/benchmarks](docs/benchmarks/2026-12-07-topk.md) are single-host observations; the dated suite reports supersede nothing by ranking and claim no speedup. [ROADMAP.md](docs/ROADMAP.md), [CHANGELOG.md](CHANGELOG.md) and [architecture notes](docs/ARCHITECTURE.md) track implementation and remaining operational limits.

Bug reports and reproducible test cases are welcome through [issues](https://github.com/TheHamiX/RUSQL/issues) and pull requests. Licensed under [GPL-3.0-only](LICENSE).

## Documentation

| Document | Contents |
| --- | --- |
| [Website](https://thehamix.github.io/RUSQL/) | public landing page, quick start and project overview |
| [Documentation guide](https://thehamix.github.io/RUSQL/docs.html) | install, embedded API, SQL, limits, interchange and CLI |
| [Compatibility matrix](https://thehamix.github.io/RUSQL/compatibility.html) | supported, partial and not implemented SQLite-shaped behavior |
| [Architecture and platforms](https://thehamix.github.io/RUSQL/architecture.html) | pages, WAL, snapshots, limits and platform support |
| [معرفی فارسی](https://thehamix.github.io/RUSQL/fa.html) | Persian overview |
| [docs/DISK.md](docs/DISK.md) | disk architecture, operational bounds, formats and migration |
| [docs/AGENTS.md](docs/AGENTS.md) | local agent interface: JSON lines, MCP, grants, previews and host approval |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | architecture notes |
| [docs/VALIDATION.md](docs/VALIDATION.md) | fresh validation evidence |
| [docs/FUZZING.md](docs/FUZZING.md) | deterministic fuzz/differential seeds and reproduction |
| [docs/BENCHMARKS.md](docs/BENCHMARKS.md) | benchmark profiles, metrics, seeds and limits |
| [docs/READINESS.md](docs/READINESS.md) | embedded database contract and compatibility limits |
| [docs/ROADMAP.md](docs/ROADMAP.md) | roadmap and remaining gaps |
| [CHANGELOG.md](CHANGELOG.md) | release history |
| [docs/orchestration/STATE.md](docs/orchestration/STATE.md) | delivery ledger |
| [docs/orchestration/disk-acceptance.md](docs/orchestration/disk-acceptance.md) | disk acceptance contract |
| [docs/benchmarks/2026-12-07-topk.md](docs/benchmarks/2026-12-07-topk.md) | historical reference-engine timing |
| [LICENSE](LICENSE) | GPL-3.0-only |

---

## Support

<p align="center">
  ☕ <b>Support my work</b><br/>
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
