# Primary disk architecture — 2026-12-12

The primary Database API and CLI execute from authoritative disk pages.
Whole-database RAM dependence has been removed from those paths; resident engines
have explicit MemoryDatabase names for reference testing. [DISK.md](DISK.md)
describes the implementation and bounds. `Database::vacuum(DEST)` writes a
compacted fresh database with only live pages; Windows builds now compile for
the disk engine, with file-sync durability instead of directory fsync.
See the Unreleased and 0.5.0 sections of [CHANGELOG.md](../CHANGELOG.md) for
the latest additions and their limits.

---

# RUSQL roadmap

The 0.3 embedded contract, extended by the 0.4.0 and 0.5.0 releases, is tracked by
[READINESS.md](READINESS.md) and [IMPLEMENTATION.md](IMPLEMENTATION.md).
Safe Rust, zero external dependencies and Rust 1.89 remain project constraints.

| Milestone | Delivered behavior |
| --- | --- |
| Stabilization | Mixed-case persisted index identity, hash/general equivalence and existing regression preservation |
| Compound queries | UNION/UNION ALL, global tails and parameter/output validation |
| Interchange | Atomic CSV and portable SQL dump/restore in Rust and CLI |
| Integrity | Composite/named keys, CHECK, foreign-key actions, schema evolution and replay |
| Query composition | Correlated scalar/EXISTS/IN, derived tables, nonrecursive CTEs, INSERT SELECT and WITH writes |
| Recovery | Versioned checksum envelope, page I/O, redo journal and crash/restart tests |
| Coordination | Shared read-only readers, exclusive writers and busy timeouts |
| Controls | Output/key/work ceilings, cancellation and simple SELECT streaming cursors |
| Integration | Debug/release/MSRV/Clippy/doc checks, examples and documented compatibility boundaries |

Delivered after 0.3.0 and collected in 0.4.0: INTERSECT/EXCEPT, recursive
CTEs, savepoints, window functions, equality-join index probes, compacted-copy
vacuum, a Windows compile path, and these SQLite catch-up steps: window
ROWS/RANGE frames, INTERSECT/EXCEPT ALL,
GROUP BY/ORDER BY ordinals and aliases, type parameters; then AUTOINCREMENT,
HAVING aliases, NATURAL JOIN/USING, UPDATE/DELETE ORDER BY/LIMIT and standalone
VALUES; then read-only VIEW and introspection PRAGMA; then row triggers and
ATTACH/DETACH; then ordered composite/range disk indexes, a cost-based access
planner, in-place page reuse for unobserved pages and smaller row-only commits;
then SQLite 3 file import (read-only through `Database::import` and
`--import`), SQLite-style API helpers (`execute_batch`, `changes`,
`last_insert_rowid`) and sqlite3-style CLI dot commands and output flags;
then SQLite-style expressions (bitwise operators, `IS`/`IS NOT`, `GLOB`),
more scalar functions including `printf`/`format` and scalar `min`/`max`,
seven more read-only pragmas and CLI `.mode column`.

Delivered after 0.4.0 and collected in 0.5.0: `INSERT OR ...` conflict
clauses and `ON CONFLICT` UPSERT in the memory, v2 and disk engines;
`RETURNING` on top-level `INSERT`, `INSERT ... SELECT`, `UPDATE` and `DELETE`
in those engines; `CREATE TABLE ... AS SELECT`, connection-local
`CREATE TEMP/TEMPORARY TABLE` with shadowing and `UPDATE ... FROM` in the same
engines; column/expression `COLLATE` (BINARY, NOCASE, RTRIM), expression and
partial indexes with collation-aware planning and migration; and `INSTEAD OF`
triggers on views in the memory, v2 and disk engines.

Delivered after 0.5.0 (unreleased): GROUPS and EXCLUDE window frames, FILTER
on aggregates and aggregate window functions, seven date/time scalar functions,
text JSON functions and SQLite JSONB interchange, PRAGMA
setters for connection-local `foreign_keys`, `case_sensitive_like`,
`busy_timeout`, fixed `journal_mode` and transactional persisted `user_version`,
and persisted `ANALYZE` table/index statistics with DDL/DML invalidation,
stats-aware cost estimates plus `EXPLAIN` and `EXPLAIN QUERY PLAN` plan output;
then planner OR/IN index unions, covering/index-only reads and cost-ordered
disk joins with collation-safe equality probes; deterministic fuzz,
property and differential suites for lexer/parser, SQL evaluation, WAL/page
decoders, SQLite import, transactions, resource limits, concurrency,
corruption/crash cases and path/symlink security with documented seeds wired
into CI; and a reproducible disk benchmark suite covering point, index, join,
aggregate, sort and window reads plus insert, update, delete, durable commit,
checkpoint, recovery, vacuum, import and export, with documented seeds and
profiles, a SQLite comparison, dated reports published under
[docs/benchmarks](benchmarks/) and no speedup claim.

Also delivered after 0.5.0 are packed pages and rows, batched
page updates, per-generation catalog and page caching, real disk consistency
checks, selective index joins, all eleven built-in window functions, `total`,
`group_concat`, `string_agg`, JSON operators, JSON and JSONB aggregates,
`json_each`, `json_tree`, `jsonb_each` and `jsonb_tree` in FROM and JOIN clauses,
SQLite JSONB interchange, and the local agent interface behind
`rusql --agent DATABASE`, `rusql --mcp DATABASE` and `rusql::agent::Session`
(JSON lines or stdio MCP tools, scoped table and insert-only grants, guarded
write previews and optional host approval before a commit).
SQLite import now converts rowid and `WITHOUT ROWID` tables to native rows and preserves `user_version`.
The disk CLI supports multiline interactive input and filtered schema and SQL dumps.
Disk read snapshots now coexist with one live writer across connections and
processes: snapshots hold a shared page lock, opens and commits serialize only
through the short `.gate.lock` gate, and in-place page reuse is skipped while
any snapshot is alive so pinned versions stay intact (legacy databases without
the gate keep the shared-owner-lock read mode).
See [DISK.md](DISK.md#file-compatibility-and-migration) before upgrading.

Known SQLite gaps include native `WITHOUT ROWID` storage, hidden JSON table columns,
timezone-aware `localtime`, virtual-table import and writing
SQLite database files.
Further releases may also select full index tombstone cleanup or stronger
platform/hardware durability certification.
The additive v2 profile below supplies immutable committed snapshot readers and
bounded replication through its companion crate. Multiple concurrent writers,
network server protocols, arbitrary replicated SQL conflict resolution and
SQLite compatibility still need separate designs and conformance targets.
No future feature is implied by the current release's completion.

Each future milestone should preserve old data or define a tested migration,
cover success/error/NULL/empty/rollback cases, validate optimized paths against
references, and update the supported contract only after fresh verification.

## Exploratory next-generation architecture

The [Persian architecture proposal](NEXTGEN_ARCHITECTURE.fa.md) and its
[staged implementation roadmap](NEXTGEN_ROADMAP.fa.md) are historical design
inputs. The [integrated v2 profile](V2.md) adds RUSQLW2 storage, snapshot readers,
SQL page projections and optional companion crates alongside the 0.3 API.
[The integration ledger](orchestration/STATE.md) and [fresh validation](VALIDATION.md)
identify implemented paths and evidence. The original proposals do not imply
beyond-RAM SQL planning, automatic BwTree/direct-I/O query selection or arbitrary
offline SQL replication; those need their own acceptance work.
