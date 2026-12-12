# rusql architecture

The [disk-authoritative profile](DISK.md) is the persistent execution path for
databases larger than RAM. `v2/disk_store` publishes immutable page roots with
a descriptor WAL; `v2/disk` stores only schema/frontiers in RAM;
`v2/disk_query` reads rows lazily and `v2/spill` implements external operators.
`v2/disk_migration` streams legacy and v2 formats into fresh destinations.
The public `rusql::Database`, `v2::Database`, `rusql` and `rusql-v2` names all
select this disk engine. The following sections describe the explicitly named
`MemoryDatabase` reference architecture, not the primary persistent path.

RUSQL 0.3 is an embedded Rust engine with an in-memory catalog and recoverable
whole-file persistence. It uses safe Rust and the standard library only.

```mermaid
flowchart LR
    Caller["Library or CLI"] --> DB["Database: locks, snapshots, transactions"]
    DB --> Parser["Lexer / parser / parameter slots"]
    Parser --> AST["Owned immutable AST"]
    DB --> Query["Lexical query contexts and binding"]
    Query --> Exec["SELECT / compound / DML execution"]
    Exec --> Eval["Expressions and aggregates"]
    Exec --> Integrity["Constraints and schema evolution"]
    Exec --> Catalog["Catalog: rows and indexes"]
    DB --> Cursor["Snapshot cursor"]
    Cursor --> Exec
    DB --> Storage["Checksummed snapshots and redo recovery"]
    Storage --> Pager["Bounded page I/O"]
```

## Source map

| Module | Responsibility |
| --- | --- |
| main | Interactive SQL, scripts, connection options, bounded input and protected CSV/dump output |
| lexer / parser / ast | Tokens, precedence, query/constraint grammar, bounded nesting |
| statement / statement_cache / params | Shared immutable prepared syntax, exact SQL LRU, canonical parameter slots and per-execution bindings |
| query | Borrowed catalog contexts, lexical outer scopes, CTE/derived table materialization, nested schema checks and DML snapshot contexts |
| validate | Names, function arity, aggregate placement, grouping and correlated group references |
| exec / compound / topk | DML staging, indexed candidates, source/join pipeline, UNION and stable bounded sorting |
| eval / value | SQL NULL logic, lazy branches, scalar/aggregate functions, exact typed ordering/hash and storage encoding |
| constraints / schema | Composite keys, CHECK, references/actions, catalog validation and dependency-aware schema changes |
| catalog | Typed row/index maintenance and strict raw catalog serialization/deserialization |
| execution / query_limits | Shared statement work/cancellation and independent source/output/key payload bounds |
| cursor | Owned snapshot iterator, simple SELECT streaming and materialized complex-read fallback |
| db | Public API, transaction/atomic routing, connection health and schema replay |
| storage / pager | Snapshot envelopes, journal publication/recovery, page checksums and bounded file page cache |

## Mutation and transaction boundaries

`execute_sql` parses and preflights every parameter before beginning its
sequential batch. Runtime failure retains earlier successful statements.
`execute_atomic` stages the entire batch and rejects transaction controls.
Read-only batches avoid copying and saving. File-backed autocommit publishes
memory only after persistence succeeds. Pre-journal failures preserve old state;
post-journal errors require recovery or explicit indeterminate-commit poisoning.
See [STORAGE.md](STORAGE.md) for the exact durable boundary.

Committed and transaction catalogs are Arc snapshots. BEGIN shares the catalog;
the first mutation clones shared state. Rollback discards it. Ordinary failed
statements leave a transaction usable; there are no implicit nested transactions.
`save`/`save_as` save committed state, excluding pending transaction writes.
Constraints stage the candidate catalog and validate local/check constraints and
references before publication. Atomic batches defer NO ACTION reference checks
to their final state; explicit transaction statements remain immediate.

UPDATE evaluates all assignments against original rows before applying updates.
DML containing queries reads a borrowed immutable statement-start catalog while
mutating a separate candidate. This gives stable correlated reads and permits
self INSERT SELECT. Cascades use before/after row changes and are bounded.
Schema changes preserve CHECK/reference dependencies; replay emits foreign keys
after tables and custom indexes so cyclic references and index-backed keys work.

## Query composition and execution

Binding precedes scanning, including unused CTEs and empty tables. Contexts borrow
base catalog tables and retain owned materialized CTE/derived tables. Child
queries resolve local columns, then nearest enclosing row scope. A local table
alias hides an outer alias even when the requested local column is absent.
CTEs shadow base names and cannot see themselves or forward definitions. Derived
tables are nonlateral; scalar/EXISTS/IN expressions may correlate. Grouping checks
also inspect references inside nested queries. Aggregate functions inside a
subquery do not make its enclosing query an aggregate.

The eager SELECT pipeline constructs sources, filters WHERE, forms groups,
evaluates HAVING, projects, deduplicates, orders and applies OFFSET/LIMIT.
Ungrouped aggregates over no rows have one group; COUNT=0 and other aggregates
are NULL. Complete predicates always filter indexed candidates. Equality and
single-column range indexes map Value keys to row positions; deletes compact
rows and remap positions. Eligible complete equality ON conjunctions use a
right-side hash map; residual/general joins use nested loops. Hash keys preserve
duplicates and exact numeric/BLOB equality; NULL never matches. Empty left
sources skip right hash construction after schema binding.

Flat compound SELECT chains validate all arms, require equal width and apply
UNION/UNION ALL left to right. Names come from the first arm. One final ordering
and page follows combination; compound ordering uses unambiguous output names.

ORDER BY/LIMIT uses stable heap selection when OFFSET+LIMIT is smaller than the
output, then sorts retained rows. Every key is evaluated even if discarded;
LIMIT 0 cannot conceal errors. Source/output materialization is still bounded.
Aggregates scan group scopes without building a second complete value vector;
DISTINCT aggregates keep a bounded seen set.

## Cursors and controls

A cursor owns an Arc catalog snapshot, cloned parameter values and its execution
control. It remains valid after database mutation, rollback or drop. Simple
SELECTs stream row evaluation; blocking query shapes materialize on construction.
Index candidate position vectors may still allocate before iteration. Streaming
LIMIT/OFFSET yields selected rows but continues validation when exhausted; a
caller that drops early also stops unfinished work. An error is yielded once,
then the iterator is fused.

QueryLimits bounds source payload/row stages and potential join pairs.
ExecutionLimits bounds output/key structures and modeled work; nested queries
share the statement work control. Cancellation is cooperative, not an I/O or
wall-clock deadline. Value payload budgets exclude allocator overhead, cached
indexes/catalog copies and all-process totals. See [HARDENING.md](HARDENING.md).

## Storage and platform scope

Plain RUSQL catalogs remain readable; new saves use a version 1 snapshot envelope
and a synced redo journal. The page layer uses a bounded cache for byte-range
reads and handles short writes. The catalog and serialized snapshots remain
materialized; there is no disk B-tree, incremental dirty-page commit or MVCC.
Shared read-only connections exclude writers for their lifetime; writers hold
exclusive access. Linux validation and configured macOS/Windows CI are distinct
records. No universal hardware power-loss claim follows from process-crash tests.

This section describes `rusql::MemoryDatabase`. The reference [v2 profile](V2.md)
uses its own WAL, immutable snapshot readers and a COW page projection, exposed
through `rusql::v2::MemoryDatabase`; it shares this SQL/constraint layer. The catalog remains
in memory for both profiles. Separate companion crates provide optional
acceleration, durable BwTree batches, Linux I/O and constrained replication.
