# Production guide

## Opening a database

Open the primary disk engine with `rusql::Database::open(path)` (single writer
lease) or `open_multi_writer` / `connect()` for concurrent staging. Keep one
directory per database and never edit live sidecars by hand.

## Durability

- `PRAGMA synchronous=FULL` (default) syncs data pages and the WAL commit
  frame before acknowledging a commit.
- `PRAGMA synchronous=NORMAL` keeps page syncs but lets the WAL commit sync be
  deferred; on power loss recent commits can be lost, but recovery remains
  consistent (torn tail is truncated).
- `PRAGMA synchronous=OFF` skips both data and journal syncs; only process
  crash consistency is guaranteed.
- `PRAGMA journal_mode` reports `wal`; `PRAGMA wal_checkpoint` forces a
  checkpoint on an otherwise idle connection.
- Connections sharing one `Database` can call `Database::commit_group(&mut
  [&mut first, &mut second])` to publish independent transactions with one WAL
  sync; each connection's transaction still commits atomically and receipts
  return only after the shared sync.
- `rusql DB --verify-storage` and `--recovery-report` are read-only diagnostics
  that never take owner locks.

## Backups and upgrades

1. Stop writers or rely on `Database::backup` / `rusql DB --backup OUT` which
   pins a consistent snapshot while writers continue.
2. Verify with `Database::verify_storage_file` or by importing into a fresh
   path (`Database::import`).
3. Restore with `Database::restore_backup(BACKUP, FRESH_PATH)`.
4. For format upgrades use `rusql-migrate --dry-run` first, then migrate to a
   fresh file and verify before switching over.

## Pooling and connections

`Database::connect()` creates independent connections sharing one owner and
coordinator (`active_writers`, `PRAGMA active_writers`). A pool should keep one
`Database` handle per file and hand out `connect()` handles; drop writers
before `checkpoint()` or `vacuum()`.

## Troubleshooting

| Symptom | Action |
| --- | --- |
| `ErrorKind::Busy` | another writer holds `NAME.lock`; retry with `busy_timeout` |
| `ErrorKind::OutcomeUnknown` | reopen the database and check `verify_storage` |
| `ErrorKind::RetryConflict` | rollback and retry the transaction |
| `ErrorKind::Corruption` | restore from backup; inspect with `--verify-storage` |
| stale manifest note | next writable open or checkpoint repins it |
