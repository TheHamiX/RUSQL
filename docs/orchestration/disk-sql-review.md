# Disk SQL execution integration

The disk profile must not retain table payloads, index maps, or a vector of every
row identity in its committed state. An optional projection followed by catalog
reconstruction cannot meet that requirement. The implementation now shares the
existing schema binder, scalar evaluator and lexical query rules while obtaining
base rows through a disk storage interface. It does not call the legacy read
executor or reconstruct a catalog containing base or temporary result rows.

## Interfaces supplied to the coordinator

`v2::disk_query::DiskRead` supplies `catalog()` with schema-only descriptors and
`scan(table) -> Result<RowScan>` with stable `(u64, Row)` identities. Its optional
`probe(table, columns, key)` returns exact-equality index candidates in source
order, or `None` for a full scan. Full residual predicates always run. Equality
pushdown accepts complete declared index keys from AND terms with literals or
parameters, including reversed comparison and qualified aliases.

`relation(source, statement, bindings, query_limits, spill_config)` returns
`DiskQuery { columns, rows: spill::Relation }`. The immutable relation has a
restartable fallible iterator and retains its temporary files. `execute` is the
explicit collecting adapter and checks collection row/byte limits. `with_statement`
materializes leading WITH definitions on disk and invokes a mutation callback
with its underlying statement and lexical bindings. Reentrant `relation` calls
retain that lexical parent, including WITH INSERT SELECT.

The public `query(source, sql, values, query_limits, spill_config)` exposes the
same disk result for independent integration tests and custom lazy sources.

## Read pipeline

Base scans, left/inner/cross joins, WHERE results, CTEs, grouping input, group rows,
aggregate DISTINCT values, projected rows, UNION and ordering all use temporary
disk relations. External stable sorting uses the configured run buffer and
bounded merge fan-in. No cardinality-dependent Vec, HashSet, BTreeMap of rows or
row identities is retained by this executor. In-memory allocations scale with
schema/query size, one row/group accumulator and configured sort buffers.

GROUP BY uses an external key sort and preserves within-group input order.
Aggregates consume disk groups through the scalar evaluator, keeping lazy CASE,
COALESCE, IFNULL, short circuiting and scalar subqueries. DISTINCT aggregate
values retain their first ordinal and restore original order before floating
point accumulation. SELECT DISTINCT and UNION retain the first stable
representative and restore first-occurrence order. ORDER BY is stable.

The original binder validates names, query widths, grouping, all compound arms
and unused CTEs before execution. Disk contexts add only row-source lookup and
disk aggregate/subquery dispatch. Derived sources retain the original outer-row
barrier and lexical CTE visibility. Scalar/IN cardinality and NULL behavior and
EXISTS projection elision use the existing rules. Runtime WHERE errors precede
projection errors; stored ORDER expression errors are reported after projection,
DISTINCT and SELECT slice validation. Compound tails validate before arms run.

Output collection limits apply in `execute`, not to disk scratch relations.
Explicit `QueryLimits` still bound logical source/join/CTE/compound cardinality
and payload separately from spill resident memory. The disk facade should lift
default total relation ceilings to permit beyond-RAM work while retaining fixed
spill/cache/row buffers and shared work/cancellation limits. Cancellation tokens
flow into spill sort/read/write operations. Large values are bounded separately
by the configured row limit; arbitrary individual-value streaming is outside
this row-oriented interface.

## Necessary storage and mutation integration

The coordinator owns the authoritative page store and schema-only snapshot. It
must keep row identities in ordered page keys, not in `Vec<RowId>`. Statement
savepoints and committed snapshots must clone roots/descriptors, not payloads.
Mutations must emit stable-identity before/after receipts without full-state
diffs. Cascades require disk worklists/demands and statement-start row lookup;
the independently reviewed fixed-point and deletion semantics remain required.
Unique/CHECK/FK validation must scan/probe bounded data, with temporary sorts
for unique keys as needed. DDL must stream row rewrites and index builds.

Pager writes need private transaction roots and a single atomic publication;
ordinary PagedMap puts publish a root per key. Recovery/checkpoint must retain
only compact root records or stream redo to pages, not encode/decode a full
State or collect all WAL payloads. A page view cannot be optional after it
becomes authoritative. Normal reads, DML expressions and subqueries must all
route to the disk executor. Failure must not fall back to a resident catalog.

## Evidence and acceptance

`tests/disk_query.rs` compares complete results with the legacy executor across
joins, grouping, all aggregates and DISTINCT aggregates, lazy expressions,
compound folding/order/slices, CTE shadowing, derived sources, two-level
correlations, scalar/IN/EXISTS behavior, NULL/BLOB parameters, empty inputs and
binding errors. Its base fixture catalog deliberately contains zero rows. A
generated 10,000-row source groups/sorts using 1 KiB runs. A probe-only source
rejects full scans, proving index probes and residual predicates run. A real
disk facade WITH INSERT SELECT regression reproduced lost lexical bindings
before correction. Query payload and compound stage limits are tested.

Meaningful memory acceptance uses independent cold subprocesses under one hard
memory limit with fixed schema, row width, pager cache, spill run and fan-in,
then grows live data 1x/4x/16x beyond that limit. Required successful operations
are open/recovery, COUNT/SUM, full cursor scans and sorted payloads, high-cardinality
GROUP/DISTINCT/CTE/UNION, indexed point access, full UPDATE/DELETE/INSERT SELECT,
checkpoint/vacuum and pinned snapshots across commits. Increase only logical
work/cardinality ceilings, keeping resident buffers fixed. Verify result counts
and checksums, zero resident base rows/row-ID vectors, no materializing fallback,
RSS plateau within fixed process overhead and temporary-file cleanup. Small
oracle equivalence and deterministic crash/recovery tests complement this
scaling gate; file size or an early resource-limit error alone proves nothing.
