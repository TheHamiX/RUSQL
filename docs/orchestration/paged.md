# SQL page projection integration

Date: 2026-12-10. Owner: release-audit subagent. Owned new files:
`src/v2/paged.rs`, `tests/v2_paged.rs`, this report. Shared v2 coordinator hooks
were implemented by the v2 worker; no legacy routing or pager source was edited
by this subagent.

## Delivered behavior

Persistent v2 SQL commits now maintain a rebuildable `PagedMap` row projection.
The WAL/checkpoint and recovered scalar `State` remain authoritative. Page keys
are binary `(TableId, RowId)` pairs, encoded as full unsigned 64-bit big-endian
values; they are independent of SQL names, primary keys and row offsets. Row
payloads reuse the typed R2B2 logical codec, preserving BLOBs and REAL bits.
Schema/column identities and row order are captured from the matching state.

`Snapshot::paged_snapshot()` returns a completed immutable page view attached
to the original SQL snapshot pin. Its `get_row(table, RowId)` and lazy
`scan_table(table)` decode values from pager pages. A scan retains its page
root, file/cache ownership and SQL snapshot pin until dropped. It reports one
error and then terminates. The explicit `Snapshot::execute_paged_sql(sql,
PagedReadLimits)` materializes page values into a separately bounded catalog
and invokes the current full read-only SQL dialect, including CTE/subquery and
compound queries. It does not silently substitute scalar catalog row values.

All statements must be reads before materialization begins. Per-call limits
include SQL bytes, aggregate materialized row count and owned row bytes, plus
the existing SQL query/work/output budgets. The Snapshot wrapper clamps SQL
query/execution limits to the connection's configured bounds and forwards its
shared cancellation token. A single modeled work balance covers the page SQL
batch, including per-row decoding admission and index rebuilding work.

## Publication and failure semantics

1. SQL constraints, stable identities and the row-delta WAL payload are prepared
   using the ordinary v2 staging path. The authoritative immutable state is
   allocated before WAL publication.
2. A successful synced WAL append supplies `CommitReceipt.durable_lsn`.
3. Under the existing coordinator lock, the projection applies row puts/deletes
   and tombstones dropped-table keys. Each physical pager root remains private.
4. A marker containing the WAL database UUID, logical SQL commit sequence,
   schema version and durable LSN is written last. The returned page snapshot
   pins that final root. Physical pager generation is deliberately separate
   from logical SQL commit sequence.
5. Only a completed page view and its matching SQL state are exposed together
   when the coordinator lock is released. An existing reader keeps its prior
   root and schema.

WAL failure retains the existing v2 NotCommitted/OutcomeUnknown behavior.
After WAL append succeeds, a projection failure clears the new page view and
records the auxiliary error; the new SQL state is published and the original
successful WAL receipt is returned. Callers cannot retry a committed write
because a later page update was misreported as NotCommitted. Existing completed
page snapshots remain readable. New explicit page reads fail until a successful
`Database::rebuild_page_projection(PagerOptions)`; ordinary SQL remains usable.

Opening recovers and validates the authoritative WAL/checkpoint first, then
attempts a fresh projection generation. Old complete or partial page manifests
are never trusted as recovery authority. Explicit rebuild uses the same path.
Fresh unique generation files prevent replacing a file still held by an old
snapshot. Normal generation data/root/lock files are removed after their final
live page view closes. Process death can leave orphan auxiliary generations;
they are ignored on reopen and require offline housekeeping. No startup sweep
deletes paths owned by another live reader or database.

## Honest scope

This is functional SQL-to-pager integration: SQL commits produce page rows and
the explicit read API consumes those rows. It is not disk-resident SQL storage.
Active SQL catalogs, indexes, transaction staging and snapshots still reside in
memory. Explicit page SQL currently materializes **all live tables**, so an
unrelated large table may exhaust its aggregate materialization limit. Lazy row
scans use bounded pager cache and one decoded row, but retain in-memory stable
ID/order metadata and the original SQL state. Pager decoding may temporarily
hold a value buffer up to `PagerOptions.max_value_bytes`, plus one decoded row,
before aggregate row-byte admission. Schema/index allocations, cache, scalar
catalog copies and allocator overhead are not a total-RSS quota.

Each changed row currently publishes its own physical pager root and syncs;
the completion marker adds another publication. This establishes correctness,
not high write throughput. There is no transactional pager batch or background
projection worker. A page failure disables incremental projection until rebuild.
Persistent pager/WAL platform limitations remain those of their storage modules.
SQL bind parameters through this explicit page SQL text API are rejected;
prepared collecting v2 execution remains available through the ordinary API.

## Evidence

- Initial integration RED: `cargo test --test v2_paged --quiet` failed because
  page module and root wrappers were absent.
- Cancellation RED: `page_sql_obeys_connection_cancellation_and_query_work_limits`
  returned successful rows after connection cancellation; fixed by forwarding
  the shared token and clamping connection budgets, with materialization work
  charged in the adapter.
- `cargo test --test v2_paged --quiet`: 11 passed, none failed/ignored. Includes
  a subprocess helper and three parent-driven process exits before any page
  write, after the first partial root and after the final marker root. Reopen
  rebuilds the complete committed two-row update with unchanged stable IDs.
- Real row-page corruption fails explicit page SQL while ordinary scalar SQL
  succeeds, proving page values are consumed; a rebuild restores the page view.
- Concurrent readers observe only complete multirow updates. Old readers retain
  original rows after rename/delete/drop/recreate/checkpoint/reopen, and normal
  generation cleanup occurs after the last lazy reader is dropped.
- Full read SQL equivalence covers CTE/correlated scalar/UNION, BLOB/NULL, FK
  cascade, schema-only constraints/index changes and column add/drop/rename.
- `cargo test --release --test v2_paged --quiet`: 11 passed, none failed/ignored.
- `cargo clippy --test v2_paged -- -D warnings`: passed.

Fresh debug/release/Clippy verification should be repeated by the coordinator
on the final integrated source. These local checks do not certify other hosts.
