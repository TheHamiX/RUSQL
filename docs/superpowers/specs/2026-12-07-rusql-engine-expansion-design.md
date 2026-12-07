# RUSQL engine expansion: proposed design

Status: **approved by the user on 2026-12-07; initial milestone authorized**.

User goal: extend RUSQL itself into a substantially more complete and optimized
embedded SQL engine, using Turso as a comparison target. This document defines
reviewable work and release evidence; it does not claim parity or superiority.

## Baselines and meaning of completion

- RUSQL: version 0.2.0, commit `9ce7e9b1baa972ddb130e17525d82eacba762d68`.
- Turso comparison snapshot: commit
  `8557b67638fb43c3ca7f45d5976b966e3266ea29`.
- Reference inventory: [Turso COMPAT.md at the pinned commit](https://github.com/tursodatabase/turso/blob/8557b67638fb43c3ca7f45d5976b966e3266ea29/COMPAT.md)
  and [README at that commit](https://github.com/tursodatabase/turso/blob/8557b67638fb43c3ca7f45d5976b966e3266ea29/README.md).
- Turso's SQL reference version in this snapshot is SQLite 3.50.4.

"100%" must refer to a finite list of externally tested requirements. Each
capability needs a named conformance test, supported semantics, limitations and
evidence. A completed roadmap alone does not establish complete SQL, SQLite,
Turso API or file-format compatibility. Performance has separate workload gates;
there is no meaningful promise to implement every possible optimization.

Current verified baseline on 2026-12-07:

- `cargo test --all-targets`: **104 tests passed**.
- `cargo test --doc`: **1 test passed**.
- `cargo fmt --all -- --check`: passed.
- `cargo clippy --all-targets -- -D warnings`: passed.
- `cargo run --release --example bench`: completed.

One baseline benchmark run, on this host, reported 2.61 microseconds per indexed
PK lookup, 1,310.76 microseconds per single-row indexed delete, 20.23 milliseconds
for sorting about 22,000 rows with LIMIT 10, and 306.44 microseconds per
file-backed autocommit insert in its small growing database. These numbers are
observations of the existing workload, not stable estimates or a comparison
against Turso. The benchmark uses different repetition counts for different
operations and does not yet provide distributions or peak-memory measurements.

## Project constraints

1. Keep RUSQL an independent engine, with its own parser, executor and storage.
2. Retain Rust 1.89+, `#![forbid(unsafe_code)]` and zero external dependencies in
   the core for the initial milestone. Optional integrations are a later decision.
3. Keep existing public entry points and CLI behavior working. Additive public
   enum variants may require downstream exhaustive matches to be updated.
4. Existing RUSQL files remain readable. Never reinterpret an old header as a
   different storage layout. Any future pager format requires explicit migration.
5. Preserve atomic statement/batch mutations and existing failed-save behavior.
6. Report only implemented and verified behavior in the README and changelog.

## Approaches considered

- **Extend the current engine incrementally (recommended).** Add the API and
  expression foundations, broaden SQL, then introduce measured execution and
  storage changes behind explicit compatibility boundaries. This preserves the
  project's independent implementation and existing files.
- **Redesign the query and storage cores together.** A relational plan and pager
  can be designed as a new subsystem, with the old engine retained as a reference
  interpreter and migration reader. This increases the initial migration and
  compatibility surface.
- **Permit selected dependencies while keeping the engine independent.** Libraries
  can supply parsers, serialization, CSV, JSON or cryptography. This changes the
  project's zero-dependency contract and needs an explicit decision.

## Workstreams and release gates

Each row is an independently specified subproject. Later rows are requirements
inventory, not an assertion that their design or implementation is complete.

| Workstream | Deliverable | Evidence required before completion |
| --- | --- | --- |
| 1. API and value foundations | Typed positional/named parameters, reusable prepared ASTs, bounded AST cache, BLOB values and literals | Binding/error/transaction/storage tests described below; existing suite passes |
| 2. Query language | UNION/ALL, INTERSECT, EXCEPT; derived/scalar/correlated subqueries, EXISTS; ordinary and recursive CTEs; remaining joins and USING | Result/error comparison with pinned reference; empty input, NULL, duplicates, name scopes, recursion and resource bounds |
| 3. Schema and mutation semantics | CHECK, FK/actions/deferred checks, composite PK, generated columns, expression defaults, automatic IDs, views/triggers, UPSERT/conflict actions, INSERT SELECT, RETURNING, UPDATE FROM | Atomicity under constraint failures; DDL replay; FK/trigger recursion and rollback; original schema/data survive failed writes |
| 4. SQL functions and extensibility | Date/time, JSON/JSONB, missing core/aggregate functions, FILTER, collations, full window frames and ranking/offset functions; Rust function registration | Per-function semantics and boundary vectors; deterministic behavior; callback/error/transaction tests; window-frame conformance |
| 5. Planning and execution | IN/range/NULL candidates, composite prefixes, indexed joins, bound column positions, streaming simple SELECT, bounded top-k, EXPLAIN, plan statistics | Optimized/reference output equivalence and counters proving avoided work; time and memory results on named workloads |
| 6. Transaction and Rust ergonomics | Named savepoints, RAII guards, typed row conversion, structured errors, read-only open, busy handling, cancellation and resource budgets | State-machine tests, failed-commit retry/rollback, early-drop behavior, DDL invalidation and cancellation atomicity |
| 7. Storage redesign | Stable row IDs, shared table/chunk snapshots, versioned pager format, bounded cache, WAL, recovery and checkpointing | Explicit copy migration; bounded memory for databases larger than RAM; fault/crash matrix; changed-page write accounting |
| 8. Concurrency | Concurrent read snapshots and coordinated writer first; multi-writer isolation as a separate extension | Recorded isolation histories; process/lock death cases; reader retention during checkpoints; no dirty reads or lost updates |
| 9. Interchange and integration | CSV import/export, online backup, attached databases, maintenance/integrity checks, virtual tables, change capture, language/async adapters | Round trips; failed-import rollback; consistent backup while writing; documented API/platform support |
| 10. Advanced parity extensions | Full-text/spatial/vector indexes, incremental views/subscriptions, encryption and sync | Separate feature specs, formats and compatibility tests; appropriate dependency/crypto decisions; verified results against pinned target |

SQLite file interchange, SQLite C API compatibility and Postgres dialect/wire
compatibility are additional explicit tracks if complete Turso-surface parity is
required. The custom RUSQL format and existing BOOLEAN/type-coercion semantics do
not automatically provide them. New frontends/adapters must keep the independent
RUSQL core and specify each intentional dialect difference.

## Initial milestone: parameters, prepared execution and binary values

This is the first proposed implementation unit. It does not include a pager/WAL
rewrite, concurrent connections, recursive queries or full Turso parity.

### Parameters and prepared statements

Introduce an immutable, owned `PreparedStatement` holding a shared parsed AST and
parameter metadata. It must not borrow `Database` for its lifetime. `prepare`
accepts exactly one nonempty statement; existing batch APIs retain their current
behavior. Schema binding runs on every execution so schema changes and rollbacks
cannot leave cached column bindings or plans stale.

Proposed public operations:

- `Database::prepare(&self, sql) -> Result<PreparedStatement>`.
- `Database::prepare_cached(&mut self, sql) -> Result<PreparedStatement>`.
- `Database::execute_prepared(&mut self, prepared, positional_values)`.
- `Database::execute_prepared_named(&mut self, prepared, named_values)`.
- `Database::execute_params(&mut self, sql, positional_values)` and `execute_named`.
- Parameter count, index and original-name inspection on `PreparedStatement`.
- Cache capacity adjustment and explicit cache clearing on `Database`.

Binding rules:

- Support `?`, `?NNN`, `:name`, `@name` and `$name`.
- Slots are 1-based; an anonymous/new named slot follows the highest slot already
  allocated. An explicit numbered placeholder selects its numbered slot.
- Repeated identical names share a slot. Names are case-sensitive and include
  their prefix: `:x`, `@x` and `$x` are different names.
- Parameter count is the highest allocated slot. Metadata indices are 1-based;
  unallocated sparse slots and anonymous slots have no name. A named token owns
  the name of its allocated slot; later numbered aliases do not replace it.
  Thus `:x, ?1` has count 1 and name `:x`, while `?1, ?01` has count 1 and no
  name. Name lookup is exact, including prefix and case.
- The positional API supplies slots through the highest index, including sparse
  gaps. The named API requires each used slot to be name-addressable; otherwise
  it returns a binding error directing the caller to positional execution.
- Missing, extra and duplicate bindings are errors before execution or mutation.
  An explicit NULL is a value, not a missing binding. No values are interpolated
  into SQL text. Unbound parameters are rejected even in skipped branches.
- Cap the highest slot at 32,766 and honor existing SQL/depth limits.
- Parameters are value expressions only, never identifiers, types or DDL defaults.
- Parameter expression equality uses canonical slot identity, not spelling:
  `?1` and `?01` are the same slot. Keep display/name metadata separately so
  grouped-expression validation and stable column labels remain consistent.
- Existing batch APIs preflight every statement for unbound parameters before
  executing the first statement. Empty tables and skipped branches cannot conceal
  a missing binding; recognizing new tokens must not introduce partial batch
  writes that previously failed during parsing.

Keep parameter identity in the AST and pass a separate per-execution binding
context through evaluation, validation and index planning. Do not replace
parameters with ordinary literal nodes: that would incorrectly turn `ORDER BY ?`
bound to an integer into an ordinal, and make `SELECT ?` column names depend on
the bound value. Existing public evaluation/execution entry points remain wrappers
using an empty binding context.

### Bounded statement cache

Cache parsed AST plus parameter metadata, not values, row results or bound plans.
Use exact SQL text as the key and bounded LRU eviction. Proposed defaults: at most
32 entries and at most 1 MiB of cached SQL text in aggregate; an oversized statement
is valid but uncached. Zero capacity disables caching. Prepared handles remain
valid after cache eviction or clearing. Never cache schema or binding failures as
successful executable plans.

### Binary values

Add `Value::Blob(Vec<u8>)`, `DataType::Blob`, SQL `BLOB` declarations and hexadecimal
`X'...'` literals. Bytes are never implicitly decoded as UTF-8. Define binary
comparison as lexicographic byte ordering, with a distinct type rank after TEXT;
equality, ordering and hashing must agree. Invalid odd-length/nonhex literals fail
before execution. Empty blobs are distinct from NULL and empty text.

For the current text-record format add tag `x` followed by validated lowercase
hex digits, retaining all existing encodings and the `RUSQL` header. Old files
remain readable by the new engine; old engines must reject unknown tags/types
instead of corrupting data. SQL schema export must use BLOB declarations and
replayable hex literals for binary defaults. Exact byte round trips include zero
bytes, invalid UTF-8 and all byte values.

BLOB column assignment accepts BLOB or NULL; implicit numeric, boolean and text
coercions into BLOB are rejected. Separate explicit casts from assignment
coercion: TEXT-to-BLOB uses UTF-8 bytes, BLOB-to-TEXT requires valid UTF-8 and
otherwise returns an error, and BLOB-to-numeric/boolean casts return an error.
TYPEOF reports `blob`, LENGTH counts bytes and SUBSTR slices bytes. Shell display
and schema literals use canonical uppercase `X'HEX'`. Text/arithmetic functions
must reject BLOB inputs unless their documented contract explicitly supports
binary data; do not feed hexadecimal display strings to existing text functions.
The public infallible `Value::to_text()` renders BLOBs as canonical diagnostic
hex, exactly like shell display; it is not an implicit SQL cast. Assignment to a
TEXT column rejects BLOBs without an explicit valid UTF-8 CAST.

### Source responsibilities

| Source | Responsibility |
| --- | --- |
| `src/lexer.rs`, `src/parser.rs`, `src/ast.rs` | Placeholder/BLOB tokens, bounded slots and parameter expression identity |
| new `src/statement.rs` | Owned prepared representation and parameter metadata |
| new `src/params.rs` | Positional/named validation and immutable binding context |
| new private cache module | Bounded shared AST cache and LRU eviction |
| `src/value.rs`, `src/catalog.rs` | Binary type, ordering/hash, storage encoding and constraint validation |
| `src/eval.rs`, `src/validate.rs`, `src/exec.rs` | Bound evaluation and index candidates without losing expression identity |
| `src/db.rs`, `src/lib.rs` | Additive public API and existing transaction/persistence paths |
| new focused integration tests | API, parameter errors, binary persistence and compatibility |
| `README.md`, `CHANGELOG.md`, examples | Actual delivered syntax/APIs, limitations and examples |

### Initial milestone acceptance cases

1. Reuse one prepared INSERT/SELECT with changing values and no stale bindings.
2. Cover all placeholder forms, repeated names/indices, mixed forms, sparse
   positions, zero/oversized indices, quotes/comments and Unicode values.
3. Missing/extra/duplicate bindings fail before any statement mutation; quoted SQL
   injection strings persist as plain TEXT. Test empty tables and skipped branches.
4. Parameters work in predicates, projections, arithmetic, INSERT/UPDATE values,
   JOIN ON, aggregate arguments and LIMIT/OFFSET. ORDER BY parameters remain value
   expressions and projection labels remain stable across executions.
5. Prepared statements rebind schema after ALTER/DROP/recreate and rollback;
   missing/changed columns produce current errors rather than stale access.
6. Capacity/byte-budget eviction is deterministic; cache holds no values; live
   prepared handles survive eviction. The same SQL with different bindings works
   in independent databases without leaking values or schema assumptions.
7. BLOB values round trip through SQL/API, constraints, defaults, indexes,
   transactions, schema export, save/reopen and all supported value comparisons.
8. Malformed binary encodings fail cleanly. Existing storage fixtures and existing
   numeric/NULL/hash/depth/atomicity regressions continue to pass.
9. Cover failed file saves and failed commit retry/rollback with bound writes.
10. Run formatting, Clippy, debug/release integration tests and doctests; compare
    parse-inclusive and prepared workloads with checksummed equivalent results.

## Optimization and storage architecture gates

Retain a forced-reference execution path and add observable work counters before
claiming a planner improvement. IN/range/indexed-join optimizations must pass the
full residual predicate and agree with reference execution for NULL, mixed numeric
boundaries, duplicates, aliases and LEFT JOIN null extension. Simple streaming
LIMIT must still validate the entire query before scanning, including LIMIT 0.
Specify error behavior for expressions in rows never visited by a streaming plan.

A pager changes format and ownership: design stable row IDs and shared tables or
chunks before removing positional indexes. Specify page checksums, transactional
allocation, a bounded cache, commit records, recovery, checkpoint retention and
durable commit-point semantics. Test failures at create/write/sync/rename/WAL
append/commit/checkpoint/rotation, truncated/torn records, repeated recovery,
process death and active-reader checkpoints. Process-kill tests alone do not
establish behavior under power loss.

Benchmark comparisons must pin both engines, data generation, machine/compiler,
cache and durability settings. Report median/p95, variability, result checksums,
peak memory, bytes written and execution counters across insert/update/delete,
range/point lookup, joins, groups, sort+LIMIT, reopen and durable transaction sizes.
Only name workloads and dimensions for which superiority was measured.

## Review requested

Approve or amend the recommended independent-engine approach, initial milestone,
core dependency/safety constraints and test gates. After review, create the
task-by-task implementation plan and an isolated development worktree, then
implement and review the initial milestone before beginning the next workstream.

No runtime code has been changed as part of preparing this proposal.
