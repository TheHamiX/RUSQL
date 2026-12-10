# Embedded database readiness

Assessment date: **2026-12-10**. Target: an embedded, file-backed Rust database,
continuing the existing RUSQL implementation. This is a proposed completion
contract with acceptance gates, not a claim that the missing features exist.

## What completion means

A release is complete against a versioned feature contract when every required
capability has executable success, failure, rollback and compatibility evidence.
A passing regression suite alone does not prove complete SQL support or crash
safety. No percentage is assigned: there is no defined denominator for every
possible database capability.

Keep the current project constraints: safe Rust, no external dependencies,
Rust 1.89 or newer, and a documented migration before changing storage
compatibility. Continue to support the Rust library and script/interactive CLI.
SQLite SQL behavior can be used as a comparison for explicitly shared features;
RUSQL retains its documented types, NULL rules and file format. SQLite file/API
compatibility is a separate target.

## Current evidence

The source at baseline `742f5f3` has tables, typed values and BLOBs, column
constraints, prepared bindings, schema changes, joins, grouping, transactions,
atomic batches, exclusive file locks and whole-file persistence. Equality and
single-column range indexes are implemented. Eligible equality ON predicates
use hash joins; other predicates use nested loops.

The original baseline evidence remains valid for the legacy API. The additive
v2 work is tested separately and deliberately does not change the legacy file
format. The latest local Linux run includes the v2 storage, cursor, CLI and
failure-harness tests; the optional crates have independent manifests and locks.
The configured macOS/Windows CI was not executed during this assessment. The
existing graphify outputs predate recent source changes; source code and freshly
executed tests take precedence over that graph.

The assessment reproduced a storage defect: a valid loaded index named `MiXeD`
allowed `CREATE INDEX mixed` to save a duplicate that prevented reopening. The
fix checks collisions without ASCII case sensitivity and preserves the existing
definition for `IF NOT EXISTS`. Six new regressions failed before that fix and
passed afterward. Four additional tests protect hash/general join equivalence
for exact mixed numeric keys, duplicates, NULLs, composite binary keys,
booleans and pair budgets. See `tests/index_names.rs` and `tests/joins.rs`.

Validation before the next-generation implementation commit, on Linux:

- `cargo fmt --all -- --check`: passed; baseline formatting corrected.
- `cargo clippy --all-targets -- -D warnings`: passed.
- `cargo test --all-targets`: 252 passed, 2 explicit crash-harness helpers ignored, no failures.
- `cargo test --doc`: 2 passed, no failures.
- `cargo test --release --all-targets`: 252 passed, 2 ignored, no failures.
- `cargo +1.89.0 check --all-targets`: passed with the declared minimum Rust.
- `git diff --check`: passed.

All four optional crates also passed their Rust 1.89 test suites: accelerated
12, BwTree 12, replication 18 and io_uring 7 tests; two native io_uring tests
remain opt-in. The native WAL and direct-page round trips were also exercised
explicitly on this Linux host. Windows `cargo clippy --target
x86_64-pc-windows-gnu --all-targets -- -D warnings` passed as a cross-compilation
check. Windows tests were not executed; durable v2 tests are Unix-only, and two
Windows regressions instead require unsupported persistent opens to leave files
and sidecars untouched.

These checks cover the current contract and the added regressions. They do not
close the missing-feature, concurrency or crash-recovery gates below.

## Required delivery gates

| Gate | Current state | Evidence required before closing |
| --- | --- | --- |
| Existing behavior and metadata integrity | Regression baseline exists; mixed-case collision fixed in this change | Full format, Clippy, debug/release and doc suites; stored fixtures reopen after successful/failed writes; optimization/reference results agree |
| Compound queries | UNION / UNION ALL absent | Defined equal column counts, left-to-right combination, duplicate/NULL/value semantics, names from the first SELECT, final ORDER BY/LIMIT, prepared/direct/atomic execution and bounded intermediates |
| Data interchange and recovery tools | Schema export and save_as exist; CSV and portable data dump absent | CSV quoting/newlines/UTF-8/header/NULL contract; errors roll back an entire import; exact binary/text/NULL round trips; data dump and restore preserve rows, defaults and indexes |
| Relational integrity | Column PK/UNIQUE/NOT NULL exist; table/composite PK, CHECK and FK absent | Enforced INSERT/UPDATE/DELETE and ALTER behavior, NULL semantics, parent-key changes, reference actions, rollback, reload validation and schema export |
| Query composition | Subqueries and CTEs absent | Separate designs for scalar/EXISTS/IN/derived queries and nonrecursive CTEs; unambiguous name binding, cardinality errors, bounded nesting, parameter metadata and empty-input validation |
| Recoverable persistence | v2 WAL, checksums, checkpoint, bounded replay and pager reference exist; SQL still uses the in-memory catalog adapter | Commit/recovery protocol, format compatibility, deterministic I/O failures and subprocess crash tests; acknowledged durable commits survive supported restart conditions; interrupted operations recover an entirely old or new state |
| Reader/writer coordination | One exclusive file-backed connection | Explicit read-only/open/busy behavior; multiple readers with one writer under a documented isolation model; cross-process tests including lock release after process death |
| Resource bounds and scale | Sources/pairs/value bytes bounded; whole database and query outputs materialized | Bound or stream projection/group/sort/hash-build allocations; handle empty hash inputs without RHS work; define cancellation/work limits; benchmark actual supported workloads and memory use |
| Release and compatibility | Cross-platform CI configured; current dialect documented | Versioned supported-feature matrix, migration fixtures, documented public API changes, minimum-Rust and platform checks, reproducible correctness/performance records and no unresolved critical data-loss/wrong-result defects |

SQL windows, recursive CTEs, replication, a network server and multiple concurrent
writers need their own contracts if selected for a later release. Their absence
does not establish or refute completion of a specifically versioned embedded
feature set.

## Storage work must start with recovery semantics

The v2 WAL and checkpoint use checksums, a durable prefix and an exclusive owner
lock. The fault harness kills child processes at write, sync, rename and
directory-sync barriers and reopens the database. The portable capability is
Unix directory synchronization; persistent v2 opens fail explicitly where that
contract cannot be provided. The legacy save path remains best effort and keeps
its original format. A full power-loss claim still requires hardware and platform
evidence, and a committed suffix removed by an external device failure cannot
be distinguished without an independent witness.

Before changing the format, specify commit outcomes before/after each durable
write and rename; recovery ownership under the lock; repeatable recovery after
another interruption; corruption detection; and reading/migrating old fixtures.
Inject failures at those boundaries and run child-process crash/reopen checks.
A journal or WAL and a pager are separate designs; adding one name to the source
does not close the durability gate.

## Next SQL milestone: UNION / UNION ALL

Preserve simple SELECT behavior and represent a compound query separately, so
the existing SELECT AST does not become a recursive join of query tails. Parse
an iterative chain of SELECT cores and one final ORDER BY/LIMIT/OFFSET. Start
with unparenthesized UNION and UNION ALL; INTERSECT/EXCEPT, per-arm ordering and
parenthesized compounds remain explicitly rejected in this milestone.

Validate every arm, including empty results. Require equal projection counts.
Take output names from the first arm; retain values without implicit cross-arm
coercion. UNION removes duplicate complete rows using existing Value equality,
including NULL keys; UNION ALL retains multiplicity. Evaluate mixed chains left
to right. Final ordering refers to output names/selected expressions under a
documented binding rule; preserve the existing rejection of ordinal ORDER BY.
Apply the final page once after combining the arms. Define and test compound
output row/byte limits in addition to each arm's SELECT budget before executing
unbounded chains.

Use the same parameter-slot allocation across the whole statement. Read-only
routing, direct AST execution, prepared execution, atomic-batch classification
and transaction snapshots must all recognize the compound statement. No writes
or file-format changes are needed. Acceptance examples include:

```sql
SELECT 1 AS n UNION ALL SELECT 1;       -- two rows
SELECT NULL AS n UNION SELECT NULL;     -- one NULL row
SELECT 2 AS n UNION SELECT 1 ORDER BY n LIMIT 1; -- one row: 1
SELECT 1 UNION SELECT 1, 2;             -- error: column-count mismatch
SELECT ?1 AS n UNION ALL SELECT ?2;     -- one prepared statement, two slots
```

Each implementation milestone updates this document, the supported dialect,
examples and changelog only after its acceptance tests pass. The delivery order
is maintained in [ROADMAP.md](ROADMAP.md).
