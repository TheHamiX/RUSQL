# Changelog

## 1.0.0 - 2026-12-25

- **Upgrade notice.** Back up the database before writing with this release. The reader accepts earlier row, page and journal formats; earlier binaries cannot read newly written packed pages, versioned row/index records (`MVC1`) or row-level delta journal frames (`DPR2`). [Migration procedure](docs/DISK.md#file-compatibility-and-migration).
- Add `PRAGMA synchronous=FULL|NORMAL|OFF` (FULL default), `PRAGMA wal_checkpoint` and a group-append WAL primitive; document the crash windows in the production guide.
- Add online `Database::backup`, `backup_incremental`, `verify_backup`, `restore_backup` and CLI `--backup` / `--restore-backup`.
- Add the `rusql-migrate` standalone tool with dry-run, verification and in-place rollback copies, plus PostgreSQL/MySQL SQL dump import (`v2::disk::dump_import`).
- Add the official Rust SDK facade (`rusql::sdk`), Python SDK (`sdk/python`), Node.js SDK (`sdk/node`), `rusql-server` TCP/HTTP server doc and browser GUI (`gui/index.html`).
- Publish the format specification (`docs/FORMAT.md`, `PRAGMA format_version`, committed golden generation fixtures), platform matrix, frozen API/error catalogue, threat model, production guide, CLI completions and man page.
- Add the large-dataset generator/test, soak workflow, optional DuckDB benchmark driver and AI-assisted schema migration assistant.
- Add agent API version marker, `schema_context` and `counters` ops; keep the MCP tool annotations.
- Add structured query analysis (`rusql::analysis`, `Database::analyze_query`/`Snapshot::analyze_query`, agent `analyze`) with plan steps, estimates, actual rows, costs, per-statement counters and index suggestions (`tests/query_analysis.rs`).
- Add agent row filters, column masking/hiding, write quotas, commit rate limits, session wall-clock deadlines and an append-only session audit log (`tests/agent_policies.rs`).
- Add snapshot branches (`rusql::v2::branch`): fork at a commit sequence (or from a pinned snapshot), stage SQL atomically, inspect a row-level diff, approve and commit into main with conflict detection or discard, with an audit trail (`tests/branching.rs`).
- Close SQL gaps: timezone-aware `localtime`/`utc` modifiers using `TZ`/TZif, hidden `json`/`root` JSON table-function columns, `WITHOUT ROWID`/`STRICT` creation using the documented native layout, `PRAGMA synchronous=FULL|NORMAL|OFF`, `PRAGMA wal_checkpoint` and `PRAGMA format_version`.
- Extend MCP with resources, prompts, progress notifications and `Session::serve_mcp_http` alongside stdio; keep host approval and cancellation tests (`tests/agent.rs`, `tests/agent_protocol.py`, optional `tests/mcp_sdk.py`).
- Add MCP client elicitation: when a stdio client advertises `elicitation`, `rusql_commit` sends `elicitation/create` with the affected preview row count and publishes only after an `accept` decision; declining/discarding answers with `approval_denied` and rolls the preview back (`tests/agent.rs`).
- Add WAL group-sync coalescing and `Database::commit_group` for connections sharing one database: independent transactions publish with one journal sync while receipts wait for it (`tests/disk_writers.rs`); document the `synchronous` crash windows in `docs/GUIDE.md`.
- Speed up row decoding and batch construction: `packed::Reader::values_into`/`decode_row_into` reuse row buffers in ANALYZE scans and repeated decodes, and `Batch::from_rows` classifies and fills typed columns in fewer passes; add buffer-reuse coverage in `src/storage/packed.rs` and benchmark reproduction notes in `docs/BENCHMARKS.md`.

- **Upgrade notice.** Back up the database before writing with the unreleased code. The reader accepts earlier row, page and journal formats; earlier binaries cannot read newly written packed pages, versioned row/index records (`MVC1`) or row-level delta journal frames (`DPR2`). [Migration procedure](docs/DISK.md#file-compatibility-and-migration).
- Cut durable write amplification for updates, deletes and per-statement commits: commits record sorted row-level record deltas in variable-size `DPR2` journal frames (falling back to the 44-byte `DPR1` root record for large transactions), shadow-page writes update only changed page regions, and ordinary commits defer the redundant `.pages.root` manifest to checkpoints, clean close and writable opens. The storage verifier detects malformed deltas as `root.delta`; Full durability still syncs pages before the WAL commit decision and recovers committed roots across torn frames and crashes. Existing DPR1 files remain readable; add `tests/disk_delta.rs` and update contract, recovery and manifest-fault coverage.
- Add MVCC versioned rows and index entries keyed by commit sequence (`MVC1` records, marker keys `[5]`/`[6]`), fixed-snapshot reads, tombstone-safe index probes, and watermark-based cleanup of versions no live snapshot, cursor, read-only reader or writer base can reach. `BEGIN`/`COMMIT`, savepoints and rollback semantics are preserved; `Database::oldest_pinned_commit_seq()`, `Snapshot::oldest_pinned_commit_seq()`, `Database::snapshot_metrics()` and `PRAGMA oldest_pinned_commit_seq` expose the oldest pinned sequence. Existing files remain readable and are upgraded on first versioned write; earlier binaries cannot read upgraded files, so keep a backup or use `--export` first. Add `tests/disk_mvcc.rs` covering long-lived readers, update/delete chains, rollback/savepoints, checkpoint/reopen, rollback/GC, integrity checks and differential parity with the resident and legacy reference engines. Page/node framing, WAL layout and verifier invariant names are unchanged.
- Harden crash recovery for torn and reordered writes: extend deterministic fault injection with partial-sector writes, torn WAL frames, dropped and reordered fsyncs, short/zero/disk-full writes and process exits during recovery at every publication boundary, and add the read-only recovery report (`Database::recovery_report()`, `Database::recovery_report_file(path)` and `rusql DATABASE --recovery-report`) showing replayed frames, commit sequences, torn tails and planned truncations. Trailing corrupt WAL frames are accepted as torn tails and truncated to the committed prefix; tests assert recovered state equals a clean run and passes the storage verifier. No on-disk format changed.
- Add opt-in concurrent writers for disk connections (`Options.multi_writer`, `Database::open_multi_writer`, `Database::create_new_multi_writer`): independent `connect` connections stage on private roots and serialize commits with first-committer-wins conflict detection. Disjoint row, index, schema and metadata changes rebase and merge onto the current root with version records tagged by the final commit sequence; overlapping changes return typed `ErrorKind::RetryConflict`/`StorageErrorKind::Conflict` without waiting and publish nothing. The default single-writer lease and `Database::begin_single_writer()` remain available, `Database::active_writers()` and `PRAGMA active_writers` expose the active writer count, and an explicit checkpoint rejects the calling connection's active transaction or returns `Busy` for another active writer. No new sidecar, lock mode or on-disk format; add `tests/disk_writers.rs` and the seeded `concurrent_writers_stress_target` in `tests/fuzz_stress.rs`.
- Allow disk read snapshots to coexist with a live writer across connections and processes. Readers pin a committed root while the writer appends new pages; journal recovery, WAL frame append/sync and checkpoint rotation serialize with a short `.gate.lock` commit gate, and in-place page reuse is skipped while any snapshot holds the shared `.pages.lock` so old versions stay intact. Databases without `.gate.lock` (written by older binaries) keep the legacy shared-owner-lock read mode. Read-only opens still never create or repair files. Pages pinned by read snapshots stay on disk until `vacuum`. No page or journal format changed; writable disk opens create the `.gate.lock` sidecar, and export/migration path checks reserve it.
- Reuse foreign key checks across connections, autocommits and agent previews on the same verified disk generation. Plain inserts skip unrelated tables on first use. Deferred changes still get a full check before commit.
- Add the storage engine contract in `docs/STORAGE-CONTRACT.md` and a read-only verifier: `Database::verify_storage()`, `Database::verify_storage_file(path)` and `rusql DATABASE --verify-storage` walk the journal, checkpoint, page file, root manifest and live free list without creating, truncating or repairing anything, and name every violated invariant (`wal.*`, `checkpoint.*`, `root.*`, `pages.*`, `page.*`, `manifest.*`, `owner.*`, `free.*`). A torn journal tail, trailing page bytes and a missing manifest are notes; everything else fails the check. `tests/storage_contract.rs` corrupts each invariant and asserts the verifier identifies it. No disk format changed.
- Add `Session::open_reviewed` for host approval of the exact staged changes. Inspect scoped before and after snapshots and reject a commit across JSON lines and MCP. Include a runnable MCP host example.
- Separate readable and writable tables for agent sessions with `--write-table` and limit mutations to plain inserts with `--insert-only`. Expose the grants in JSON and MCP schema results.
- Check agent row counts before applying a mutation. Stop on the first excess match and reject impossible INSERT and CREATE counts before execution.
- Reuse unpinned private pages after transaction rollback and discarded agent previews. Keep older low-level transactions readable until they close.
- Seek bounded primary-key pages forward and backward, including key-only reads and EXPLAIN. Allow agents to reject pages, plans and schema responses from a different commit sequence.
- Read the highest live integer primary key with a reverse page scan when allocating disk AUTOINCREMENT values. Preserve IDs generated by nested triggers across multi-row statements.
- Batch disk schema edits, rebuild only changed index slots and avoid scanning unrelated tables for isolated schema changes.
- Expose the same agent policies over local MCP stdio. Advertise only permitted tools, support cancellation and test both discovery and legacy initialization.
- Add opt-in agent write previews, exact row-count guards, batch parameters, create-only schema access and single-use commit receipts. Discard unpublished changes on errors and disconnects.
- Add `rusql --agent DATABASE` and `rusql::agent::Session` for bounded JSON schema discovery, parameterized reads and query plans. Limit visible tables at startup and stop simple scans after the requested prefix.
- Add shared, file-level read-only disk snapshots and writable existing-only opens. Readers leave recovery tails and manifests untouched.
- Read persistent inputs for temporary tables from the disk statement snapshot. Preserve CTE visibility and table shadowing without copying the database into memory.
- Bound memory for persistent `CREATE TABLE AS SELECT` when output types need inference. Reuse the completed result for batched writes and leave unrelated physical indexes untouched.
- Fix CSV and bulk imports into a temporary table that shadows a persistent table. Apply AUTOINCREMENT to streamed rows and preserve its counter across savepoint rollback. Release the implicit writer after a failed page write.
- Add `json_each`, `json_tree`, `jsonb_each` and `jsonb_tree` in FROM and JOIN clauses, including correlated arguments, optional paths, views and prepared statements. Rust callers building `ast::TableRef` or `ast::Join` literals must supply the new `arguments` field. Use `arguments: None` for a named table.
- Add an interactive disk shell, filtered `.schema` and `.dump` commands and a shared incremental statement reader for scripts and restore. Preserve multiline triggers and enforce the eight-level `.read` nesting limit.
- Spill window partitions, peer boundaries and result columns in bounded batches while preserving original ordinals and SQL frame semantics.
- Add `PRAGMA foreign_key_check`, align `foreign_key_list` IDs with SQLite and apply parent collations to foreign-key checks and actions. A referenced key must be unconditionally unique under the declared column collations. Before upgrading, replace any partial or expression index used as the sole proof of parent uniqueness.
- Import SQLite `WITHOUT ROWID` and supported `STRICT` definitions into native tables. Restore signed `user_version` values, primary-key column order and defaults for older records.
- Batch repeated single-row writes across prepared statements, atomic scripts and restores, including secondary indexes and AUTOINCREMENT. Preserve per-row errors, snapshot isolation and savepoint rollback.
- Pack short values inline, batch page changes and reuse decoded nodes. Cache parsed statements and committed schemas, stop index probes at range boundaries, reduce writes for unchanged indexes and choose selective driving tables for eligible inner joins.
- Verify the live disk tree in `PRAGMA quick_check` and verify index contents and local constraints in `PRAGMA integrity_check`. Preserve checkpoint roots during page reuse.
- Add `percent_rank`, `cume_dist`, `ntile`, `lag`, `lead`, `first_value`, `last_value`, `nth_value`, `total`, `group_concat`, `string_agg`, JSON operators and text and binary JSON group functions. Add SQLite differential tests.
- Exchange SQLite JSONB, retain the legacy envelope reader, preserve numeric text through JSON serialization and handle deep paths without cloning subtrees. Upgrade JSON-dependent expression indexes transactionally.
- Add a reproducible disk benchmark suite in `examples/bench_suite.rs` with a standard-library SQLite comparison in `benchmarks/sqlite_driver.py` and a dated-report workflow in `.github/workflows/benchmark.yml`. Workloads cover sequential and random point reads, index scans, joins, aggregates, sorting and window functions, plus insert, update, delete, per-statement durable commits, checkpoint, recovery from a copied database and log, vacuum, export and import, all against identical seeded datasets with documented seeds and `smoke`/`ci`/`local` profiles. Reports publish throughput, P50/P95/P99 latency, write volume, write amplification, disk usage, page-cache hit ratio and cross-engine checksums; percentiles come from raw samples, checksums chain values inside a row and sum rows so row order never affects parity. Add process-wide page-cache hit/miss counters in `storage::pager` and byte/operation counters in `storage::io` for these diagnostics. Publishing writes `docs/benchmarks/<date>-bench-suite-<profile>.md` and refuses a report with a checksum mismatch or a skipped workload; `--require-sqlite` fails the run when a SQLite workload is missing or a checksum or sample count differs. `benchmarks/test_sqlite_driver.py` checks the driver's seeded recovery checksums. Method, limits and reproduction live in `docs/BENCHMARKS.md`; no timings are claimed as a speedup, and no disk format, metadata or SQL behavior changed.
- Add deterministic fuzz, property and differential suites under `tests/fuzz_*` and `tests/differential_fuzz.rs`, with zero new dependencies and documented SplitMix64 seeds in `docs/FUZZING.md`. Targets cover lexer/parser mutation and structured SQL, SQL evaluation against the legacy and v2 resident reference engines and disk, WAL and page decoders with truncation/flip/torn-tail mutations, SQLite import and fixture differential checks, randomized transaction/savepoint sequences, resource-exhaustion limits and cancellation, multi-threaded snapshot/writer concurrency, malformed/corrupted database files, process-crash recovery at WAL barriers, and path, symlink, hardlink and malformed-file security. Failures print target, seed, case and mutation/query recipe and honour `RUSQL_FUZZ_SEED` (decimal or `0x` hex) and `RUSQL_FUZZ_CASES`; CI runs default seeds plus alternate seeds `20261222` and `424242`. No disk format, metadata or SQL behavior changed.
- Improve the disk planner with OR/IN index unions, covering/index-only reads and cost-ordered joins. Nested `OR` predicates and constant `IN` lists on indexed columns plan as unions of equality probes (normalized under the comparison collation, sorted/deduplicated, NULL list entries ignored) or one short-bounded range when cheaper; every OR branch must be indexable and cheaper than a scan, while `NOT IN`, non-constant/empty lists and scan-only branches scan. Eligible single-table SELECTs read simple BINARY non-partial covering index entries directly (`USING COVERING INDEX` in `EXPLAIN QUERY PLAN`) and leave uncovered columns `NULL`; NOCASE/RTRIM, expression, partial and digest-marked indexes fall back to ordinary probes. Disk joins execute inner-join steps before the next LEFT JOIN barrier by estimated probe/scan cost, respect qualified ON dependencies, keep unqualified ON order, and probe equality keys only when effective comparison collations are BINARY. Full predicates and ON conditions still recheck, join-pair budgets still count candidates, and final `SELECT *` columns are restored to SQL order. Add differential tests across the legacy memory, v2 memory and disk engines for OR/IN unions, NULLs, duplicates, mixed numeric values, empty tables, covering probes/ranges, join ordering, column layout and join-pair limits, plus plan assertions; update README, DISK, READINESS, ROADMAP, compatibility site and validation records. No disk format or metadata fields changed.
- Add `ANALYZE [table]` persisted table/index statistics and `EXPLAIN [QUERY PLAN]` plan output in the memory, v2 and disk engines. `ANALYZE` stores main-table row counts and per-index leading-prefix non-NULL and distinct normalized key cardinalities in legacy catalog `STATS` records (`FORMAT 3`) and v2/disk WAL/checkpoint `stats:` metadata; `ANALYZE` is transactional, DDL removes affected table statistics, and DML clears table statistics (including trigger and cascade targets) so stale estimates are never used. The cost planner uses fresh cardinalities for scan/probe/range estimates and falls back to fixed selectivity defaults otherwise. `EXPLAIN QUERY PLAN` returns `(id, parent, notused, detail)` access-path rows such as `SCAN`, `SEARCH ... USING INDEX (...)` and `SCAN CONSTANT ROW`; `EXPLAIN` returns an eight-column plan trace (`Init`, `Rewind`, `SeekGE`, `Result`, `Halt`) that describes chosen paths without executing the inner statement, itemizes top-level FROM/JOIN loops and UPDATE/DELETE targets, and reports other statements as command descriptions. Add parser, persistence, reopen, stale-statistics, rollback and differential-plan tests plus documentation. No SQL behavior or result ordering changed.
- Add a public GitHub Pages site under `site/` with deployment workflow, landing page, documentation guide, SQLite compatibility matrix, architecture/platform support page and Persian overview. Add canonical URLs, structured metadata, Open Graph/Twitter cards, sitemap, robots.txt and a local font bundle; link the site from README and Cargo package metadata for discoverability. The Pages workflow validates the bundle, explains how to enable Pages and skips deployment cleanly while Pages is off, and can optionally enable Pages and update the repository description, homepage and topics when a `PAGES_ADMIN_TOKEN` secret (Pages write + Administration write) is configured.
- Add PRAGMA setters in the memory, v2 and disk engines and the CLI: `foreign_keys` and `case_sensitive_like` (connection-local booleans with ASCII LIKE folding and switchable foreign-key checks/cascades), `busy_timeout` (non-negative milliseconds, NULL leaves it unchanged and the setter reports `timeout`), transactional persisted 32-bit `user_version` (NULL clears to zero; survives reopen/WAL/checkpoint and rolls back with transactions, savepoints and atomic batches), and fixed `journal_mode = wal` reporting. Connection-local settings reset on `connect()`/reopen; unsupported values and pragmas fail explicitly. Legacy catalog saves add an optional `USER_VERSION` record only when nonzero; v2/disk retain it in metadata. Foreign-key row links are checked by mutations/commits when enforcement is enabled; reloads validate local/unique/CHECK constraints. Add success/error/NULL/rollback/reopen/CLI tests and refresh pragma documentation.
- Add `GROUPS` and `EXCLUDE NO OTHERS|CURRENT ROW|GROUP|TIES` window frames and `FILTER (WHERE expr)` on aggregates and aggregate window functions in the memory, v2 and disk engines. Peers use all ORDER BY values; GROUPS offsets count peer groups; FILTER skips rows whose predicate is not true and is rejected on scalar and ranking calls. Ranking functions ignore frames. Add `date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime` and `timediff` with ISO-8601/Julian/Unix time values, timezone suffixes, field/start/end/weekday/subsec/unixepoch/julianday/auto/floor/ceiling and timediff modifiers; invalid values or modifiers return NULL. Add JSON scalar functions `json`, `json_array`, `json_object`, `json_extract`, `json_insert`, `json_replace`, `json_set`, `json_array_insert`, `json_remove`, `json_patch`, `json_pretty`, `json_quote`, `json_type`, `json_valid`, `json_error_position`, `json_array_length` and `jsonb_*` variants with RFC-8259/JSON5 input, SQLite-style value extraction and path validation.

## 0.5.0 — 2026-12-22

- Add `INSTEAD OF INSERT|UPDATE|DELETE` triggers on views in the memory, v2 and disk engines. `BEFORE`/`AFTER` require tables and `INSTEAD OF` requires existing views; impossible targets fail explicitly. View DML requires a matching trigger: `INSERT` maps its column list onto view output columns (omitted columns are NULL) and supports `INSERT ... SELECT`, `UPDATE` supports `WHERE`/`ORDER BY`/`LIMIT/OFFSET`/aliases, and `DELETE` supports `WHERE`/`ORDER BY`/`LIMIT/OFFSET`; `RETURNING` returns the `NEW` or `OLD` view row. View columns have no defaults, constraints or value coercion, and `UPDATE ... FROM` plus conflict clauses are rejected on views. Triggers fire per view row with NULL `INSERT` OLD and `DELETE` NEW columns, nest across tables and views, and fail with `trigger recursion depth exceeded` past 64 levels. `DROP VIEW` drops its triggers, catalog loads validate trigger targets, and schema export plus SQL dumps preserve triggers (dumps emit them after table rows; disk restore splits trigger bodies as single statements). No disk format or metadata fields changed.
- Add `COLLATE BINARY|NOCASE|RTRIM` for column declarations, postfix expressions, comparisons, ORDER BY/GROUP BY and index keys, plus deterministic expression and partial `WHERE` indexes in the memory, v2 and disk engines. UNIQUE/PRIMARY KEY checks and index maps normalize TEXT keys under effective collations while NULL keys stay distinct. The planner matches expressions/collations and requires partial predicates as query conjuncts; mismatches fall back to scans. Expression keys report cid -2/NULL in `PRAGMA index_info`, ALTER RENAME rewrites them and DROP COLUMN guards them. Catalog storage keeps legacy records readable and adds optional COL fields, `FORMAT` version 2 and `IDX2` records; disk index layout marker `3` replaces `2`, with marker-2 and unmarked hash files readable through scans and rebuilding on first write. No metadata fields changed.
- Add `CREATE TABLE ... AS SELECT`, connection-local `CREATE TEMP/TEMPORARY TABLE` with `temp.name`/`main.name` resolution and shadowing, and SQLite-style `UPDATE ... FROM` in the memory, v2 and disk engines. CTAS infers output names/types from the read query, rejects duplicate or empty names, keeps empty results and NULLs, and rolls back on query/coercion/output-limit errors. Temporary tables support DDL, DML, CTAS, indexes, AUTOINCREMENT and table constraints per connection, shadow unqualified main names while explicit `temp.`/`main.` names select the namespace, report through `PRAGMA table_list`/`table_info`, and are excluded from catalog storage, WAL checkpoints, snapshots, schema export and dumps. `UPDATE ... FROM` accepts joins, derived/aggregate sources, target aliases, `WHERE`, `ORDER BY`/`LIMIT/OFFSET` and `RETURNING`; each target row is updated once from one matching source row, self-joins require distinct aliases, NULL/empty/unmatched and constraint/trigger/rollback/output-limit cases follow statement rules. No disk format or metadata fields changed.
- Add `RETURNING` to top-level `INSERT`, `INSERT ... SELECT`, `UPDATE` and `DELETE` in the memory, v2 and disk engines. `RETURNING *`, `table.*`, expressions and aliases return the inserted or updated row (including defaults, AUTOINCREMENT keys and UPSERT updated rows) or the deleted row; rows are buffered and returned only after all modifications, triggers and constraints succeed. Expressions validate against the target table (top-level aggregates and windows are rejected), subqueries see the statement-start snapshot, trigger bodies reject `RETURNING`, prepared parameters work in `RETURNING` expressions, and output row/byte and work limits roll back the statement. No disk format or metadata fields changed.
- Add `INSERT OR {REPLACE|IGNORE|FAIL|ABORT|ROLLBACK}` and `ON CONFLICT [target] DO NOTHING|DO UPDATE SET ... [WHERE ...]` UPSERT in the parser and in the memory, v2 and disk engines, for both `VALUES` and `INSERT ... SELECT`. Targets must match a PRIMARY KEY or UNIQUE constraint; expression, `COLLATE`, ordered and partial-index targets are rejected explicitly. `DO UPDATE` expressions can reference existing columns and `excluded.*`. Unique conflicts keep NULLs distinct, local NOT NULL/CHECK constraints and work limits apply, and conflict algorithms preserve statement/transaction rules (`ABORT` rolls back the statement, `FAIL` keeps earlier rows in the statement, `ROLLBACK` ends the transaction, `IGNORE` skips and `REPLACE` deletes conflicting rows). No disk format or metadata fields changed.

## 0.4.0 — 2026-12-19

0.4.0 collects the SQLite catch-up work delivered after 0.3.0: richer
queries and DDL, read-only views and introspection pragmas, row triggers,
ATTACH/DETACH, ordered disk indexes with a cost planner, in-place page
reuse and incremental commits, SQLite 3 file import, sqlite3-style API
helpers and CLI dot commands, SQLite-style expressions and scalar
functions, more pragmas and `.mode column`.

- Add SQLite-style expressions: bitwise `&`, `|`, `<<`, `>>` and `~` on
  64-bit integers (REAL truncates, TEXT/BLOB is rejected), null-safe value
  equality `IS` / `IS NOT` beside `IS [NOT] NULL`, and case-sensitive
  `GLOB` / `NOT GLOB` matching with `*`, `?`, `[...]` classes, `^` negation
  and `a-z` ranges. Shift counts follow SQLite: a negative count reverses the
  direction and 64 or more yields zero or the sign fill.
- Add scalar functions: `instr`, `hex`, `unhex`, `quote`, `unicode`, `char`,
  `sign`, `mod`, `iif`/`if` (lazy), `likely`/`unlikely`/`likelihood`,
  `trim`/`ltrim`/`rtrim` with a character set, `like`/`glob` functions,
  `concat_ws`, `ln`, `log`, `log2`, `log10`, `exp`, and `printf`/`format`
  (flags, width, precision, `%d %i %u %o %x %X %f %e %E %g %G %s %q %Q %w %c`).
  `min(a, b, ...)` and `max(a, b, ...)` with two or more arguments are scalar
  functions; the one-argument forms stay aggregates.
- Add read-only pragmas `table_xinfo`, `index_info`, `foreign_key_list`,
  `encoding`, `journal_mode`, `page_size` and `collation_list`.
- Add CLI `.mode column`: fixed-width aligned columns with a dashed header
  rule and right-aligned numeric columns. It buffers the result and enforces
  a row and byte ceiling.
- Read SQLite 3 database files with `Database::import` and CLI `--import`.
  A zero-dependency reader parses table B-trees, overflow chains, varints and
  record serial types for UTF-8 and UTF-16 databases, then replays
  `sqlite_schema` tables, indexes, views and triggers and streams rows into one
  validated transaction. `sqlite_sequence` counters restore AUTOINCREMENT
  state and `INTEGER PRIMARY KEY` values come from the hidden rowid. The import
  is read-only, coerces values to declared column types and rejects WITHOUT
  ROWID or virtual tables, pending `-wal`/`-journal` sidecars and unsupported
  SQLite-only schema syntax with clear errors.
- Add SQLite-style API helpers on the disk `Database`: `execute_batch`,
  `changes` and `last_insert_rowid`, plus `schema_sql` on `Database` and
  `Snapshot` to emit schema definitions only.
- Add sqlite3-style CLI dot commands and output flags: `.tables`, `.schema`,
  `.indexes`, `.databases`, `.mode list|tabs|csv|insert`, `.headers`,
  `.footer`, `.separator`, `.nullvalue`, `.read`, `.import`, `.dump`, `.quit`
  and `.help`, plus `-header`, `-noheader`, `-list`, `-tabs`, `-csv`,
  `-separator`, `-nullvalue` and `-cmd`. Existing default output (tab-separated
  headers and the `(N rows)` footer) is unchanged.
- Replace the disk hashed index layout with ordered composite index keys and a
  cost-based access planner. Leading equality prefixes, single-column range
  bounds and composite equality joins probe index ranges; SELECT, UPDATE,
  DELETE and joins use the same planner, and the full predicate is rechecked.
  Old index files stay readable and upgrade on their first write. Key components
  over 32 encoded bytes become fixed-size digests so long TEXT/BLOB keys fit a
  page; range probes on indexes holding digests fall back to a scan. Planner
  costs use fixed selectivity estimates; no ANALYZE statistics are persisted.
- Reuse pages orphaned by committed disk transactions in place when no snapshot
  reader is alive. Freed pages stay untouched while any snapshot is open; the
  free list is in memory, so reopen keeps old pages until vacuum.
- Skip rewriting the unchanged disk catalog checkpoint record on row-only
  commits (incremental commit).
- Add row triggers: `CREATE TRIGGER [IF NOT EXISTS] ... BEFORE|AFTER
  INSERT|UPDATE [OF cols]|DELETE ON table [FOR EACH ROW] [WHEN expr] BEGIN ... END`
  and `DROP TRIGGER [IF EXISTS]`, with `OLD`/`NEW` scope in all three engines.
  Definitions persist in catalog storage and WAL/checkpoint metadata.
- Add `ATTACH [DATABASE] 'file' AS name` and `DETACH [DATABASE] name`, with
  `name.table` read/write routing for SELECT, JOIN, INSERT, UPDATE and DELETE.
  Catalog-format attached files are saved back; paged attached files are read-only.
  In v2 and disk engines attachments are also stored in commit metadata, so they
  survive reopening the main database (SQLite keeps ATTACH per connection).

- Add read-only views: `CREATE VIEW [IF NOT EXISTS] name [(columns)] AS query`
  and `DROP VIEW [IF EXISTS] name`. Views expand to derived sources in FROM,
  JOIN, subqueries, CTEs and DML predicates in both engines; definitions persist
  in catalog storage, WAL/checkpoint metadata and SQL dump/restore. View cycles,
  duplicate names and table/view name clashes are rejected.
- Add read-only introspection pragmas: `table_info`, `table_list`, `index_list`,
  `integrity_check`, `foreign_keys` and `database_list`, in memory, v2 and disk
  engines plus snapshot readers and the CLI.
- Add `INTEGER PRIMARY KEY AUTOINCREMENT`. Omitted or NULL keys receive a
  monotonic integer that is never reused after deletes; explicit integers
  advance the counter. The counter persists in catalog storage and WAL
  metadata across reopen. ALTER TABLE ADD rejects AUTOINCREMENT columns.
- Resolve output aliases in `HAVING` (a source column still wins).
- Add `NATURAL JOIN` and `JOIN ... USING (...)` for INNER and LEFT joins,
  deriving equality conditions in both engines. Common columns remain separate
  in `*` output and unqualified shared names are ambiguous.
- Allow `ORDER BY` and `LIMIT/OFFSET` on `UPDATE` and `DELETE` in both engines.
- Add standalone `VALUES (...)` queries with ORDER BY / LIMIT / OFFSET, usable
  as derived table sources and CTE bodies.
- Add window frame clauses: `ROWS` and `RANGE` with `BETWEEN start AND end` or
  a single start bound, using `UNBOUNDED PRECEDING`, `N PRECEDING`,
  `CURRENT ROW`, `N FOLLOWING` and `UNBOUNDED FOLLOWING`. Ranking functions
  ignore the frame. RANGE offsets require exactly one numeric ORDER BY term
  and treat NULLs as peers; invalid frames are rejected at plan time.
- Add `INTERSECT ALL` and `EXCEPT ALL` with multiset semantics in both engines.
- Accept 1-based ordinals and output aliases in `GROUP BY` and `ORDER BY`,
  and ordinals in compound `ORDER BY`.
- Accept and ignore type length/precision/scale parameters such as
  `VARCHAR(255)` and `DECIMAL(10,2)` in column definitions and CAST.
- Add INTERSECT and EXCEPT to the compound SELECT chain. Operators fold left
  to right with value equality, NULLs compare equal, and both return distinct
  rows. INTERSECT ALL / EXCEPT ALL are rejected. Implemented for the disk and
  resident engines with the same limits and validation.
- Add SAVEPOINT, RELEASE [SAVEPOINT] and ROLLBACK [TRANSACTION] TO [SAVEPOINT].
  Rolling back restores rows and schema to the named savepoint; the savepoint
  stays active and later savepoints are discarded. A savepoint outside a
  transaction starts one; RELEASE never commits. Atomic batches and SQL
  restore reject savepoint statements.
- Add recursive CTEs (`WITH RECURSIVE`). A self-referencing compound CTE
  iterates its base arm and UNION / UNION ALL recursive arms until no new rows
  are produced, with distinct handling for UNION and a 1000-round ceiling.
  Recursive arms reject aggregates, GROUP BY, INTERSECT/EXCEPT and compound
  ORDER BY/LIMIT/OFFSET. Works in disk reads, WITH DML and resident engines.
- Add window functions: ROW_NUMBER, RANK, DENSE_RANK and the COUNT, SUM, AVG,
  MIN, MAX aggregates over `OVER ([PARTITION BY ...] [ORDER BY ...])`. Aggregate
  windows use the whole partition without ORDER BY and a running frame that
  includes peers with ORDER BY. Window functions are limited to projections
  and ORDER BY of non-grouped queries; frame clauses and DISTINCT arguments
  are rejected.
- Add `Database::vacuum(DEST)` and CLI `--vacuum DEST`. They write a compacted
  copy of live rows, schema and metadata to a fresh database, reclaiming pages
  left unreachable by updates, deletes and rollbacks, while the source stays
  open and unchanged.
- Use single-column index candidates for disk equality joins. The full ON
  predicate still decides every match, so NULLs, duplicates and mixed numeric
  types keep scan results.
- Enable persistent disk storage on Windows by removing the Unix-only platform
  gate. Windows has no standard-library directory sync, so durability relies
  on file flushes and NTFS metadata journaling. Linux tests verify the change;
  Windows runtime is compile-checked only.

## 0.3.0 — 2026-12-12

- Make `Database`, `v2::Database`, `rusql` and `rusql-v2` use authoritative disk
  pages, fixed-size descriptor WAL/checkpoint recovery and immutable snapshot
  roots. Persistent SQL no longer requires the database to fit in RAM.
- Keep rows, index entries, private transaction changes and blocking SQL
  intermediates on disk with bounded page caches, sort runs and merge readers.
  Stream joins, grouping, DISTINCT, compounds, CTEs, constrained DML and cascades.
- Add prepared/named owned row cursors, disk-backed batch cursors, streamed
  CSV/SQL interchange and exact portable migration/export with source preservation.
- Keep resident reference implementations under explicit `MemoryDatabase`,
  `v2::MemoryDatabase`, `rusql-memory` and `rusql-memory-v2` names. Primary names,
  error/configuration types and connection APIs change during development;
  consumers must update imports. Disk SQL has no resident-engine fallback.
- Preserve constraints, stable identities, metadata, transaction sequence and
  exact REAL bits in streamed imports from earlier development formats.
- Document per-record/schema bounds, scratch files, Unix persistence and
  append-only page growth. Export/import provides offline live-row copying;
  online page reclamation is not implemented.

- Integrate the four opt-in acceleration, BwTree, Linux io_uring and replication companion crates, executable examples and bounded protocol models; keep their dependencies and unsafe boundaries outside the core.
- Correct nonlateral derived-source scope barriers and self-referential/cyclic FK key swaps. Resolve cascade demands and local/index validation at the final surviving state while retaining immediate RESTRICT, rollback and stable removal identities.
- Preserve connection work/output/cancellation controls across v2 reads, writes and page SQL; avoid unrelated FK scans for all-read atomic batches. Reject malformed identity frontiers and duplicate replay operations.
- Add UNION/UNION ALL, nonrecursive CTEs, aliased derived tables, correlated scalar/EXISTS/IN subqueries, INSERT SELECT and WITH writes with statement snapshot semantics.
- Enforce named/table/composite keys, CHECK and foreign keys with update/delete actions, bounded cascades, schema evolution and persisted validation.
- Add strict atomic CSV import, exact CSV export and SQL dump/restore through library and CLI, including protection for database and recovery sidecars.
- Add versioned checksummed snapshots, bounded page I/O, synced whole-file redo journals, repeatable recovery and explicit indeterminate-commit poisoning; preserve legacy read/migration support. Older binaries cannot read new saves.
- Extend the explicitly resident reference engine with shared read-only opens, exclusive writers, busy timeouts, CLI connection options and process/crash coordination regressions. Disk primary connections use a shared coordinator and one writer.
- Add ExecutionLimits, cooperative cancellation and snapshot QueryCursor APIs. Disk primary queries spool externally; the resident reference engine retains its bounded materialized complex-query implementation.
- Public API: new AST variants and Catalog.constraints affect exhaustive matches/struct literals; use Catalog::default() and update matches. Primary database names now select disk storage. Reference OpenOptions/ExecutionLimits/QueryCursor APIs remain available under their explicit modules. The file format belongs to RUSQL, not SQLite.

- Resolve CREATE INDEX collisions against loaded mixed-case index names using the same ASCII case-insensitive rules as storage and schema changes. Ordinary collisions leave the database unchanged; IF NOT EXISTS preserves the original index definition. Add file-reopen, direct-AST, transaction and atomic-batch regressions.
- Cover reference-engine equality joins against general ON evaluation with hand-checked numeric-boundary, NULL, duplicate, composite BLOB, boolean and pair-budget regressions.
- In the resident reference engine, account for materialized value bytes in `QueryLimits` (`max_intermediate_bytes`, default 64 MiB per source/join stage) alongside the row and join-pair budgets, and add a nested-loop join benchmark. The new public field breaks existing `QueryLimits` struct literals; add it or finish the literal with `..Default::default()`.
- In the resident reference engine, accumulate aggregates in one pass without materializing a value vector per aggregate or cloning scopes into groups, cutting GROUP BY time and per-group allocation (~40% faster here).
- In the resident reference engine, restrict `<`, `<=`, `>` and `>=` predicates to a single-column index key range in SELECT, UPDATE and DELETE candidate lookup; the full predicate still decides every row.
- In the resident reference engine, share table/column names between the row scopes of one source and move scopes into output rows instead of copying them (~2.5× faster full scans, grouping and sorting here).
- Decode storage values in place and reuse one field buffer per loaded record, removing per-field and per-record allocations.
- Treat `a` and `t.a` as one `ORDER BY` name when repeated projections resolve to the same expression.
- Reject a symlinked `.lock` sidecar as well as a symlinked database file.
- Track the regression test suite in git; `.gitignore` no longer excludes `tests/`.
- Reuse the held connection lock when `save_as` receives another spelling of the current database file (such as a relative path), with a regression test.
- Treat repeated identical projections as one `ORDER BY` name while genuine duplicate aliases still fail.
- Reject `DISTINCT` queries whose `ORDER BY` terms are not selected expressions, removing ordering by an arbitrary representative row.
- Compact deleted rows in one pass and replace per-entry hash lookups with sorted-position searches.
- Bound SELECT source growth and nested-loop pair attempts with configurable `QueryLimits`, including prepared/direct/atomic execution; retain batch and transaction failure guarantees.
- Use stable bounded heap selection for ORDER BY with LIMIT, preserving tie order, full expression-error visibility and DISTINCT/grouping semantics; add an equivalent-results median/p95 benchmark.
- Add typed positional/named parameters, owned reusable `PreparedStatement` handles and bounded exact-SQL LRU caching; validate bindings before execution and resolve schema on each use.
- Support `?`, `?NNN`, `:name`, `@name`, `$name`, 1-based metadata inspection and cached one-statement convenience APIs; reject unbound parameters across legacy batches before mutation.
- Add exact binary `Value::Blob`/`DataType::Blob`, SQL BLOB declarations and hex literals, explicit UTF-8 casts, byte LENGTH/SUBSTR, binary ordering/indexing and replayable defaults.
- Retain existing RUSQL files/header while adding the `x` binary value tag; older readers reject BLOB types/values. Additive public enum variants require exhaustive-match updates.
- Document binding/cache/binary guarantees; add an asserting prepared example and checksummed parse-inclusive versus reusable-prepared benchmark observations without speed guarantees.

- Coordinate file-backed connections with exclusive OS sidecar locks.
- Bound SQL and storage input through configurable Limits.
- Share transaction snapshots until first mutation; SELECT preserves sharing.
- Require Rust 1.89 for dependency-free standard-library file locks.
- Document concurrency, input bounds and remaining limitations in docs/HARDENING.md.

## 0.2.0 — 2026-12-07

- Publish the engine sources, regression tests, examples and CI to GitHub; align package metadata with the repository's existing GPLv3 license and document the remaining roadmap.
- Add ALTER TABLE RENAME TO, RENAME COLUMN, ADD COLUMN and DROP COLUMN with atomic validation, typed defaults and existing-row backfill.
- Add DROP INDEX IF EXISTS, optional ON table disambiguation and protection for indexes backing column constraints.
- Preserve indexed column references and custom index names across schema changes; migrate canonical constraint index names with renames.
- Make schema exports replay the exact index definitions even after replacement or reuse of generated index names.
- Add parser, schema, persistence and rollback regression coverage plus a schema migration example; retain exactly RUSQL as the file header.

## 0.1.0

- Use **rusql** consistently for the package, crate, binary, shell, examples and generated graph. Use exactly `RUSQL` as the storage header.
- Preserve transaction snapshots after failed commits, stage file-backed autocommit writes, skip persistence for SELECT/read-only transactions, and add `Database::execute_atomic`.
- Add SQL three-valued NULL logic, lazy boolean/null functions, exact mixed integer/float comparison, consistent signed-zero/NaN collection keys and checked numeric casts.
- Validate columns/functions/aggregate grouping before scanning; reject invalid queries even over empty tables.
- Use compound/composite equality index candidates and residual predicate checks across SELECT, UPDATE and DELETE.
- Replace unsafe temporary-path collisions with exclusively created temporary files, validate malformed storage, and encode quoted identifiers in the RUSQL format.
- Validate table mutation inputs and preserve row/index state on failed constraints.
- Require statement separators, reject malformed comments/literals/unsupported type parameters, support the full signed integer literal range, and improve shell statement splitting; bound expression nesting to prevent stack exhaustion.
- Add CLI execution/file/stdin modes, reliable failure exit codes, version output and unfinished-transaction detection for scripts.
- Export quoted schema/default/index definitions; normalize typed DEFAULT values.
- Add regression coverage, README, architecture notes, demo SQL, a license file, Cargo artifact ignores and cross-platform CI.
