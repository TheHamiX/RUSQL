# Release source and memory-evidence review

Independent read-only source review, 2026-12-12. Production source and tests
were not modified. This report addresses the difference between the pinned
large-memory executable and the final combined-gate tree; it is not another
512 MiB acceptance run.

## Measured source identities

The running memory executable still hashes to
`a6c018c13f75c7ca8738d30c0e9aaf1bbbe467aa4451180a463d39d17172346c`.
Its recorded source manifest is
`c0009e8a0757ae3ac2c3c145aeb68b312b5fb2e365052c37d226d5342bcec94a`.
Current root sources match the complete final combined-gate manifest
`a759c1f501b142ffb359c4d0fcbd2aeb8c7c1fa16d5e04ee0d01fb7bfa335ea6`.
Independent log totals are 561 passing tests in each debug/release profile,
five ignored explicit drivers in each, and three passing doc tests.

Byte hashes establish that these files are unchanged from the memory pin:
`src/v2/disk_query.rs`, `src/v2/spill.rs`, `src/storage/pager.rs`,
`src/storage/wal.rs`, `tests/disk_memory.rs`, `src/eval.rs`, `src/exec.rs`,
`src/constraints.rs`, `src/params.rs` and `src/parser.rs`.

Three changed files were reconstructed exactly to their pinned hashes by
reversing the following small transformations; no old source archive was needed:

| File | Exact transformation from pinned to current |
| --- | --- |
| `src/v2/codec.rs` | Test fixture type `Database` renamed `MemoryDatabase` |
| `src/v2/write_batch.rs` | Test fixture type `Database` renamed `MemoryDatabase` |
| `src/query/cursor.rs` | Three-line internal `set_schema_version` setter added |

The codec and write-batch transformations do not change production bodies.
The batch cursor setter changes its bounded version field; rows continue to
arrive from the owned iterator.

## Current routing and bounded state

`src/lib.rs` exports `Database` and `DiskDatabase` from `v2::disk`.
`src/v2/mod.rs` also exports disk `Database`/`Snapshot`; the older adapter is
explicitly `MemoryDatabase`/`MemorySnapshot`. The default executable and both
disk aliases call the shared `disk_cli`, which imports `v2::disk::Database`.
The two new memory runners expose the reference implementations explicitly.

The disk facade reads through `disk_query::execute`/`relation` and implements
`DiskRead` with page scans and bounded index probes. Its load path rejects row
payloads, populated index maps and resident row-ID vectors in the schema state.
SQL INSERT SELECT, UPDATE and DELETE walk a pinned disk source and mutate a
private root one row at a time. The call to the shared executor in
`schema_change` receives the row-free schema catalog; this is a schema operation,
not a resident fallback for data queries or DML. Schema/metadata clones remain
bounded separately from database row cardinality.

Current facade additions visible in reviewed paths include prepared/named and
owned batch cursors, connection cancellation during cursor consumption,
transactional metadata bounds, metadata entry cancellation and reopened metadata
validation. `DiskStore`/transaction/snapshot retain an `Arc<PathBuf>` for export
provenance and reject recovery sidecar destinations. Its path is shared, not a
row collection. Portable/text exports check entry cancellation and stream page
rows. The new interchange module processes bounded CSV records/SQL statements,
uses a row iterator for bulk insert and writes snapshot rows incrementally.

The final small controls cover prepared/named cursor ownership and snapshots,
row/batch cursor cancellation, metadata rollback/bounds/reopen, reserved-sidecar
export rejection, interchange late-error rollback and the small ten-phase
hard-memory control. The final combined gate includes these tests.

## Limits of this review

The pin records hashes, not a retained full source snapshot. Except for the
three reconstructed files above, this review cannot prove an exhaustive
line-by-line delta for every changed facade/CLI/module file. In particular,
`disk.rs`, `disk_store.rs` and `disk_migration.rs` differ and participate in
measured operations. Unchanged external-query/pager/spill bodies plus reviewed
bounded current state support the architecture, but do not turn the old pinned
run into a full final-source 512 MiB run.

The current acceptance status and phase receipts belong to
[the memory report](disk-memory-next.md) and
[the migration report](disk-migration.md). Pending or interrupted phases are not
successes. Large CSV/SQL interchange, a large-large join, independent scaling
runs and non-Linux persistent runtime are not measured by this review.

Machine-readable review receipt:
`.freebuff/orchestration/2026-12-12-disk-final/release-delta-review.json`.

## Subsequent Windows lint fix

After this review, the first GitHub matrix found a non-Unix unused mutable
DirBuilder binding. The coordinator moved mutability inside the existing Unix
0700 configuration block. This bounded builder change does not alter sorting,
page storage, row iteration or the measured Linux permission mode. The unchanged
spill hash cited above describes the reviewed tree before this small fix.
