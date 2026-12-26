> Primary development API/CLI now use [disk-backed SQL](DISK.md).
> This document's resident catalog/file sections describe the explicit
> `MemoryDatabase` reference engines. Disk storage uses private page roots,
> descriptor recovery and external operators instead.

# Workload, storage and concurrency bounds

## File ownership and recovery

For the primary disk engine, one writable connection holds the exclusive
journal owner lock (`NAME.lock`). Disk read snapshots coexist with that writer
across connections and processes: each snapshot holds the shared page lock
(`NAME.pages.lock`) for its lifetime, serializes only the journal scan with the
short commit gate (`NAME.gate.lock`), and makes commits skip in-place page
reuse so pinned pages stay intact. Gate waits retry for at most ten seconds and
report `Busy` on timeout. A database without `NAME.gate.lock`
(created by an older binary) opens read-only in the legacy mode with shared
`NAME.lock` and `NAME.pages.lock`, which excludes writers. The resident
`MemoryDatabase` reference engines keep the legacy shared-reader and
exclusive-writer locks. Locks last until drop or successful save_as. Busy
timeout defaults to zero, retries only WouldBlock, and sleeps at most 10ms per
retry. CLI --read-only and --busy-timeout MS expose the same options.

Use a trusted private directory, keep live lock sidecars, and coordinate all
low-level Catalog saves yourself. Symlinks/nonregular paths are rejected; Unix
main files with multiple hard links are rejected at open/save. Other-platform
callers must avoid hardlink aliases. Advisory locks do not protect against
uncooperative writers or directory replacement. save_as/export rejects own
reserved main/sidecar aliases. Data is unencrypted and has no authentication.

The [storage contract](STORAGE.md) specifies checksums, legacy migration, journal
commit decisions and repeatable recovery. An ordinary predecision failure
preserves state; an indeterminate postdecision outcome poisons the connection.
Drop/reopen to recover before further data/transaction operations.

## Input and source limits

Limits defaults to 16 MiB SQL/CSV input and 256 MiB physical storage input.
Checks run before parsing/deserialization, including prepared-handle execution.
Storage metadata overhead counts toward the load limit. The storage bound is
an input limit; it does not cap a growing database's saved output. A later reopen
may require a raised bound. Direct parser/AST APIs bypass SQL byte bounds; direct catalog string parsing bypasses the file-input bound. CSV/dump exports materialize strings without a separate export-byte ceiling.

QueryLimits defaults to 100,000 rows and 64 MiB value payload in each base/join
source stage, plus 1,000,000 potential pair attempts across one SELECT. Index
candidates count before scope construction; complete predicates still run.
Hash joins charge the same full potential product as nested loops. LEFT NULL
extensions have zero added payload. Each nested SELECT receives source limits.
A SELECT without FROM needs one source row; zero bounds are valid.

## Execution limits and cancellation

ExecutionLimits defaults:

| Field | Default | Coverage |
| --- | --- | --- |
| max_output_rows | 100,000 | Projected output, group count, DISTINCT aggregate keys and right hash build rows |
| max_output_bytes | 64 MiB | Output, compound output, group/order keys, DISTINCT aggregate keys and hash key copies, separately per structure; scalar text expansion |
| max_work_steps | 100,000,000 | Evaluated expressions, visited DML/source/join rows, index-build rows, reference checks and modeled string/LIKE work |

```rust
use rusql::{Database, ExecutionLimits, QueryLimits};
let mut db = Database::new();
db.set_query_limits(QueryLimits { max_intermediate_rows: 10_000, ..Default::default() });
db.set_execution_limits(ExecutionLimits { max_work_steps: 1_000_000, ..Default::default() });
let cancellation = db.cancellation_token();
// Another thread may call cancellation.cancel(). Reset explicitly for reuse.
db.execute_sql("SELECT 1")?;
# Ok::<(), rusql::Error>(())
```

A nested query shares its parent's work/cancellation control. An atomic batch
gets per-statement controls and a bounded final reference-validation pass.
Prepared handles use current connection limits; cursors capture limits/token at
construction and retain one work balance through iteration. Cancellation stays
set until reset. Failure publishes no candidate mutation; ordinary SQL batches
retain earlier successful statements, ordinary atomic-batch errors publish no candidate changes. A postdecision indeterminate persistence error requires drop/reopen and may recover the new committed state.

The eager pipeline charges projected values before DISTINCT/LIMIT; LIMIT 0
does not avoid output bounds or late errors. Scalar text expansion checks its
result size before allocating growing CONCAT/REPLACE/case-conversion output.
LIKE charges its dynamic-programming work before the inner matching loop.
These are modeled-work bounds, not a precise CPU meter or interrupt deadline:
parsing, sorting comparisons, catalog/index maintenance, allocations and file
sync may run between cooperative checks.

## Memory and iterator behavior

Payload bytes count integers/reals as 8, booleans as 1, TEXT/BLOB contents fully
and NULL as zero. They exclude Vec/HashMap overhead, shared names, ASTs, retained
prepared handles, catalog/index copies and total simultaneous memory. Every
materialized CTE/SELECT stage has its own bound. Index candidate vectors are
still materialized. Large trusted workloads should set explicit limits and
use process isolation where an all-process memory/time sandbox is required.

QueryCursor streams simple SELECT source evaluation, owns its snapshot and
bindings, and yields errors once. Complex reads use bounded materialization;
is_streaming() exposes the mode. Streaming rows count source/output payload
cumulatively, preserving configured eager scan ceilings. Consume to exhaustion
to observe errors outside the returned LIMIT/OFFSET range; drop to stop work.
The caller may retain every yielded row, which is outside cursor memory control.

BEGIN shares a snapshot until first mutation. In the resident reference
engines, writes may clone the full catalog and commits rewrite the whole file.
In the primary disk engine, read snapshots coexist with one writer as described
above. There is no multiwriter transaction model, network server, encryption
or compatibility promise with SQLite. The release contract and evidence are
tracked in [READINESS.md](READINESS.md).
