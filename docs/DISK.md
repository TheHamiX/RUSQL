# Disk-authoritative SQL

Use `rusql::Database` (also `DiskDatabase` / `v2::Database`) and the default `rusql` CLI
for persistent databases larger than process memory. Rows, row identities,
secondary index entries, transaction changes and blocking query results stay in
page or scratch files. RAM holds schema/metadata, the configured page cache,
bounded sort runs/merge readers and individual decoded records. No SQL operation
reconstructs a row-bearing Catalog or falls back to the resident reference engine.

```sh
cargo run --release -- app.disk --atomic -f examples/embedded.sql
cargo run --release -- app.disk -e "SELECT * FROM projects"
# These aliases select the same disk engine:
cargo run --release --bin rusql-v2 -- app.disk -e "SELECT COUNT(*) FROM projects"
```

The enhanced dialect includes joins, aggregates, GROUP BY/HAVING, DISTINCT,
ORDER BY, compounds, nonrecursive CTEs, nonlateral derived sources, correlated
subqueries, constrained DML and supported ALTER operations. SQL binding and
scalar semantics are shared with the reference engine. Temporary disk
relations preserve stable ordering and expression/error phases; a cursor can
spool to disk before delivering its first row. Streaming refers to bounded RAM
and incremental output, not a promise of zero startup work.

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
`bulk_insert` accepts a fallible iterator without retaining all input rows.
`connect` shares the coordinator; `snapshot` pins an immutable disk root.
One writer is admitted at a time while earlier snapshots remain readable.
Statement and atomic rollback restore private roots and schema frontiers.
Metadata is bounded and transactional; snapshot metadata borrows its bounded
schema snapshot. Column/table identities and live row IDs survive reopen.

## Files and durable publication

The path is a small root journal. `.pages` contains immutable COW pages;
`.checkpoint` contains a compact descriptor and `.pages.root` is a redundant
manifest. Keep journal, checkpoint and page file together. Copying one live
file independently is not a backup. Use `export` for a consistent exact snapshot.
Pages are synced before the root descriptor WAL is appended/synced. That WAL
sync decides commit. Manifest failure afterward preserves the successful receipt
and fences writes until reopen; uncertain WAL writes return OutcomeUnknown.
Recovery streams journal records and retains the last valid root descriptor.
Checkpoint rotates descriptors without serializing all rows. Old roots retain
the page-file lease; append-only pages are never reclaimed from pinned readers.

## Migration and export

Formats are explicitly selected by their headers; legacy and old v2 files are
not silently overwritten or reinterpreted. Use a fresh destination:

```sh
rusql-disk new.disk --import old.db --checkpoint
rusql-disk new.disk --export exact.snapshot
rusql-disk copy.disk --import exact.snapshot
```

`DiskDatabase::import` accepts legacy RUSQL text/envelopes, old v2 RUSQLW2
checkpoint/WAL streams with R2B1/R2B2 records, or exact RUSQLX1 snapshots.
It verifies framing/checksums, streams rows into one private root, rebuilds
indexes and validates final constraints. Old v2 identities, exact REAL bits,
metadata and acknowledged sequence are preserved. Legacy files have no stable
identity/transaction sequence, so new identities are allocated. A synced
`.migration-incomplete` marker prevents opening partial destinations; a failed
migration preserves the source and requires a new destination for retry.
`migration::export_legacy` offers streamed legacy text when metadata is absent;
use the exact portable export when identities or metadata must be retained.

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

Set `RUSQL_TEMP_DIR` to an existing trusted directory on a disk filesystem when
the host default temporary directory is tmpfs. The same location is used by
blocking operators, cascade demand stores and atomic CLI output. File and
iterator leases clean scratch on normal completion/error/drop; abrupt process
exit can leave scratch directories for offline cleanup. The permanent page file
is append-only and can grow after rolled-back/updated/deleted data; online page
reclamation is not implemented. Export/import to a fresh destination provides
bounded-memory offline copying of live rows while preserving the old database
and its pinned snapshots. Disk space, I/O cost and one-writer contention remain
real resource constraints. Joins and FK probes can use repeated scans and have
high work cost even though memory stays bounded.

Persistent storage currently requires Unix directory sync. Linux hard-memory,
crash/failure and correctness evidence is recorded in
[the acceptance contract](orchestration/disk-acceptance.md) and worker reports.
Windows/macOS runtime behavior is not established by Linux tests.
`MemoryDatabase` and `v2::MemoryDatabase` are explicitly resident reference
implementations. Their CLI runners are `rusql-memory` and `rusql-memory-v2`.
They provide comparison/format fixtures and are never a fallback for primary SQL.
The project is under development; primary names deliberately select disk storage.

## Streamed CSV and SQL

`import_csv(table, Read)` uses bounded CSV records and one statement savepoint;
`export_csv(table, Write)` writes a pinned snapshot one row at a time.
`dump_sql(Write)` emits schema, indexes, constraints and rows incrementally;
`restore_sql(Read)` splits bounded statements into one atomic restore, validating
final foreign keys so cycles can be restored. Late parse/data/I/O failures restore
the earlier private root. Total streams may exceed RAM and SQL-statement limits.
Each CSV record and each SQL statement still obeys `limits.max_sql_bytes`.

CLI equivalents are `--import-csv TABLE PATH`, `--export-csv TABLE PATH`,
`--dump PATH` and `--restore PATH`; `-` selects stdin/stdout. File exports use
fresh private files and remove an incomplete output on ordinary failure.
SQL/CSV interchange retains documented typed values; exact portable `export`
also retains identity frontiers, metadata, sequence and individual REAL bits.
