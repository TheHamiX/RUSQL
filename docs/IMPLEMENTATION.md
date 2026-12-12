> Primary development API/CLI now use [disk-backed SQL](DISK.md).
> This document's resident catalog/file sections describe the explicit
> `MemoryDatabase` reference engines. Disk storage uses private page roots,
> descriptor recovery and external operators instead.

# Embedded engine implementation ledger

Approved by the user on 2026-12-07: execute all readiness gates without further
milestone approval. Specification: [READINESS.md](READINESS.md).

Constraints: safe Rust, zero external dependencies, Rust 1.89 minimum, preserve
existing files through an explicit compatibility path, retain existing tests.
Original implementation worktree: `codex/embedded-completion`. Its candidate and
the existing stabilization changes were reconciled into the user's project folder
on 2026-12-10. The current combined delivery also includes the additive
[v2 integration](V2.md); see [orchestration/STATE.md](orchestration/STATE.md).

## Execution and ownership

| Task | Deliverable and implementation | Acceptance | State |
| --- | --- | --- | --- |
| 1 | Flat `CompoundSelect`/UNION AST, parser, binding traversal and executor; port local v0.3 implementation to current prepared/query-budget APIs | NULL/duplicates/mixed chains, full validation, named/positional/direct/atomic queries, global ordering/pages and output budgets | implemented |
| 2 | Strict CSV parser/export and portable SQL dump/restore; library and CLI; preserve BLOB/NULL/text exactly | Malformed import and constraint failures publish nothing; quoted UTF-8/newlines, defaults, reordered headers, dump/schema/index round trips | implemented |
| 3 | Durable storage envelope and redo journal; page/checksum helpers, bounded loading, recovery under exclusive lock | Old-format fixtures readable; corrupt/truncated files rejected; injected I/O failures and subprocess crash/reopen; recovery repeatable | implemented |
| 4 | Catalog table constraints, composite keys, CHECK, foreign keys and reference actions; parser/schema/export/storage integration | All DML and ALTER paths, NULLs, deferred transaction validation where specified, rollback/reopen and schema replay | implemented |
| 5 | Query composition: nonrecursive CTE, derived tables, scalar/EXISTS/IN subqueries with bounded nesting and explicit correlation rules | Empty-input binding, cardinality, aliases/shadowing, parameters, bounds and atomic rollback | implemented |
| 6 | Read-only connections, shared reader/exclusive writer locking, bounded busy wait, transaction snapshot reads | Multiple readers and writer contention, read-only write rejection, cross-process lock release and recovery | implemented |
| 7 | Query allocation/work limits, cancellation, bounded hash-build/output/grouping and iterator query API | Oversized intermediate/output/hash/group work fails predictably, no publication on errors, empty sources avoid unnecessary RHS work | implemented |
| 8 | Integration and conformance: combined features, examples and migration/versioned feature matrix | fmt, Clippy, debug/release/doc tests, MSRV, CLI smoke/dump/recovery flows, independent code review | implemented |

Tasks 1 and 2 share Database routing and module exports: task 1 owns db.rs/lib.rs
initially; task 2 supplies pure catalog/statement helpers and CLI then root adds
its Database methods. Task 3 owns storage.rs and catalog save/load only and
supplies lock/recovery hooks to root. Task 4 starts after 1/3 release AST/catalog
ownership. Task 5 follows task 1 and must preserve its compound semantics.
Root integrates shared interfaces sequentially. No automatic pushes or merges.

## Rulings

- Ruling: continue in an attached isolated worktree containing the reviewed local
  stabilization changes; this avoids concurrent changes on main.
- Ruling: reuse old local UNION/CSV sources as implementation references, while
  adding failing integration tests against the current engine before porting.
- Ruling: classify mandatory readiness features separately from optional SQL
  windows, recursive CTEs, replication and server protocols, as the approved
  embedded contract already does.

## Verification records

The original embedded implementation grew from 183 to 330 code tests, with
3 documentation tests. Those historical results precede the integration and
independent review fixes in the current folder. Fresh combined acceptance,
executable workflows, source identity and remaining limits are recorded in
[VALIDATION.md](VALIDATION.md).
