# Crash-recovery worker report (e0c38995)

Read [STORAGE-WAVE.md](STORAGE-WAVE.md) first; it is the shared contract for
this wave. This file is this chat's own durable handoff report — edit only
this file under `docs/orchestration/`. Canonical docs
(`STORAGE-CONTRACT.md`, `DISK.md`, `STORAGE.md`, `VALIDATION.md`,
`CHANGELOG.md`, README/site) are coordinator-owned; put exact proposed text
under "Proposals for coordinator" here.

## Assignment

Implement ticket e0c38995: extend fault injection beyond process exit —
partial-sector writes, torn WAL frames, dropped or reordered fsyncs and
crashes during recovery at every publication boundary; add a recovery report
command showing what was replayed or truncated; assert recovered state is
identical to a clean run.

## Owned scope

- `src/storage/fault.rs`: partial-sector/short/zero write simulation,
  dropped/reordered sync capabilities, deterministic plans and reports.
- `src/storage/wal.rs`: recovery, replay, append, checkpoint and verification
  paths. Do not rewrite writer-lock acquisition functions
  (`OpenMode::lock`/lock holder) that Writers may edit.
- `src/storage/verify.rs`, `src/v2/disk_verify.rs` and the verifier walk,
  plus new `writer.*` invariant hooks if Writers needs them (keep edits
  minimal and re-read first).
- `src/storage/pager.rs` observer/barrier plumbing only — never page format,
  version-record or `PagerWrite` semantics owned by MVCC.
- New `src/storage/recovery.rs` (declared in `src/storage.rs`) and
  `src/disk_cli.rs` for the read-only recovery report command.
- `tests/wal_crash.rs`, `tests/fuzz_storage.rs`, `tests/storage_contract.rs`
  and new `tests/recovery_report.rs` / `tests/torn_recovery.rs`.

Not yours: MVCC version semantics, SQL transaction/multi-writer behavior,
on-disk format changes (fault/report must not change the format; decoder
hardening that changes acceptance must state compatibility impact).

## Frozen requirements to honor

- **Recovery report command**: CLI `rusql DATABASE --recovery-report`
  (write the exact report/exit-code contract in your report before
  implementing CLI edge cases; define exclusivity with `--verify-storage` and
  SQL/import/export flags) plus API
  `Database::recovery_report_file(path)` (files only, no open) and
  `Database::recovery_report()` (open handle, live facts), returning a
  report type with `render()`. It is read-only: never creates, truncates,
  repairs or rewrites files and never takes owner locks; it must work on
  crashed leftovers and show what was/would be replayed or truncated (frames,
  commit sequences, torn tail, checkpoint frontier) without panicking.
- **Fault coverage**: partial-sector writes, torn WAL frames, dropped or
  reordered fsyncs, crashes during recovery itself, disk-full/short-write
  and recovery at every durable publication boundary. Recovered state must
  equal a clean run and pass `verify_storage()`.
- **Combined-tree coverage**: MVCC already adds versioned records and pins
  (`src/v2/disk_versions.rs`, `src/v2/disk_store.rs`); Writers will add
  multi-writer admission/commit steps and list new publication boundaries in
  `writers.md`. Read both worker reports and maintain a coverage matrix in
  this report: boundary → test → torn/short/dropped/reordered/crash-recovery
  assertion. Every new durable step must have a named observer/fault
  boundary; if one is missing, record an interface request rather than
  skipping it.
- Existing `WalBarrier`, `PagerBarrier`, `ReplaceBarrier` behavior stays
  compatible; adding variants requires updating exhaustive matches.
- Do not change on-disk format. Any decoder strictness change must list
  before/after acceptance and compatibility impact.
- New verifier invariants need stable dotted names and corruption tests;
  keep `tests/storage_contract.rs` green.
- Read `git status` and re-read shared files before editing; the other two
  chats are editing `src/v2/disk*.rs` and `src/storage/pager.rs` right now.

## Status

Implementation complete (2026-12-24), pending coordinator compile/test run.
Read `STORAGE-WAVE.md`, `recovery.md`, `mvcc.md` and `writers.md`; current
combined tree has MVCC's version/pin hooks (no new durable boundary) and
Writers' multi-writer path reusing existing page-sync/WAL/manifest boundaries
(its publication-boundary list is still pending). Fault-plan extensions,
read-only recovery report API/CLI, WAL torn-final-frame hardening and
clean-run comparison tests are written; no command could be run from this
environment.

## Owned files changed

- `src/storage/fault.rs` — added `FaultAction::Torn`, `DropSync`,
  `ReorderSync`; validation; torn write/zero-fill simulation; deferred sync
  tracking; save-io dropped directory sync.
- `src/storage/recovery.rs` — new public `RecoveryReport` / `ReplayedFrame`
  read-only report type with `render()`, `is_ok()`, `needs_recovery()`.
- `src/storage.rs` — declared `pub mod recovery;`.
- `src/storage/wal.rs` — final-frame torn-tail acceptance in recovery and
  `verify_wal_file`; `WalVerifyFacts` records `valid_end`/`torn_bytes`.
- `src/v2/disk_verify.rs` — added `Database::recovery_report_file(path)` and
  `Database::recovery_report()` (open-handle live facts), read-only, plus
  manifest action and replay/truncation facts; existing `verify_storage*`
  unchanged in semantics.
- `src/disk_cli.rs` — added read-only `--recovery-report` flag, help text,
  exclusivity with `--verify-storage` and SQL/import/export/atomic/checkpoint/
  command modes, exit-code contract.
- `tests/recovery_report.rs` — new tests for clean/pending/corrupt/missing
  reports, read-only directory byte stability, live poisoned facts, CLI
  exclusivity and exit codes.
- `tests/torn_recovery.rs` — new tests for torn WAL sectors at every prefix,
  dropped/reordered WAL and page syncs, torn checkpoint/rotation publication,
  torn page writes, SQL torn WAL recovery plus verifier, and subprocess crashes
  at every recovery publication boundary compared with a clean run.
- `tests/fuzz_storage.rs` — added a seeded zeroed torn-sector mutation to the
  WAL decoder target.
- `tests/storage_contract.rs` — added a corrupt-final-frame torn-tail note
  test (prefix recovery, no violation, verifier stays clean after writable
  open).
- `tests/wal_recovery.rs` — minimal cross-file expectation update for corrupt
  final-frame torn-tail acceptance (listed below).

## Decisions and interfaces

- **Recovery report contract (written before CLI edge cases).**
  - New public module `storage::recovery` with `RecoveryReport` and
    `ReplayedFrame`. `RecoveryReport` exposes read-only facts:
    `checkpoint_seq: Option<u64>`, `journal_base_seq: u64`,
    `journal_frames: u64`, `skipped_frames: u64`,
    `replayed: Vec<ReplayedFrame>` (frames above the checkpoint frontier in
    order, each with `offset`, `commit_seq`, `tx_id`, `lsn`),
    `truncate_offset: Option<u64>`, `truncated_journal_bytes: u64`,
    `truncated_page_bytes: u64`, `manifest_action: String` (`up to date` or
    `needs re-pin`), `root_generation: Option<u64>`, `root_page: Option<u64>`,
    `root_lsn: Option<u64>`, live-handle facts `live_generation`,
    `live_page`, `live_lsn`, `live_poisoned`, `live_free_pages`, and
    `violations: Vec<storage::verify::Violation>`. Methods: `is_ok()`,
    `needs_recovery()`, `render()`.
  - API: `Database::recovery_report_file(path)` performs a read-only file walk
    with no open, no owner lock, no creation, no truncation and no rewrite;
    `Database::recovery_report()` performs the same file walk for an open
    handle plus live root/poison/free-list facts. Both return
    `Result<RecoveryReport>` and never panic on truncated, corrupt or missing
    files.
  - CLI: `rusql DATABASE --recovery-report` prints `report.render()` to stdout
    and exits 0 when `report.is_ok()`, nonzero otherwise (violations include
    missing/unreadable/corrupt files like `--verify-storage`). Pending replay
    or planned truncation is not a violation, so a crashed database with a
    torn tail renders and exits 0. The flag is mutually exclusive with
    `--verify-storage`, SQL/file/dump/restore/CSV input, import, export,
    vacuum, `--atomic`, `--checkpoint` and `-cmd`; specifying a conflicting
    mode is a usage error on stderr and nonzero. It never opens the database
    read-write and therefore never recovers or modifies it.
  - `render()` is deterministic text:
    - Header `recovery report: clean` when no violation and no truncation or
      manifest repair is pending (routine WAL replay frames are still listed),
      `recovery report: pending recovery (replayed=<n>,
      journal_truncated=<n> bytes, page_truncated=<n> bytes)` when a writable
      open would truncate a torn tail or re-pin the manifest, or
      `recovery report: <n> violation(s)`. `needs_recovery()` remains true
      whenever replay frames or pending repairs exist.
    - `checkpoint: sequence <n>` or `checkpoint: none`.
    - `journal: base_seq=<n> frames=<n> replayed=<n> skipped=<n>`.
    - `replay: none` or `replay: seq=<s> tx=<t> lsn=<l> offset=<o>` per frame.
    - `truncate: none` or `truncate: journal <n> byte(s) at offset <o>` and
      `truncate: page file <n> byte(s)` when nonzero.
    - `manifest: up to date` or `manifest: needs re-pin`.
    - `root: generation=<g> page=<p> lsn=<l>` or `root: none`.
    - `live: generation=<g> page=<p> lsn=<l> poisoned=<bool> free_pages=<n>`
      only for the open-handle API.
    - `violation [<invariant>] <detail>` for each storage violation.
- **Fault plan contract.** Existing `FaultAction::Error`, `Short` and `Zero`
  stay unchanged. Add `Torn(keep)` (partial-sector write: write only the first
  `keep` bytes of the transfer, leave the remainder of the target range
  untouched, extend to the full transfer length when needed and report the
  full length; simulates a torn sector) and `DropSync`/`ReorderSync` for sync
  operations: `DropSync` reports success without calling the underlying sync,
  `ReorderSync` records/defers the sync until after the next write/sync while
  reporting success, and `FaultPlan::report` shows the deterministic trace.
- **WAL acceptance hardening.** A malformed *final* frame whose declared
  extent ends at EOF (or an incomplete trailing header/frame) is treated as a
  torn tail: truncated on writable open and skipped on read-only open, instead
  of failing the whole open as corruption. Malformed non-final frames still
  fail closed. Before: any complete corrupt frame failed open. After: only a
  trailing corrupt frame is truncated to the preceding committed prefix. No
  on-disk format bytes change; valid files behave identically. `verify_storage`
  and `recovery_report` report the same tail as a note, not a violation.
  `tests/wal_recovery.rs` assertions for final-frame corruption need the
  matching minimal cross-file update (listed below).
  - Compatibility note: the current `storage::wal` reader accepts a trailing
    corrupt final frame as torn tail (recovering its committed prefix); a
    malformed non-final frame still returns `Corruption`; the separate old-WAL
    migration reader in `src/v2/disk_migration.rs` keeps its stricter
    completed-corruption rejection, so `tests/disk_migration.rs` is unchanged.
- **Recovery report open-handle facts.** `Database::recovery_report()` re-walks
  the files read-only and adds the live root `(generation, page, lsn)` when
  available, `live_poisoned`, `live_free_pages`, and the existing
  `owner.poisoned` / `root.live` / `free.*` violations. It takes no new owner
  locks and never mutates files.
- **Fault plan trace.** `FaultPlan::report()` includes the new actions through
  the existing rule/event format; deterministic tests assert the selected
  action appears in the report. `ReorderSync` is deferred per `FaultIo` handle
  and flushed before the next write, `set_len` or file sync; `DropSync` on a
  save-io directory sync skips the call. `FaultPlan::inject` validates that
  `Torn` is only used on `Write`, `DropSync` on a sync operation and
  `ReorderSync` on a file sync operation.

## Cross-file edits and interface requests

- Minimal cross-file edit (blocking existing tests): `tests/wal_recovery.rs`
  - `complete_corrupt_frame_and_wrong_file_fail_closed`: uses two frames so a
    non-final frame mutation still expects `Corruption`; asserts a corrupt
    final frame is a torn tail that truncates to the first commit.
  - `duplicate_gap_trailing_and_corrupt_frames_fail_closed`: single-byte
    fail-closed mutation loop is scoped to the non-final frame
    (`64..starts[1]`); complete garbage appended is 64 bytes (minimum frame
    size) so it remains corruption instead of a short torn tail.
- `src/storage.rs`: only `pub mod recovery;` added to declare the new module
  (within Recovery scope per `STORAGE-WAVE.md`).
- No interface request to MVCC: versioned row/index writes use the existing page
  write/sync/root/WAL/journal publication boundaries and add no durable barrier
  of their own. `src/storage/pager.rs` was not edited by Recovery (MVCC's
  `PagerWrite::generation` addition remains untouched).
- Writers has added `src/v2/disk_writers.rs`/tests and documented in
  `writers.md` that multi-writer commit reuses the existing page-sync /
  root-journal-append-sync / manifest-install path with no new sidecar, lock,
  format or named observer boundary; its "Publication boundaries" section is
  still a placeholder. Existing `WalBarrier`, `PagerBarrier` and
  `ReplaceBarrier` variants are unchanged; no exhaustive match update was
  needed. `src/storage/wal.rs` also contains Writers' `StorageErrorKind::Conflict`
  variant, preserved alongside Recovery's replay/verify edits.

## Publication boundaries and coverage matrix

| Durable boundary | Tests | Assertions |
| --- | --- | --- |
| WAL append header/payload/commit marker writes | `torn_recovery::torn_wal_sector_at_every_prefix_recovers_clean_prefix`; `fault_plan_covers_short_zero_disk_full_and_reports_schedule`; `wal_crash::wal_retries_physical_short_writes_and_fences_write_or_sync_failures` | Every byte prefix `Torn` with crash after write; short/zero/StorageFull; torn final frame truncated; recovered commits/length/durable LSN equal clean run; append continues monotonically |
| WAL append sync | `torn_recovery::fault_plan_covers_short_zero_disk_full_and_reports_schedule`; `dropped_and_reordered_fsyncs_keep_committed_state_clean`; `wal_crash::process_kills_at_every_wal_and_checkpoint_barrier_preserve_commits` | StorageFull sync fences; `DropSync`/`ReorderSync` trace and recovered state equal clean; process kills before/after sync preserve old/new complete commit |
| Checkpoint file replace (write/sync/rename/dir sync) | `torn_recovery::torn_checkpoint_or_rotation_publication_preserves_one_complete_pair`; `dropped_and_reordered_fsyncs_keep_committed_state_clean`; `wal_crash::checkpoint_physical_file_and_directory_sync_failures_are_recoverable`; `wal_crash::process_kills_at_every_wal_and_checkpoint_barrier_preserve_commits` | Torn temp write before rename cleaned up; dropped file/dir syncs recover old/new pair; short/disk-full fences; process kills at all 8 `ReplaceBarrier` steps, `BeforeCheckpointPublish`, `AfterCheckpointPublish` |
| WAL rotation temp replace | `torn_recovery::torn_checkpoint_or_rotation_publication_preserves_one_complete_pair`; `wal_crash::checkpoint_physical...`; `wal_crash::process_kills...` | Torn rotation temp after checkpoint publish leaves checkpoint + old WAL usable; kills at all 8 `ReplaceBarrier` steps around `BeforeWalRotation`/`AfterWalRotation` |
| Page append/overwrite write | `torn_recovery::torn_page_write_before_publication_leaves_old_root_readable`; `wal_crash::pager_physical_short_write_and_sync_failures_keep_old_snapshots_readable`; `disk_reclaim::a_torn_private_reuse_cannot_break_checkpoint_recovery` | Partial-sector page at keeps 0/256/512/2048 before publication leaves old root readable and clean run equal; short/disk-full fences; torn private page reuse cannot break checkpoint recovery |
| Page data sync | `torn_recovery::dropped_and_reordered_page_syncs_keep_published_root_clean`; `wal_crash::process_kills_at_every_page_and_root_barrier_publish_one_complete_root`; `wal_crash::pager_physical...` | Dropped/reordered page sync trace and reopened root match clean map; kills around data sync/root publish yield complete old/new root |
| Page root manifest replace (publish/republish) | `wal_crash::process_kills_at_every_page_and_root_barrier_publish_one_complete_root`; `disk_store::manifest_swap_faults_preserve_wal_receipt_and_repin_on_reopen`; `disk_store::commit_wal_boundary_disk_full_faults_recover_and_retry` | Process kills at all 8 `ReplaceBarrier` root steps, `BeforeRootPublish`/`AfterRootPublish`; manifest faults preserve WAL receipt and reopen repins from WAL |
| Recovery WAL tail truncate + sync | `wal_crash::kills_at_every_wal_recovery_truncation_boundary_and_repeatedly_recover`; `torn_recovery::crashes_at_every_recovery_publication_boundary_match_clean_run`; `torn_recovery::repeated_crashes_during_recovery_converge_to_clean_run` | Child exits at `RecoveryBeforeTruncate`/`AfterTruncate`/`AfterTruncateSync`; repeated crashes; final recovered snapshot equals clean run and `verify_storage_file` is ok |
| Recovery page tail truncate + sync | `disk_store::crashes_at_every_disk_store_recovery_boundary_recover_and_retry`; `torn_recovery::crashes_at_every_recovery_publication_boundary_match_clean_run` | Child exits at pager recovery truncate boundaries; trailing page bytes removed; clean-run match |
| Recovery manifest republish | `disk_store::crashes_at_every_disk_store_recovery_boundary_recover_and_retry`; `torn_recovery::crashes_at_every_recovery_publication_boundary_match_clean_run` | Child exits at `BeforeRootPublish`/`AfterRootPublish` and all 8 `PagerBarrier::Root(ReplaceBarrier)` steps; clean-run match; verifier ok |
| WAL/checkpoint torn decoding and fuzz | `wal_recovery::*`; `storage_contract::journal_header_and_frame_invariants_are_named`; `storage_contract::a_torn_journal_tail_is_a_note_and_is_not_truncated`; `fuzz_storage::wal_decoder_fuzz_target` | Non-final corruption fails closed; final corrupt frame/torn tail truncates; verifier notes torn tail; seeded zeroed torn-sector mutation reopens stably |
| Read-only recovery report on crashed leftovers | `recovery_report::*`; `torn_recovery::crashes_at_every_recovery_publication_boundary_match_clean_run` | Report lists replay frames/sequences, torn tail offset/bytes, page truncation, checkpoint frontier and manifest action; files/locks unchanged; no panic on malformed/missing files; process-crash leftovers report ok |

## Checks run

Nothing could be executed in this worker environment (no shell/cargo/rustfmt).
Intended verification commands for the coordinator:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --test recovery_report --test torn_recovery --test wal_recovery \
  --test storage_contract --test wal_crash --test fuzz_storage --test disk_store
cargo test --all-targets
```

Manual review performed: re-read `src/storage/wal.rs`, `src/storage/fault.rs`,
`src/storage/pager.rs` (MVCC diff only), `src/v2/disk_verify.rs`,
`src/disk_cli.rs`, and checked new test/API signatures against existing public
types. Formatting and compilation remain unverified until the coordinator runs
the commands above.

## Open risks / unverified

- No compiler or test run was possible here; type/borrow errors and rustfmt
  differences may remain for the coordinator to fix.
- The WAL final-frame acceptance change is a deliberate decoder relaxation
  (documented above). Existing `tests/wal_recovery.rs` was minimally updated;
  the separate old-WAL migration decoder keeps its strict completed-corruption
  rule, so behavior differs only for a corrupt final frame in migration import
  versus normal open.
- `torn_recovery::crashes_at_every_recovery_publication_boundary_match_clean_run`
  relies on hidden `.next` temp files left by a killed manifest replacement
  being ignored (existing documented behavior); no cleanup change was made.
- Writers has not filled its `Publication boundaries` section yet; its
  decisions say the multi-writer rebase path reuses existing page-sync /
  root-journal-append-sync / manifest-install boundaries with no new sidecar
  or lock. Re-check when Writers completes; add coverage/interface request if
  any new durable step appears.

## Proposals for coordinator

### `docs/STORAGE-CONTRACT.md`

Replace the journal torn-tail paragraph with:

> The first frame has commit sequence `base sequence + 1`; each later frame is
> the previous sequence plus one. Recovery may find a torn final frame (fewer
> bytes than a header, an incomplete frame, or a trailing frame whose declared
> extent ends at EOF with an invalid header/trailer/checksum): that tail is
> truncated on a writable open and left untouched on a read-only open, and the
> verifier reports it as a note instead of a violation. Any malformed
> non-final frame fails the open.

Add a short `## Recovery report` section:

> `Database::recovery_report_file(path)` performs a read-only file walk (no
> open, no owner locks, no creation, truncation, repair or rewrite) and returns
> a `RecoveryReport` naming: checkpoint frontier; journal base sequence,
> complete frame count, skipped and to-be-replayed frames with commit
> sequences/tx ids/LSNs/offsets; torn tail offset and bytes; trailing page-file
> bytes; manifest action; and authoritative root. `Database::recovery_report()`
> adds live-handle facts (live root, poison state, free-list count) and live
> invariant violations. `rusql DATABASE --recovery-report` prints
> `report.render()` to stdout and exits 0 when the report has no violations
> (pending replay/truncation is not a violation), nonzero otherwise; it is
> mutually exclusive with `--verify-storage` and SQL/import/export/vacuum/
> `--atomic`/`--checkpoint`/`-cmd` modes.

No new invariant names are introduced; a torn final frame is a note.

### `docs/DISK.md`

Add to the commit/checkpoint/recovery section:

> A trailing WAL frame whose declared extent ends at EOF with an invalid
> header, commit marker or checksum is treated as a torn tail: writable open
> truncates it and read-only open skips it, while malformed non-final frames
> still fail closed. Read-only inspection is available through
> `Database::recovery_report()`, `Database::recovery_report_file(path)` and
> `rusql DATABASE --recovery-report`, which report what recovery would replay
> or truncate (frames, commit sequences, torn tail, checkpoint frontier, page
> tail and manifest re-pin) without creating, locking, repairing or rewriting
> any file. Deterministic fault injection adds partial-sector/torn writes,
> short/zero/disk-full writes, dropped and reordered fsyncs, and crashes during
> recovery at every durable publication boundary; recovered state is compared
> with a clean run and passes the storage verifier.

### `docs/STORAGE.md`

Add to the disk WAL/page recovery section:

> Fault plans can simulate partial-sector writes, torn WAL trailing frames,
> dropped or reordered fsyncs and recovery-time process exits at every
> publication boundary; tests compare recovered state with a clean run and with
> `verify_storage`. `Database::recovery_report_file`, `Database::recovery_report`
> and `--recovery-report` provide a read-only account of replay frames, commit
> sequences, torn tails, page truncation and checkpoint frontier without
> taking owner locks.

### `CHANGELOG.md`

Add an Unreleased bullet:

> - Harden crash recovery for torn and reordered writes: extend deterministic
>   fault injection with partial-sector writes, torn WAL frames, dropped and
>   reordered fsyncs, short/zero/disk-full writes and process exits during
>   recovery at every publication boundary, and add the read-only recovery
>   report (`Database::recovery_report()`, `Database::recovery_report_file(path)`
>   and `rusql DATABASE --recovery-report`) showing replayed frames, commit
>   sequences, torn tails and planned truncations. Trailing corrupt WAL frames
>   are accepted as torn tails and truncated to the committed prefix; tests
>   assert recovered state equals a clean run and passes the storage verifier.
>   No on-disk format changed.

### `README.md`

Update the verification example/CLI bullet to mention
`rusql app.db --recovery-report` as the read-only replay/truncation report.

### `docs/VALIDATION.md`

Proposed entry (coordinator should record actual run results):

> Crash-recovery hardening (2026-12-24): added `tests/recovery_report.rs` and
> `tests/torn_recovery.rs` plus seeded zeroed-sector WAL fuzz mutation covering
> partial-sector/torn WAL writes, dropped/reordered fsyncs, recovery crashes at
> all WAL/pager truncation and manifest-replace boundaries, clean-run
> comparison and `verify_storage()`; read-only recovery report API/CLI tests
> check file/lock stability and malformed-input safety.

### `docs/FUZZING.md`

Update the `wal_decoder_fuzz_target` row to include the seeded zeroed torn-sector
mutation.

## Coordinator review — after the first continue round (2026-12-24)

No changes from this chat were visible in the shared tree at the checkpoint
(no `src/storage/recovery.rs`, no `fault.rs`/`wal.rs`/CLI edits, no report
updates). Record your start and first milestone here before or alongside code.
You can begin on `src/storage/fault.rs`, `src/storage/recovery.rs`, the
`--recovery-report` CLI/API and your own tests without waiting for the other
two tickets. MVCC is mid-flight in `src/storage/pager.rs` (only
`PagerWrite::generation`) and `src/v2/disk*.rs`; keep pager edits to
observer/barrier plumbing, do not touch version semantics, and re-read shared
files before editing. Confirm whether the versioned row/index writes add any
new durable publication boundary beyond existing page/sync/root/WAL/journal
barriers, and add coverage for the boundaries Writers lists in `writers.md`
when it appears.

## Coordinator integration (2026-12-24)

Applied the proposed canonical text to `docs/STORAGE-CONTRACT.md` (torn final
frame wording, `## Recovery report`, no new invariant names), `docs/DISK.md`
(torn-tail acceptance, read-only recovery report and fault-injection paragraph,
`tests/recovery_report.rs`/`tests/torn_recovery.rs` in the test list),
`docs/STORAGE.md` (WAL/page recovery section), `CHANGELOG.md` (Unreleased
bullet), `README.md` (verification/CLI mentions), `docs/FUZZING.md` (zeroed
torn-sector mutation in `wal_decoder_fuzz_target`) and `docs/VALIDATION.md`
(pending combined-run entry). Combined compile/test/fmt verification has not
been run on this device; it remains pending as listed in VALIDATION.md. Writers
lists no new publication boundary; verify its final report in the combined
checkpoint.

## Next executable action

Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`
and the focused test targets listed under Checks run; fix any compile,
formatting or assertion issue, then update this report with outcomes.
