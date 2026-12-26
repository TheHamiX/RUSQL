# Storage wave coordination — MVCC, concurrent writers, crash recovery

Three chats are implementing three roadmap tickets in this one shared working
tree at the same time. This file is the single coordination contract for that
wave. It does not replace the ticket descriptions; it fixes boundaries,
interfaces and reporting so the three changes compose.

Wave status (updated 2026-12-25):

| Short name | Ticket | Status | Worker report |
| --- | --- | --- | --- |
| MVCC | 8b04dc45 | done — verified on `storage-wave` | [mvcc.md](mvcc.md) |
| Writers | 6b0983ba | done — verified on `storage-wave` | [writers.md](writers.md) |
| Recovery | e0c38995 | done — verified on `storage-wave` | [recovery.md](recovery.md) |

Coordinator: this separate chat. It owns this file, `STATE.md`, the shared
canonical docs and the final combined verification. Workers propose shared-doc
text in their own report instead of editing canonical docs themselves.

## Read-first rule

Before starting or resuming work:

1. Read this file and your own worker report (`docs/orchestration/<name>.md`).
2. Re-read every shared file you are about to edit; another chat may have
   changed it minutes earlier.
3. Record decisions, files changed, checks and next action in your report at
   every milestone and before ending a turn.

## Coordinator closeout — wave implementation integrated (2026-12-24)

All three implementations and worker reports are in the shared working tree:

- **MVCC (done)**, **Recovery (done)** and **Writers (implemented)** reports
  are filled with decisions, interfaces, tests, risks and doc proposals.
  Canonical coordinator-owned docs were updated from those proposals and the
  final code: `docs/STORAGE-CONTRACT.md` (logical row/index versions, snapshot
  pin/GC rules, recovery report, multi-writer rules and conflict semantics),
  `docs/DISK.md` (MVCC snapshot text, upgrade notice, multi-writer paragraph,
  torn-final-frame acceptance, read-only recovery report, test lists),
  `docs/STORAGE.md` (disk WAL/page recovery and recovery report),
  `CHANGELOG.md` (upgrade notice + MVCC, recovery and multi-writer bullets),
  `README.md` (verification/CLI mentions), `docs/FUZZING.md` (zeroed torn-sector
  mutation and `concurrent_writers_stress_target` seed) and
  `docs/VALIDATION.md` (implementation record with pending checks).
- Coordinator fixes during integration:
  1. `src/v2/disk.rs`: removed a stray `}` that closed `impl Transaction`
     before `fn versioning` (a merge artifact of MVCC's versioning method and
     Writers' identity-allocation helpers); `versioning()` is inside the impl
     block again.
  2. `src/v2/disk_writers.rs`: rebase conflict detection for DATA/INDEX keys
     compares logical payloads (`logical_raw` at the respective frontier),
     not raw version-record bytes, so cleanup pruning of older versions alone
     cannot raise a false `Conflict` for disjoint writers; `writers.md`
     decision 5 was updated to match.
- Publication boundaries: MVCC and Writers add none beyond the existing page
  write/sync, root-manifest, WAL append/checkpoint and recovery boundaries;
  Recovery's coverage matrix covers them. No new sidecar, lock, file format or
  reserved-suffix change; lock order (journal then page file) and the default
  single-writer lease are unchanged. `StorageErrorKind::Conflict` maps to
  `v2::ErrorKind::RetryConflict`; `PRAGMA oldest_pinned_commit_seq` and
  `PRAGMA active_writers` are separate read-only rows.
- Verification status: the combined tree was verified on branch
  `storage-wave` in GitHub Actions (fmt, denied-warning Clippy, debug and
  release tests, doc tests, Rust 1.89, deterministic fuzz seeds and optional
  crates across Ubuntu, macOS and Windows) after merging `origin/main`
  (read-snapshot coexistence) and `origin/TheHamiX/rusql-engine` (verified
  foreign-key cache) and applying the coordinator review fixes. The temporary
  `wave-check` workflow was removed from the final branch tree. All changes
  are committed and pushed on the `storage-wave` branch for the user to review
  and merge; local `main` was not modified.

## Working-tree rules

- All three chats share the same checkout. Do **not** commit, push, create or
  switch branches, stash, `git restore`, or run whole-tree formatting. Leave
  changes uncommitted in the working tree for the user/coordinator.
- Never overwrite a whole shared file. Read it, then make small targeted
  replacements. The only files a worker owns wholesale are the files listed
  as its own below (and its own new modules/tests).
- Do not revert, reformat or "clean up" code written by another chat. If a
  compile/test failure is in a file you do not own, record it in your report
  under "Open risks" and continue with what you can verify; do not patch around
  it unless it blocks you, and then list the exact edit under "Cross-file
  edits".
- Keep the core dependency-free (standard library only), Rust 1.89 compatible
  and warning-clean (`-D warnings` Clippy). `Cargo.toml`, `Cargo.lock`,
  `.github/` and `site/` are coordinator-owned: put proposed changes in your
  report.
- No new test dependency on another chat's unfinished API without recording
  the interface request first.

## Shared canonical documents (coordinator-owned)

Workers do **not** edit these; each worker writes exact, ready-to-apply
proposed text under "Proposals for coordinator" in its own report:

`docs/STORAGE-CONTRACT.md`, `docs/DISK.md`, `docs/STORAGE.md`,
`docs/VALIDATION.md`, `docs/BENCHMARKS.md`, `CHANGELOG.md`, `README.md`,
`site/`, `docs/ROADMAP.md`, `.github/`, `Cargo.toml`, `Cargo.lock`.

The coordinator applies them at integration checkpoints so the contract,
invariant names, compatibility notice, changelog bullet and validation record
stay consistent across all three tickets.

## Ownership map

### MVCC (ticket 8b04dc45)

Owns:

- new `src/v2/disk_versions.rs` (already started: `MVC1` version records,
  marker key `[5]` = `m1`, history marker key `[6]`, commit-sequence version
  chains, pruning);
- versioned row/index read and write paths in `src/v2/disk.rs` and its
  siblings (`disk_point.rs`, `disk_insert.rs`, `disk_query.rs`,
  `disk_stream.rs`, `disk_window.rs`, `disk_interchange.rs` as needed):
  decoding/visibility at a snapshot sequence, staging versioned writes,
  metadata/catalog handling, `PRAGMA integrity_check`/`quick_check` coverage
  for version records;
- snapshot pin registry, GC hook and public snapshot/oldest-sequence API in
  `src/v2/disk_store.rs` and `src/v2/disk.rs`;
- `src/storage/pager.rs` only for small versioning hooks (for example
  `PagerWrite::generation`); no page/node format change unless recorded in
  the report;
- new `tests/disk_mvcc.rs` (differential coverage, long-lived readers,
  update/delete chains, rollback/savepoints, checkpoint, reopen, format
  compatibility).

Key deliverables that the other two tickets build on:

- one version record format and one visibility rule (below);
- `Versioning { seq, watermark }` as the only construction point for version
  tags, usable with an explicit final commit sequence at publication time;
- pinned read sequences for every live snapshot, cursor, read-only snapshot
  and writer transaction base, plus `oldest_pinned_commit_seq`;
- `Database::oldest_pinned_commit_seq()`, `Snapshot::oldest_pinned_commit_seq()`,
  `Database::snapshot_metrics()` (reusing `v2::SnapshotMetrics`) and
  `PRAGMA oldest_pinned_commit_seq`;
- readable/migratable compatibility for files written before the marker
  (unversioned values wrapped on first versioned write, old files remain
  readable; record the exact upgrade notice for the coordinator).

Does not own: multi-writer admission/conflict detection, SQL writer lease
changes, WAL/lock-mode changes, fault injection, recovery report, canonical
docs.

### Writers (ticket 6b0983ba)

Owns:

- new `src/v2/disk_writers.rs` (module declared from `src/v2/disk.rs`) for
  writer admission, conflict detection and the commit sequencer;
- transaction lifecycle in `src/v2/disk.rs`: `Shared`, `connect`, `begin`,
  `commit`, `rollback`, `checkpoint` admission, active-writer bookkeeping.
  Preserve MVCC's versioning hooks in these functions while editing;
- `src/v2/disk_store.rs` only where commit/begin admission must change,
  preserving MVCC's `Versioning`, `sequence`, pin registry and GC helpers;
- `src/storage/wal.rs` only the writer-lock acquisition (`OpenMode::lock` /
  lock holder) if the multi-writer mode needs it; leave replay, append,
  checkpoint, verification and fault code to Recovery;
- `StorageErrorKind` → add a typed conflict kind and map it to the existing
  `v2::ErrorKind::RetryConflict`; `src/v2/mod.rs` error mapping, options and
  new API surface;
- `Database::active_writers()` and `PRAGMA active_writers`;
- new `tests/disk_writers.rs` and a concurrent-writer stress test/target.

Does not own: version record format/GC rules, WAL frame encoding, recovery
report/CLI, canonical docs.

### Recovery (ticket e0c38995)

Owns:

- `src/storage/fault.rs` (partial-sector / short / zero writes, dropped or
  reordered fsync simulation, deterministic plans and reports);
- `src/storage/wal.rs` recovery, replay, append, checkpoint and verification
  paths (do not rewrite writer-lock functions owned by Writers);
- `src/storage/verify.rs`, `src/v2/disk_verify.rs` and the verifier walk;
- `src/storage/pager.rs` observer/barrier plumbing only (never page/version
  logic or `PagerWrite` semantics);
- new `src/storage/recovery.rs` (module declared in `src/storage.rs`) and
  `src/disk_cli.rs` for the read-only recovery report command;
- `tests/wal_crash.rs`, `tests/fuzz_storage.rs`, `tests/storage_contract.rs`
  and new `tests/recovery_report.rs` / `tests/torn_recovery.rs` as needed.

Does not own: MVCC version semantics, SQL transaction behavior, multi-writer
admission, on-disk format changes (fault/report must not change the format;
decoder hardening that changes acceptance needs a format-owner note in the
report).

## Frozen shared interfaces (do not diverge)

These are the cross-ticket contracts. Change them only by recording an
interface request in your report and updating this file with the coordinator.

### 1. One commit-sequence authority

- `DurableLog` allocates the commit sequence under its append lock; the value
  appears identically in `CommitReceipt::commit_seq`, the WAL frame
  `commit_seq`, `PagerRoot::generation`, `DiskSnapshot::commit_seq()` and
  `SnapshotMetrics::current_commit_seq`.
- No second timestamp, generation or LSN is used as a version identity. Page
  generation/LSN remain frontier checks only.
- MVCC version records are keyed by the commit sequence of the commit that
  published them. A version visible to another snapshot must never carry a
  provisional or guessed sequence.
- While the single-writer lease guarantees no intervening commit,
  `DiskTxn::sequence()` (= base + 1) may equal the final sequence. In
  multi-writer mode Writers must make published version tags equal the final
  `CommitReceipt::commit_seq` (either by reserving the final sequence before
  staging publication or by applying its staged logical changes with
  `Versioning { seq: final_seq, watermark }` at commit). It must not invent a
  second version encoding. MVCC keeps `append_version`, `prune_record`,
  `write_record` and `Versioning` usable with an explicit final sequence and
  records the chosen mechanism in its report; Writers consumes it.
- A snapshot at sequence `S` sees, for each row/index key, the newest version
  with `version_seq <= S` (delete tombstones win when newest); a transaction
  sees its own staged writes regardless of its read sequence.

### 2. Snapshot pinning and version GC

- `DiskStore`'s pin registry is the single authority for live read
  sequences. Every live handle that can read old versions pins its read
  sequence for its whole lifetime: `DiskSnapshot` clones, `Snapshot`/cursors,
  unpinned/read-only snapshots, and every active writer transaction's base
  sequence. Writers must register its transaction base through MVCC's pin
  API and unpin on commit/rollback/drop; it must not bypass the registry.
- The GC watermark is the minimum read sequence over all live pins (or the
  current commit sequence when none). Pruning discards only versions no live
  snapshot can reach: keep the newest live version at or below the watermark
  and every version above it; drop a tombstone at or below the watermark and
  everything older. Pruning must never touch versions needed by an
  uncommitted transaction's private view or rollback/savepoint state.
- GC runs only after publication/under the store lock and must re-check the
  watermark under that lock before freeing or pruning pages/records.

### 3. Single-writer default and multi-writer opt-in

- Default `Database::open` / `create_new` behavior stays the current
  single-writer exclusive OS lease: existing lock, busy-timeout, read-only
  shared-lock and no-create semantics (`tests/concurrency.rs`,
  `tests/disk_read_only.rs`, `tests/disk_database.rs`, `tests/wal_crash.rs`)
  must keep passing unchanged.
- Multi-writer is an explicit opt-in surface chosen and documented by
  Writers. It must keep the single-writer lease available, expose
  `Database::active_writers()` and `PRAGMA active_writers` (0 when no write
  transaction is active), and keep read-only snapshots lock-compatible with
  the default lease.
- Conflict result: add `StorageErrorKind::Conflict`, mapped one-to-one to
  `v2::ErrorKind::RetryConflict` (typed, non-waiting, `tx_id` attached as the
  resident engine does). Keep `Busy` for lock/lease contention and
  `NotCommitted`/`OutcomeUnknown` for failure/outcome paths. A conflict is
  never a durable commit; rollback releases the transaction's staged state.
- Any new sidecar, lock or persistent writer-registry file must be listed in
  the report, added to `FileFamily`/reserved-suffix checks
  (`DiskSnapshot::validate_export_path`), rejected for symlinks/hardlinks
  like existing files, never created by read-only opens, and safe against
  stale entries after crashes.
- `DiskStore`/`Database::checkpoint` behavior with active writers must be
  defined and tested by Writers (a checkpoint never folds away a version or
  root a live writer/snapshot still needs).

### 4. PRAGMA names

Each worker adds only its own read-only PRAGMA row(s), with no argument:

- `PRAGMA oldest_pinned_commit_seq` → single row, single column, `NULL` when
  no snapshot is pinned, else the oldest pinned commit sequence (MVCC).
  Disk engine required; other engines return their own equivalent or `NULL`
  as documented in the report.
- `PRAGMA active_writers` → current active write transaction/connection
  count (Writers). Disk engine required; others may return 0.

Keep `pragma::schema` and `pragma::rows` exhaustive and error-compatible with
the existing tests; do not renumber or alter existing pragmas.

### 5. Recovery report command

- CLI: `rusql DATABASE --recovery-report` (Recovery owns parsing/help and
  mode exclusivity with `--verify-storage` and SQL/import/export modes).
- API: `Database::recovery_report_file(path)` (files only, like
  `verify_storage_file`) and `Database::recovery_report()` (open handle, live
  facts) returning a report type with `render()`, owned by Recovery.
- It is read-only: it never creates, truncates, repairs or rewrites any
  file and never takes owner locks, so it can describe a database left by a
  crashed process. It reports what recovery would replay or truncate (frames
  and commit sequences, torn tail, checkpoint frontier) and names unreadable
  files as errors/facts instead of panicking. Exact exit-code and output
  contract go in the Recovery report proposal for the contract doc.
- Recovery extends boundary coverage to every durable publication boundary,
  including those added by MVCC or Writers. Any new durable step added by
  MVCC/Writers must have a named observer/fault boundary; the owner records
  it in its report under "Publication boundaries". Recovery's report must
  contain a coverage matrix: boundary → test → assertion (torn, short write,
  dropped/reordered sync, crash during recovery), and recovered state must
  equal a clean run plus `verify_storage()` passing. If MVCC/Writers add a
  boundary after Recovery believes it is done, Recovery adds coverage before
  marking the ticket done; the coordinator checks the matrix in final
  integration.

### 6. Format compatibility and verification

- MVCC owns the logical format change (marker keys `[5]`/`[6]`, `m1`, `MVC1`
  version records inside existing row/index values). Page/node framing and
  the WAL frame layout stay unchanged unless an owner records a format
  proposal in its report. Files without the marker remain readable; the
  first versioned write establishes the marker; recovery/verification walks
  must not misread versioned values as corruption. Update
  `PRAGMA integrity_check`/`quick_check` decoding and note the upgrade
  notice for the contract/changelog.
- Writers' format changes (if any) require old-file compatibility and the
  storage verifier to name any new violated invariant (`writer.*` etc.).
- Recovery does not change accepted formats silently: any decoder
  strictness change must be listed with the before/after acceptance and
  compatibility impact.
- Every new verifier invariant is added to the `StorageReport` with a
  stable dotted name and a corruption test; Recovery updates the shared
  contract test file, MVCC/Writers put invariant tests in their own new test
  files.

## Integration gates and escalation

1. **Foundation checkpoint (MVCC).** When `Versioning`, the marker/format,
   pin/GC hooks and `PRAGMA oldest_pinned_commit_seq` are usable, MVCC
   records the exact signatures and compatibility decision in `mvcc.md`.
   Writers builds against them; Recovery may start with existing boundaries.
2. **Writer checkpoint (Writers).** Record the opt-in multi-writer API,
   lock/lease protocol, sidecar list, conflict error mapping, active-writer
   PRAGMA and the complete list of new publication boundaries in `writers.md`.
3. **Recovery checkpoint (Recovery).** Record the boundary coverage matrix
   over the combined tree, fault-plan features, report command contract and
   torn-write results in `recovery.md`.
4. **Coordinator integration.** The coordinator reviews the three reports,
   applies the proposed contract/DISK/CHANGELOG/VALIDATION text, checks that
   ownership was respected, runs or collects the combined verification
   (CI matrix after commit/push when available), corrects roadmap statuses and
   reports to the user. A ticket is only marked done when its report lists
   changed files, checks with outcomes and remaining risks; where a check
   could not run here, say so instead of implying it passed.

## Reporting template (use in your own worker file)

Keep it short and append-only; update at milestones and before ending a turn:

```md
## Status
Objective, state (in progress / umbrella complete), last update.

## Owned files changed
Exact paths, one line each, including new untracked files.

## Decisions and interfaces
Public/crate signatures, names, formats, lock order, compatibility rule.
Append new entries; never delete earlier ones.

## Cross-file edits and interface requests
- Request: what you need from another owner, why, blocking or not.
- Edit outside ownership: path, lines, why (minimal).

## Publication boundaries (MVCC/Writers)
Named observer/fault boundaries added or changed.

## Checks run
Exact commands/seeds/targets and outcomes; CI run links if any; what could not run.

## Open risks / unverified
Anything not tested, temporary shared-tree breakage, follow-ups.

## Proposals for coordinator
Ready-to-apply text for STORAGE-CONTRACT.md, DISK.md, STORAGE.md,
VALIDATION.md, CHANGELOG.md, README/site if applicable.

## Next executable action
The next concrete step.
```

## Coordinator observation at wave start (2026-12-24)

- The MVCC chat had already started when this wave file was written: new
  `src/v2/disk_versions.rs` (`MVC1` version chains, marker keys `[5]`/`[6]`),
  modified `src/storage/pager.rs` (`PagerWrite::generation`),
  `src/v2/disk_store.rs` (pin registry, `oldest_pinned_commit_seq`,
  `pinned_snapshots`, `oldest_pinned_age`, `DiskTxn::sequence`,
  `should_gc_versions`), `src/v2/disk.rs` (`Snapshot::versioned`,
  `oldest_pinned_commit_seq`, `snapshot_metrics`, versioned read paths and
  `Transaction::versioning`), plus `disk_point.rs`/`disk_insert.rs`.
  Treat those names as the foundation names; other workers build on them
  instead of duplicating them.
- The working tree was otherwise clean at wave start; Writers and Recovery
  had not yet written files when this file was created. Check `git status`
  and re-read shared files before editing; the set of modified files will
  grow while all three chats work.
- The coordinator will keep `docs/orchestration/STORAGE-WAVE.md` current if
  an interface decision is changed through a worker report.
