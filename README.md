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

**rusql** is an embedded SQL database engine and SQLite-shaped alternative written from scratch in safe Rust: its own file format, a disk-first pager/WAL and a bounded embedded API. The primary `rusql::Database` API and the `rusql` CLI execute from disk pages, so rows, indexes, transaction changes and blocking query results never need to fit in RAM.

**Version 0.5.0** ships the SQLite catch-up: `COLLATE`, expression and partial indexes, `RETURNING`, `INSERT OR ...` / `ON CONFLICT` upserts, `CREATE TABLE ... AS SELECT`, temporary tables, `UPDATE ... FROM` and `INSTEAD OF` view triggers. Unreleased work adds packed pages and batched writes, all eleven built-in window functions, JSON operators, aggregates, table-valued functions and JSONB interchange, real `integrity_check`/`quick_check`, `WITHOUT ROWID` import, an interactive shell, a local agent interface and a read-only storage verifier. Full history: [CHANGELOG.md](CHANGELOG.md).

> **Upgrading an existing database?** Back it up with the previous binary first. The new reader accepts legacy row and page formats, but earlier binaries cannot read packed pages written by unreleased code. See [file compatibility and migration](docs/DISK.md#file-compatibility-and-migration).

## Contents

- [Highlights](#highlights)
- [Quick start](#quick-start)
- [Use RUSQL with an agent](#use-rusql-with-an-agent)
- [Storage, durability and verification](#storage-durability-and-verification)
- [SQL dialect at a glance](#sql-dialect-at-a-glance)
- [Interchange and CLI](#interchange-and-cli)
- [Development](#development)
- [Documentation](#documentation)
- [Support](#support)

## Highlights

- **Disk-first execution.** Immutable pages, overflow values, indexes and external sort/group/join operators keep the working set bounded; private copy-on-write roots give snapshot readers and in-place reuse of unobserved pages. See [docs/DISK.md](docs/DISK.md).
- **Zero core dependencies.** The library and CLI build without external crates and forbid unsafe code. Optional crates under `experimental/` add bounded acceleration, a durable BwTree, Linux `io_uring` and constrained replication.
- **Atomic commits and recovery.** CRC-32C checksummed pages, a synced WAL commit decision, an atomic checkpoint record and bounded, repeatable recovery with an explicit `OutcomeUnknown` outcome.
- **Verifiable storage.** `Database::verify_storage()`, `Database::verify_storage_file(path)` and `rusql DATABASE --verify-storage` walk the WAL, checkpoint, page file, root manifest and live free list without repairing anything, and name every broken invariant; `rusql DATABASE --recovery-report` gives the matching read-only replay/truncation account. Rules and names: [docs/STORAGE-CONTRACT.md](docs/STORAGE-CONTRACT.md).
- **A practical SQLite-style dialect.** All eleven built-in window functions with `ROWS`/`RANGE`/`GROUPS`/`EXCLUDE` and `FILTER`, CTEs, views, triggers, upserts, `RETURNING`, JSON operators and table-valued JSON, `COLLATE`, pragmas and real `integrity_check`. Per-feature status: [compatibility matrix](https://thehamix.github.io/RUSQL/compatibility.html).
- **Built for AI agents.** `rusql --agent` and `rusql --mcp` serve scoped JSON lines and stdio MCP sessions with table and insert-only grants, guarded write previews and optional host approval. See [docs/AGENTS.md](docs/AGENTS.md).
- **Measured, not promised.** A reproducible benchmark suite compares the engine with SQLite under identical seeded workloads and publishes dated single-host reports with throughput, latency percentiles, write amplification, disk usage and cache hit ratio. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md).
- **Bounded and inspectable controls.** Output, work, join, policy and cache ceilings plus shared cancellation, documented per API.
- **Reference engines for comparison.** `MemoryDatabase` and `v2::MemoryDatabase` are explicit resident engines used by SQL equivalence tests; disk execution never falls back to them.

## Quick start

### Install

Prebuilt archives are attached to tagged GitHub releases for **Linux x86_64 GNU**. Download the [v0.5.0 release](https://github.com/TheHamiX/RUSQL/releases/tag/v0.5.0) archive and `SHA256SUMS`, verify and unpack:

```sh
gh release download v0.5.0 --repo TheHamiX/RUSQL \
  --pattern 'rusql-v0.5.0-x86_64-unknown-linux-gnu.tar.gz' \
  --pattern SHA256SUMS
sha256sum -c SHA256SUMS
tar -xzf rusql-v0.5.0-x86_64-unknown-linux-gnu.tar.gz
./rusql-v0.5.0-x86_64-unknown-linux-gnu/rusql --help
```

Or build from source with Rust 1.89 or newer on Linux, macOS or Windows:

```sh
cargo install --git https://github.com/TheHamiX/RUSQL.git --tag v0.5.0 --bin rusql
# or, from a checkout of main:
cargo build --release --bin rusql
```

### Run SQL

```sh
cargo run --release -- app.db -e "
CREATE TABLE readings(id INT PRIMARY KEY, note TEXT);
INSERT INTO readings VALUES (1, 'Ada');
SELECT * FROM readings;
"
```

Scripts run from `-f FILE`, stdin or `--atomic` batches; `rusql app.db` at a terminal opens the interactive shell with dot commands such as `.tables`, `.schema [pattern]`, `.dump [pattern ...]` and `.read file`. See [docs](https://thehamix.github.io/RUSQL/docs.html#cli) for output modes and flags.

### Embed the library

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

`DatabaseOptions` tunes page cache and value size, query/storage bounds, join work, output/work/cancellation limits and WAL/snapshot retention. Prepared statements accept positional (`?`, `?NNN`) and named (`:name`, `@name`, `$name`) parameters; `execute_sql`/`execute_prepared` collect output while `query*` returns fallible cursors. Errors are `DatabaseError` values with a kind and message. More examples live under [examples/](examples/) and in the [documentation guide](https://thehamix.github.io/RUSQL/docs.html).

## Use RUSQL with an agent

```sh
cargo build --release --bin rusql
printf '%s\n' '{"op":"schema","names_only":true}' | target/release/rusql --agent app.db
target/release/rusql --mcp app.db --table readings --max-rows 20
```

Both modes open an existing database read-only by default and answer schema discovery, parameterized queries, plans and guarded write previews over JSON lines or stdio MCP tools. `--table` limits visible tables, `--write-table` and `--insert-only` grant writes, and `rusql::agent::Session::open_reviewed` lets an embedded host approve each commit. Protocol, grants and approval flow: [docs/AGENTS.md](docs/AGENTS.md).

## Storage, durability and verification

A database is a family of files: a WAL journal (`NAME`), a checkpoint (`NAME.checkpoint`), the page file (`NAME.pages`) with its redundant root manifest (`NAME.pages.root`), and two owner locks. The journal sync is the commit decision; the manifest and checkpoint are atomically replaced; recovery replays only committed frames and truncates a torn tail on a writable open. Snapshots pin a committed root and its page frontier, and only unreachable pages are reused in place. The full contract — layouts, lock order, snapshot rules and every invariant name — is in [docs/STORAGE-CONTRACT.md](docs/STORAGE-CONTRACT.md); SQL-level bounds and migration are in [docs/DISK.md](docs/DISK.md).

```sh
rusql app.db --verify-storage
```

The verifier is read-only: it never creates, truncates or repairs a file, and it never takes the owner locks, so it can inspect a database a crashed process left behind. Each problem is reported with a stable invariant name (for example `wal.frame.checksum`, `page.frontier`, `free.overlap`), and the command exits nonzero when anything is violated. `PRAGMA integrity_check` and `PRAGMA quick_check` check the SQL trees and indexes above the storage layer. `rusql app.db --recovery-report` (and `Database::recovery_report_file(path)` / `Database::recovery_report()`) is the matching read-only account of what recovery would replay or truncate — frames, commit sequences, torn tails, page truncation and checkpoint frontier — without creating, locking or rewriting any file.

## SQL dialect at a glance

- **Queries:** `SELECT`, `DISTINCT`, joins (`INNER`, `LEFT`, `CROSS`, `NATURAL`, `USING`), `GROUP BY`/`HAVING`, `ORDER BY`, `LIMIT`/`OFFSET`, `UNION`/`INTERSECT`/`EXCEPT` and `ALL` forms, recursive CTEs, derived tables and correlated subqueries.
- **Windows:** `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE` and aggregate windows with `ROWS`/`RANGE`/`GROUPS`, `EXCLUDE` and aggregate `FILTER`.
- **Writes:** multi-row `INSERT`, `INSERT ... SELECT`, conflict clauses and upserts, `UPDATE ... FROM`, `ORDER BY`/`LIMIT` on `UPDATE`/`DELETE`, `RETURNING`, transactional `BEGIN`/`COMMIT`/`ROLLBACK`/savepoints and atomic batches.
- **Schema:** tables and temporary tables, `CREATE TABLE ... AS SELECT`, views with `INSTEAD OF` triggers, row triggers, `ALTER`, `ATTACH`/`DETACH`, expression/partial/`COLLATE` indexes, `ANALYZE` and `EXPLAIN [QUERY PLAN]`.
- **Functions:** text, numeric, date/time (`date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime`, `timediff`), JSON scalars, `->`/`->>` operators, JSON/JSONB aggregates and `json_each`/`json_tree` table functions.
- **Types and integrity:** `NULL`, integer, real, text, blob; primary/unique/composite/named keys, `CHECK`, `FOREIGN KEY` actions, `WITHOUT ROWID`/`STRICT` accepted from SQLite imports.
- **Pragmas:** introspection (`table_info`, `table_xinfo`, `table_list`, `index_info`, `foreign_key_list`, `foreign_key_check`, `integrity_check`, `quick_check`, …) and setters (`foreign_keys`, `case_sensitive_like`, `busy_timeout`, `user_version`, `journal_mode`).

Exact supported, partial and rejected behavior is listed in the [compatibility matrix](https://thehamix.github.io/RUSQL/compatibility.html); remaining gaps are in [docs/ROADMAP.md](docs/ROADMAP.md).

## Interchange and CLI

- **CSV:** streamed typed import/export with an atomic import, headers, `\N` NULLs and `X'HEX'` blobs; `--import-csv`/`--export-csv` and `.import`.
- **SQL dump/restore:** schema, rows and triggers as streamed SQL with atomic restore (`--dump`, `--restore`, `.dump [pattern ...]`).
- **Portable snapshots:** exact identity-preserving export/import (`--export`, `--import`), compaction with `--vacuum`.
- **SQLite import:** read-only `Database::import` and `--import` read SQLite 3 files — rowid and `WITHOUT ROWID` tables, supported `STRICT` definitions, overflow chains, UTF-8/UTF-16 text and `user_version`; rusql never writes SQLite files.
- **CLI:** interactive shell, sqlite3-style dot commands, output modes `list`/`tabs`/`csv`/`column`/`insert`, `--atomic` batches, `--checkpoint`, `--verify-storage`, `--recovery-report` and agent modes. Details: [docs guide](https://thehamix.github.io/RUSQL/docs.html), [SQLite import](docs/DISK.md#sqlite-import-and-migration).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo +1.89.0 check --all-targets
```

Deterministic fuzz, property and differential targets use fixed seeds and no extra dependencies; failures print the target, seed, case and recipe, and honour `RUSQL_FUZZ_SEED` and `RUSQL_FUZZ_CASES`:

```sh
cargo test --test fuzz_targets --test fuzz_storage --test differential_fuzz \
  --test fuzz_stress --test fuzz_security --test fuzz_paths
```

Benchmarks run the same seeded workloads against RUSQL and SQLite and write a dated report:

```sh
cargo run --release --example bench_suite -- --profile ci --seed 20261222 \
  --sqlite-driver benchmarks/sqlite_driver.py \
  --report docs/benchmarks/2026-12-23-bench-suite-ci.md
```

Hosted CI runs formatting, Clippy, debug, doc and release tests, examples and CLI smoke on Linux, macOS and Windows, plus the Rust 1.89 MSRV check and four optional crates. On Unix, durable storage syncs the parent directory; on Windows it syncs files and relies on NTFS metadata journaling. Hard-memory acceptance runs are Linux-only. See [docs/FUZZING.md](docs/FUZZING.md), [docs/BENCHMARKS.md](docs/BENCHMARKS.md) and [docs/VALIDATION.md](docs/VALIDATION.md).

## Documentation

| Document | Contents |
| --- | --- |
| [Website](https://thehamix.github.io/RUSQL/) | landing page, quick start and project overview |
| [Documentation guide](https://thehamix.github.io/RUSQL/docs.html) | install, embedded API, SQL, limits, interchange and CLI |
| [Compatibility matrix](https://thehamix.github.io/RUSQL/compatibility.html) | supported, partial and not implemented SQLite-shaped behavior |
| [Architecture and platforms](https://thehamix.github.io/RUSQL/architecture.html) | pages, WAL, snapshots, limits and platform support |
| [docs/STORAGE-CONTRACT.md](docs/STORAGE-CONTRACT.md) | file family, formats, locks, snapshot rules, verifier invariants |
| [docs/DISK.md](docs/DISK.md) | disk engine bounds, formats and migration |
| [docs/AGENTS.md](docs/AGENTS.md) | agent interface: JSON lines, MCP, grants, previews, approval |
| [docs/BENCHMARKS.md](docs/BENCHMARKS.md) | benchmark profiles, metrics, seeds and dated reports |
| [docs/FUZZING.md](docs/FUZZING.md) | deterministic fuzz/differential seeds and reproduction |
| [docs/VALIDATION.md](docs/VALIDATION.md) | fresh validation evidence |
| [docs/READINESS.md](docs/READINESS.md) | embedded database contract and compatibility limits |
| [docs/ROADMAP.md](docs/ROADMAP.md) | roadmap and remaining gaps |
| [CHANGELOG.md](CHANGELOG.md) | release history |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | architecture notes |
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
