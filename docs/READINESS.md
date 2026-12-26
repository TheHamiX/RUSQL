> Primary development API/CLI now use [disk-backed SQL](DISK.md).
> This document's resident catalog/file sections describe the explicit
> `MemoryDatabase` reference engines. Disk storage uses private page roots,
> descriptor recovery and external operators instead.

# Embedded database contract — 0.5

Target accepted on 2026-12-07: finish the existing RUSQL engine as an embedded,
file-backed database. This versioned contract defines the completion boundary;
it does not claim every SQL feature, SQLite compatibility or universal hardware
durability. Implementation ownership and commands are tracked in
[IMPLEMENTATION.md](IMPLEMENTATION.md); fresh results belong in
[VALIDATION.md](VALIDATION.md).

The user expanded the delivery on 2026-12-10 to include integration of the
existing v2 implementation and optional companion crates. That additive profile
is defined in [V2.md](V2.md) and the [integration plan](orchestration/INTEGRATION.md).
The legacy API and the embedded guarantees below remain applicable; v2 snapshot
readers, WAL and page projection have their own documented semantics and limits.

## Delivered feature gates

| Gate | Implemented contract | Regression evidence |
| --- | --- | --- |
| Baseline integrity | Safe Rust, zero dependencies, existing dialect preserved; ASCII-case index identity; hash/general join equivalence | index_names, joins, existing parser/value/DML/schema/prepared suites |
| Compound queries | Flat UNION/UNION ALL left fold; equal width, first-arm names, final named ordering/pages; all-arm validation and output ceilings | compound, execution_limits |
| Interchange | Header/quoted UTF-8 CSV, NULL sentinel, BLOBs, typed defaults; atomic import; schema+data SQL dump and atomic restore | csv, dump, interchange_cli |
| Relational integrity | Column/composite/named keys, CHECK and FK actions; atomic cascades; dependency-aware ALTER/drop; schema/storage replay | constraints, constraint_review, schema_changes, schema_export |
| Query composition | Correlated scalar/EXISTS/IN, derived aliased nonlateral sources, nonrecursive CTEs, INSERT SELECT and WITH DML; full empty-input binding | subqueries, ctes, cursor |
| Recoverable files | Versioned completion/checksum metadata, bounded byte pages, synced whole-file redo journal with row-level deltas, repeatable torn-write recovery, poisoned indeterminate commits, legacy migration, read-only recovery report | storage unit failure/crash tests, recovery, torn_recovery, recovery_report, disk_delta, storage, db health tests |
| Coordination | Disk read snapshots coexisting with one writer across connections and processes (`.pages.lock` presence, `.gate.lock` commit gate, legacy fallback without the gate), MVCC versioned reads and watermark cleanup, opt-in multi-writer connections with typed conflicts; bounded busy/gate waits; lock release on drop/process death; read-only CLI | disk_read_only, disk_mvcc, disk_writers, concurrency, connection_cli, hardening |
| Workload control | Source/output/group/order/DISTINCT/hash payload and row ceilings, modeled work/cancel, simple SELECT streaming cursor and bounded fallback | query_limits, execution_limits, cursor, topk |
| Integrity checks | `PRAGMA quick_check` walks the live disk tree; `PRAGMA integrity_check` validates index contents and local constraints | disk_integrity, pager, disk_store |
| Agent interface | `rusql --agent`/`--mcp` and `rusql::agent::Session`: JSON lines and stdio MCP tools, bounded reads and plans, scoped table and insert-only grants, guarded previews and host approval | agent, agent_protocol.py, agent_review.py |
| Integration | Rust 1.89, formatting, denied Clippy warnings, debug/release/doc suites, executable examples and CLI recovery/interchange smoke; deterministic fuzz/differential/corruption/crash targets with documented seeds; reproducible benchmark profiles with documented seeds and dated reports | VALIDATION.md, FUZZING.md, BENCHMARKS.md and configured CI |

## SQL and integrity rulings

- UNION, INTERSECT and EXCEPT (including the ALL forms) compare complete rows
  by Value equality, including NULL, and retain types without cross-arm
  coercion. Mixed chains fold left to right. Compound ORDER BY accepts unique
  unqualified first-arm output names; local tails and parenthesized compound
  arms are rejected.
- Scalar queries require one column and at most one row; zero rows yields NULL.
  EXISTS validates and normally skips SELECT projections; DISTINCT with OFFSET
  and compound queries with OFFSET retain value evaluation for row-count
  semantics. CTE definitions still materialize. IN/NOT IN follows
  SQL three-valued NULL semantics. Inner names shadow outer names; correlation
  resolves nearest scope. LIMIT/OFFSET remain constant expressions.
- CTEs materialize in declaration order and reject self/forward references,
  including when unused. Derived sources require aliases and cannot correlate.
  Materialized column names must be unique/nonempty. Parser nesting is bounded
  at 64, constructed AST depth at 128 and runtime query nesting at 64.
- Primary keys reject NULL in every component; UNIQUE permits keys containing
  NULL. CHECK succeeds on true/NULL and rejects false; it accepts deterministic
  scalar expressions, without parameters/aggregates/subqueries. Named
  constraints support ALTER ADD/DROP, preserving dependency validation. Canonical
  stored CHECK clauses are limited to 16 MiB and must replay within parser
  nesting bounds; invalid candidates fail before schema publication.
- Foreign keys require a matching complete primary/unique key or unique index.
  Any NULL child component exempts that row. Actions are NO ACTION, RESTRICT,
  CASCADE, SET NULL and SET DEFAULT on update/delete, with bounded cascades.
  Ordinary statements/explicit transactions check references immediately;
  atomic batches defer NO ACTION to final validation, while RESTRICT stays
  immediate. Candidate errors publish no statement changes.
- `PRAGMA` setters accept `= value` and `(value)` forms for `foreign_keys`,
  `case_sensitive_like`, `busy_timeout`, `user_version` and `journal_mode`.
  `foreign_keys` (default ON) and `case_sensitive_like` (default OFF) are
  connection-local booleans; `OFF` disables write enforcement without
  rescanning existing rows, and `LIKE` folds ASCII letters unless
  case-sensitivity is enabled. `busy_timeout` stores a
  non-negative millisecond timeout (NULL leaves it unchanged); `journal_mode`
  reports fixed `wal` and rejects other modes. `user_version` is a 32-bit
  signed, transactional, persisted value (NULL clears to zero), surviving
  rollback/savepoints/atomic batches and writable reopen in the legacy, v2 and
  disk engines and CLI. Connection-local settings reset on reopen/connect;
  unsupported values and unsupported pragmas fail explicitly. Legacy catalog
  serialization emits an optional `USER_VERSION` record when nonzero; v2/disk
  retain it in WAL/checkpoint metadata.
- INSERT SELECT and correlated DML read a statement-start snapshot. Schema
  replay emits foreign references after all tables/indexes; atomic dump restore
  can therefore recreate cyclic relationships before final data validation.
- `INSERT OR REPLACE/IGNORE/FAIL/ABORT/ROLLBACK` and `ON CONFLICT DO NOTHING` /
  `DO UPDATE` apply to PRIMARY KEY and UNIQUE conflicts in all three engines,
  including `INSERT ... SELECT`. `DO UPDATE` exposes the existing row and
  `excluded.*`; targets are plain column lists matching a UNIQUE or PRIMARY KEY
  constraint, and NOT NULL/CHECK constraints plus work limits still apply.
  `FAIL` preserves earlier rows in its statement, `ABORT` rolls back the
  statement, and `ROLLBACK` ends the active transaction. Existing files remain
  readable; no disk format or metadata fields changed.
- `RETURNING` applies to top-level `INSERT`, `INSERT ... SELECT`, `UPDATE` and
  `DELETE` in all three engines with `*`, `table.*`, expressions and aliases
  validated against the target table (top-level aggregates/windows rejected).
  Inserted/updated rows (including defaults, AUTOINCREMENT keys and UPSERT
  updates) and deleted rows are buffered and returned only after all
  modifications, triggers and constraints succeed, with statement-start snapshot
  visibility for subqueries and unchanged returned values by AFTER triggers.
  Trigger bodies reject `RETURNING`; prepared parameters, output/work limits and
  statement/transaction rollback follow the normal statement rules. Existing
  files remain readable; no disk format or metadata fields changed.
- `CREATE TABLE ... AS SELECT` executes the read query first and publishes the
  target only after output names are non-empty/unique and values coerce. Types
  come from source columns/expression inference with a TEXT fallback; empty
  results keep the typed columns and NULLs stay NULL. Query/coercion/output-limit
  failures roll back without a partial table, and CTAS tables persist in
  catalog storage, dumps and schema export.
- `CREATE TEMP/TEMPORARY TABLE` tables are connection-local and shadow main
  tables for unqualified references; `temp.name` and `main.name` (including
  qualified columns and stars) select the namespace. Temp tables support DDL,
  DML, CTAS, indexes, AUTOINCREMENT and PRIMARY KEY/UNIQUE/NOT NULL/CHECK
  constraints, roll back with transactions/savepoints, and reject triggers.
  `PRAGMA table_list` reports the `temp` schema and `table_info`/`index_list`
  resolve the shadow. Temp tables are never serialized to catalog storage, WAL
  checkpoints, snapshots, schema export or dumps.
- `UPDATE ... FROM` uses SQLite's arbitrary-one matching rule: each target row
  is updated at most once from one matching source row. Joins, derived and
  aggregate sources, target aliases, `WHERE`, `ORDER BY`/`LIMIT/OFFSET`,
  `RETURNING`, triggers and constraints are supported; duplicate target/source
  aliases are rejected and self-joins need a distinct source alias. Empty
  sources and unmatched rows affect zero rows, NULL assignments remain NULL,
  and errors, constraint failures, triggers and output limits roll back the
  statement or transaction. No disk format or metadata fields changed.
- `COLLATE BINARY|NOCASE|RTRIM` applies to TEXT comparisons (`=`, `!=`, `<`,
  `<=`, `>`, `>=`, `BETWEEN`, `IN`, `IS`, CASE and join equality), `ORDER BY`,
  `GROUP BY` and index keys; non-TEXT values keep normal order and NULLs remain
  distinct. Column declarations set defaults and postfix `expr COLLATE`
  overrides them (explicit COLLATE, then column collation, then BINARY).
  Unknown names, duplicate column COLLATE and `ON CONFLICT` COLLATE fail
  explicitly; UNIQUE/PK keys compare under their effective collation with NULL
  keys exempt.
- `CREATE [UNIQUE] INDEX` supports deterministic scalar expression keys and
  optional partial `WHERE` predicates (no parameters, subqueries, aggregates,
  windows, `*` or other-table qualifiers). Index maps/page entries normalize
  keys by effective collation, include only predicate-true partial rows, and
  update on INSERT/UPDATE/DELETE/ALTER RENAME/rollback. The planner uses an
  index only with matching expression and collation and, for partial indexes,
  a matching top-level query conjunct; mismatches scan safely. Expression keys
  report cid -2/NULL in `PRAGMA index_info`, DROP COLUMN rejects referenced
  columns, and RENAME rewrites expressions/predicates. Catalog storage keeps
  legacy plain records readable and adds optional `COL` AUTOINCREMENT/COLLATE
  fields, `IDX2` expression/predicate records and `FORMAT` version 2; disk
  layout marker `3` replaces marker `2` (old marker-2 and unmarked hash files
  remain readable through scans and rebuild on first write). Dumps, restores and
  schema export preserve column COLLATE, expression keys and partial WHERE.
- `ANALYZE [table]` persists main-table row counts and per-index equality-prefix
  cardinalities in legacy `STATS` records (`FORMAT 3`) and v2/disk `stats:`
  metadata; DDL removes affected table statistics and DML clears statistics for
  the catalog (including trigger and cascade targets), while transactions and
  savepoints restore them on rollback. The planner uses fresh statistics when
  present and fixed selectivity defaults otherwise. `EXPLAIN QUERY PLAN` reports
  top-level access paths and `EXPLAIN` a compact plan trace without executing
  the inner statement; neither itemizes scalar/IN/EXISTS subquery plans, and
  `EXPLAIN` is not SQLite VM bytecode.
- The cost planner turns indexable `OR` and constant `IN` predicates into index
  unions or short ranges (each OR branch must be indexable, NULL list entries
  are ignored, normalized values are sorted/deduplicated, and NOT IN,
  non-constant, empty or scan-only branches scan). Eligible single-table SELECTs
  whose projection, WHERE, GROUP BY, HAVING, ORDER BY and LIMIT/OFFSET
  expressions reference only columns of a simple BINARY non-partial index read
  covering index entries and leave uncovered columns NULL; NOCASE/RTRIM,
  expression, partial and digest-marked indexes fall back to ordinary probes.
  Disk joins order inner-join steps before the next LEFT JOIN barrier by
  estimated probe/scan cost, keep original order for unqualified ON columns,
  and use equality index probes only with binary comparison collations. Full
  predicates and ON conditions always recheck, join-pair budgets still count
  candidates, and final columns are restored to SQL order; without ORDER BY,
  row order follows execution order.
- `INSTEAD OF INSERT|UPDATE|DELETE` triggers can target views in the memory,
  v2 and disk engines. `BEFORE`/`AFTER` require tables and `INSTEAD OF`
  requires existing views; `UPDATE OF` and `WHEN` validate against view output
  columns. View DML requires a matching trigger and maps `INSERT` lists onto
  output columns (omitted columns are NULL), supports `INSERT ... SELECT`,
  `UPDATE` with WHERE/ORDER BY/LIMIT/OFFSET/aliases, and `DELETE` with
  WHERE/ORDER BY/LIMIT/OFFSET; `RETURNING` returns the view `NEW`/`OLD` row.
  View columns are output metadata with no defaults, constraints or value
  coercion; `UPDATE ... FROM` and conflict clauses are rejected on views.
  Triggers fire per view row with NULL `INSERT` OLD / `DELETE` NEW columns,
  nest across tables and views, and hit the 64-level depth error on recursion.
  `DROP VIEW` drops its triggers; trigger targets are validated when catalog
  storage loads. `schema_sql`/`.schema` and `dump_sql`/`.dump` include triggers
  (dumps after table rows), and disk restore parses trigger bodies as one
  statement. No disk format or metadata fields changed.
- Window frames add `GROUPS` and `EXCLUDE` (`NO OTHERS`, `CURRENT ROW`, `GROUP`,
  `TIES`) beside `ROWS`/`RANGE` in the memory, v2 and disk engines. Peers use
  all ORDER BY values and GROUPS offsets count peer groups. `FILTER (WHERE
  expr)` applies to aggregate calls and aggregate window functions, skipping
  rows whose predicate is not true; scalar and ranking calls reject FILTER and
  ranking functions ignore frames. `date`, `time`, `datetime`, `julianday`,
  `unixepoch`, `strftime` and `timediff` support ISO-8601, Julian and Unix
  time values plus documented modifiers; invalid values or modifiers yield
  NULL. JSON scalar functions (`json`, `json_array`, `json_object`,
  `json_extract`, `json_insert`, `json_replace`, `json_set`,
  `json_array_insert`, `json_remove`, `json_patch`, `json_pretty`,
  `json_quote`, `json_type`, `json_valid`, `json_error_position`,
  `json_array_length` and `jsonb_*` variants) parse RFC-8259/JSON5 input,
  return SQLite-style values/NULLs and throw errors for malformed JSON,
  invalid paths and non-JSONB BLOBs. Binary functions accept SQLite JSONB and
  the earlier RUSQL envelope and emit SQLite JSONB. Both `->` and `->>` and
  JSON/JSONB group aggregates are supported. `localtime` and `utc` assume UTC.
  See [the disk upgrade notes](DISK.md#file-compatibility-and-migration).

## Compatibility and operational limits

The Rust library, SQL scripts/stdin and interactive shell remain supported.
New public Statement/Expr/constraint variants may require exhaustive-match
updates. Catalog gained a constraints and autoincrement map; `ColumnDef` gained
an autoincrement flag, `Join` gained natural/using fields, UPDATE/DELETE gained
ORDER BY/LIMIT/OFFSET fields, and `Statement::Values` is new. Use Default-based
construction when adding fields to struct literals. QueryLimits' byte field also requires
updating older struct literals. New options, controls and cursor APIs are
additive. `Statement::Insert` and `Statement::InsertSelect` gained optional
`or_conflict` and `on_conflict` fields for the new clauses, and
`Statement::Insert`, `Statement::InsertSelect`, `Statement::Update` and
`Statement::Delete` gained a `returning` field (empty when absent).
`Statement::CreateTable` and `Statement::CreateConstrainedTable` gained a
`temporary` field, `Statement::CreateTableAs` is new, and `Statement::Update`
gained `alias` and `from` fields; `Catalog` gained a connection-local `temp`
namespace (`TempCatalog`) and a `user_version` field. `ColumnDef` gained
`collation`, `Expr` gained
`Collate`, `IndexDef` gained `keys`/`where_clause`, and `Statement::CreateIndex`
gained `keys`/`where_clause` fields. `TriggerTiming` gained `InsteadOf` for view
triggers, so exhaustive matches need the new arm. `Expr::Function` and
`WindowExpr` gained a `filter` field, `WindowFrame` gained `exclude`, and
`WindowFrameUnits` gained `Groups`, so struct literals and exhaustive matches
need updates. Constructing these literals
requires the new fields. See the README for supported syntax and API examples.

New saves retain the first RUSQL line and add a version 1 envelope/constraint
records. Existing plain files load and migrate on successful save; old binaries
cannot read new files. Keep a backup before migration. CRC-32 is accidental
corruption detection, not authentication. Storage remains whole-file and
in-memory; a bounded byte-page cache does not make it a disk-resident B-tree.
[STORAGE.md](STORAGE.md) defines commit/recovery/platform behavior, including
legacy-header truncation ambiguity and indeterminate errors.

Connection locks are advisory and live for the connection lifetime. The
primary disk engine provides MVCC read snapshots: read-only connections and
`snapshot()` readers coexist with one live writer, pin one committed root and
never block its commits; in-place page reuse is skipped while any read snapshot
is alive. One writer is admitted at a time, so concurrent write transactions
and write-write merging are still absent. The resident `MemoryDatabase`
reference engines keep shared-reader/exclusive-writer locks. Trusted
directories and cooperating callers remain required. Work/payload limits are
not all-process memory or wall-clock quotas; complex queries/CTEs materialize,
and index candidates/catalog copies retain memory. Cursors expose their mode.
See [HARDENING.md](HARDENING.md) for the exact budget and cancellation model.

Version 0.4.0 extends this contract with the work delivered after 0.3.0:
INTERSECT/EXCEPT and the ALL forms, recursive CTEs, savepoints, window
functions with ROWS/RANGE frames, GROUP BY/ORDER BY ordinals and aliases, type
parameters, AUTOINCREMENT, HAVING aliases, NATURAL JOIN/USING, UPDATE/DELETE
ORDER BY/LIMIT, standalone VALUES, read-only views, introspection
pragmas, row triggers, ATTACH/DETACH, ordered composite/range disk indexes with
a cost-based planner, in-place page reuse, incremental commits, read-only
SQLite 3 file import, SQLite-style API helpers, sqlite3-style CLI dot commands,
SQLite-style expressions and scalar functions, more read-only pragmas and
`.mode column`. Version 0.5.0 extends the contract with
`COLLATE BINARY|NOCASE|RTRIM`, expression and partial indexes, `RETURNING`,
`INSERT OR ...` and `ON CONFLICT` upserts, `CREATE TABLE ... AS SELECT`,
temporary tables, `UPDATE ... FROM` and `INSTEAD OF` triggers on views,
including trigger-aware schema and SQL dumps. Existing files remain readable
and no disk format version changed. Unreleased work after 0.5.0 adds GROUPS and
EXCLUDE window frames, aggregate and window FILTER clauses, the remaining built-in
window functions, seven date/time and
JSON scalar functions, JSONB interchange, JSON aggregates, operators and
table-valued functions, packed disk pages with batched writes and
reclaimed private pages, real `integrity_check`/`quick_check` tree and index
verification, `WITHOUT ROWID` and `STRICT` SQLite import, an interactive disk
shell with filtered schema and dump commands, and the local agent interface
behind `rusql --agent`, `rusql --mcp` and `rusql::agent::Session` (JSON lines or
stdio MCP tools, scoped table and insert-only grants, guarded write previews and
optional host approval; see [AGENTS.md](AGENTS.md)),
planner OR/IN index unions, covering index-only reads and cost-ordered disk
joins with collation-safe equality probes, deterministic fuzz, property and
differential targets for lexer/parser, SQL evaluation, WAL/page decoders,
SQLite import, transactions, resource limits, concurrency, corruption/crash
and path/symlink security (documented seeds in [FUZZING.md](FUZZING.md)), a
reproducible disk benchmark suite with a SQLite comparison and dated
single-host reports ([BENCHMARKS.md](BENCHMARKS.md), which claims no
speedup), and
PRAGMA setters for
`foreign_keys`, `case_sensitive_like`, `busy_timeout`, transactional persisted
`user_version` and fixed `journal_mode` reporting (legacy saves add an optional
`USER_VERSION` record only when nonzero).
Replication, network server protocols, multiple concurrent writers and full
SQLite SQL/API/file compatibility remain outside the contract; remaining
SQLite gaps are listed in [ROADMAP.md](ROADMAP.md). Each new capability keeps
its own tests and documented limits.

## Verification scope

Source and fresh execution are authoritative. graphify output predates these
changes and is not conformance evidence. Local validation runs on Linux; the
macOS/Windows CI matrix remains configured and must run on those hosts before
claiming verified behavior there. Subprocess crash tests establish behavior at
the exercised boundaries, without simulating every hardware/filesystem failure.
No test-suite percentage is presented as a universal database-completeness score.
