# Changelog

## Unreleased

- Add an opt-in v2 SQL facade and `rusql-v2` script tool with stable table/column/row identities, private write batches, immutable snapshots, bounded scalar cursor batches, explicit transaction outcomes, checksummed WAL recovery/checkpoint, bounded metadata, and offline legacy import/export. The legacy `RUSQL` format and CLI remain available.
- Add a portable storage I/O/fault harness, reference 4 KiB copy-on-write pager, bounded Rayon/AVX-512 comparison companion, concurrent immutable-delta index experiment, Linux io_uring adapter and fixed-page O_DIRECT experiment, bounded HLC replication profile, and three checked finite TLA+ models. These optional components retain separate persistence/integration and release gates described in `docs/NEXTGEN_IMPLEMENTATION.fa.md`.
- Resolve CREATE INDEX collisions against loaded mixed-case index names using the same ASCII case-insensitive rules as storage and schema changes. Ordinary collisions leave the database unchanged; IF NOT EXISTS preserves the original index definition. Add file-reopen, direct-AST, transaction and atomic-batch regressions.
- Cover equality joins against general ON evaluation with hand-checked numeric-boundary, NULL, duplicate, composite BLOB, boolean and pair-budget regressions; document current hash joins, range planning and remaining embedded readiness gates.
- Account for materialized value bytes in `QueryLimits` (`max_intermediate_bytes`, default 64 MiB per source/join stage) alongside the row and join-pair budgets, and add a nested-loop join benchmark. The new public field breaks existing `QueryLimits` struct literals; add it or finish the literal with `..Default::default()`.
- Accumulate aggregates in one pass without materializing a value vector per aggregate or cloning scopes into groups, cutting GROUP BY time and per-group allocation (~40% faster here).
- Restrict `<`, `<=`, `>` and `>=` predicates to a single-column index key range in SELECT, UPDATE and DELETE candidate lookup; the full predicate still decides every row.
- Share table/column names between the row scopes of one source and move scopes into output rows instead of copying them (~2.5× faster full scans, grouping and sorting here).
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
