# Security, performance and concurrency

## File ownership

`Database::open` acquires a nonblocking exclusive OS lock on a persistent
`<database>.lock` sidecar before loading the catalog. A competing connection,
including another process, receives an error. The handle owns this lock until
it is dropped or a successful `save_as` moves it to another destination.
The OS releases the lock after a process exits, including a crash; the empty
sidecar remains and must not be deleted while connections may be active.

Parent directories are canonicalized. Database symlinks are rejected. Use a
private, trusted directory: advisory locks do not prevent other programs from
editing files, and hard-link aliases or untrusted directory replacement are
outside this coordination contract. Low-level `Catalog::save_to` does not acquire
connection locks. There is no WAL or MVCC. For threads, share one `Database` behind
`Arc<Mutex<Database>>`, holding the guard across an entire transaction or using
`execute_atomic` under one guard. Separate files can be used independently.

## Input bounds

`Limits::default()` allows 16 MiB of SQL per batch and 256 MiB of storage input.
SQL is checked before tokenization in both `execute_sql` and `execute_atomic`.
Storage reads stop after the configured bound plus one byte, rejecting excess
input before deserialization. Only regular database files are accepted.

```rust
use rusql::{Database, Limits};
let limits = Limits {
    max_sql_bytes: 1024 * 1024,
    max_storage_bytes: 64 * 1024 * 1024,
};
let mut db = Database::with_limits(limits);
db.execute_sql("SELECT 1")?;
// File-backed equivalent: Database::open_with_limits("app.db", limits)?;
# Ok::<(), rusql::Error>(())
```

These are input byte bounds, not total memory, row, CPU or query-intermediate
quotas. Direct parser/executor APIs and constructed ASTs bypass SQL byte bounds.
Applications accepting untrusted queries need additional isolation and workload
controls. Data is not encrypted and the engine provides no authentication.

## Query source budgets

`QueryLimits` separately controls SELECT source construction. Defaults allow at
most **100,000 source/intermediate rows** and **64 MiB of value payload** at
each source/join stage, plus **1,000,000 attempted nested-loop join pairs**
across a SELECT. A rejected `ON` predicate still consumes a pair attempt. Eligible
equality joins use hashing but charge the full potential pair count. A LEFT
JOIN's unmatched output consumes a row slot and retains the left-side payload;
the added NULL values contribute zero bytes. Base/index candidate
rows are counted before scopes are constructed and charged bytes as each scope
is built; each join output is checked before growing the next stage.

```rust
use rusql::{Database, QueryLimits};
let mut db = Database::new();
db.set_query_limits(QueryLimits {
    max_intermediate_rows: 10_000,
    max_join_pairs: 50_000,
    max_intermediate_bytes: 8 * 1024 * 1024,
});
db.execute_sql("SELECT 1")?;
# Ok::<(), rusql::Error>(())
```

Each SELECT gets a fresh budget. The executing database's configuration applies
to plain SQL, direct AST execution, existing prepared handles and atomic batches.
Low-level `exec::execute_stmt` uses the default budget. Exhaustion returns an
error; the connection remains usable. Ordinary batches keep earlier successful
statements, while `execute_atomic` restores the prior state, including within an
active transaction. Zero limits are valid; a SELECT without FROM needs one source
row. Raise limits explicitly when a trusted workload needs larger sources.

These budgets count source rows, join pairs and the payload bytes of the values
held in each stage, not elapsed time. Text and blob contents count fully,
integers/reals count 8 bytes, booleans count 1 and NULL counts zero, so wide values
hit the byte limit even under
the row limit. Shared table/column names and per-value overhead are not counted,
making the byte figure a lower bound on real memory use. Projected results,
grouping, functions, sort keys, right-side hash-join key copies and index candidate construction can consume
additional memory or work. COUNT and LIMIT do not bypass source
limits. ORDER BY with LIMIT keeps at most OFFSET + LIMIT sort entries (capped by
the actual row count), but the executor still materializes source and projected
rows and evaluates all sort expressions. A huge OFFSET can require full sort
retention. These controls are not a complete sandbox for untrusted SQL.

## Snapshot costs

Committed and transaction catalogs use `Arc` snapshots. `BEGIN` shares the
committed catalog without copying rows or indexes; SELECT preserves sharing.
The first mutation clones a shared catalog through `Arc::make_mut`. Rollback
discards the transaction snapshot. Atomic batches retain their previous state
until all statements and persistence succeed. Writes still clone a whole
catalog when shared and file commits still serialize the whole database.
Batch writes with `execute_atomic` or explicit transactions to reduce disk writes.

Rust 1.89 or newer is required for standard-library file locking. No external
dependencies or unsafe code were added. Existing storage files remain compatible.
