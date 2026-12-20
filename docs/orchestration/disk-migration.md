# Streaming disk migration acceptance

Workers disk_storage and disk_migration_finish; 2026-12-11/12. Owned `src/v2/disk_migration.rs`,
`tests/disk_migration.rs`. Root registered child `disk::migration` and added
`ensure_complete` before normal open. Original storage ownership was explicitly
reauthorized in disk-migration-next.md for `DiskStore::commit_migration` and
`DurableLog::initialize_checkpoint`.

Public API:

- `migration::migrate(source,destination,Options)->Result<disk::Database>`.
- `migration::export(&disk::Snapshot,destination)->Result<()>`: exact portable
  `RUSQLX1` stream with checksummed header, `R2B2` payload and completion trailer.
- `migration::export_legacy(&Snapshot,destination)->Result<()>`: plain `RUSQL`
  text stream. It rejects metadata and documents that legacy import assigns new
  identities. Exact portable export retains identity/frontier/metadata.
- `migration::ensure_complete(&Path)` rejects `.migration-incomplete`.

Migration holds the source's exclusive `.lock`, opens source data read-only,
requires a completely fresh destination, syncs its incomplete marker before
creating pages, streams into one private page root, rebuilds persisted indexes
and validates constraints, syncs pages, writes a compact root checkpoint and
rotated WAL header at the source sequence, and then removes/directory-syncs the
incomplete marker. Errors retain the marker, so normal open refuses a partial
destination. Retry uses a new destination. Source contents are never rewritten.

Legacy plain/enveloped text is read one bounded record at a time; envelope page
directory is reread via a second file cursor rather than retained in a Vec.
Both IEEE page/completion checksums are verified. A pending valid legacy journal
is selected by generation without replaying it into the source file. Old v2
`RUSQLW2` frame/checkpoint headers, CRC32C and commit trailers are checked while
streaming `R2B1`/`R2B2` logical records. Only schema/metadata and one bounded row
are resident. There is no full old State/catalog reconstruction. Duplicate row
operations and global RowId ownership use temporary disk KV markers rather
than an unbounded HashSet. Rows and index builds keep stable IDs. Schema-only
Catalog decoding explicitly rejects ROW records before parser allocation.

An old v2 positive acknowledged sequence is adopted directly with one descriptor
checkpoint, avoiding a sequence-sized loop. Imported nodes use generation 1,
which remains below the adopted source frontier. Empty old v2/portable sources
retain sequence zero and no committed root. Legacy text has no transaction
sequence and starts at one. Identity frontiers preserve previously dropped or
deleted IDs; later writes allocate beyond the imported frontiers.

Focused final verification passes 37 tests (14 migration + 12 disk-store +
11 WAL recovery), with 3 migration tests ignored by default (the large acceptance
and two subprocess helpers). Exact commands:

- `cargo test --release --offline --locked --test disk_migration --test disk_store --test wal_recovery --quiet`.
- `cargo +1.89.0 test --offline --locked --test disk_migration --test disk_store --test wal_recovery --quiet`.
- `cargo clippy --offline --locked --test disk_migration -- -D warnings`.
- Owned-file `rustfmt --edition 2021 --check --config skip_children=true` and
  `git diff --check`.

Coverage includes legacy integrity envelopes; old v2 checkpoints plus later WAL;
schema/defaults/indexes/CHECK/FK; sequence/table/row IDs; exact -0.0/BLOB and an
immutable R2B1 NaN payload fixture with nontrivial IDs; metadata; portable
roundtrips; empty sequence zero; schema rename/add/drop and deleted IDs; fresh
destination, busy source, cancellation, checksums and incomplete open rejection.
Completed corrupt WAL records reject; valid torn header/payload/trailer tails
retain only the preceding commit without source truncation. Checkpoint
identity/length/payload/footer and legacy envelope header/page/payload/footer
corruption reject without changing any source bytes. An actual killed child
after more than 1 MiB of private page writes leaves the synced incomplete marker,
refuses normal open and reuse of that destination, preserves the full source,
and allows a fresh destination retry. Authenticated malformed logical cases
reject duplicate operations, missing tables, invalid identities/frontiers and
schema changes without definitions.

Two final-review defects were reproduced RED then fixed GREEN. First, a portable
sequence-zero snapshot with nonzero schema_version and otherwise empty state was
accepted and discarded. The zero-sequence guard now includes schema_version.
The regression uses a correctly checksummed R2B1 empty-schema payload at sequence
zero and checks source bytes remain identical. Second, the legacy importer
charged COL/CONS/IDX toward the aggregate schema bound but omitted TABLE and
ENDTABLE. Repeated invalid zero-column tables could therefore build an unbounded
schema string before rejection. Every non-ROW record and the schema header now
charge the bound before append; a 128-byte-budget regression confirms early
bounded rejection and exact source preservation.

Migration index building delegates to the disk facade's common streaming index
builder with controlled bindings. The former `put_row` loop unnecessarily
rewrote all full payloads even when there were no indexes. The shared builder
writes index entries only and checks cancellation/work per row. Legacy-format
fixtures now explicitly construct `rusql::db::Database` and
`v2::MemoryDatabase`, following primary API alias promotion.

The 12-row memory control imports, verifies complete BLOB values, exports and
reimports under `prlimit --as=134217728:134217728`; an initial debug run reported
`VmHWM: 8976 kB`.

The corrected large acceptance completed successfully on 2026-12-12. It imported
8,192 old-v2 rows containing 65,536-byte BLOBs (536,870,912 live payload bytes),
verified every byte and the ID count/sum, exported an exact portable snapshot,
reimported it to a fresh destination and checked COUNT(*). Both soft and hard
RLIMIT_AS were 134,217,728 bytes. The pinned child exited 0 in 2,420.6 seconds;
peak sampled VmHWM was 6,688 KiB. The source stayed byte-identical at SHA-256
`a5a219ecb4886c18e976d3dd999f2f53c3262620330a47c8a4a7dc9d2230249d`. Exact
status/result, source-before/after hashes, files and process limits are under
`.freebuff/orchestration/disk-migration/monitor-resume/`.

This acceptance uses pinned executable SHA-256
`b1bb0041c0ca011514e8f1e15a27fc6d8d626c913daadf54c923521103a42caf`, whose
source manifest is preserved alongside it. Final-tree migration differs at the
legacy schema-record bound and entry-cancellation/provenance controls; the large
chain exercises valid old-v2 and portable inputs without cancellation. Those
paths and later changes are distinguished in
[the source delta review](disk-release-delta-review.md); this result is not
represented as an exhaustive rerun of every final facade change.

Corrected release migration source SHA256:
`48a30e0a4c8e4c44142a1e63d87f8c1e22af2cb5014df1c312adbac9a722a42b`.
Executable SHA256:
`b1bb0041c0ca011514e8f1e15a27fc6d8d626c913daadf54c923521103a42caf`.
The source manifest and executable are retained under
`.freebuff/orchestration/disk-migration/current-large*`. Later fixture type-name
edits follow the primary API alias promotion. The only subsequent migration
source change charges all legacy-text schema records; it does not affect the
binary old-v2/portable paths exercised by the large chain. Current source SHA256
is `b68fa6d64d3b4c0582959dc6bd96836b60110c4a2eadd369d40158c75875e9d0`.

A predecessor fixture left QueryLimits at its default 64-MiB intermediate-byte
bound, which could not verify its 512-MiB query, and ran the full-row-rewriting
index builder. It was explicitly terminated after 1124.73 seconds after this
fixture issue was established. Its test failed on the killed child before first
import completion. It is not accepted large-run evidence; last observed VmHWM
was 7132 kB. Its executable SHA256 is
`f753139b91035f1cb21256ac15bdc9eb6a6848840faeba4d8a278db144e6079f` and its
binary is retained under `.freebuff/orchestration/disk-migration/` for audit.


## Atomic publication hardening — 2026-12-20

Migration and backup publication were audited for fresh-destination atomicity,
crash safety and cleanup. Source and destination leaf paths are normalized
under canonical parents; destinations whose main or sidecar paths overlap the
source or any possible source sidecar are rejected before creating files.
The `.migration-incomplete` marker's handle is closed before destination
creation so marker removal works on Windows; marker creation/write failures
clean up the marker, while after destination creation the documented synced
marker remains for diagnosis and fresh-destination retry. Marker removal and
parent-directory sync are the publication decision; a post-removal directory
sync error reports `OutcomeUnknown`.

`migration::export` and `migration::export_legacy` now publish via a uniquely
created sibling temporary file that is streamed, synced and hard-linked
without replacing an existing destination, then directory-synced; ordinary
errors and cancellation remove the temporary file and preserve the destination.
CLI `--export-csv`/`--dump` file outputs use the same helper. `save_as` was
audited against the existing whole-file journal protocol and now has a
dedicated failure regression preserving both the current database and an
existing destination with a corrupt journal.

Interrupted create-only publication can leave a hidden
`.<name>.<pid>.<counter>.new` hard-link sibling beside a complete destination.
Migration source validation removes matching stale publication siblings before
the Unix hard-link alias check, and the source `.lock` is explicitly unlocked
when migration returns so an inherited descriptor in a concurrently spawned
process cannot keep the source busy.

Deterministic private hooks exercise child-process process exits at every export
create barrier (write, sync, link, directory sync) and every migration marker
step (creation, write, sync, directory sync, destination creation, import,
commit, marker removal), plus observer-error cleanup, cancellation cleanup and
symlink/sidecar overlap rejection. These unit tests run on Linux, macOS and
Windows; existing legacy/old-v2/RUSQLX1/SQLite migration fixtures continue to
verify source readability and exact identity/metadata preservation.

## Independent large-run monitor — 2026-12-12

The initially assigned corrected child PID 33233 and its parent session 85744
were unavailable when independently inspected. `write_stdin` returned Unknown
process id. Its test-owned destination still had a migration-incomplete marker
and no portable export or reimported destination; therefore that interrupted run
is not accepted. No engine failure cause or successful exit is inferred.

A detached supervisor now reruns the retained corrected release binary against
a fresh test-owned destination. The 537,215,277-byte old WAL was reflink-copied
without changing its bytes; it contains 8192 rows with 65,536-byte BLOBs, or
536,870,912 live payload bytes. Its allocated source size is 537,223,168 bytes on
ext4 `/dev/nvme0n1p3`, outside tmpfs. Source SHA256 is
`a5a219ecb4886c18e976d3dd999f2f53c3262620330a47c8a4a7dc9d2230249d`.
The child verifies complete BLOB contents and row ID sum 33,550,336, then exports,
reimports and counts the resulting rows. Both soft and hard Max address space
were independently read as 134,217,728 bytes from `/proc/63091/limits`.

Durable evidence is in
`.freebuff/orchestration/disk-migration/monitor-resume/`: run.py,
manifest.json, status.json, process-limits.txt, independent-observation.json,
child.stdout and child.stderr. The supervisor writes result.json with exact exit
status, source-before/after hashes, sampled peak VmHWM and stage/file sizes at
completion. The binary SHA256 remains `b1bb0041c0ca011514e8f1e15a27fc6d8d626c913daadf54c923521103a42caf`.
The recorded partial source manifest is retained exactly; newer legacy-schema
budget and entry-cancellation guards are not in this binary. Current runtime
paths in this acceptance use valid old-v2 and portable data with no cancellation.
The independent rerun completed successfully. `result.json` records exit 0,
`passed: true`, 2,420.6 seconds, sampled peak VmHWM 6,688 KiB, identical
source-before/after SHA-256, and the complete export/reimport/count file set.
The pinned-binary caveat remains: valid old-v2/portable paths were exercised,
while later cancellation and legacy-schema budget controls are covered by the
current focused suites.
