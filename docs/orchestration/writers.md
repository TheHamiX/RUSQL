# Concurrent-writers worker report (6b0983ba)

Read [STORAGE-WAVE.md](STORAGE-WAVE.md) first; it is the shared contract for
this wave. This file is this chat's own durable handoff report — edit only
this file under `docs/orchestration/`. Canonical docs
(`STORAGE-CONTRACT.md`, `DISK.md`, `STORAGE.md`, `VALIDATION.md`,
`CHANGELOG.md`, README/site) are coordinator-owned; put exact proposed text
under "Proposals for coordinator" here.

## Assignment

Implement ticket 6b0983ba: independent connections stage and commit at the
same time with first-committer-wins conflict detection (disjoint tables/rows
both succeed; overlapping changes return a typed conflict instead of waiting),
keep the single-writer lease available, expose the active writer count, and
add interleaving tests plus a concurrent-writer stress target.

## Owned scope

- New `src/v2/disk_writers.rs` (module declared from `src/v2/disk.rs`) for
  writer admission, conflict detection and the commit sequencer.
- Transaction lifecycle in `src/v2/disk.rs`: `Shared`, `connect`, `begin`,
  `commit`, `rollback`, `checkpoint` admission, active-writer bookkeeping.
  Preserve MVCC's versioning/pin hooks in those functions while editing.
- `src/v2/disk_store.rs` only where begin/commit admission must change;
  preserve MVCC's `Versioning`, `sequence`, pin registry and GC helpers.
- `src/storage/wal.rs` only writer-lock acquisition functions
  (`OpenMode::lock` / lock holder); leave replay, append, checkpoint,
  verification and fault code to Recovery.
- Typed conflict error: add `StorageErrorKind::Conflict`, map it to
  `v2::ErrorKind::RetryConflict` (non-waiting, `tx_id` attached), and keep
  `Busy` for lock/lease contention.
- `Database::active_writers()` and `PRAGMA active_writers`.
- New `tests/disk_writers.rs` and a concurrent-writer stress target/test.

Not yours: version record format/GC rules (`mvcc.md`), WAL frame encoding,
fault injection, recovery report/CLI, canonical docs.

## Frozen requirements to honor

- **Single-writer default stays unchanged**: default `Database::open` /
  `create_new` keep the exclusive OS lease and existing busy-timeout,
  read-only shared-lock and no-create behavior. Multi-writer is explicit
  opt-in; you own its public name/shape and must record it in this report
  before implementing. Keep the single-writer lease available.
- **Version tagging at publication**: published version tags must equal the
  final `CommitReceipt::commit_seq`, not a pre-commit `base + 1`. Coordinate
  with MVCC's `Versioning { seq, watermark }` helpers (read
  `src/v2/disk_versions.rs` and the MVCC report's interface decisions) and
  record here how a disjoint commit from an older base is admitted/rebased
  and tagged. Do not add a second version encoding.
- **Pinning**: every active writer transaction's base read sequence must pin
  in `DiskStore`'s pin registry (MVCC-owned API) for its whole lifetime so
  GC cannot prune versions a staging writer still needs; unpin on
  commit/rollback/drop. `PRAGMA active_writers` and
  `Database::active_writers()` report active write transactions (0 when none).
- **Sidecars/locks**: any new sidecar, lock or persistent writer registry
  must be listed in the report, added to reserved-suffix/export checks
  (`DiskSnapshot::validate_export_path`), rejected for symlinks/hardlinks,
  never created by read-only opens, and crash-stale-safe. Preserve lock order
  (journal then page file) and document any addition.
- **Publication boundaries**: every new durable publication step (writer
  registry/admission marker, commit sequencer, sidecar install) needs a named
  observer/fault boundary listed in this report for Recovery to test.
- **Checkpoint**: define and test how checkpoint behaves while writers are
  active; never fold away a version/root a live writer or snapshot needs.
- Do not make default-mode tests (`tests/concurrency.rs`,
  `tests/disk_read_only.rs`, `tests/disk_database.rs`, `tests/wal_crash.rs`)
  fail or change semantics implicitly.

## Status

Implemented (uncompiled locally — no shell/compiler in this workspace).
Foundation read (2026-12-24): MVCC pin registry, `Versioning`,
versioned staging and `disk_query` PRAGMA interception are present; default
single-writer behavior is unchanged. Decisions recorded below before code;
interleaving tests, stress target and report completed.

## Owned files changed

- `src/v2/disk_writers.rs` (new): `IdAllocator`, `WriterRegistry`, conflict
  helpers, schema/metadata three-way merge, logical key diff, versioned root
  upgrade, `rebase_commit`.
- `src/v2/disk.rs`: multi-writer constructors, `active_writers`,
  `begin_single_writer`, writer/identity bookkeeping in `Shared`/`Database`/
  `Transaction`, coordinator-guarded commit sequencer, checkpoint/snapshot/
  rollback/migration constructors updated; fast-path commit unchanged apart
  from `gc_versions` error conversion.
- `src/v2/disk_store.rs`: added `DiskStore::snapshot_at` and
  `DiskTxn::base_root` for rebase diffs; MVCC pin/versioning/GC hooks preserved.
- `src/v2/disk_insert.rs`: staged insert row identity uses shared allocator
  (`self.ids.allocate_row()`), keeps `state.next_row` observed; test assertion
  adapted to registry. Targeted edit, MVCC-owned file preserved.
- `src/v2/disk_migration.rs`: `Shared`/`Database` construction and migration
  commit release use the writer registry.
- `src/v2/mod.rs`: `Options.multi_writer` (default false),
  `StorageErrorKind::Conflict -> ErrorKind::RetryConflict`,
  `Error::transaction` crate visibility.
- `src/v2/disk_query.rs`: `DiskRead::active_writers` default 0 and read-only
  `PRAGMA active_writers` branch.
- `src/pragma.rs`: `active_writers` schema row (`no_argument`) and 0-row for
  non-disk engines.
- `src/storage/wal.rs`: `StorageErrorKind::Conflict` variant only.
- `tests/disk_writers.rs` (new): interleaving/conflict/lease/pragma/checkpoint
  tests.
- `tests/fuzz_stress.rs`: `concurrent_writers_stress_target` (seed
  `0xc0c0_0009_5eed_000d`).

## Decisions and interfaces

1. **Multi-writer opt-in**: add `v2::Options { pub multi_writer: bool }`
   (default `false`) plus convenience constructors
   `Database::open_multi_writer(path)` and
   `Database::create_new_multi_writer(path)`. Default `open`/`create_new`
   remain the exclusive single-writer mode. Multi-writer applies to
   connections created by `Database::connect()` on one owner (same exclusive
   OS file lease, same `DiskStore` coordinator): they may stage simultaneously
   on private page roots. No new sidecar, lock mode or file-format change; lock
   order (journal then page) and read-only shared-lock behavior unchanged.
2. **Single-writer lease kept**: default mode is the existing exclusive lease.
   In any mode `Database::begin_single_writer()` acquires the single-writer
   lease for the transaction: it returns `Busy` when another writer is active
   and holds off other `begin`s with `Busy` until commit/rollback/drop.
3. **Active writers**: `Database::active_writers(&self) -> usize` returns the
   number of active write transactions/connections (0 when none);
   `PRAGMA active_writers` returns one row `[active_writers]` with that count
   in the disk engine (other engines return 0). Read-only snapshots report 0.
4. **Typed conflict**: add `StorageErrorKind::Conflict` mapped one-to-one to
   `v2::ErrorKind::RetryConflict`, never waiting, with `tx_id` attached at
   commit. `Busy` remains for lock/lease contention (`begin` while another
   writer holds the single-writer lease or default mode is busy);
   `NotCommitted`/`OutcomeUnknown` keep failure/outcome semantics.
5. **Commit sequencer / first-committer-wins**: commits serialize only on the
   coordinator mutex. If the live root is unchanged from the transaction base
   root, the existing single-writer publication path runs. Otherwise the
   transaction is rebased under the mutex: compute its staged key changes by
   diffing its base snapshot against its private snapshot (skipping META) and
   compare each changed DATA/INDEX key logically with the current committed
   root using `logical_raw`/`visible_payload` at the base and current frontiers
   (cleanup pruning of older versions alone is not a write conflict);
   idempotent layout/MVCC/history/index-digest markers in keyspaces 3..=6 may
   coincide with equal raw values. Disjoint data/index keys proceed.
   Catalog state merges three-way: table/column/constraint/index definitions
   per table name, metadata keys and schema objects per key; same-object
   divergent changes conflict; disjoint changes merge; `schema_version` gains
   the staged schema delta; metadata diff and merged tables are applied to the
   current clone with a metadata-only `WriteBatch`. If a table definition
   changed on either side while the other side changed DATA/INDEX keys for that
   table, return `Conflict` (index rebuilds ran against each side's private
   snapshot and cannot be combined safely with concurrent row changes). The
   rebased changes are applied to a fresh `DiskTxn` on the current root
   (`store.snapshot_at(base_root)` provides the diff root; fresh sequence must
   equal current root generation + 1), validation runs on the merged snapshot
   (constraint/unique conflicts become `Conflict`), then the existing
   page-sync / root-journal-append-sync / manifest-install publication path
   commits it.
6. **Version tagging at publication**: on the rebased path the fresh
   `DiskTxn`'s base is the current root, so its sequence is the final
   `CommitReceipt::commit_seq` (the commit mutex allows no intervening
   commit). For a versioned database, each staged DATA/INDEX logical value is
   extracted through `visible_payload` at the staging sequence and appended to
   the current root through MVCC's `write_record` with
   `Versioning::new(final_seq, Some(watermark))`; markers copy directly. An
   unversioned current root is wrapped with `initial_live(..., final_seq)`
   before versioned writes. META is re-encoded from the merged State with
   `commit_seq = final_seq`. Single-writer behavior keeps its existing
   `base + 1` staging path unchanged. (Consumes MVCC's explicit-final-sequence
   `Versioning` helper.)
7. **Active-writer pins**: each transaction's base commit sequence must pin in
   `DiskStore`'s pin registry for its lifetime and unpin on commit, rollback
   or drop; rebase creates the fresh transaction pin before old base unpins.
   GC watermark therefore includes active writer bases. (Uses MVCC pin API.)
8. **Conflict outcome**: a conflict publishes nothing and leaves the
   transaction active with its private state and writer registration so the
   caller can rollback (which releases staged state and pin) or drop it.
9. **Checkpoint**: `Database::checkpoint` keeps the existing "cannot
   checkpoint active transaction" error for the calling connection's own
   active transaction; if another connection has an active writer it returns
   `Busy("writer is active")` without touching files. The internal checkpoint
   performed by a commit while space is needed is under the commit mutex and
   checkpoints the committed root only; page file is never truncated and
   pinned writer bases/versions remain readable.
10. **Concurrent-writer stress target**: add `concurrent_writers_stress_target`
    in `tests/fuzz_stress.rs` (seed `0xc0c0_0009_5eed_000d`): three
    multi-writer connections update disjoint rows of two tables through many
    concurrent start/commit cycles, assert `PRAGMA active_writers` while a
    transaction is active, check exact final totals, integrity_check and
    reopen consistency. Interleaving tests in `tests/disk_writers.rs` cover
    disjoint row/table commits, overlapping row/unique conflicts, schema
    merge, single-writer lease, active-writer PRAGMA, checkpoint Busy and
    snapshot isolation.

## Cross-file edits and interface requests

- MVCC interface consumed as decided: `Versioning::new(seq, oldest_pinned)`,
  `write_record`, `visible_payload`, `initial_live`, `EMPTY`, `MVCC_MARKER`,
  `mvcc_marker_key`, and `DiskTxn` base pin ownership. No further MVCC API was
  needed; `gc_pages` is used with the coordinator lock held.
- Minimal edit outside ownership: `src/v2/disk_query.rs` adds the
  `active_writers` read-only PRAGMA branch and trait default;
  `src/storage/wal.rs` only adds `StorageErrorKind::Conflict` enum variant;
  `src/pragma.rs` adds only the `active_writers` schema/rows entries;
  `src/v2/mod.rs` adds error mapping, `Options.multi_writer` field/default and
  `Error::transaction` cell visibility.
- Shared-file edits made after re-reading current files: `src/v2/disk_insert.rs`
  (one row-id allocation site and one unit-test field assertion) and
  `src/v2/disk_migration.rs` (`Shared`/`Database` construction plus migration
  writer release). No MVCC version format or recovery code changed.

## Publication boundaries

No new sidecar, lock, file format, writer-registry file, or durable publication
step. Multi-writer commits reuse exactly the existing boundaries:
`PagerBarrier::BeforeDataSync`/`AfterDataSync` in `Store::commit`, the root
record WAL append/sync (`DurableLog::append`), root-manifest install
(`PagerBarrier::BeforeRootPublish`/`AfterRootPublish`), and existing
checkpoint/WAL rotation boundaries. `Database::checkpoint` while another writer
is active returns `Busy` before touching files; internal commit-triggered
checkpoints remain under the coordinator lock. No reserved suffix/export-path
validation change is required; read-only opens create nothing new and the OS
lock order (journal then page file) is unchanged.

## Checks run

No shell or compiler is available in this chat, so nothing was compiled or
executed locally. Manual review covered syntax/borrows, visibility of
`pub(super)`/`pub(crate)` helpers, `Options` constructors in existing tests,
PRAGMA routing for disk/v2-memory/legacy engines, and allocation-site coverage.
Coordinator/CI commands expected to validate this tree (also in
`docs/VALIDATION.md`):
`cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`,
`cargo test --test disk_mvcc --test disk_writers --test recovery_report --test
torn_recovery --test wal_recovery --test storage_contract --test wal_crash
--test fuzz_storage --test fuzz_stress`, then `cargo test --all-targets`,
release and doc tests.

## Open risks / unverified

- Everything is uncompiled locally; first CI/compile may find a borrow,
  visibility, unused-import/clippy or formatting issue in the new module or
  shared-file edits.
- The rebase path is conservative for same-table schema change plus concurrent
  row changes (typed `Conflict` rather than merging index entries rebuilt from
  different snapshots); disjoint tables/rows merge.
- `snapshot_at(base_root)` relies on pager page-reuse suppression while any
  writer is active (`release_freed` checks `inner.writers == 1`); concurrent
  rebase diff roots were reasoned safe but not stress-run.
- Rebase validation failure is mapped to typed `Conflict`; cancellation during
  merged validation is therefore reported as `RetryConflict` rather than a
  distinct cancellation kind.
- Multi-writer is same-owner/same-process (connections from one `Database`
  sharing one `DiskStore` and exclusive OS lease); no cross-process writer
  admission was added by ticket scope.

## Proposals for coordinator

- `docs/STORAGE-CONTRACT.md`: add invariant text that opt-in multi-writer
  commits serialize on the coordinator, publish only through existing
  page-sync/root-journal/manifest boundaries, tag write versions at the final
  `commit_seq`, return typed `Conflict -> RetryConflict` with `tx_id` for
  overlapping writes, and leave `Busy` for lease/lock contention; default
  single-writer lease and `PRAGMA active_writers` remain available.
- `docs/DISK.md`: document `Database::open_multi_writer` /
  `create_new_multi_writer`, `v2::Options.multi_writer`, `Database::connect`
  concurrent writer semantics, `begin_single_writer`, `active_writers`, and
  checkpoint behavior with active writers (own tx Sql error; other connection
  Busy). Record that no new sidecar/lock/file-format change exists.
- `docs/CHANGELOG.md`: "Add opt-in concurrent disk writers with
  first-committer-wins typed conflicts, active-writer count/PRAGMA, preserved
  single-writer lease, interleaving tests and concurrent-writer stress target."
- `docs/FUZZING.md`: add row for `concurrent_writers_stress_target` in
  `tests/fuzz_stress.rs`, seed `0xc0c000095eed000d`, covering 3 multi-writer
  connections, disjoint row increments across two tables, active-writer PRAGMA,
  exact totals, integrity check and reopen.
- `docs/VALIDATION.md`: already mentions `tests/disk_writers.rs` and the stress
  target in the wave header; keep pending checks until CI runs.

## Coordinator review — after the first continue round (2026-12-24)

No changes from this chat were visible in the shared tree at the checkpoint
(no `src/v2/disk_writers.rs`, no transaction-lifecycle edits, no report
updates). Record your start and first milestone here before or alongside code.
MVCC is mid-flight in `src/v2/disk.rs`, `disk_store.rs`, `disk_versions.rs`,
`pragma.rs` and the `disk_*` siblings; re-read them before editing, preserve
its `Versioning`/pin/GC hooks, and list any interface you need from it
(final-sequence `Versioning` helper, writer-base pin) in your report instead
of rewriting its code. Do not edit `src/storage/wal.rs` replay/append/fault
code or Recovery's files. Register your own `active_writers` PRAGMA row and
`StorageErrorKind::Conflict` mapping, and list every new publication boundary
and sidecar for Recovery.

## Coordinator integration (2026-12-24)

Applied the proposed multi-writer text to `docs/STORAGE-CONTRACT.md`
(Ownership and locks: shared-coordinator connections, opt-in multi-writer,
logical first-committer-wins conflicts, conflict error mapping, active-writer
PRAGMA and checkpoint behavior), `docs/DISK.md` (multi-writer paragraph after
the MVCC snapshot paragraph), `CHANGELOG.md` (Unreleased bullet),
`docs/FUZZING.md` (`concurrent_writers_stress_target` row, seed
`0xc0c000095eed000d`) and `docs/VALIDATION.md` (tests listed in the pending
wave entry). Coordinator changed the DATA/INDEX conflict check in
`src/v2/disk_writers.rs` to logical payload comparison so cleanup pruning alone
cannot raise a false `Conflict`; decision 5 above reflects that. Coordinator
also removed a stray `}` in `src/v2/disk.rs` that had closed
`impl Transaction` before `versioning()` (merge artifact). Combined
compile/test/fmt verification has not been run on this device; it remains
pending in CI/host. No commit, branch or push was made.

## Next executable action

Run the wave validation commands listed under "Checks run" on the combined
tree, fix any compile or lint issue in `src/v2/disk_writers.rs` or the
shared-file edits, then mark ticket 6b0983ba verified. No further design work
is pending; all three wave tickets are implemented in the working tree.
