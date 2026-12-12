# Changelog

## 0.3.0 — 2026-12-12

- Make `Database`, `v2::Database`, `rusql` and `rusql-v2` use authoritative disk
  pages, fixed-size descriptor WAL/checkpoint recovery and immutable snapshot
  roots. Persistent SQL no longer requires the database to fit in RAM.
- Keep rows, index entries, private transaction changes and blocking SQL
  intermediates on disk with bounded page caches, sort runs and merge readers.
  Stream joins, grouping, DISTINCT, compounds, CTEs, constrained DML and cascades.
- Add prepared/named owned row cursors, disk-backed batch cursors, streamed
  CSV/SQL interchange and exact portable migration/export with source preservation.
- Keep resident reference implementations under explicit `MemoryDatabase`,
  `v2::MemoryDatabase`, `rusql-memory` and `rusql-memory-v2` names. Primary names,
  error/configuration types and connection APIs change during development;
  consumers must update imports. Disk SQL has no resident-engine fallback.
- Preserve constraints, stable identities, metadata, transaction sequence and
  exact REAL bits in streamed imports from earlier development formats.
- Document per-record/schema bounds, scratch files, Unix persistence and
  append-only page growth. Export/import provides offline live-row copying;
  online page reclamation is not implemented.

- Integrate the four opt-in acceleration, BwTree, Linux io_uring and replication companion crates, executable examples and bounded protocol models; keep their dependencies and unsafe boundaries outside the core.
- Correct nonlateral derived-source scope barriers and self-referential/cyclic FK key swaps. Resolve cascade demands and local/index validation at the final surviving state while retaining immediate RESTRICT, rollback and stable removal identities.
- Preserve connection work/output/cancellation controls across v2 reads, writes and page SQL; avoid unrelated FK scans for all-read atomic batches. Reject malformed identity frontiers and duplicate replay operations.
- Add UNION/UNION ALL, nonrecursive CTEs, aliased derived tables, correlated scalar/EXISTS/IN subqueries, INSERT SELECT and WITH writes with statement snapshot semantics.
- Enforce named/table/composite keys, CHECK and foreign keys with update/delete actions, bounded cascades, schema evolution and persisted validation.
- Add strict atomic CSV import, exact CSV export and SQL dump/restore through library and CLI, including protection for database and recovery sidecars.
- Add versioned checksummed snapshots, bounded page I/O, synced whole-file redo journals, repeatable recovery and explicit indeterminate-commit poisoning; preserve legacy read/migration support. Older binaries cannot read new saves.
- Extend the explicitly resident reference engine with shared read-only opens, exclusive writers, busy timeouts, CLI connection options and process/crash coordination regressions. Disk primary connections use a shared coordinator and one writer.
- Add ExecutionLimits, cooperative cancellation and snapshot QueryCursor APIs. Disk primary queries spool externally; the resident reference engine retains its bounded materialized complex-query implementation.
- Public API: new AST variants and Catalog.constraints affect exhaustive matches/struct literals; use Catalog::default() and update matches. Primary database names now select disk storage. Reference OpenOptions/ExecutionLimits/QueryCursor APIs remain available under their explicit modules. The file format belongs to RUSQL, not SQLite.

- Resolve CREATE INDEX collisions against loaded mixed-case index names using the same ASCII case-insensitive rules as storage and schema changes. Ordinary collisions leave the database unchanged; IF NOT EXISTS preserves the original index definition. Add file-reopen, direct-AST, transaction and atomic-batch regressions.
- Cover reference-engine equality joins against general ON evaluation with hand-checked numeric-boundary, NULL, duplicate, composite BLOB, boolean and pair-budget regressions.
- In the resident reference engine, account for materialized value bytes in `QueryLimits` (`max_intermediate_bytes`, default 64 MiB per source/join stage) alongside the row and join-pair budgets, and add a nested-loop join benchmark. The new public field breaks existing `QueryLimits` struct literals; add it or finish the literal with `..Default::default()`.
- In the resident reference engine, accumulate aggregates in one pass without materializing a value vector per aggregate or cloning scopes into groups, cutting GROUP BY time and per-group allocation (~40% faster here).
- In the resident reference engine, restrict `<`, `<=`, `>` and `>=` predicates to a single-column index key range in SELECT, UPDATE and DELETE candidate lookup; the full predicate still decides every row.
- In the resident reference engine, share table/column names between the row scopes of one source and move scopes into output rows instead of copying them (~2.5× faster full scans, grouping and sorting here).
- Decode storage values in place and reuse one field buffer per loaded record, removing per-field and per-record allocations.
- Treat `a` and `t.a` as one `ORDER BY` name when repeated projections resolve to the same expression.
- Reject a symlinked `.lock` sidecar as well as a symlinked database file.
- Track the regression test suite in git; `.gitignore` no longer excludes `tests/`.
- Reuse the held connection lock when `save_as` receives another spelling of the current database file (such as a relative path), with a regression test.
- Treat repeated identical projections as one `ORDER BY` name while genuine duplicate aliases still fail.
- Reject `DISTINCT` queries whose `ORDER BY` terms are not selected expressions, removing ordering by an arbitrary representative row.
- Compact deleted rows in one pass and replace per-entry hash lookups with sorted-position searches.
- Bound SELECT source growth and nested-loop pair attempts with configurable `QueryLimits`, including prepared/direct/atomic execution; retain batch and transaction failure guarantees.
- Use stable bounded heap selection for ORDER BY with LIMIT, preserving tie order, full expression-error visibility and DISTINCT/grouping semantics; add an equivalent-results median/p95 benchmark.
- Add typed positional/named parameters, owned reusable `PreparedStatement` handles and bounded exact-SQL LRU caching; validate bindings before execution and resolve schema on each use.
- Support `?`, `?NNN`, `:name`, `@name`, `$name`, 1-based metadata inspection and cached one-statement convenience APIs; reject unbound parameters across legacy batches before mutation.
- Add exact binary `Value::Blob`/`DataType::Blob`, SQL BLOB declarations and hex literals, explicit UTF-8 casts, byte LENGTH/SUBSTR, binary ordering/indexing and replayable defaults.
- Retain existing RUSQL files/header while adding the `x` binary value tag; older readers reject BLOB types/values. Additive public enum variants require exhaustive-match updates.
- Document binding/cache/binary guarantees; add an asserting prepared example and checksummed parse-inclusive versus reusable-prepared benchmark observations without speed guarantees.

- Coordinate file-backed connections with exclusive OS sidecar locks.
- Bound SQL and storage input through configurable Limits.
- Share transaction snapshots until first mutation; SELECT preserves sharing.
- Require Rust 1.89 for dependency-free standard-library file locks.
- Document concurrency, input bounds and remaining limitations in docs/HARDENING.md.

## 0.2.0 — 2026-12-07

- Publish the engine sources, regression tests, examples and CI to GitHub; align package metadata with the repository's existing GPLv3 license and document the remaining roadmap.
- Add ALTER TABLE RENAME TO, RENAME COLUMN, ADD COLUMN and DROP COLUMN with atomic validation, typed defaults and existing-row backfill.
- Add DROP INDEX IF EXISTS, optional ON table disambiguation and protection for indexes backing column constraints.
- Preserve indexed column references and custom index names across schema changes; migrate canonical constraint index names with renames.
- Make schema exports replay the exact index definitions even after replacement or reuse of generated index names.
- Add parser, schema, persistence and rollback regression coverage plus a schema migration example; retain exactly RUSQL as the file header.

## 0.1.0

- Use **rusql** consistently for the package, crate, binary, shell, examples and generated graph. Use exactly `RUSQL` as the storage header.
- Preserve transaction snapshots after failed commits, stage file-backed autocommit writes, skip persistence for SELECT/read-only transactions, and add `Database::execute_atomic`.
- Add SQL three-valued NULL logic, lazy boolean/null functions, exact mixed integer/float comparison, consistent signed-zero/NaN collection keys and checked numeric casts.
- Validate columns/functions/aggregate grouping before scanning; reject invalid queries even over empty tables.
- Use compound/composite equality index candidates and residual predicate checks across SELECT, UPDATE and DELETE.
- Replace unsafe temporary-path collisions with exclusively created temporary files, validate malformed storage, and encode quoted identifiers in the RUSQL format.
- Validate table mutation inputs and preserve row/index state on failed constraints.
- Require statement separators, reject malformed comments/literals/unsupported type parameters, support the full signed integer literal range, and improve shell statement splitting; bound expression nesting to prevent stack exhaustion.
- Add CLI execution/file/stdin modes, reliable failure exit codes, version output and unfinished-transaction detection for scripts.
- Export quoted schema/default/index definitions; normalize typed DEFAULT values.
- Add regression coverage, README, architecture notes, demo SQL, a license file, Cargo artifact ignores and cross-platform CI.
