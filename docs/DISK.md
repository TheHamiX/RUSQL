# Disk-authoritative SQL

The on-disk file family, journal and page formats, lock order and snapshot
rules are fixed in [STORAGE-CONTRACT.md](STORAGE-CONTRACT.md); the storage
verifier (`Database::verify_storage()`, `rusql DATABASE --verify-storage`) checks
every invariant named there without repairing anything.

Use `rusql::Database` (also `DiskDatabase` / `v2::Database`) and the default `rusql` CLI
for persistent databases larger than process memory. Rows, row identities,
secondary index entries, transaction changes and blocking query results stay in
page or scratch files. RAM holds schema/metadata, the configured page cache,
bounded sort runs/merge readers and individual decoded records. Persistent base
tables stay on disk when a statement writes to a temporary table. Temporary
destinations live in the connection's catalog. `INSERT … SELECT` and
`CREATE TEMP TABLE … AS SELECT` materialize the selected output for that
destination. `UPDATE … FROM` can replay its source from disk. Keep temporary
results within process memory.

```sh
cargo run --release -- app.disk --atomic -f examples/embedded.sql
cargo run --release -- app.disk -e "SELECT * FROM projects"
# These aliases select the same disk engine:
cargo run --release --bin rusql-v2 -- app.disk -e "SELECT COUNT(*) FROM projects"
```

The enhanced dialect includes joins, aggregates, GROUP BY/HAVING, DISTINCT,
ORDER BY, compounds (UNION, UNION ALL, INTERSECT, EXCEPT), recursive and
nonrecursive CTEs, ranking and distribution functions, LAG/LEAD, frame values
and aggregate windows with ROWS/RANGE/GROUPS, EXCLUDE and FILTER. Other
features include date/time, scalar, aggregate and table-valued JSON and JSONB
functions, nonlateral derived
sources, correlated subqueries, constrained DML, savepoints and supported ALTER
operations. SQL binding and
scalar semantics are shared with the reference engine. Temporary disk
relations preserve stable ordering and expression/error phases; a cursor can
spool to disk before delivering its first row. Streaming refers to bounded RAM
and incremental output. A blocking operator may process all input first.

The JSON table functions walk one validated document with a stack of open
containers. Each correlated invocation can read values from earlier sources,
so the planner keeps those joins in declaration order. Simple projections and
global aggregates over one JSON source can consume the cursor directly.
The document, decoded values, paths and each output row must fit in memory.
A join that repeats a large source column can still require substantial scratch
space. Query byte, row, work and join-pair limits apply.

```rust
use rusql::{Database, Value};

let mut db = Database::open("app.disk")?;
db.execute_atomic("CREATE TABLE t(id INT PRIMARY KEY, value TEXT)")?;
let insert = db.prepare("INSERT INTO t VALUES (?, ?)")?;
db.execute_prepared(&insert, &[Value::Integer(1), Value::Text("Ada".into())])?;
for row in db.query("SELECT value FROM t ORDER BY id")? {
    println!("{:?}", row?);
}
# Ok::<(), rusql::v2::Error>(())
```

`query`, `query_params`, `query_named`, `query_prepared` and
`query_prepared_named` return fallible owned row iterators. Snapshot
`query_cursor` adapts disk-spooled rows to bounded batches and retains the
snapshot schema version; shared cancellation also applies during consumption.
`execute_named` and `execute_prepared_named` bind exact prefixed names.
`scan_table` streams stable identities and values; `execute_sql`, `execute_prepared`,
`execute_atomic` and `row_ids` are explicit collecting conveniences; their
returned output consumes caller RAM and SELECT collection obeys output quotas.
`bulk_insert` accepts a fallible iterator. Persistent tables consume it in
bounded batches. Temporary tables retain their own rows on the connection.
An unqualified target follows temporary-table shadowing. Use `main.name` to
select a persistent table explicitly. Both `bulk_insert` and `import_csv`
generate missing or NULL AUTOINCREMENT values and advance the counter for
higher explicit IDs. Generated values follow both the saved insertion
counter and the highest live key, including a key moved by UPDATE. A
reverse index seek obtains the maximum when the insert plan starts. Later
staged inserts share it. Statement and savepoint rollback restore the
counter. An AFTER trigger that inserts into the same table advances the
outer statement's sequence.
A failed implicit write releases its writer lease. Reopen the store after a
pager I/O failure before attempting another write.
`connect` shares the coordinator; `snapshot` pins an immutable disk root.
One SQL writer is admitted at a time while earlier snapshots remain readable.
The lower-level `DiskStore` permits competing private transactions. They pin
their original base pages, and only a transaction on the current root can
commit. For a full rollback, the pager tracks up to 8,192 private page IDs
per transaction for reuse within the same open store. Unpublished snapshots
suppress this reuse. The pager clears the list before synchronizing pages
for publication, so an unknown commit outcome cannot make those pages
available for reuse. Rollback never truncates the file or erases data.
Statement and atomic rollback restore private roots and schema frontiers.
Metadata is bounded and transactional; snapshot metadata borrows its bounded
schema snapshot. Column/table identities and live row IDs survive reopen.
Rows and index entries are versioned by commit sequence (`MVC1` records). A
reader keeps a fixed snapshot sequence and sees the newest version at or below
it; updates and deletes append versions/tombstones, and old versions are
discarded once no live snapshot, cursor, read-only reader or writer base pins
them. `Database::oldest_pinned_commit_seq()`,
`Snapshot::oldest_pinned_commit_seq()`, `PRAGMA oldest_pinned_commit_seq` and
`Database::snapshot_metrics()` report the oldest pinned sequence. Files from
earlier releases remain readable and are upgraded on their first versioned
write; earlier binaries cannot read files after that upgrade, so keep a backup
or export before writing with this version.

Independent write connections created by `Database::connect` share one
coordinator. The default mode keeps the single-writer lease (`Busy` for another
concurrent writer); `Options.multi_writer`, `Database::open_multi_writer` and
`Database::create_new_multi_writer` admit concurrent staging transactions on
private roots, while `Database::begin_single_writer()` still takes the
exclusive lease. Commits serialize on the publication lock with
first-committer-wins conflict detection: disjoint row, table, schema and
metadata changes merge onto the current root and are tagged with the final
commit sequence; overlapping logical changes return a typed
`ErrorKind::RetryConflict` without waiting and publish nothing, leaving the
transaction active for rollback. `Database::active_writers()` and
`PRAGMA active_writers` report active write transactions. An explicit
checkpoint rejects the calling connection's active transaction and returns
`Busy` while another writer is active; a commit's internal checkpoint runs
under the publication lock on the committed root.

## File compatibility and migration

**Make a backup before the first write.** Close other connections and use
`--export` with the earlier binary to keep an exact snapshot. Keep the
original files together until the upgraded copy has been checked. For a
reversible trial, use fresh destination names. In this example, `rusql-old`
and `rusql-new` refer to the binaries before and after the upgrade.

```sh
rusql-old original.db --export before-upgrade.snapshot
rusql-new trial.db --import before-upgrade.snapshot
rusql-new trial.db -e 'PRAGMA integrity_check'
```

The disk reader accepts legacy PGV2 leaf and branch kinds 1 and 2 alongside
packed kinds 4 and 5. The new writer stores short values up to 384 bytes
inline and uses overflow pages for larger ones. The R2R1 row encoding uses
variable-length integer fields and preserves floating-point bits. Legacy
rows remain readable. Existing files can contain both formats after a write.
Versioned row and index records (`MVC1`, marker keys `[5]`/`[6]`) follow the
same upgrade rule: files without the marker remain readable and are converted
on their first versioned write. New commits may also carry row-level record
deltas in `DPR2` journal frames and partial page-region writes; earlier binaries
cannot read DPR2 frames or versioned files or packed pages. The reader still
accepts legacy `DPR1` journal frames and existing files. To roll back, use the
original backup or move compatible schema and data via a SQL dump and restore.
Test restore separately if the schema uses newer SQL features. SQL dumps do not
preserve every internal identity or item of metadata.

Layout 4 evaluates JSON expressions using the new JSONB representation.
Layout 3 with no JSON-dependent keys, predicates or checks can reuse its
indexes immediately. Other older ordered layouts fall back to scans until
the next persistent table write rebuilds keys in the same transaction.
For old JSON-dependent schemas a full check requests an upgrade first.
Failed upgrades and transaction rollback retain the original committed root.
Unknown layout markers block writes. Ordinary BLOB values stay unchanged.

## Reads, writes and checks

Each connection has a 32-entry syntax cache. `prepare_cached` shares parsed
statements while execution binds the current schema and parameters. Set
`set_statement_cache_capacity(0)` to disable it or call `clear_statement_cache`
to evict entries. Committed snapshots share one schema per generation.
Cached schemas do not keep a snapshot or a page lease alive.

The pager caches decoded nodes and batches changes to touched pages. The
write buffer targets 1 MiB plus an individual large record. Single-row inserts
of literals or bound values can share a private batch inside transactions,
atomic scripts and SQL restores. The writer checks unique keys, partial and
expression indexes, CHECK constraints and AUTOINCREMENT before acknowledging
each row. A snapshot, read, savepoint, other DML or commit first makes staged
rows visible to the writer. Rolling back a script or savepoint discards both
staged entries and later pages. Peer connections keep reading the committed
root. A failed physical flush requires rollback.

With immediate foreign keys and no triggers, attached databases or temporary
objects, the first plain insert after opening a file checks existing child
rows against parent keys and skips unrelated tables. A successful commit
with enforcement enabled lets connections sharing the same database reuse
that check for the exact commit sequence. Eligible single-row inserts then
check only the new row's references against the index and staged entries.
This also applies to autocommits and repeated agent previews. Lossy keys
still require full-value comparison.

Rolling back to a savepoint, deferring checks or writing with enforcement
disabled invalidates the transaction's check. Deferred changes get a full
check at the transaction or script boundary. Discarding a preview leaves the
committed state unchanged. Reopening the file or committing with enforcement
disabled clears the shared check. Triggers, conflict clauses and RETURNING
use the general statement path.

Small internal relations stay in RAM up to the lesser of 128 KiB and the
sort run budget, then switch to checksummed scratch files.

Schema changes retain index entries when the table ID, ordinal and index
specification stay the same. Inserting or dropping a named index can shift
other slots, including implicit composite keys. The writer rebuilds those
slots and their long-key markers together. Adding and removing columns
rewrite rows in bounded batches. Dropping a table reads the keys without
loading overflow values. On isolated tables, creating an empty table or an
index on an empty table does not scan rows in other tables. Cross-table
constraints, triggers and format upgrades can still require full checks.

`PRAGMA foreign_key_check` reports unmatched references independently of
`foreign_keys`. It checks a pinned snapshot, including the writer's private
rows. The check honors work, cancellation and output limits and spills larger
reports to temporary storage. An optional table argument restricts the scan
to a single child. The `fkid` column matches `PRAGMA foreign_key_list`, which
numbers constraints in reverse declaration order. An omitted target column
list is shown as NULL and resolves to the full primary key during checks.

Queries with a SQL LIMIT or an agent row cap can seek in either direction
on a column-level INTEGER PRIMARY KEY. This applies to simple column
projections ordered by that key, with optional integer equality, range or
BETWEEN bounds. A key-only page skips table row fetches. The executor
rechecks the complete predicate and skips OFFSET matches before counting
returned rows. Use [keyset pagination](AGENTS.md#read-the-next-page) to
avoid walking all earlier pages.

Disk windows sort normalized partition and ordering keys in bounded runs.
An original ordinal restores input order after evaluation. Frame rows and
peer offsets use checksummed scratch files once the small buffers fill.
At most eight result column readers stay open for an evaluation batch.
Window result bytes still count toward the execution limit, and an individual
row including its projected window values must fit the configured row bound.
The memory engines keep their resident row representation.

`PRAGMA quick_check` scans live page entries, verifies their ordering and
checks row decoding, schema and identities. `PRAGMA integrity_check` also
recomputes index keys and partial predicates, verifies digest flags and
entry counts, and checks local constraints including uniqueness. Both run
against the requesting snapshot and report failures as errors. These checks
exclude free pages, unreachable generations and cross-table foreign keys.

## Shared read-only access

`Database::open_read_only(path)` returns an immutable `v2::Snapshot`.
`Database::open_read_only_with_options(path, options)` also accepts query and
execution budgets. Read snapshots can coexist across connections and processes,
and can stay open while one writable connection commits and checkpoints. Each
snapshot pins one committed root; a writer keeps later roots separate and skips
in-place page reuse while any read snapshot holds the shared `.pages.lock`.
Pages that would have been reused stay on disk until `vacuum`. Within one
process, `db.snapshot()?` remains the cheap way to serve readers from a writer.

A reader holds the shared `.pages.lock` for its snapshot lifetime and takes the
shared `.gate.lock` only while scanning the checkpoint and journal at open, so
it never sees a partial WAL frame or a half-rotated pair. The writer keeps the
exclusive `.lock`: one writable owner connection per database across processes,
whose `connect` connections and optional multi-writer mode share it. A database
without `.gate.lock` (written by an older binary) keeps the legacy mode: a
read-only open takes shared `.lock` and `.pages.lock` and therefore excludes
writers. A read-only open that races a writable open creating the gate retries
in the coexisting mode after the gate appears. Read-only opens never create
`.gate.lock` or any other file.

A shared open reads the checkpoint and complete journal frames, skips a torn
trailing frame or partial page and leaves the files as found. It never creates
a database, truncates recovery tails or refreshes the redundant manifest.
The next writable open handles those repairs. Disk queries can still use
scratch storage, so configure `RUSQL_TEMP_DIR` outside a read-only directory.
`Database::open_existing` and `open_existing_with_options` require the existing
journal, pages and lock files and allow writes and normal recovery.

## Files and durable publication

The path is a small root journal. `.pages` contains immutable COW pages;
`.checkpoint` contains a compact descriptor and `.pages.root` is a redundant
manifest. Keep journal, checkpoint and page file together. Copying one live
file independently is not a backup. Use `export` for a consistent exact snapshot.
Shadow pages write only changed page regions: new pages extend the file to a
full slot and write the header plus used payload, while reused pages write only
differing header and payload spans; the checksum still covers the whole page.
Commits record row-level record deltas in a `DPR2` journal frame when they fit
the 64 KiB frame budget and fall back to the 44-byte `DPR1` root record for
large transactions. Pages are synced before the root descriptor WAL is
appended/synced. That WAL sync decides commit. Ordinary commits defer the
redundant root manifest; checkpoints, clean close and writable opens refresh it.
Manifest failure during publication preserves the successful receipt and fences
writes until reopen; uncertain WAL writes return OutcomeUnknown. Recovery
streams journal records and retains the last valid root descriptor.
Checkpoint rotates descriptors without serializing all rows. Old roots retain
the page-file lease; pages reachable from a live snapshot are never overwritten.
Commits reuse pages orphaned by the transaction in place only after the root
descriptor is durable and when no snapshot reader is alive. While any reader is
open, pages freed by a commit stay on disk and are not reused; every live
snapshot clone, range cursor and pinned snapshot keeps that retention active.
Reuse overwrites only pages unreachable from every committed root and live
snapshot. Rewriting a leaf drops its deleted-key tombstones whenever at least
one live entry remains; a fully deleted leaf keeps its tombstones until another
live entry reuses it or `vacuum` drops all deletions. The free list lives in
memory, so a reopened file keeps its garbage pages until `vacuum` copies only
live rows, schema, indexes and metadata with preserved identities and REAL bits.
Root page ids may therefore decrease after reuse; the journal still enforces one
file identity, increasing generations and nondecreasing LSN, and a checkpoint
root must name a valid checksummed page. Row-only commits skip rewriting an
unchanged catalog checkpoint record. Disk indexes use ordered composite keys:
leading equality prefixes and single-column range bounds scan index ranges,
and a cost-based planner chooses between those probes and a full scan for
SELECT, UPDATE, DELETE and joins. OR predicates and constant IN lists on
indexed columns plan as unions of equality probes (or one short-bounded range
when cheaper); every OR branch must be indexable, NULL list entries are
ignored, normalized values are sorted/deduplicated, and NOT IN, non-constant or
empty lists and scan-only OR branches fall back to a scan. Union candidates
are merged by row id and deduplicated, and the full predicate always rechecks
every row. Always-false OR branches (such as `k = NULL`) fall back to a scan.

Eligible single-table SELECTs whose projection, WHERE, GROUP BY, HAVING,
ORDER BY and LIMIT/OFFSET expressions reference only columns of a simple
BINARY non-partial index read index entries directly and rebuild rows from
index keys with uncovered columns NULL (`USING COVERING INDEX` in
`EXPLAIN QUERY PLAN`).
The caller never reads uncovered columns; NOCASE/RTRIM, expression, partial
indexes and digest-marked indexes fall back to ordinary probes that fetch
table rows.

Disk joins execute inner-join steps before the next LEFT JOIN barrier in
estimated probe/scan cost order, only when all qualified ON columns are
already joined; ON predicates with unqualified columns keep original order in
their segment. Equality index probes are used only for right-table columns
whose effective comparison collation is BINARY (column declarations and
explicit COLLATE), and mismatched collations fall back to a scan. The complete
ON predicate still decides every match, the join-pair budget still counts
candidates, and final output columns are restored to SQL order so `SELECT *`
keeps the written column layout; without ORDER BY, row order follows execution
order. The planner uses persisted `ANALYZE` row counts and leading-prefix
cardinalities when fresh and falls back to fixed selectivity estimates
otherwise; DDL removes affected table statistics and DML clears table
statistics (including trigger and cascade targets), so stale cardinalities are
never used. `ANALYZE` streams existing index entries (bounded by one key tuple
and its prefix counters) and stores statistics in the catalog checkpoint
metadata (`stats:` keys); files without those keys load unchanged and use the
defaults. Key components over 32 encoded bytes are indexed as fixed-size
digests; range probes on an index that holds a digest fall back to a full scan.
Index layout marker `3` stores collation-normalized keys for declared
`BINARY`/`NOCASE`/`RTRIM` columns, deterministic expression keys and
partial-index predicates (rows excluded by a false/NULL predicate have no
index entry). The planner uses a key only when the predicate expression and
effective collation match and, for a partial index, the query contains its
predicate as a top-level conjunct; otherwise it scans. Existing unmarked
hashed-layout files remain readable through their legacy probe/scan and
upgrade on first write; older ordered layout marker `2` files remain readable
through scans and rebuild as marker `3` on their first write.

### Commit, checkpoint and recovery protocol

WAL frame headers and commit markers carry versioned magic, lengths, transaction
and commit sequence numbers and CRC-32C checksums. Disk frames are legacy
44-byte `DPR1` root records or `DPR2` records adding sorted row-level deltas,
within the 64 KiB frame limit; oversized transactions fall back to `DPR1`.
Recovery validates the header, checkpoint frontier and every complete frame; it
rejects duplicate or gapped commit sequences, corrupt non-final
headers/markers, malformed delta records and frames above the configured limit.
A trailing frame whose declared extent ends at EOF with an invalid header,
commit marker or checksum is treated as a torn tail: writable open truncates
and syncs it, read-only open skips it, the operation is repeatable, and
committed bytes are never replaced.
Checkpoint descriptors carry the page-file identity, sequence, payload length,
completion marker and checksum; truncated, trailing, mismatched or oversized
checkpoint files fail closed, and the WAL header sequence may not be ahead of or
behind its checkpoint frontier.

Checkpoint publication syncs and replaces `.checkpoint` before rotating the WAL
header. Any failure after a rename is reported as `OutcomeUnknown` and fences
further writes until reopen, while recovery selects the newest complete
checksummed root descriptor (old or new). The page manifest `.pages.root` is
redundant once the WAL descriptor is durable and is not rewritten on ordinary
commits: a manifest write, rename or directory-sync failure keeps the
acknowledged receipt, manifest publication happens at checkpoints, clean close
and writable opens, and reopen repins the manifest from the authoritative WAL
root. A stale manifest older than the journal root is valid and repaired by the
next writable open. Page data is synced before any root publication; page
checksum, identity, generation and snapshot-frontier checks fail closed on
corrupt or reused pages. Unknown commit outcomes require drop/reopen; recovery
preserves either the complete old or complete new root, and a fresh commit can
then continue with the next monotonic sequence.

Read-only inspection is available through `Database::recovery_report()`,
`Database::recovery_report_file(path)` and `rusql DATABASE --recovery-report`,
which report what recovery would replay or truncate (frames, commit sequences,
torn tail, checkpoint frontier, page tail and manifest re-pin) without creating,
locking, repairing or rewriting any file. Deterministic fault injection adds
partial-sector/torn writes, short/zero/disk-full writes, dropped and reordered
fsyncs, and crashes during recovery at every durable publication boundary;
recovered state is compared with a clean run and passes the storage verifier.

Each page-file header and every 4096-byte page carries a CRC-32C checksum. Page
magic, type, reserved bytes, payload length and identity are validated on every
read, and page generation/LSN must not exceed the snapshot or checkpoint
frontier. Checkpoint roots are validated for page identity, checksum and page
layout; reused pages keep their id and checksummed header. Truncated headers,
truncated page files, corrupt manifests and corrupt or stale pages fail closed
as corruption. Temporary manifest files are removed on publish failure, and stale
`.next` files from process death are ignored. `Database::vacuum` writes its
temporary exact snapshot and sidecars in the configured scratch directory and
removes them on success, cancellation or error; destination paths that already
exist or alias the source or its reserved sidecars are rejected before creating
output. These checks preserve existing 0.4 file readability.

Deterministic observer and I/O fault-injection tests cover every WAL
write/header/payload/marker/sync boundary, every replacement barrier of
checkpoint publication and WAL rotation, page write/data-sync/root-publication
barriers, recovery tail-truncation and manifest-republish barriers, injected
short writes, disk-full errors, outcome-unknown retries and process kills
before, during and repeatedly within recovery. They also cover page-layout,
identity, generation and frontier corruption, reader-pinned reuse and snapshot
retention, indexed delete/reinsert tombstone churn, reopen and vacuum
compaction with temporary-file cleanup. Migration and export unit tests add
cross-platform child-process interruptions at every atomic export barrier
(write, sync, link and directory sync) and every migration marker/publication
step, plus observer-error cleanup, cancellation cleanup, symlink and sidecar
overlap rejection. See `tests/wal_crash.rs`, `tests/wal_recovery.rs`,
`tests/disk_store.rs`, `tests/disk_reclaim.rs`, `tests/pager.rs`,
`tests/disk_migration.rs`, `tests/recovery_report.rs`, `tests/torn_recovery.rs`,
`tests/disk_delta.rs` and `tests/storage_contract.rs`. Failures are injected
through per-instance callbacks; production code reads no environment-controlled
fault switches.

## Migration and export

Formats are explicitly selected by their headers; legacy and old v2 files are
not silently overwritten or reinterpreted. Use a fresh destination:

```sh
rusql-disk new.disk --import old.db --checkpoint
rusql-disk new.disk --export exact.snapshot
rusql-disk copy.disk --import exact.snapshot
```

`DiskDatabase::import` accepts legacy RUSQL text/envelopes, old v2 RUSQLW2
checkpoint/WAL streams with R2B1/R2B2 records, exact RUSQLX1 snapshots, or
SQLite 3 database files. It verifies framing/checksums, streams rows into one
private root, rebuilds indexes and validates final constraints. Old v2
identities, exact REAL bits, metadata and acknowledged sequence are preserved.
Legacy files have no stable identity/transaction sequence, so new identities
are allocated. Migration normalizes source and destination leaf paths under
their canonical parents and rejects destinations whose main or sidecar paths
overlap the source or any source sidecar (`.lock`, `.checkpoint`, `.journal`,
`.wal`, `.pages*`, `.migration-incomplete`, SQLite `-wal`/`-journal`). Source
and destination symlinks or nonregular sidecars are rejected by the format and
freshness checks. A synced `.migration-incomplete` marker is created and
directory-synced before any destination files; its handle is closed before
destination creation (required on Windows). After streaming, index rebuild,
constraint validation and durable commit, marker removal and parent-directory
sync are the publication decision. Crash before removal leaves the synced
marker and normal open refuses the partial destination; crash after removal
leaves a complete destination. A failed destination is retained with its marker
for diagnosis and retry uses a fresh destination; source files are never
rewritten and remain readable after failure or interruption.
`migration::export_legacy` offers streamed legacy text when metadata is absent;
use the exact portable export when identities or metadata must be retained.

`Database::export`, `migration::export` and `migration::export_legacy` publish
fresh destinations atomically: a uniquely created sibling temporary file is
streamed, synced and hard-linked into place, then the parent directory is
synced; the temporary file is removed on success or ordinary failure. An
interrupted export leaves either a complete destination or no destination,
with only an ignored hidden temporary file possibly left by process death.
When such a destination is used as a migration source, stale hidden
`<name>.<pid>.<counter>.new` hard-link siblings are removed before the source's
Unix hard-link alias check; migration also explicitly unlocks the source `.lock`
on return so an inherited descriptor in a concurrently spawned process cannot
keep it busy. Existing destinations, symlinks, reserved source sidecar aliases, cancellation,
stream errors and disk-full failures preserve the destination and clean the
temporary file. CLI `--export-csv` and `--dump` file outputs use the same
create-only publication; `-` still streams to stdout. On Unix each publication
and marker boundary syncs the parent directory. On Windows the standard library
cannot sync a directory, so file flushes and NTFS metadata journaling provide
the ordering fallback; the same paths are exercised on Linux, macOS and Windows
by the test matrix.

### SQLite import

`Database::import` and `--import` read SQLite 3 files without modifying them.
The reader walks rowid tables and `WITHOUT ROWID` index B-trees, including
interior records and overflow payloads. It decodes UTF-8, UTF-16le and UTF-16be
records and streams them into a single validated transaction. For a composite
primary key, the importer maps the stored key-first fields back to declared
column order and fills missing trailing fields with ALTER TABLE defaults.
It restores `user_version` and `sqlite_sequence` counters. Compatible indexes,
views and triggers are rebuilt after loading rows.

The destination uses native RUSQL rows and indexes. `WITHOUT ROWID`, key sort
directions and `STRICT` are source layout or type options. The importer
preserves key columns, uniqueness and required values, and applies RUSQL's
normal type coercion and row identity rules in the destination. Query with
`ORDER BY` when order matters. Incompatible values, unsupported types or
schema syntax, virtual tables and nonempty `-wal` or `-journal` sidecars
fail the import. RUSQL does not write SQLite files.

## Memory and operational bounds

`Database::default_options` lifts aggregate intermediate row/byte ceilings for
the disk engine; explicit lower logical quotas still apply. Collection output,
query work, cancellation, SQL bytes, schema/metadata and individual values keep
separate bounds. Increasing total relation quotas does not allocate that amount
of memory. Configure `Options.pager_options` and `spill::Config` for a particular
process budget. A row is decoded as a unit: an individual oversized value can
still exceed its configured record bound and fail. This is independent of
aggregate database size. Schema and metadata must fit their explicit bound;
unlimited schema size and streaming within a single value are not supported.

For a persistent `CREATE TABLE AS SELECT`, the disk engine inspects column
values when the types cannot be determined statically. It retains one type
per column and replays the completed relation for batched writes. This avoids
re-evaluating the SELECT and keeps wide result sets out of a single vector.
Output row and byte limits still apply to the source result.

Set `RUSQL_TEMP_DIR` to an existing trusted directory on a disk filesystem when
the host default temporary directory is tmpfs. The same location is used by
blocking operators, cascade demand stores and atomic CLI output. File and
iterator leases clean scratch on normal completion/error/drop; abrupt process
exit can leave scratch directories for offline cleanup. The permanent page file
can grow after rollbacks, updates and deletions despite page reuse.
`Database::vacuum(DEST)` (CLI `--vacuum DEST`) streams a compacted fresh
database that holds only live rows, schema and metadata, with bounded RAM,
preserved identities, indexes and REAL bits, and without changing the open
source or its pinned snapshots. Export/import to a fresh destination provides
the same offline copy; the old database and its pinned snapshots stay intact.
`DEST` must be fresh and must not alias the source or its reserved sidecars;
the temporary exact snapshot and its sidecars are removed on success,
cancellation or error. A failed destination migration retains its documented
incomplete marker for recovery/diagnosis. Disk space, I/O cost and one-writer
contention remain real resource constraints. Joins and FK probes can use
repeated scans and have high work cost even though memory stays bounded.

On Unix, durable storage also syncs the parent directory. Windows builds
compile for the same disk engine, but the standard library cannot sync a
directory there; durability relies on file flushes and NTFS metadata journaling.
Linux hard-memory, crash/failure and correctness evidence is recorded in
[the acceptance contract](orchestration/disk-acceptance.md) and worker reports.
Windows/macOS runtime behavior is not established by Linux tests.
`MemoryDatabase` and `v2::MemoryDatabase` are explicitly resident reference
implementations. Their CLI runners are `rusql-memory` and `rusql-memory-v2`.
They provide comparison/format fixtures and are never a fallback for primary SQL.
The project is under development; primary names deliberately select disk storage.

## Streamed CSV and SQL

`import_csv(table, Read)` uses bounded CSV records and one statement savepoint;
`export_csv(table, Write)` writes a pinned snapshot one row at a time.
`dump_sql(Write)` emits schema, indexes, constraints and rows incrementally,
followed by trigger definitions; `restore_sql(Read)` splits bounded statements,
including trigger bodies, into one atomic restore, validating final foreign
keys so cycles can be restored. Late parse/data/I/O failures restore
the earlier private root. Total streams may exceed RAM and SQL-statement limits.
Each CSV record and each SQL statement still obeys `limits.max_sql_bytes`.

CLI equivalents are `--import-csv TABLE PATH`, `--export-csv TABLE PATH`,
`--dump PATH` and `--restore PATH`; `-` selects stdin/stdout. File exports use
fresh destinations and atomic create-only publication with a synced sibling
temporary file; ordinary failures remove that temporary file and preserve the
existing destination. SQL/CSV interchange retains documented typed values;
exact portable `export` also retains identity frontiers, metadata, sequence and
individual REAL bits.
