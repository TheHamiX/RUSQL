# Embedded 0.3 and v2 integration plan

User selection: 2026-12-10, 0.3 plus the full existing v2 implementation.
Execution is authorized across the named worker chats. This plan extends the
versioned embedded contract; it does not redefine SQLite compatibility.

## Architecture and interfaces

Retain the 0.3 SQL parser, catalog, constraint executor, legacy redo-journal
Database and cursor. Add public `rusql::v2`, `rusql::storage::{io,wal,pager,fault}`
and `rusql::query::{batch,bind,budget,cursor,operator}` under the existing module
root files. Both binaries share the enhanced SQL semantics; `default-run`
continues to select `rusql`. v2 has a separate format and an explicit offline
import/export path. Never select a weaker format/recovery path implicitly.

## Work packages

1. Reconcile embedded candidate into this folder, retaining recoverable originals.
   Completed: 51 files; original NEXTGEN and project-intro content retained.
2. Independently review and repair SQL correctness. Derived sources carry an
   explicit `Statement::Derived` barrier while lexical CTEs remain visible.
   Cascade changes must bind original row identities and converge for cyclic
   key transitions. Keep deterministic conflict detection and rollback.
3. Integrate v2 source and conformance. Persist all catalog constraints in an
   extended logical WAL schema record and continue reading the prior R2B1
   record. Route CTE/compound/derived reads through the current query engine.
   Track direct/cascade removals through statement-scoped exact offsets so
   duplicate row payloads do not substitute for stable RowId identity.
   Verify actual storage bits when deciding deltas, preserving REAL signed zero.
4. Connect the existing page tree to SQL through an explicit, tested adapter.
   Define authority, publication and rebuild/recovery first; a standalone tree
   or copied module alone does not satisfy this package. Keep limitations
   explicit if SQL planning/catalogs continue to materialize in memory.
5. Reconcile optional crates and protocol models against the integrated core.
   Preserve opt-in dependencies/unsafe boundaries outside the safe zero-dependency
   core. Test portable/default paths, bounded schedules, durable SQL replication
   projection and required-native paths when available. Historical benchmarks
   and TLC output must stay labeled historical until rerun.
6. Review the combined changes independently, fix confirmed failures, then run
   final acceptance against the exact resulting source. Register executable
   examples in CI and label the preserved 0.2 video as historical.

## Final acceptance

- Core formatting, denied-warning Clippy, debug/release/doc suites and Rust 1.89.
- Legacy migration, constrained CTE/compound/prepared workloads on v2; WAL and
  checkpoint reopen, original data/RowId and exact BLOB/REAL preservation.
- Shared immutable v2 snapshots and writer admission/conflict outcomes.
- Page adapter SQL/row equivalence, atomic visibility, restart/rebuild and
  interrupted publication behavior.
- All four experimental crate checks/tests; models with an identified TLC jar
  if available. Record native/platform prerequisites instead of fabricating runs.
- Integrated examples and CLI SQL, CSV, dump/restore, read-only and v2 migration.
- Fresh `docs/VALIDATION.md` record and updated current feature/format matrix.

Linux execution does not establish macOS/Windows runtime acceptance. Native
kernel and CPU paths need their actual exercised branch recorded. No remote
publication or release is required for the local reviewable result.

## Durable state

See STATE.md and per-worker reports for exact owners, chat IDs and next actions.
Credentials are not part of project state or worker context. Completed reports
and concise source pointers provide replacement-chat handoffs; host-managed
context compaction is not assumed to have a manual API.
