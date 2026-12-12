# Disk-authoritative engine contract and acceptance

Date: 2026-12-12. This is the acceptance boundary for the user's requirement to
remove the requirement that a database fit in RAM. Implementation is in progress;
the previous integrated profile and its passing tests do not establish this goal.

## Required behavior

The persistent engine opens, queries, mutates, checkpoints and recovers a database
larger than the process memory budget. Persistent rows, row identities, secondary
index contents and transaction changes live on disk. RAM holds bounded caches,
bounded execution buffers and the current operation's bounded records. Raising
whole-database limits, refusing a large source table, or rebuilding a complete
Catalog for each query does not satisfy this contract.

The existing collecting `QueryResult::Select { rows: Vec<Row> }` remains an
explicit convenience whose returned output consumes caller memory. The primary
scalable query API and CLI stream rows/batches; even collecting a small result
from a large table must not materialize the table first. Existing in-memory APIs
may remain explicit reference implementations but cannot be the persistent
engine's hidden execution fallback.

## Findings in the prior implementation

The following paths explain why page projection alone was insufficient. Line
numbers refer to the source at the start of this analysis and may move as work lands.

- `src/catalog.rs:18`: index entries map to all row positions; `Table.rows` is a
  `Vec<Row>`. `src/v2/write_batch.rs:19` embeds that Catalog and every table's
  `Identity.rows: Vec<RowId>` in State.
- `src/v2/mod.rs:446`: open reconstructs the entire checkpoint plus every redo
  record into State, then rebuilds a projection. Writer admission, individual
  statements and commit clone complete State versions (`:746`, `:1157`, `:792`).
- `src/v2/write_batch.rs:69`: deriving a batch scans/diffs old and new tables,
  builds complete row-ID maps and clones changed values. `codec.rs:294` encodes a
  full database checkpoint into a single bounded Vec.
- `src/storage/wal.rs:68`: Recovery contains a checkpoint byte Vec and a Vec of
  all committed payloads. Its aggregate recovery ceiling rejects longer logs
  instead of replaying them with constant memory.
- `src/v2/paged.rs`: SchemaView retains every row ID, page snapshots pin full
  State, and `materialize` loads all tables and rebuilds indexes before SQL.
- `src/query/cursor.rs`: CatalogSource returns `&Catalog`, and scanning reads
  `table.rows`. Constraints also build full child/parent key sets. These are
  execution interfaces, not merely storage implementation details.

## Storage decision

Use authoritative immutable COW page roots with a durable root-commit journal.
This reuses the portable pager's checksums, overflow values and immutable
snapshots. Retaining logical row-redo is possible but would additionally require
streaming transaction records, disk overlays and incremental replay; retaining
the complete row catalog is not an alternative. Rebuilding disposable projection
files on open is explicitly rejected.

A committed descriptor contains database/file-generation identity, commit and
schema sequence, data/catalog/index/metadata root references, stable ID frontiers
and checksum. It does not enumerate every row or table. Catalog metadata is
stored in keyed pages with a bounded schema cache; initial implementation may
cache a schema-only catalog only if its bound and subsequent disk lookup path are
explicit. Row keys include stable TableId/RowId, with no position vectors.
Secondary keys reference RowId and use the existing Value ordering/equality
contract, including mixed numeric keys, NULL and NaN. Exact stored REAL bits are
preserved in row values independently from SQL equality. Existing pager separator
size limits must not silently reject otherwise valid long TEXT/BLOB keys: use
bounded candidate hashes with residual verification, overflow keys, or a lazy
scan fallback until full index support is available.

Each writer owns a private root. Mutations append COW pages and update that root;
statement/savepoint rollback restores root/frontier descriptors, never Catalog
clones. Uncommitted disk pages may exist but cannot become reachable from a
committed descriptor. Large statements and transactions spill their work sets;
their total size is not limited to the memory buffer. One writer remains valid.

Commit order is: validate the candidate view; finish referenced private pages;
sync the page file; append a fixed-size root descriptor and commit marker; sync
the journal; publish one immutable root to readers. The journal sync is the
durable decision. A failed manifest update after it cannot report NotCommitted;
retain the receipt if recovery can finish, otherwise fence with OutcomeUnknown.
Before the durable decision, old roots remain authoritative. If physical redo is
chosen instead, enforce WAL-before-durable-page; do not mix that rule with the
separate shadow-page protocol by passing fabricated durable LSNs to existing APIs.

Open reads a small durable manifest and sequentially validates journal records,
retaining only the latest valid descriptor. Validate referenced roots/frontiers;
discard incomplete uncommitted tails, fail closed on identified corruption, and
make repeated recovery idempotent. Checkpoint writes root/frontier metadata and
rotates only an already durable prefix. It does not serialize live rows. Online
vacuum/reclamation must preserve every pinned root; snapshots pin page-generation
leases rather than complete State. Copying compaction uses bounded page/row walks.

## Execution, integrity and interchange

Introduce a storage view exposing schema lookup, point row lookup and restartable
range/row scans. Persistent snapshots implement this view, not CatalogSource.
Binding uses schema only. Rows decode lazily; row IDs stream from keys. Pager
range scans seek to lower bounds rather than walking all preceding subtrees.
Charge caches, page pins, decoded records, batch buffers and merge readers before
allocation, with a documented additive working-set bound.

Scan/filter/projection and UNION ALL stream. ORDER BY, DISTINCT/UNION, grouped
aggregates, CTE/derived results and fallible phase barriers use disk relations.
External sort has bounded runs, bounded merge fan-in and stable ordinal ties.
DISTINCT retains first representatives; order-sensitive SUM/AVG consume each
group in reference row order. Joins use bounded block/rewind or external
partitioning, without collecting an entire side as an implicit fallback.
Correlated queries read the same statement-start disk snapshot. Preserve existing
name/error/NULL semantics, including validation on empty inputs and late errors
under LIMIT 0. Spooling results before delivery may preserve legacy phase error
precedence while bounding RAM.

PK/UNIQUE/FK probes use persistent indexes or lazy scans; cascades and final
atomic-batch checks use disk work queues keyed by stable identities. No full
parent-key HashSet, survivor position Vec or table clone is allowed. CSV import,
dump/restore, index creation and schema rewrite scan and write incrementally;
errors restore the private statement root. Existing metadata/SQL/value size
limits remain explicit input-safety contracts, not database-size caps.

## Source/API work packages

| Files | Required boundary |
| --- | --- |
| `src/storage/pager.rs` | Private transaction root, multi-key staging, savepoint/restore, prepare/sync, publish/adopt-root, bounded seek iterator; retain existing standalone API compatibility |
| `src/v2/disk_store.rs` | DiskStore/DiskSnapshot/DiskTxn over pager; streamed root-journal open/recovery/commit/checkpoint, corruption/fault hooks |
| `src/v2/disk.rs` | Public disk Database/Snapshot facade; no row-bearing State; lazy scans, prepared/atomic writes, snapshot leases and streaming migration |
| `src/v2/disk_query.rs` | Schema-only binding and disk execution of the supported dialect; no call to full-catalog reconstruction |
| `src/v2/spill.rs` | Immutable disk Relation, append builder, restartable fallible iterator, stable external merge sort and adjacent dedup; leased scratch cleanup |
| `src/v2/mod.rs`, `codec.rs`, `write_batch.rs` | Dispatch/version compatibility and streaming old-format reader; full State retained solely for explicit in-memory/reference APIs |
| `src/constraints.rs`, query/bind/cursor interfaces | Separate schema/expression rules from row-vector storage; disk constraint and operator adapters |
| `src/bin/rusql-v2.rs`, import/export APIs | Stream output/input; fresh-destination migrations and precise format/API documentation |

`RelationBuilder::new(Config)`/`with_cancellation` accepts rows through
`push(&[Value])` and yields immutable Relation through `finish`. Relation supports
`iter`, `sort_by`, `dedup_sorted_by`, `len` and `bytes`. Config.run_bytes bounds
the run buffer, not total disk bytes. One oversized-buffer row forms a singleton
run subject to the explicit per-record bound. Clone and iterator leases retain
scratch files until their final owner drops. Cancellation/I/O/decode failures are
terminal for a reader; partial derived relations are dropped automatically.
`RUSQL_TEMP_DIR` selects an existing trusted scratch directory. The acceptance
driver sets it only in each subprocess, placing both data and operator scratch
under workspace `target/disk-acceptance`, on ext4 `/dev/nvme0n1p3` on this host.
The host's `/tmp` is tmpfs, so it is not used for the large proof.

## Compatibility and migration

Use a new identifiable disk format/version and a fresh destination. Preserve
RUSQL legacy and RUSQLW2/R2B1/R2B2 readers as migration inputs; never silently
reinterpret or overwrite them. Parse old text/envelope/checkpoint/WAL records in
bounded chunks and build disk roots without old State. Preserve constraints,
defaults, custom indexes, exact values/REAL bits, stable IDs where present,
metadata and acknowledged transaction sequence. Verify source/destination hashes
and logical row checksums. Publish the new destination's completion marker only
after validation and required syncs; crash before completion leaves source intact
and an explicitly incomplete resumable/discardable destination.

Borrowed `Snapshot::metadata -> &[u8]` needs owned-value/page-guard semantics on a
lazy store; document that API decision. `row_ids -> Vec` and collecting query
helpers can remain explicit collectors alongside streaming alternatives, but no
internal persistent path may call them to enumerate a whole database.

## Minimum executable acceptance

1. Storage tests: multirow atomic root publication; rollback/root savepoints;
   immutable old readers; exact values; durable ID frontier recovery; page-cache
   eviction/pin accounting; lower-bound seek; long indexed values; streaming
   checkpoint and long-journal replay without aggregate payload allocations.
2. Failure/crash tests: short/zero/error writes and every page-sync, descriptor
   write/sync, manifest and checkpoint boundary; kill then reopen twice. Acks
   survive; no partial transaction; unknown outcomes fence; no referenced root
   reclaimed while a reader is alive. Corruption does not silently select an
   unvalidated generation or reconstruct from a hidden RAM copy.
3. SQL differential tests against the existing reference: direct/prepared/atomic
   reads and writes, joins, groups, mixed compounds, CTE/subqueries, constraints
   and cascades; empty/NULL/BLOB/2^53/NaN/negative-zero/error-phase cases. Force
   spill buffers to a few KiB so all blocking operators cross run/merge boundaries.
4. Migration tests: legacy text/envelope and old v2 checkpoint+WAL fixtures;
   constraints/defaults/indexes/metadata/identities round-trip exactly; migration
   and export stream under the same memory restriction; source survives failures.
5. Large-data subprocess acceptance (mandatory, separate from unit tests): build
   deterministic incompressible logical payload at least **4 times the enforced
   process memory ceiling**, e.g. >=512 MiB live payload with <=128 MiB address
   space on the Linux test host. Data must be live distinct rows; file padding,
   sparse files and dead COW pages do not count. Generate incrementally and exit.
   In fresh processes, open, point/range read, scan+checksum, COUNT, external sort,
   DISTINCT/GROUP BY, representative join/CTE, update/delete/insert, commit,
   checkpoint, crash recovery, migration and reopen must complete successfully.
   Consume rows into a checksum, not a Vec. Include a transaction and operator
   spool larger than RAM, not only many tiny autocommits.
6. Record exact command, revision/source hash, dataset seed/live bytes/row count,
   RAM ceiling, page/run/fan-in settings, checksum, elapsed time, peak RSS and
   cache/overlay/spill peaks in raw logs. Use `RLIMIT_AS` in child pre-exec on Linux
   plus `/usr/bin/time -v` or `/proc` sampling; an OS cgroup is an optional stronger
   host-specific check. RSS stays below the declared allowance on 1x/4x/8x
   datasets with fixed working buffers. OS page cache is not engine heap and must
   be identified separately. A small result or LIMIT must not hide a full source
   load. Parent/fixture memory is measured separately from the tested process.

Ordinary correctness checks, Clippy, MSRV and platform CI still apply. The spill
utility's focused tests establish its behavior only; they do not establish
disk-authoritative SQL or whole-project completion.

## Focused implementation evidence (2026-12-11)

`tests/disk_spill.rs` now has eleven focused tests: typed/restartable row I/O;
stable multi-pass external sorting; stable adjacent dedup; empty relations;
clone/iterator cleanup leases; per-record rejection without a total-relation
limit; cancellation during reading and sorting; truncated, corrupt and malicious
length records; and the decoded-memory bound for wide NULL rows. The wide-row
case failed before the decoded allocation bound was added and then passed.

Fresh integrated checks used `CARGO_TARGET_DIR=target/disk-spill-checks`:

```text
cargo test --offline --locked --test disk_spill --test disk_memory
cargo clippy --offline --locked --lib --test disk_spill --test disk_memory -- -D warnings
cargo +1.89.0 test --offline --locked --test disk_spill --test disk_memory
```

All three exited zero: eleven spill tests plus two memory-driver/control tests
passed (the large opt-in test is ignored by these ordinary test invocations).
Raw commands, status and timing are in
`.freebuff/orchestration/disk-spill/integrated-final.json` with individual
logs. An earlier integration attempt hit a concurrent `disk.rs` borrow error;
the fresh commands above ran after that source error was corrected.

The Linux driver in `tests/disk_memory.rs` launches each phase through `prlimit`
with both soft and hard address-space limits of 134,217,728 bytes, verifies the
applied limit in `/proc/self/limits`, and records `/proc/self/status` peak RSS.
The ordinary control uses 24 rows. The opt-in case uses 8,192 live distinct
65,536-byte BLOBs (536,870,912 bytes): one bulk transaction, a fresh open, exact
streaming payload checks and checksum, COUNT, full external ORDER BY with the
payload retained in every sorted row, LIMIT, acknowledged process exit without
destructors and fresh recovery, rollback, update/delete/insert, checkpoint and a
final fresh reopen. Each phase verifies zero catalog-resident rows. This proves
only these exercised operations; the broader operator/migration acceptance list
above remains a separate requirement.

The opt-in run completed successfully on 2026-12-11 in 1,431.434 seconds:

```text
CARGO_TARGET_DIR=target/disk-spill cargo test --offline --locked --test disk_memory -- --ignored --exact disk_database_larger_than_process_memory --nocapture
```

| Fresh child phase | Exit | Peak RSS (KiB) | Time (seconds) |
| --- | ---: | ---: | ---: |
| Build one 512 MiB transaction | 0 | 9,128 | 234.00 |
| Open, COUNT, exact scan, external sort, LIMIT | 0 | 59,936 | 205.59 |
| Acknowledged commit then exit without destructors | 77 (expected) | 8,736 | — |
| Recover, exact scan, external sort | 0 | 59,856 | 243.82 |
| Update/delete then rollback, verify originals | 0 | 8,984 | 265.29 |
| Update/delete/insert, commit and checkpoint | 0 | 8,900 | 227.08 |
| Reopen and verify durable mutations | 0 | 8,016 | 82.91 |

Both full original-data scans produced checksum `10159174824241663214`. All
children stayed under the 131,072 KiB RSS allowance and reported zero resident
catalog rows. The parent test's post-exit scratch-cleanup check also passed.
Raw phase logs are in `.freebuff/orchestration/disk-memory/large-50807/`;
`large-run.json` records the aggregate zero exit, exact command and elapsed time,
and `large-run-evidence.json` records seed/configuration, phase log hashes,
filesystem and the executing binary's SHA-256. This pins the proof to the running
checkpoint even though integration source edits continued during the long run.
Fresh ordinary integrated/MSRV checks above cover the later source. A final
full-scale run against a frozen integrated revision remains appropriate before
claiming all mandatory acceptance scenarios, especially DISTINCT/GROUP BY,
join/CTE and migration plus scaling/counter instrumentation listed above.
