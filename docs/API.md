# Frozen public API (1.0)

The supported Rust surface is:

- `rusql::Database` (disk engine alias of `rusql::v2::disk::Database`) with
  `open`, `open_existing`, `create_new`, `open_read_only`, `connect`, `snapshot`,
  `execute_sql`, `execute_batch`, `execute_atomic`, `query`, `query_params`,
  `prepare`, `execute_prepared`, `begin`, `commit`, `rollback`, `savepoint`,
  `rollback_to_savepoint`, `release_savepoint`, `checkpoint`, `import`, `export`,
  `vacuum`, `backup`, `restore_backup`, `verify_storage`, `verify_storage_file`,
  `recovery_report`, `recovery_report_file`, `oldest_pinned_commit_seq`,
  `active_writers`, `snapshot_metrics`, `resource_stats`, `dump_sql`,
  `restore_sql`, `schema_sql`, `analyze_query`, `analyze_query_named`, `branch`,
  `branch_at`, `commit_group`; `Snapshot::analyze_query`, `Snapshot::branch`.
- `rusql::analysis` (`QueryAnalysis`, `PlanStep`, `QueryCounters`,
  `IndexSuggestion`), `rusql::v2::branch` (`Branch`, `BranchDiff`, `RowChange`,
  `AuditEntry`) and `rusql::sdk` (`ConnectOptions`, `Migration`, query helpers).
- `rusql::MemoryDatabase` for the explicit in-memory reference engine.
- `rusql::{Value, Row, QueryResult, PreparedStatement, QueryCursor}`.
- `rusql::{DatabaseOptions, DatabaseError, DatabaseResult, ErrorKind,
  ResourceLimits, ResourceStats, ExecutionLimits, QueryLimits, CancellationToken}`.
- `rusql::storage` low-level contract types (`wal`, `pager`, `verify`, `fault`,
  `recovery`) and `rusql::agent` (`Session`, `Policy`, `Access`, `Change`,
  `Review`, `RowFilter`, `ColumnPolicy`, `SessionAudit`; session `audit_log`,
  row filters, column masking/hiding, write quotas, commit rate limits,
  wall-clock deadlines and `serve_mcp_http`).

Deprecation policy: additive changes only in 1.x; removals or signature changes
require a major release. New options fields are additive and default to the
previous behavior. The core crate stays dependency-free and `#![forbid(unsafe_code)]`.

## Error catalogue

| ErrorKind | Meaning | Retryable |
| --- | --- | --- |
| `Sql` | SQL syntax/semantic/constraint error | no |
| `NotCommitted` | transaction rolled back or not published | no |
| `OutcomeUnknown` | crash/IO left commit outcome uncertain; reopen required | no (verify after reopen) |
| `Busy` | another writer or lock holder is active | yes |
| `RetryConflict` | multi-writer first-committer-wins conflict | yes, after rollback |
| `Corruption` | checksum/format/invariant violation | no |
| `ResourceLimit` | configured row/byte/work budget exceeded | yes, with wider limit |

`DatabaseError` carries `kind`, `message` and optional `tx_id`.
