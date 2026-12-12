# Disk-authoritative storage implementation

Date: 2026-12-11. Worker: disk_storage. Owned source:
`src/storage/pager.rs`, `src/storage/wal.rs`, new `src/v2/disk_store.rs`;
acceptance: `tests/disk_store.rs`. Root registers the public module and owns SQL,
schema metadata, v2 routing and migration. No source outside ownership changed.
Additional assigned executable: `src/bin/rusql-disk.rs`, `tests/disk_cli.rs`.

## Contract and public interface

`DiskStore::{open,create_new}(path:&Path,options:PagerOptions)` opens one permanent
page file `path + ".pages"` and a small authoritative root WAL at `path`.
`begin(&self)->StorageResult<DiskTxn>` returns an owned private-root transaction;
`snapshot(&self)->DiskSnapshot` returns a cloneable immutable committed view.
`commit(&mut self,DiskTxn)->StorageResult<CommitReceipt>` rejects a stale base,
syncs pages, appends/syncs a descriptor and then installs the redundant manifest.
`checkpoint(&mut self)` checkpoints that descriptor, never rows. Diagnostic and
fault methods: `is_poisoned`, `manifest_error`, `cached_pages`, `set_observer`,
`set_page_observer`.

DiskSnapshot exposes `get(&[Value])->StorageResult<Option<Vec<u8>>>`,
`scan(Option<Vec<Value>>,Option<Vec<Value>>)->RangeCursor`, `commit_seq()` and
`durable_lsn()`. DiskTxn has the same reads plus `snapshot`, `put(Vec<Value>,
Vec<u8>)`, `remove(Vec<Value>)`, `savepoint()->DiskSavepoint` and
`restore(&DiskSavepoint)`. Savepoints are bound to a particular transaction;
restoring a different transaction's root fails, including at the same generation.

No Catalog, row-ID vectors, index maps or transaction-size diff exists here.
Only the current root descriptor, fixed bounded page cache, one encoded value,
search-path nodes and scan stack are resident. The caller stores schema and
identity frontiers as ordinary small KV metadata and rows by stable IDs.

## Durable decision and recovery

The journal uses existing RUSQLW2 framing with an opaque `DPR1` descriptor:
44 bytes containing page-file UUID, root PageId, generation and page LSN.
All new pages are synced before its commit frame is written. Pages are immutable
and private until the root is journaled. This is a shadow-page root-journal
protocol; it does not weaken or bypass ordinary pager `page_lsn <= durable_lsn`
publication. The old public per-key pager API is retained unchanged.

The descriptor frame is 108 bytes; a checkpoint containing one is 92 bytes,
independent of database or transaction size. `DurableLog::open_replay` validates
and visits one committed frame at a time. It preserves old log checks and
truncated-tail behavior while bypassing the old aggregate recovery-Vec budget
only for this streaming callback path. The original `DurableLog::open` behavior
and budget remain intact. Root recovery retains only the last descriptor.

Pager `open_shadow` validates header/UUID and the WAL-authorized root, ignoring a
missing/corrupt/stale redundant `.root` file. It does not create a missing page
file when a committed descriptor references one. Reopen reads only header/root,
then lazily validates descendants/row overflows on access. Installing the chosen
root repairs the redundant manifest. Schema/data validation belongs to the SQL
layer; storage validates page identities/checksums/frontiers and the journal.

Private write I/O failures are NotCommitted and fence future writes when the
transaction is dropped; the old committed root remains available. Pre-WAL sync
or observer failures publish nothing. An ambiguous WAL write/sync error fences
writes and requires reopen. After WAL success, manifest failure returns the
successful receipt, exposes the committed new root and fences further writes
until reopen. This prevents retrying an already committed logical transaction.

Snapshots retain roots and file ownership, so normal writes can advance while
old views read old data. The permanent pager lock remains held until the final
snapshot/transaction drops; opening a second store meanwhile returns Busy.
Pages are append-only; no reachable page is reclaimed from live snapshots.
Range scans now seek past subtrees wholly below the lower bound rather than
reading preceding leaves. This preserves ordinary pager ordering semantics.

## Fresh acceptance

First shared Cargo attempts failed only because concurrently registered
`disk`, `disk_query` and `spill` modules/cascade were not yet on disk. To avoid
mutating sibling files, an ignored temporary rustc harness linked the exact
owned sources plus real Value/io modules. It passed the tests below. After the
other modules landed, the real Cargo targets passed the same 37 tests:

```sh
cargo test --test disk_store --test pager --test wal_recovery --test wal_crash --quiet
```

Current counts after the checkpoint regression: disk_store 12, pager 10, WAL
recovery 11, WAL crash 5; zero failures;
one intentionally ignored parent-invoked crash helper. disk_store cases cover:

- 1,000 private edits, one commit, savepoint restore, stale transaction rejection,
  immutable prior snapshots and cache bound of two pages.
- 3.2 MiB row payload with one 44-byte root record, constant-size checkpoint,
  mutation and lazy reopen.
- 11,000 valid root-journal frames exceeding the old aggregate recovery budget,
  replayed with bounded cache and one retained descriptor.
- Missing/corrupt redundant manifest repaired from authoritative root journal.
- A valid-checksum checkpoint UUID/root/LSN that disagrees with a later journal
  root is rejected. The UUID case was reproduced failing before the check was
  added; all three corruptions pass as rejection regressions afterward.
- Private page failure, pre-WAL sync/write failure, uncertain WAL sync fencing,
  and successful WAL receipt/live rows after manifest installation failure.
- Real child-process exits after first private page, after page sync, after WAL
  header, after WAL sync and before manifest. Recovery selects all old rows or
  all new rows at the expected boundary, never partial multirow state.

Owned formatting and `git diff --check` pass. Raw isolated outputs are in ignored
`.freebuff/orchestration/disk-storage-isolated/`; actual Cargo is authoritative
when all shared source is stable. Final root release/MSRV/lint and beyond-RAM SQL
acceptance remain coordinator gates; storage tests alone do not establish the
complete user requirement.

The standalone executable subsequently passed `cargo test --bin rusql-disk
--test disk_cli --quiet` (2 binary unit tests, 6 CLI integration tests),
`cargo clippy --bin rusql-disk --test disk_cli --test disk_store -- -D warnings`
and `cargo +1.89.0 check --bin rusql-disk`. Owned rustfmt check is clean. Full
combined root/release and hard-memory validation remain separate final gates.

## Scalable SQL executable

`rusql-disk DATABASE [-e SQL | -f FILE] [--atomic] [--checkpoint]` uses
`v2::disk::Database`. `-f -` and piped stdin are supported, as are `--help`,
`--version`, `--cache-pages N` and `--sort-bytes N`. A database file is required;
no transient RAM database is substituted. The root coordinator owns routing the
preferred `rusql` executable and legacy format migration.

The buffered reader retains at most one SQL statement, enforcing the connection
SQL-byte limit per statement. Quote doubling, quoted semicolons, line comments
and nested block comments preserve statement boundaries. A script can exceed
the SQL-statement limit in aggregate. Read statements use `Database::query`
and print each result row directly, including CTE/compound/derived query forms;
neither the complete script nor complete SELECT output is collected.

`--atomic` uses one private transaction and deferred statement FK checks followed
by final commit validation. Explicit transaction controls are rejected in that
mode. Output is staged to a private temporary file and copied to stdout only
after commit; failure discards it. Without `--atomic`, explicit transaction
controls remain available, and an open transaction at EOF is rolled back with
an error. Failed scripts remove temporary output. A post-commit output failure
is explicitly described as committed, preventing an inappropriate write retry.

CLI acceptance includes a script larger than 16 MiB using bounded individual
statements, quoted/comment delimiters, deferred FK inserts, failed atomic
rollback with no leaked output, checkpoint/reopen and incremental child-stdout
consumption of 20,000 rows with more than 9 MiB of text. The last case reads
stdout in 8 KiB blocks rather than `wait_with_output` collection. This checks
the executable streaming route; the coordinator's separate hard-memory fixture
must establish the database-size-versus-RAM acceptance contract.

## Current implementation limits

Individual values have `PagerOptions.max_value_bytes`; this bounds decode, not
aggregate DB size. Pager keys must fit a separator (~2 KiB); SQL must use fixed
row keys and scan/hash-plus-residual for oversized SQL index values. Permanent
page growth needs streamed offline vacuum/retention work; the existing public
pager vacuum remains safe but per-key synced. Persistent platform currently
requires Unix directory sync. Root WAL is authoritative only together with its
page file; backup/migration must copy a consistent root and reachable pages.
