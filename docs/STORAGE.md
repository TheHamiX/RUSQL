> Primary development API/CLI now use [disk-backed SQL](DISK.md).
> This document's resident catalog/file sections describe the explicit
> `MemoryDatabase` reference engines. Disk storage uses private page roots,
> descriptor recovery and external operators instead; its on-disk formats,
> ownership rules, snapshot rules and every verifiable invariant are fixed in
> [STORAGE-CONTRACT.md](STORAGE-CONTRACT.md) and checked by
> `Database::verify_storage()` / `rusql --verify-storage`.

# Storage, recovery and connection locks

`Database::open` and `open_with_limits` retain their immediate, exclusive
connection behavior. `Database::open_with_options` also accepts `read_only`,
`busy_timeout` and input `limits`. A read-only connection takes a shared OS file
lock; a writable connection takes an exclusive OS file lock. Locks remain held
until the connection is dropped. Multiple readers may coexist, and every live
reader excludes writers. A writer excludes all other connections. This is a
serializable, single-writer/multiple-reader connection model, without MVCC.

Busy waiting retries only an OS `WouldBlock` result. It sleeps for at most 10ms
per attempt until the configured timeout; other errors return immediately. A
zero timeout preserves the original immediate-failure behavior. The sidecar
`<database>.lock` is retained on disk after closing; the operating system
releases its lock when the owning process exits or dies. Existing database,
lock and journal symlinks, directories and nonregular sidecars are rejected.
The parent directory must be trusted: these path checks do not provide an
adversarial-directory sandbox. On Unix, file-backed `Database` connections
reject main files with multiple hard links at open and before saving, because
aliases would otherwise select independent lock sidecars. On other platforms,
callers must avoid hardlink aliases while connections are live. `save_as` also
rejects destinations overlapping the connection's lock or recovery sidecars,
including a destination whose sidecar would overlap its current main file.

Read-only opens require an existing regular database. Reads and read-only
transactions are allowed; DML, DDL, `save`, `save_as`, CSV import and SQL restore
return an error. This includes imports with no rows and DDL that would otherwise
do nothing. A read-only connection does not create the main database file. The
lock sidecar may need creation permissions when it is absent.

The CLI exposes the same options through `--read-only` and `--busy-timeout MS`.
Both require a database path; the timeout is an unsigned integer number of
milliseconds and defaults to zero. Read-only mode allows SQL reads, CSV export
and dumps, and rejects CSV import and restore. Interactive `\open` preserves
the selected connection settings.

## Snapshot envelope

The first line remains exactly `RUSQL`. Existing plain catalog files remain
readable. Successful saves wrap the catalog records in a version 1 snapshot
envelope with an increasing generation, payload byte length, 4096-byte page
directory, CRC-32 for every page, and a completion footer. The footer repeats
the generation and length and checksums all preceding envelope bytes, including
the header and page directory. Changed row values, missing complete trailing
tables, malformed page metadata and incomplete/trailing bytes are rejected.
CRC-32 detects accidental corruption and does not authenticate untrusted files.
Legacy compatibility has one unavoidable ambiguity: truncating a new file to
only `RUSQL\n` produces the same bytes as a valid legacy empty catalog. The
envelope cannot detect complete removal of its metadata; its integrity checks
apply when the envelope remains identifiable.

`Catalog::to_storage_string` preserves the original plain serialization API
for catalogs without collations, expression keys or partial indexes. New
features extend that plain record stream compatibly: `COL` accepts optional
trailing AUTOINCREMENT and `COLLATE` fields, expression/partial index records
use `IDX2`, a nonzero `PRAGMA user_version` emits an optional top-level
`USER_VERSION` record, and a catalog using the format-2 features starts with a
`FORMAT` record carrying version 2 after `RUSQL`. Older plain `RUSQL` files
without `FORMAT` remain readable and load as version 1; `FORMAT` versions other
than 1 or 2 are rejected. `USER_VERSION` is parsed as a 32-bit signed integer;
malformed, duplicate or nested records fail explicitly. `from_storage_string`
accepts both envelope and plain forms and verifies envelopes before parsing
catalog records. Loading validates local/unique/CHECK constraints and rebuilds
indexes; cross-table foreign-key row links are checked by connection
mutations/commits while `PRAGMA foreign_keys` is `ON`, so a database written
with enforcement `OFF` remains reopenable. `max_storage_bytes` bounds physical file bytes, including
envelope metadata. A legacy file near that limit may need a larger limit after
its first successful save. The catalog and snapshot payload are still
materialized in memory; this format does not introduce an on-disk B-tree.
Storage limits bound opening and recovery input, rather than limiting snapshot
writes. A successful write can exceed the connection's input limit; reopening
that file then requires a larger limit. `Catalog::save_to` remains a low-level,
unbounded snapshot API.

## Commit and restart protocol

The exact serialized catalog is parsed and validated before preparing a new
journal, so an unreadable candidate cannot be acknowledged as saved. CHECK
clauses are bounded to 16 MiB and validated for replay before publication.
The caller holds the exclusive connection lock throughout a save:

1. Write the complete next snapshot to a uniquely created preparation file
   in the target directory; sync the file.
2. Rename the preparation file to `<database>.journal`; sync the directory.
   This durable journal is the commit decision.
3. Write and sync a separate main-file replacement, preserving the main file's
   existing permissions. Rename it over the main file; sync the directory.
4. Remove the journal and sync the directory again.

New main files and journals use mode `0600` on Unix. Successful replacements
preserve the existing main file's permissions. A failure before publishing the
journal removes the preparation file and preserves the previous main bytes.
Once the journal rename has succeeded, a process restart may replay the new
state, including if syncing the journal's directory failed.

After journal publication, the save attempts recovery immediately if completing
the operation encounters an error. If recovery succeeds, the save succeeds.
If it also fails, the error explicitly begins `commit outcome indeterminate:`;
the connection is poisoned and requires drop/reopen. Further SQL, fallible
reads, transactions and saves return an error. Rolling back memory cannot undo
a published redo decision and is therefore also rejected. The legacy infallible
`table_names` and `schema_text` remain available as diagnostic metadata;
`try_table_names` and `try_schema_text` check connection health.

Opening a writable database performs recovery under its exclusive lock before
loading. Recovery validates both the journal envelope and local catalog
constraints; foreign-key row links are checked when connection mutations or
commits run with `PRAGMA foreign_keys = ON`.
An incomplete or corrupt journal is retained and opening fails without
replacing the main file. A valid next-generation journal restores a missing,
truncated or corrupt main file. A matching journal is only cleaned up; a stale
older journal never rolls back a newer main generation. Conflicting snapshots
at the same generation and unexpected generation gaps fail explicitly.

A read-only open first takes a shared lock and checks for a journal. If one
exists, it releases shared, obtains exclusive, recovers, releases exclusive and
retries shared. It checks again after acquiring shared so a writer between
those steps cannot leave it loading an unrecovered snapshot. Recovery can thus
write files while opening a read-only SQL connection. If exclusive access or
recovery permissions are unavailable, opening fails.

Recovery may itself be interrupted and repeated. The journal is removed only
after the main replacement's sync/rename/directory-sync boundary. Unique
preparation files left by process death are ignored and never promoted; normal
error paths remove their own temporary files and preserve unrelated files.
`Catalog::save_to` and `load_from` are low-level APIs: they do not acquire locks,
and loading directly does not run recovery. Independent users of those APIs
must coordinate access and recovery themselves.

## Disk WAL and page recovery (0.4)

The primary disk engine's storage layer (`storage::wal` and `storage::pager`)
is specified in [DISK.md](DISK.md). WAL frames and checkpoint descriptors are
versioned and checksummed; recovery validates them before publication, treats
only a torn final frame (incomplete, or ending at EOF with an invalid header,
commit marker or checksum) as a torn tail, rejects corrupt non-final frames,
duplicate or gapped commit sequences and corrupt/oversized checkpoints, and
truncates the tail with a synced, repeatable recovery. A durable WAL root is
authoritative over the redundant `.pages.root` manifest: a manifest failure
after WAL sync preserves the acknowledged receipt and forces reopen, where the
manifest is repinned from the WAL root. Unknown commit outcomes require
drop/reopen and may then be retried with a new monotonic commit sequence.

Page-file headers and 4096-byte pages carry CRC-32 checksums; magic, page
type, reserved bytes, payload length, identity and generation/snapshot-frontier
checks fail closed on corruption or stale reuse. Freed pages enter an in-memory
free list only after a commit receipt when no snapshot reader is alive; live
snapshots and their clones keep old pages on disk and suppress reuse. Rewriting
a leaf drops deleted-key tombstones when a live entry remains, while a fully
deleted leaf keeps tombstones until reuse or vacuum. Reopen discards the free
list. `Database::vacuum` streams live rows, schema, indexes and metadata into a
fresh destination with preserved identities while the source and its snapshots
stay unchanged, and removes its temporary snapshot and sidecars on success,
cancellation or error. See `tests/pager.rs` and `tests/disk_reclaim.rs`.

Observer callbacks and injected I/O faults deterministically exercise every
write, sync, rename and directory-sync publication boundary, short/zero writes,
disk-full failures, outcome-unknown retries, corrupt/duplicate/torn decoding and
process kills at each recovery step, including repeated crashes during
recovery. Fault plans can simulate partial-sector (torn) writes, dropped and
reordered fsyncs, and recovery-time process exits at every publication
boundary; tests compare recovered state with a clean run and with
`verify_storage`. `Database::recovery_report_file`, `Database::recovery_report`
and `rusql DATABASE --recovery-report` provide a read-only account of replay
frames, commit sequences, torn tails, page truncation and checkpoint frontier
without taking owner locks. On Unix durability uses directory sync; Windows
uses file flushes and NTFS metadata journaling. The whole-file legacy journal
protocol below remains the resident catalog format and keeps its own
repeated-recovery tests.

## Evidence and limits

`src/storage.rs` tests inject I/O failures before each commit boundary, including
partial prepared data, sync and publication failures. They verify ordinary
rollback, recovery after transient errors, explicit indeterminate outcomes
after persistent errors, checksums, generation checks and limits. Child test
processes terminate at ten save boundaries and six recovery boundaries, then
reopen/recover twice and verify an entire old or new state. Failpoints exist
only in private unit-test callbacks; production code does not inspect
environment-controlled failure switches.

`tests/recovery.rs` covers legacy migration, structurally valid row corruption,
table-boundary truncation, journal replay, repeat recovery and unsafe sidecars.
`tests/concurrency.rs` covers shared readers, reader/writer exclusion, timed
waits, read-only API routing, recovery before reading and OS lock release after
normal process exit and forced process termination. Existing storage tests
cover permission preservation and temporary-file cleanup.

Unix directory sync errors are handled by the protocol. On other platforms the
standard library directory-sync step is unavailable, so atomic replacement and
process-crash recovery remain the supported behavior. These tests do not
simulate storage-controller caches, hardware power loss or every filesystem;
no universal hardware power-loss guarantee is established.
