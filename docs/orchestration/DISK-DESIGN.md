> 2026-12-12 steering: the user confirms no prior applications and permits
> development API changes. Primary Database/v2::Database and rusql/rusql-v2 now
> select disk storage. Resident engines are explicitly named reference types.

# Disk-authoritative SQL design

User instruction, 2026-12-11: the database must not require fitting in RAM;
complete this work. This supersedes the earlier RAM-resident delivery boundary.
Implementation is authorized in the current folder. Preserve the legacy API and
formats through explicit readers/migration; no commit, push or publication.

## Acceptance contract

Persistent SQL must open, scan, mutate, transact, checkpoint and recover while
live data exceeds process memory. Keep schema and bounded caches/buffers in RAM,
not row payloads, per-row identities, full index maps or transaction diffs.
Collecting APIs necessarily allocate their returned output within output limits;
provide a streaming cursor and make the scalable CLI path consume it. Never
reconstruct a full Catalog or silently fall back to the old collecting engine.
Retain the enhanced dialect, expression/binding rules, constraints and atomicity.

## Chosen architecture

1. Authoritative namespaced COW pager KV holds schema, stable ID frontiers,
   table rows keyed by TableId/RowId, indexes and transaction metadata. A private
   root transaction writes any number of keys before one commit publication.
2. Sync new immutable pages, append/sync a small root-descriptor WAL record,
   then install its pager manifest. A failure after WAL success preserves the
   successful receipt; reopen re-pins the authoritative descriptor. Failure
   before WAL publication cannot expose a partial root. Streaming WAL replay
   retains one descriptor, not all records. Checkpoints contain the descriptor,
   not the complete catalog. Old snapshots hold immutable roots.
3. Shared semantic binding/expression validation operates on schema-only Catalog
   metadata. StorageRead/StorageTxn rows use stable IDs and owned fallible row
   iterators. Statements retain their original root for snapshot reads and
   cascades; statement/savepoint rollback restores a private root descriptor.
4. Disk-backed relations/spools hold CTEs, joins, groups, ordering, DISTINCT,
   aggregate-distinct and mutation/constraint work. Bounded external merge passes
   preserve Value comparison, stable tie order and current phase/error rules.
   Temporary files are scoped and removed on success, error, cancellation/drop.
5. Persisted indexes must handle arbitrarily allowed row keys; oversized keys
   use bounded hash candidates plus exact residual comparison or full scans.
   No SQL uniqueness/equality decision may assume collision freedom.
6. Preferred persistent APIs/CLI use disk storage. Existing RUSQL/RUSQLW2 inputs
   have explicit compatibility/migration; old in-memory constructors can remain
   intentionally in-memory. Reports must distinguish those modes precisely.

## Ownership and interfaces

- Storage worker: pager private transaction/root descriptor + seek; streaming
  WAL replay; src/v2/disk_store.rs and storage tests. Coordinate exact methods.
- SQL worker: src/v2/disk_query.rs using shared binder and expression helpers,
  spillable read operators, semantic differential tests.
- Spill/acceptance worker: src/v2/spill.rs bounded temporary relation/sort utility,
  hard process-memory acceptance and report.
- Root: storage/schema interfaces, shared query/eval hooks, disk SQL mutation /
  constraints, v2 routing, CLI, migration and final combined checks/docs.

Workers publish exact signatures before dependent implementation and use small
compileable checkpoints. Do not mutate another owner's paths or format the tree
while others edit. Keep durable reports for host compaction/replacement.

## Required evidence

- Differential current SQL/NULL/BLOB/numeric/correlation/CTE/compound/constraint
  tests, prepared/direct/atomic/cursor paths, invalid empty-source binding.
- Lazy reopen/snapshot and no per-row catalog metadata; large INSERT SELECT,
  UPDATE/DELETE, indexes/FK/cascades, schema changes and rollback in small memory.
- Crash barriers: private pages, page sync, WAL publication, manifest install,
  checkpoint/recovery; old/new complete state, durable ack survives, unknown
  commits fenced and no inappropriate retry.
- Linux subprocess with hard memory limit and live payload >=4x that limit;
  fresh open/count/aggregate/ordered LIMIT/update/rollback/checkpoint/reopen.
  Record dataset bytes, budgets, RSS, commands and checksums. Larger than cache
  alone is insufficient. Full-output consumption uses cursor, not Vec collect.
- Core fmt/Clippy/debug/release/docs/MSRV; optional crate API compatibility.

No global completeness claim until these gates pass. Remaining limits must be
specific and not used to redefine this user's explicit beyond-RAM requirement.
