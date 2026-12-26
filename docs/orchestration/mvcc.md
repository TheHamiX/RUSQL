# MVCC worker report — versioned rows and snapshot isolation (8b04dc45)

Read [STORAGE-WAVE.md](STORAGE-WAVE.md) first; it is the shared contract for
this wave. This file is this chat's own durable handoff report — edit only
this file under `docs/orchestration/`. Canonical docs
(`STORAGE-CONTRACT.md`, `DISK.md`, `STORAGE.md`, `VALIDATION.md`,
`CHANGELOG.md`, README/site) are coordinator-owned; exact proposed text is
under "Proposals for coordinator" below.

## Assignment

Implement ticket 8b04dc45: versioned rows and index entries keyed by commit
sequence, fixed-snapshot reads, GC of unreachable versions, preservation of
BEGIN/COMMIT behavior, oldest pinned commit sequence through API and PRAGMA,
and tests for long-lived readers, update/delete chains, rollback, checkpoint,
reopen and differential parity with the reference engines.

## Owned scope

- `src/v2/disk_versions.rs` (new; `MVC1` version records, marker keys
  `[5]`/`[6]`, visibility, pruning, `Versioning { seq, watermark }`).
- Versioned row/index paths in `src/v2/disk.rs` and siblings
  (`disk_point.rs`, `disk_insert.rs`, `disk_query.rs`, `disk_integrity.rs`,
  `disk_migration.rs`), including integrity checks and import upgrade.
- Snapshot pin registry/GC and public sequence APIs in
  `src/v2/disk_store.rs` and `src/v2/disk.rs`.
- Small `src/storage/pager.rs` hook (`PagerWrite::generation`).
- `PRAGMA oldest_pinned_commit_seq` registration (canonical row only).
- New `tests/disk_mvcc.rs`.

Not owned: multi-writer admission/conflict detection (`writers.md`), WAL
lock mode/commit sequencing changes, fault injection, recovery report,
canonical docs.

## Status

Implementation complete in the shared working tree; foundation interfaces
published below and consumed by `disk_writers.rs`. Compile/test/fmt checks
could not run from this chat (no shell), and Writers/Recovery were still
editing the same tree during the last round; combined verification belongs to
the coordinator. Last update: 2026-12-24.

## Owned files changed

- `src/v2/disk_versions.rs` (new): `MVC1` version record codec, visibility,
  pruning, `Versioning`, marker keys, explicit-final-sequence helper.
- `src/v2/disk.rs`: versioned read/write paths, upgrade conversion, integrity
  read support, `gc_pages`/`gc_versions`, pin-aware transaction versioning,
  `Database::oldest_pinned_commit_seq`, `Snapshot::oldest_pinned_commit_seq`,
  `Database::snapshot_metrics`.
- `src/v2/disk_insert.rs`: versioned staged inserts, conflict/FK visibility.
- `src/v2/disk_integrity.rs`: version-aware `PRAGMA integrity_check`/
  `quick_check` validation and counts.
- `src/v2/disk_point.rs`: version-aware primary-key point select.
- `src/v2/disk_query.rs`: canonical `PRAGMA oldest_pinned_commit_seq`
  branch and `DiskRead::oldest_pinned_commit_seq` hook.
- `src/v2/disk_migration.rs`: upgrade imported legacy/v2 roots to versioned
  format before migration commit.
- `src/v2/disk_store.rs`: pin registry, `SequencePin`, writer base pin on
  `DiskTxn`, `oldest_pinned_commit_seq`, `staging_oldest_pinned`,
  `release_base_pin`, `should_gc_versions`, storage-bytes snapshot metric.
- `src/storage/pager.rs`: added `PagerWrite::generation()`.
- `src/pragma.rs`: canonical `oldest_pinned_commit_seq` schema/row.
- `tests/disk_mvcc.rs` (new): long-lived readers/update-delete chains, rollback
  and savepoints, checkpoint/reopen, API/PRAGMA, differential checks against
  `v2::MemoryDatabase` and legacy `MemoryDatabase`.

## Decisions and interfaces

### Version record and markers

- Row and index physical keys are unchanged. Their values hold an ordered
  chain: 4-byte magic `MVC1`, little-endian `u32` entry count, then each entry
  as little-endian `u64 commit_seq`, `u8 kind` (`0` tombstone, `1` live) and,
  for live entries, little-endian `u64 payload_len` plus payload. Row live
  payloads are the existing row encoding; index live payloads are empty.
- Key `[Value::Integer(5)] = b"m1"` declares versioned records. Key
  `[Value::Integer(6)] = [1]` marks that multi-version chains exist and a GC
  pass is required when the watermark advances. Page/WAL/node framing is
  unchanged.
- Visibility: for snapshot sequence `S`, choose the entry with the greatest
  `commit_seq <= S`. A live row payload decodes as that row; a tombstone or
  no eligible entry means the row/entry is absent. For index entries, a
  live entry is present and a tombstone hides the old key for newer readers.
- Old files without the marker keep the legacy unversioned read path. The
  first versioned write converts every row value and wraps/rebuilds index
  entries as one live version at that write's sequence, then writes the
  marker. Migrated files are upgraded before the migration commit.
- `PRAGMA integrity_check` validates all version records, sequence ordering,
  snapshot-frontier sequences, tombstone/live payloads and visible index
  counts; `quick_check` validates row record decoding and skips index payload
  checks as before.

### Explicit-final-sequence versioning for Writers

- `Versioning { seq: u64, watermark: u64 }` is constructible directly or via
  `Versioning::new(seq, oldest_pinned: Option<u64>)`; `watermark` is
  `min(oldest_pinned, seq)` or `seq` when nothing is pinned.
- `disk_versions` exposes `append_version`, `prune_record`, `write_record`,
  `visible_payload`, `validate_record`, `decode_row_value`, `index_live`,
  `initial_live`, `MVCC_MARKER`, `EMPTY`, `mvcc_marker_key`,
  `history_marker_key` to sibling modules.
- Single-writer transactions use `Transaction::versioning()` =
  `Versioning::new(rows.sequence(), rows.staging_oldest_pinned())`. The
  staging watermark deliberately excludes the transaction's own base pin so
  ordinary no-reader updates do not retain an unnecessary old version and do
  not trigger full GC scans.
- For a rebased concurrent commit, Writers reserves `final_seq` and passes
  that explicit sequence to `Versioning::new(final_seq, ...)` and
  `write_record(&mut fresh, key, logical_value, versioning)`, where
  `logical_value = visible_payload(staged_raw, staging_seq)` (None for a
  tombstone). `disk_writers.rs` already consumes these names.

### Pin API and GC watermark

- `DiskStore` owns the single pin registry. Every `DiskSnapshot` clone pins
  its sequence and unpins on drop. `DiskStore::begin()` pins the transaction
  base sequence through a `SequencePin` owned by `DiskTxn`; it unpins on
  commit/rollback/drop. `DiskStore::pin_sequence(seq) -> SequencePin` is the
  crate-visible guard for any additional reader that must pin a sequence.
- APIs: `Database::oldest_pinned_commit_seq() -> Result<Option<u64>>`,
  `Snapshot::oldest_pinned_commit_seq() -> Option<u64>`,
  `Database::snapshot_metrics() -> Result<v2::SnapshotMetrics>`. The single
  canonical PRAGMA is `PRAGMA oldest_pinned_commit_seq` (one column, one row,
  `NULL` when nothing is pinned, no argument; non-disk engines return `NULL`).
  `snapshot_metrics().retained_bytes` is 0 unless a pin is below the current
  sequence, in which case it reports the family's on-disk bytes as a
  conservative retention bound (not cache counters).
- GC watermark is the minimum pinned sequence over all live pins, or the
  committing sequence when none. `gc_pages(&mut DiskTxn)` is `pub(super)` for
  the multi-writer rebase path; `Database::commit` calls it while holding the
  coordinator publication lock, after taking the transaction and immediately
  before `DiskStore::commit`. It releases the committing transaction's own
  base pin, re-reads the watermark under the lock, and only scans/prunes when
  the history marker exists and the watermark advanced since the last pass.
  It keeps the newest live version at or below the watermark and every newer
  version, drops a base tombstone and everything older, deletes records with
  no remaining entries, and clears the history marker when no chain remains
  multi-version. The full DATA+INDEX scan therefore runs only when history
  exists and the oldest pin advances (for example after a long reader
  releases), not on ordinary update commits.
- Pruning happens on the committing transaction's private COW pages before the
  existing page sync and WAL root append, so a crash leaves either the old
  root with all versions or the new root with the pruned set. It never touches
  another active transaction's private pages or savepoints.

### Cross-file edits and interface requests

- Shared-file edits are within the wave ownership map:
  `src/v2/disk.rs`, `disk_store.rs`, `disk_query.rs`, `disk_integrity.rs`,
  `disk_migration.rs`, `pragma.rs`, `storage/pager.rs`. Writers added
  `active_writers`, `WriterRegistry`, `disk_writers.rs`, `Options.multi_writer`
  and adapted `Database::commit`/`begin`; their current commit fast path calls
  our `gc_versions` under the coordinator lock and preserves the versioned
  `Transaction` field. Their rebase path (`disk_writers.rs`) consumes
  `Versioning::new`, `write_record`, `visible_payload` and
  `initial_live`; it should call `super::gc_pages(&mut fresh)` under its
  coordinator lock before `store.commit(fresh)` (and may use
  `fresh.staging_oldest_pinned()` as the versioning watermark) if it wants
  immediate pruning on rebased commits; without it correctness is preserved
  and the next fast-path commit cleans up when the watermark advances.
- Request to Recovery: no new durable publication boundary, sidecar, lock or
  observer hook was added. Marker keys, version chains and GC pruning live in
  existing COW page values written before the existing page-sync/root-WAL
  append path. Existing page-sync/WAL/checkpoint/recovery fault coverage
  covers this logical format; `PRAGMA integrity_check`/`quick_check` and
  `verify_storage()` remain the post-recovery checks. If Recovery wants a
  named boundary, the only meaningful point is the existing page data sync
  before root publication.

## Publication boundaries

None added. All version/marker/GC writes are transaction COW page mutations
covered by the existing `BeforePageWrite`/`AfterPageWrite`,
`BeforeDataSync`/`AfterDataSync`, `BeforeRootPublish`/`Root`/`AfterRootPublish`
and WAL/checkpoint boundaries.

## Checks run

No command could be run from this chat (iPhone app, no shell). The working
tree was also being edited concurrently by Writers and Recovery, so a
whole-crate compile was not possible here. `tests/disk_mvcc.rs` and the full
matrix still need to be run by the coordinator/host:

- `cargo test --test disk_mvcc`
- `cargo test --all-targets`, `cargo test --release --all-targets`,
  `cargo test --doc`
- `cargo clippy --all-targets -- -D warnings`
- `cargo fmt --all -- --check` (the wave rule says workers do not run
  whole-tree formatting; coordinator should format our new/modified files)
- `cargo check --all-targets` on Rust 1.89 and the platform matrix

## Open risks / unverified

- Compilation and test execution are unverified in this chat; static review
  covered our files but the shared tree has in-flight Writers/Recovery edits.
- The old-file upgrade path (marker missing, including marker-4/marker-3 and
  migration imports) is implemented and reasoned about, but not executed
  against an old fixture here; existing marker-2/3/4 tests plus the new tests
  should be run.
- `snapshot_metrics().retained_bytes` is a conservative storage-family byte
  bound rather than a page-graph reachability calculation; it is non-zero
  only while an older sequence is pinned.
- Rebase path in `disk_writers.rs` currently uses the full oldest pin
  (including its fresh base pin) as watermark and does not call `gc_pages`;
  correctness holds, immediate pruning after concurrent rebase commits relies
  on the next GC-triggering commit.
- Full GC scan cost is O(all DATA+INDEX keys) whenever history exists and the
  watermark advances; normal update/insert workloads without old readers do
  not set the history marker.

## Proposals for coordinator

### STORAGE-CONTRACT.md — add to "Snapshot rules"

```md
- At the SQL record layer, each row and index entry value is a version record
  (magic `MVC1`) holding ordered `(commit_seq, live|tombstone, payload)`
  entries. The MVCC marker key `[5]` = `m1` enables this encoding; history
  marker key `[6]` = `1` requests cleanup. Readers select the newest live
  version with sequence `<=` their pinned commit sequence; a newest tombstone
  hides the row or index entry. Files without the marker keep the legacy
  unversioned encoding; the first versioned write converts them at its commit
  sequence.
- Every live read handle pins its commit sequence: snapshot clones, cursors,
  read-only snapshots and every active writer transaction base. The GC
  watermark is the minimum pinned sequence, or the committing sequence when
  none. Cleanup runs under the coordinator publication lock before publication:
  it releases the committing transaction's own base pin, re-reads the
  watermark, keeps the newest live version at or below it plus every newer
  version, drops a base tombstone and everything older, and removes records
  with no remaining versions. Pruning writes only private COW pages covered by
  the existing page-sync and root-WAL publication path.
- `PRAGMA oldest_pinned_commit_seq` reports the oldest pinned sequence, or
  `NULL` when none is pinned. `Database::oldest_pinned_commit_seq()`,
  `Snapshot::oldest_pinned_commit_seq()` and `Database::snapshot_metrics()`
  expose the same state.
```

### DISK.md — snapshot/compatibility text

```md
Rows and index entries are versioned by commit sequence (`MVC1` records).
A reader keeps a fixed snapshot sequence and sees the newest version at or
below it; updates and deletes append versions/tombstones, and old versions
are discarded once no live snapshot, cursor, read-only reader or writer base
pins them. `Database::oldest_pinned_commit_seq()`,
`Snapshot::oldest_pinned_commit_seq()`, `PRAGMA oldest_pinned_commit_seq` and
`Database::snapshot_metrics()` report the oldest pinned sequence. Files from
earlier releases remain readable and are upgraded on their first versioned
write; earlier binaries cannot read files after that upgrade, so make a
backup/export before writing with this version.
```

### CHANGELOG.md — Unreleased bullet

```md
- Add MVCC versioned rows and index entries keyed by commit sequence (`MVC1` records, marker keys `[5]`/`[6]`), fixed-snapshot reads, tombstone-safe index probes, and watermark-based cleanup of versions no live snapshot, cursor, read-only reader or writer base can reach. `BEGIN`/`COMMIT`, savepoints and rollback semantics are preserved; `Database::oldest_pinned_commit_seq()`, `Snapshot::oldest_pinned_commit_seq()`, `Database::snapshot_metrics()` and `PRAGMA oldest_pinned_commit_seq` expose the oldest pinned sequence. Existing files remain readable and are upgraded on first versioned write; earlier binaries cannot read upgraded files, so keep a backup or use `--export` first. Add `tests/disk_mvcc.rs` covering long-lived readers, update/delete chains, rollback/savepoints, checkpoint/reopen, rollback/GC, integrity checks and differential parity with the resident and legacy reference engines. Page/node framing, WAL layout and verifier invariant names are unchanged.
```

### VALIDATION.md — pending entry

```md
### MVCC versioned rows and snapshot isolation (pending combined run)
- `tests/disk_mvcc.rs` added for fixed long-lived snapshots, update/delete
  chains with index tombstones, rollback/savepoints, checkpoint/reopen,
  API/PRAGMA oldest pinned sequence and differential parity against
  `v2::MemoryDatabase` and legacy `MemoryDatabase`.
- `PRAGMA integrity_check`/`quick_check` decode and validate version records;
  `verify_storage()` remains the page/WAL invariant check.
- Checks pending on the combined tree: cargo test --test disk_mvcc, full
  all-targets debug/release/doc tests, Clippy -D warnings, rustfmt and MSRV.
```

## Coordinator integration (2026-12-24)

Applied the proposed canonical text to `docs/STORAGE-CONTRACT.md` (logical
row/index versions section, snapshot pin/GC rules, PRAGMA/API), `docs/DISK.md`
(MVCC snapshot paragraph, `MVC1` upgrade notice, test list), `CHANGELOG.md`
(Unreleased bullet; upgrade notice mentions versioned records) and
`docs/VALIDATION.md` (pending combined-run entry). Fixed one merge artifact in
`src/v2/disk.rs`: the extra `}` that closed `impl Transaction` before
`fn versioning`, caused by the concurrent Writers edit, was removed so
`versioning()` is inside the impl block. Combined compile/test/fmt verification
has not been run on this device; it remains pending in CI/host as listed in
VALIDATION.md.
