# Storage engine contract

This document fixes the on-disk formats, ownership rules and snapshot rules of
the primary disk engine and lists every invariant that
`Database::verify_storage()`, `Database::verify_storage_file(path)` and
`rusql DATABASE --verify-storage` enforce. It describes the current format; no
format version changed when this contract was written. See
[DISK.md](DISK.md) for the SQL-facing storage behaviour and
[STORAGE.md](STORAGE.md) for the legacy whole-file journal.

All integers are little-endian. All checksums are CRC-32C (Castagnoli), the
same `checksum` function used by the WAL and page layers. Checksums detect
accidental corruption, not tampering.

## File family

A database at path `NAME` owns these files:

| File | Content | Authority |
| --- | --- | --- |
| `NAME` | journal (redo log): 64-byte header, then frames | authoritative commit log |
| `NAME.checkpoint` | checkpoint record: header, root record, `DONE`, checksum | authoritative committed snapshot |
| `NAME.pages` | page file: header page, then fixed 4096-byte pages | data pages |
| `NAME.pages.root` | 52-byte root manifest | redundant cache of the latest root |
| `NAME.lock` | journal owner lock (writer exclusion) | coordination |
| `NAME.pages.lock` | shared read-snapshot presence lock | coordination |
| `NAME.gate.lock` | disk commit gate and reader-open gate | coordination |

Import and migration may leave `NAME.journal`, `NAME.wal`,
`NAME.migration-incomplete` and source-side files; they are not part of the
live family. The family carries two independent 16-byte identities:

- The journal identity ties the WAL header to the checkpoint header: those two
  must agree.
- The page identity ties the page file header, every root record in a journal
  frame, the checkpoint payload and the root manifest: those must agree.

The journal creates its identity and the page file creates its own; the two
need not be equal.

## Journal (`NAME`)

Header, 64 bytes:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | magic `RUSQLW2\0` |
| 8 | 4 | format version `1` |
| 12 | 4 | header length `64` |
| 16 | 16 | journal identity |
| 32 | 8 | base commit sequence |
| 40 | 8 | base LSN |
| 48 | 4 | CRC-32C of bytes `0..48` |
| 52 | 12 | zero |

Frames start at offset 64 and are contiguous: a 40-byte header, `N` payload
bytes and a 24-byte trailer.

| Frame header offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic `TXN2` |
| 4 | 4 | frame version `1` |
| 8 | 8 | payload length `N` |
| 16 | 8 | transaction id |
| 24 | 8 | commit sequence |
| 32 | 4 | CRC-32C of bytes `0..32` |
| 36 | 4 | zero |

| Trailer offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic `CMIT` |
| 4 | 8 | transaction id, equal to the frame header |
| 12 | 8 | commit sequence, equal to the frame header |
| 20 | 4 | CRC-32C of frame header and payload |

The disk engine writes one 44-byte disk-root record (`DPR1`) per frame; the
journal payload limit for a disk database is therefore 44 bytes.

| Root record offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic `DPR1` |
| 4 | 16 | page identity |
| 20 | 8 | root page id (`0` is an empty tree) |
| 28 | 8 | generation, equal to the frame commit sequence |
| 36 | 8 | LSN of the page lineage, nondecreasing across commits |

The first frame has commit sequence `base sequence + 1`; each later frame is
the previous sequence plus one. Recovery may find a torn final frame (fewer
bytes than a header, or an incomplete frame): that tail is truncated on a
writable open and left untouched on a read-only open. Any other malformed
frame fails the open.

## Checkpoint record (`NAME.checkpoint`)

Total size is `48 + N` bytes.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | magic `RUSQLC2\0` |
| 8 | 16 | journal identity |
| 24 | 8 | checkpoint sequence |
| 32 | 8 | payload length `N` (at most 44 for a disk database) |
| 40 | N | disk-root record whose generation equals the checkpoint sequence |
| `40+N` | 4 | completion marker `DONE` |
| `44+N` | 4 | CRC-32C of bytes `0..40+N` |

A checkpoint is optional. When present, its sequence is the frontier below
which journal commits are already folded into the checkpoint root.

## Page file (`NAME.pages`)

Page 0 is a 4096-byte file header:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | magic `RUSQLPG2` |
| 8 | 4 | format version `1` |
| 12 | 4 | page size `4096` |
| 16 | 16 | page identity |
| 32 | 4 | CRC-32C of bytes `0..32` |
| 36 | 4060 | zero |

Page `p` (`p >= 1`) starts at byte offset `p * 4096`. Page ids are therefore
slot numbers; page 0 can never be referenced.

Every data page is 4096 bytes with a fixed 48-byte header and a payload of at
most 4048 bytes (`PAYLOAD`):

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic `PGV2` |
| 4 | 1 | kind: `1` legacy leaf, `2` legacy branch, `3` value chunk, `4` packed leaf, `5` packed branch |
| 5 | 3 | zero |
| 8 | 8 | page id, equal to the slot number |
| 16 | 8 | generation of the write that produced the page |
| 24 | 8 | LSN of the write that produced the page |
| 32 | 4 | zero |
| 36 | 4 | payload length, at most 4048 |
| 40 | 4 | CRC-32C of the whole page with bytes `40..44` read as zero |
| 44 | 4 | zero |
| 48 | payload length | payload |

### Node payloads

- Kind 1, legacy leaf: `u32` entry count; each entry is a key, a `u64` value
  page id, a `u64` value length and a `u8` flag (`0` live value, `1` tombstone
  with page id and length both zero). A key is a `u32` arity followed by each
  part as a `u32` length and the UTF-8 storage encoding of a `Value`.
- Kind 2, legacy branch: `u32` entry count; each entry is a key and a nonzero
  `u64` child page id.
- Kind 3, value chunk: a `u64` next page id followed by up to 4040 value
  bytes. The next id is `0` at the end of a chain and otherwise lower than the
  current page id.
- Kind 4, packed leaf: `u32` entry count; each entry is a packed key followed
  by a tag: `0` tombstone, `1` overflow (a packed page id and a packed length,
  both nonzero), `2` empty live value, or `n = 2 + inline length` (inline
  length at most 384) followed by the inline bytes.
- Kind 5, packed branch: `u32` entry count; each entry is a packed key and a
  nonzero `u64` child page id.

Nodes are non-empty, carry no trailing bytes, and list strictly increasing
keys. Legacy separators must fit `key_fits` (a branch with any two adjacent
separators still fits a page); packed separators are at most
`(4048 - 4) / 2 - 8 = 2018` encoded bytes. Every child page id and every
overflow page id is lower than the page that references it, so the graph is
acyclic: a tree page only reaches strictly older page ids and an overflow
chain strictly decreases. Keys are value-encoded, so order is the engine's
total order over values, not the raw byte order of a string.

## Root manifest (`NAME.pages.root`)

Exactly 52 bytes:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | magic `RUSQLP2\0` |
| 8 | 16 | page identity |
| 24 | 8 | root page id |
| 32 | 8 | generation |
| 40 | 8 | LSN |
| 48 | 4 | CRC-32C of bytes `0..48` |

The manifest is a cache: the journal root record is authoritative. A manifest
older than the journal root is repaired by the next writable open, and a
missing manifest is recreated the same way. A manifest ahead of the journal
root, or one disagreeing with the journal at the same generation, is a
violation.

## Ownership and locks

- `NAME.lock` is the journal owner lock. Writable opens take it exclusively
  for the connection lifetime, so there is still one writer at a time.
- `NAME.pages.lock` is the shared read-snapshot presence lock. A disk
  read-only snapshot that coexists with a writer holds it shared for its
  snapshot lifetime (including every clone and cursor). The writer does not
  hold it; before reusing freed pages it probes it with a non-blocking
  exclusive lock. Readers therefore never block a writer and a writer never
  blocks an open read snapshot.
- `NAME.gate.lock` is the commit gate. A disk writer serializes journal
  recovery, WAL frame append/sync and checkpoint rotation under an exclusive
  gate. A coexisting reader takes the gate shared only while it scans the
  journal and checkpoint during open, then releases it. Gate waits are short
  blocking OS waits; owner-lock contention still reports `Busy` without
  waiting. Page-reuse probes are not taken under the gate.
- Lock order for disk opens is journal lock (if any), then gate. Readers take
  the shared page lock before the shared gate. The writer page-reuse probe is
  non-blocking and never waits for a reader, so no cycle exists.
- A database without `NAME.gate.lock` (created by an older binary) opens
  read-only in the legacy mode: shared `NAME.lock` plus shared
  `NAME.pages.lock`, which excludes writers for the reader's lifetime. A
  writable open creates `NAME.gate.lock` and switches the database to the
  coexisting mode. Read-only opens never create a missing lock file.
- Symlinks are rejected for the database, the checkpoint, the page file and
  all lock and manifest sidecars. On Unix, hard-linked database and page files
  are rejected: the owner lock relies on one path per inode.
- The database and page file must be regular files. A page file shorter than
  one page is invalid.

## Authority, commit and recovery

1. A writer stages pages in private shadow roots: new pages are appended to
   the page file and never overlap pages reachable from the published root.
2. Commit syncs the page file, appends one journal frame carrying the new root
   record and syncs the journal. That journal sync is the commit decision.
3. The root manifest is then replaced atomically (temporary file, sync,
   rename, directory sync where supported). A crash before it leaves the
   manifest one generation behind, never the commit lost.
4. A checkpoint atomically installs `NAME.checkpoint` first and then atomically
   replaces the journal with a fresh header at the checkpoint sequence. After
   an interruption either the old or the new pair is usable.

Open recovery reads the checkpoint, requires the journal base sequence to be
at most the checkpoint sequence, replays frames above the checkpoint frontier
in contiguous commit order, requires the final root generation to equal the
journal frontier, validates the checkpoint root page, and installs the
checkpointed root. A torn journal tail is truncated only on writable opens.

## Snapshot rules

- A snapshot pins `(root page, generation, LSN)`. Every page it reaches must
  have page generation `<=` snapshot generation and page LSN `<=` snapshot
  LSN. `node_at` and `value` enforce this frontier on reads.
- Published pages are immutable. A transaction only appends shadow pages and
  publishes a single root record. Pages of a rolled-back transaction are never
  published.
- A page may be overwritten in place only when no snapshot is live
  (`live == 0`), the transaction is the only writer (`writers == 1`), no
  external reader holds the shared page lock, the page id stays above the
  smallest child id needed by the new path, and the page is not the protected
  checkpoint page. `alloc_page` enforces the id and checkpoint rules;
  `release_freed` enforces the writer, snapshot and external-reader rules.
- The free list holds pages that left published trees plus private pages of
  abandoned transactions. It exists only in the open connection; a fresh
  process starts with an empty list. A free page is never reachable from the
  committed root. When any read snapshot is alive at a commit, that commit's
  replaced pages are not added to the free list and stay on disk until
  `vacuum`. Pages already on the free list were unreachable from every root
  that any live reader could pin, so reusing them is safe. The current
  checkpoint root page may sit in the free list; allocation skips it until the
  next durable checkpoint.
- After a checkpoint the engine keeps validating only the checkpoint root page
  as a page header; pages below it may be reused by later commits. Older
  writers could recycle that page for another kind or generation, so its header
  and checksum are checked, not its tree.
- Unreachable page slots are normal: they are older versions or shadow pages of
  uncommitted transactions. The verifier counts them and never flags them.

## Verification

```rust
let report = db.verify_storage()?;              // open handle: files + live state
let files = rusql::Database::verify_storage_file("app.db")?; // files only, no open
if !report.is_ok() {
    eprintln!("{}", report.render());
}
```

```sh
rusql app.db --verify-storage
```

The verifier is read-only. It opens the files, never creates, truncates,
repairs or rewrites them, and never takes the owner locks, so it can inspect a
database that a crashed process left behind. `verify_storage` adds the live
checks that only an open handle can see (poisoned state, free list, in-memory
root). The CLI prints the report and exits nonzero when any invariant is
violated.

A **violation** is a broken invariant and fails the check. A **note** is a
state that opening the database for writing repairs or tolerates, such as a
torn journal tail, trailing bytes after the last whole page, or a missing root
manifest; notes never fail the check. Each violation carries a stable dotted
invariant name and a detail naming the page id, frame offset or file involved.

### Invariant names

| Invariant | Invariant broken when |
| --- | --- |
| `wal.missing` | the journal file does not exist |
| `wal.unreadable` | the journal cannot be read |
| `wal.header` | journal header magic, version, size, checksum, padding or LSN arithmetic is wrong |
| `wal.frame.header` | a frame header is malformed or its checksum fails |
| `wal.frame.length` | a frame length is unrepresentable or overflows |
| `wal.frame.limit` | a frame declares more payload bytes than the 44-byte disk limit |
| `wal.frame.sequence` | a frame commit sequence is not the previous sequence plus one |
| `wal.frame.trailer` | a frame commit marker disagrees with its header |
| `wal.frame.checksum` | a frame payload checksum fails |
| `wal.base_seq` | the journal base sequence is ahead of the checkpoint sequence |
| `wal.checkpoint` | the journal frontier is behind the checkpoint sequence |
| `checkpoint.unreadable` | the checkpoint file cannot be read |
| `checkpoint.header` | checkpoint magic is wrong or the file is shorter than 48 bytes |
| `checkpoint.length` | checkpoint length is over the limit or disagrees with its declared payload |
| `checkpoint.marker` | the `DONE` completion marker is missing |
| `checkpoint.checksum` | the checkpoint checksum fails |
| `checkpoint.identity` | the checkpoint header names another journal identity, or the checkpoint root names another page identity |
| `checkpoint.record` | the checkpoint payload is not a disk-root record |
| `checkpoint.sequence` | the checkpoint root generation differs from its sequence |
| `root.record` | a journal frame payload is not a disk-root record |
| `root.generation` | a root record generation differs from its frame commit sequence |
| `root.identity` | a root record names another page identity than the page file |
| `root.monotonic` | a later root record changes the page identity or lowers the LSN |
| `root.checkpoint` | the newest journal root diverges from the checkpoint root |
| `root.frontier` | the newest root generation differs from the journal frontier, or no root exists for a nonzero frontier |
| `root.live` | the open handle serves a root that differs from the committed journal root |
| `pages.missing` | the page file does not exist |
| `pages.unreadable` | the page file cannot be read |
| `pages.header` | page file header magic, version, page size, checksum or padding is wrong |
| `pages.identity` | the page file names another page identity than the committed root |
| `page.header` | a reachable page header magic, kind, reserved field or payload length is wrong |
| `page.identity` | a reachable page slot carries another page id |
| `page.checksum` | a reachable page checksum fails |
| `page.frontier` | a reachable page generation or LSN exceeds its root frontier |
| `page.payload` | a reachable node payload does not decode |
| `page.reference` | a root, child or overflow page id is outside the page file or null |
| `page.order` | a child or overflow page id is not lower than the page that references it |
| `page.value` | an overflow reference or chain disagrees with its declared length or kind |
| `page.depth` | a tree path exceeds 64 levels |
| `page.shared` | a page or overflow page is reachable from more than one place |
| `manifest.unreadable` | the root manifest cannot be read |
| `manifest.header` | the root manifest is not 52 bytes or has another magic |
| `manifest.checksum` | the root manifest checksum fails |
| `manifest.identity` | the root manifest names another page file |
| `manifest.ahead` | the root manifest generation is ahead of the committed root, or claims a root with none committed |
| `manifest.diverges` | the root manifest names another root or LSN at the committed generation |
| `owner.poisoned` | the open handle requires reopen after an interrupted write or manifest failure |
| `free.range` | a free list page id is zero or beyond the page slots |
| `free.overlap` | a free list page is reachable from the committed root |
