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
