# Validation record

## Storage wave: MVCC, concurrent writers and crash recovery (2026-12-24)

The storage wave is integrated on the `storage-wave` branch together with the
read-snapshot coexistence work from `main` (`.gate.lock` commit gate and shared
`.pages.lock` reader presence) and the shared verified-foreign-key generation
cache from `TheHamiX/rusql-engine`. Coordinator integration fixed the combined
tree's deferred-manifest call and column-id borrow, bounded gate waits to ten
seconds, validated the gate as a regular non-hardlinked file, gave shared
presence an explicit unlock and a pager-descriptor fallback, retried legacy
read-only opens racing gate creation, advanced the version-GC watermark only
after a successful prune, shared the MVC1 marker cache across snapshots of one
generation, and reported transient statement pins in the oldest-pinned PRAGMA.

GitHub Actions verified the branch tree: `cargo fmt --all -- --check`,
`cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`,
`cargo test --doc`, `cargo test --release --all-targets`, Rust 1.89
`cargo check --all-targets`, the deterministic fuzz jobs and all four optional
crates on Ubuntu, macOS and Windows. The debug suite and Clippy also ran
through the temporary `wave-check` workflow, which is removed from the final
branch tree. The branch is pushed for the user to review and merge; `main` was
not rewritten.

Added tests: `tests/disk_mvcc.rs` (versioned rows/indexes, long-lived
snapshots, rollback/savepoints, checkpoint/reopen, pinned-sequence API/PRAGMA,
reference-engine differential parity), `tests/disk_writers.rs` (concurrent
disjoint commits, typed conflicts, single-writer lease, active-writer count,
snapshot isolation), `tests/recovery_report.rs` (read-only report API/CLI
contract and malformed inputs), `tests/torn_recovery.rs` (torn sectors,
dropped/reordered fsyncs, recovery-boundary crashes compared with a clean run),
plus `concurrent_writers_stress_target` in `tests/fuzz_stress.rs` and updated
`tests/wal_recovery.rs`, `tests/storage_contract.rs` and `tests/fuzz_storage.rs`.

Follow-up improvements committed on `storage-wave` (through commit `01cdd06`)
build on that verified tree: a rebased multi-writer commit returns replaced
pages to the free list when its connection is the only active writer,
transaction views cache and restore the index-layout and MVC1 markers across
statement/savepoint rollback, committed generations seed those marker cells for
the next snapshot, internal transaction reads and commit-delta snapshots skip
per-call presence locks, and the read-only coexistence lock retry distinguishes
contention from other lock errors. A lone-rebase page-reclaim test was added to
`tests/disk_writers.rs`; the marker-hint and transient-snapshot paths are
exercised by the existing storage suites.

Feature follow-up on the same branch added timezone-aware `localtime`/`utc`,
hidden JSON table-function columns, `WITHOUT ROWID`/`STRICT` creation using the
documented native layout, `PRAGMA synchronous`/`wal_checkpoint`/`format_version`,
structured query analysis with index advice (`tests/query_analysis.rs`),
agent row/column policies, quotas, rate limits, deadlines and audit
(`tests/agent_policies.rs`), snapshot branches with diff/approval/audit
(`tests/branching.rs`), and MCP resources/prompts/progress plus HTTP transport.
The temporary `wave-check` workflow verified commit `01cdd06`: formatting,
denied-warning Clippy, 72 library tests, the agent, policy, branching, date/time,
JSON table, pragma, query-analysis, schema parser and access-cost suites,
19 agent protocol tests, the reviewed-agent host driver, the interactive shell
and the Python SDK smoke test all passed. The full Linux/macOS/Windows matrix
for the final branch tree is started on this commit.

## Merged main history

The agent branch that produced the entries below was merged into `main` as a
fast-forward and its commits were attributed to the repository owner; the
history was rewritten once, so SHAs quoted from that branch no longer resolve.
The entries below keep the hashes they were written against and remain
historical record; a fresh entry for the merged tree is added above this note
when CI runs.

## Bounded windows and the interactive shell

Linux release builds passed both hard-limit tests with 512 MiB of live BLOBs
and 128 MiB of process address space. The eleven disk phases ran in 379.72 s
on one host. Peak reported RSS was 46,460 KiB overall and 30,452 KiB during
window evaluation. The migration round trip reported 40,500 KiB. These are
observations for the tested configuration. Scratch files need additional disk
space. To reproduce, point `RUSQL_TEMP_DIR` at an existing disk directory.

```sh
cargo test --release --test disk_memory disk_database_larger_than_process_memory -- --ignored --exact --nocapture
cargo test --release --test disk_migration streaming_migration_exceeds_process_memory -- --ignored --exact --nocapture
cargo build --bin rusql
python3 -B tests/interactive_shell.py
```

The terminal check uses a POSIX pseudo-terminal. It sends each input line
only after seeing a prompt and verifies that errors allow the next statement.
`tests/disk_shell.rs` also covers piped and atomic input, nested reads,
filtered dump/restore, triggers, embedded delimiters and legacy scripts.

## Packed storage and JSON interchange

The earlier entries below record the behavior of the revisions they name.
The following checks cover the pre-merge branch commits through `75a8b06` on Linux.

- `cargo test --all-targets --no-fail-fast` passed 783 tests, with five
  opt-in tests or subprocess entry points excluded from the ordinary suite.
- Formatting, denied-warning Clippy, doc tests and `cargo +1.89.0 check
  --all-targets` passed. The core manifest has no third-party dependencies.
- After `cargo build --bin rusql`, run `python3 -B tests/sqlite_parity.py`.
  With SQLite 3.54.1, seeds `20261222`, `424242`, `1`, `777` and `9999`
  each matched 158 window and aggregate queries (6,369 result rows) and
  95 JSONB values in both directions. This checks decoded JSON semantics.
  Native JSONB comparisons require SQLite 3.45 or later.
- The earlier `104a6d1` CLI created a database with legacy JSONB values,
  a unique JSONB expression index and a partial text index. The current
  binary read it directly, upgraded it on write, reopened it, checked
  integrity and restored its SQL dump. Importing the pre-upgrade portable
  backup with the earlier CLI recovered the original rows.
- `tests/disk_integrity.rs` reproduces an old expression key and checks
  lookup, rollback, uniqueness, upgrade, reopen and unknown layout rejection.
  `tests/date_time_json.rs` exercises 1,000 levels, malformed input, large
  numbers, typed extraction, path edits and native and legacy BLOBs.

See [the upgrade procedure](DISK.md#file-compatibility-and-migration) before
opening an existing file for writing.

---

# Deterministic fuzz, differential and corruption suites (2026-12-22)

The final tree at commit `373fc6db8dce2bff3cd4b9dd6191dac8196506b6` on `main`
(including the formatted test state from `e8060ec`) passed the complete GitHub
Actions matrix
([run 51061781988](https://github.com/TheHamiX/RUSQL/actions/runs/51061781988)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed — 16s |
| `check (ubuntu-latest)` | passed — 13m44s: fmt, denied-warning Clippy, debug/doc/release all-target tests, examples and CLI smoke |
| `check (windows-latest)` | passed — 21m36s: fmt, Clippy, debug/doc/release tests and examples; Unix-only cases compiled out |
| `check (macos-latest)` | passed — 23m9s: same steps as Ubuntu |
| `fuzz` | passed — 44s: all six fuzz/differential test binaries with default seeds and alternate seeds `20261222` and `424242` |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — 36s/52s/44s/33s |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

The temporary quick-fuzz workflow was removed after this validation without
changing source or tests.

Deterministic suites added in this change (16 tests across six test binaries,
no new dependencies):

- `tests/fuzz_support/mod.rs` provides SplitMix64, documented default target
  seeds, `RUSQL_FUZZ_SEED` (decimal or `0x` hex), `RUSQL_FUZZ_CASES` scaling,
  temp directories and failure diagnostics carrying target, seed, case and the
  mutation/query recipe.
- `tests/fuzz_targets.rs`: lexer/parser corpus mutations, random character
  soup and structured SQL check deterministic tokenization, EOF and parse
  outcomes across default and alternate seeds; SQLite import mutations across
  the checked-in fixtures check source immutability and usable accepted
  imports.
- `tests/fuzz_storage.rs` (Unix): WAL truncation/bit-flip/torn-tail mutations
  recover a stable committed prefix or return errors; page-store random
  put/remove/snapshot operations match a model, reopen exactly and mutated
  page/root manifests either scan in sorted order or fail cleanly.
- `tests/differential_fuzz.rs`: generated expressions, predicates, aggregates,
  grouping, DISTINCT, ORDER BY/LIMIT, joins, compounds and invalid SQL match
  across legacy memory, v2 memory and disk; every SQLite fixture dump-replays
  into the legacy reference and matches fixture queries; randomized
  transaction/savepoint/DML sequences match the v2 resident reference after
  every step and across disk reopen.
- `tests/fuzz_stress.rs`: seeded SQL, query row/byte/join-pair, output
  row/byte, work-step, WAL payload and metadata limits plus cancellation/reset
  keep databases usable; a writer connection commits paired increments while
  three reader threads verify committed-range invariants and exact final state.
- `tests/fuzz_security.rs`: malformed and corrupted disk database files
  (main/checkpoint/page/manifest truncation, flips, zeroing, appends) open or
  fail without panics; on Unix a child process exits at shuffled WAL commit
  barriers and reopen must recover the complete old or new state and accept
  further writes.
- `tests/fuzz_paths.rs`: directory/missing-parent rejection, `..` normalization
  and spaced/Unicode/dotted names; malformed SQLite headers, random bytes,
  directory sources and existing destinations preserve sources; Unix symlink
  checks cover database, lock and page sidecars, SQLite import source and
  destination, plus a hardlinked main-file alias.

The `fuzz` job in `.github/workflows/ci.yml` runs the default seeds and seeds
`20261222` and `424242`; the regular `check` jobs also run the portable targets
on Ubuntu, macOS and Windows through `cargo test --all-targets`. Default seeds,
reproduction commands and scope limits are documented in
[docs/FUZZING.md](FUZZING.md); README, READINESS, ROADMAP and CHANGELOG link
the suites. No disk format, metadata or SQL evaluation rules changed.

Explicit limits: these are bounded deterministic properties and mutation
samples, not exhaustive fuzzing, full SQL coverage or a proof of SQLite
compatibility. WAL/page/crash/symlink/hardlink targets are Unix-only (Windows
runs the portable path, malformed-file, SQL, import, limit and concurrency
targets); crash tests exercise process exit at hosted filesystem WAL barriers
and make no hardware power-loss claim; concurrency checks invariants without
timing guarantees; `RUSQL_FUZZ_CASES` is capped at 100000 and CI uses the
documented default counts.

# Planner OR/IN index unions, covering scans and join ordering (2026-12-22)

Code and test commit `763cea20e787771d9d27c9b8685ac02971e458b9` on `main`
passed the Linux and Windows GitHub Actions jobs
([run 51047481803](https://github.com/TheHamiX/RUSQL/actions/runs/51047481803));
the macOS job was cancelled before runner acquisition by GitHub hosted
capacity after 15m2s:

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed — 16s |
| `check (ubuntu-latest)` | passed — 16m51s: fmt, denied-warning Clippy, debug/doc/release all-target tests, examples and CLI smoke |
| `check (windows-latest)` | passed — 14m46s: fmt, Clippy, debug/doc/release tests and examples; Unix-only disk cases skipped |
| `check (macos-latest)` | cancelled — 15m2s: runner of type hosted was not acquired after multiple attempts (hosted capacity), not a test failure |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — 34s/31s/35s/32s |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

The quick all-target job
([run 51047481736](https://github.com/TheHamiX/RUSQL/actions/runs/51047481736),
job `157610828024`) passed in 3m19s: Clippy with denied warnings and
all-target debug tests on Ubuntu. The temporary quick workflow was removed
after this validation; this commit changes only documentation and that
workflow file.

Behavior added in this change:

- The shared cost planner flattens nested `OR` predicates and collects constant
  non-negated `IN` lists per term. Each OR branch must plan to an index
  probe/range or IN union, and the union is used only when every branch is
  indexable and the summed branch cost is below a full scan. `NULL` list
  entries are ignored, normalized values are sorted and deduplicated, and
  `NOT IN`, empty/NULL-only lists, subquery or non-constant lists and any
  scan-only OR branch fall back to scans. `AccessPlan::Union` holds
  Probe/Range/nested-Union branches; union cost sums the branch probes. Union
  candidates are merged by row id and deduplicated, and the full predicate is
  still rechecked. Constant `IN` lists also produce a range candidate when
  every equality key and bound is at most 32 encoded bytes, choosing the range
  only when it is cheaper than the union.
- Single-table disk SELECTs whose projection, WHERE, GROUP BY, HAVING,
  ORDER BY and LIMIT/OFFSET expressions (or `*`) reference only columns of a
  simple BINARY non-partial index use covering reads. The snapshot's
  `covering_probe`/`covering_range_probe` read ordered index entries
  directly, rebuild rows from indexed keys and leave uncovered columns `NULL`
  for callers that only read covered columns; `COUNT(*)` can be answered from
  the entries. NOCASE/RTRIM, expression, partial and digest-marked indexes,
  temporary/attached tables and old index layouts fall back to ordinary probes
  that fetch table rows. `EXPLAIN QUERY PLAN` reports `USING COVERING INDEX`
  for these paths.
- Disk joins execute inner-join steps before the next LEFT JOIN barrier in
  estimated probe/scan cost order, choosing only steps whose qualified `ON`
  columns are already joined; a step with unqualified `ON` columns keeps
  original order in its segment. Equality index probes require right-table
  columns and binary effective comparison collations (column declarations and
  explicit `COLLATE`); mismatched collations scan. The complete ON predicate
  still decides every match, the join-pair budget still counts candidate rows,
  and final output columns are restored to SQL order so `SELECT *` keeps the
  written column layout; without `ORDER BY`, row order follows execution
  order. Reordered join scopes now include right-table columns when their
  ON conditions are evaluated.
- No disk format or metadata fields changed; no SQL evaluation rules or
  column names changed outside plan selection.

New deterministic tests in `tests/planner_improvements.rs` (3 Unix-gated
tests) compare the legacy memory, v2 memory and disk engines:

- 13 OR/IN queries cover equality unions, an OR branch with `NULL`, an OR
  branch on a non-indexed REAL column, IN lists with missing/NULL/mixed
  numeric values, residual AND predicates, `NOT IN`, a 10-value IN range and
  empty tables; plan assertions cover union, range and scan fallback on all
  three engines.
- Covering probe, covering range, `COUNT(*)`, non-covering projections/star
  and residual WHERE, long-text digest fallback and an empty index; disk
  covering and non-covering `EXPLAIN QUERY PLAN` results are asserted.
- 100-row `a`, 1-row indexed `b` and 50-row `c` fixtures cover cost-ordered
  inner joins, LEFT JOIN barriers, `SELECT *` column layout with distinct
  values, and join-pair limits: disk succeeds at 200 pairs by reordering
  (51 candidate pairs) while disk and legacy both fail at 40. Existing
  suites, including `disk_query`'s custom `DiskRead` sources, passed in the
  same run.

Explicit limits: OR/IN range probes require short inline constants; `NOT IN`,
subquery/non-constant/empty lists and any scan-only OR branch scan. Covering
reads apply only to single-table base disk snapshots with simple BINARY
non-partial indexes and no digest-marked index; NOCASE/RTRIM, expression,
partial and digest-marked indexes fetch table rows. Join reordering is
disk-only, holds LEFT barriers and unqualified ON order, requires binary
comparison collations for equality probes, and has no cross-table cardinality
statistics beyond per-index prefix estimates; deterministic row order still
requires `ORDER BY`. The macOS runtime for this commit was not acquired due
to hosted capacity and is not claimed as run.

# Persisted ANALYZE statistics and EXPLAIN plans (2026-12-22)

Code and tests landed in commit `e052dff25c2798ecb913e25130c7b97ccd0c57d1`.
The full CI matrix
([run 50976094397](https://github.com/TheHamiX/RUSQL/actions/runs/50976094397))
passed:

| Job | Measured result |
| --- | --- |
| `check (ubuntu-latest)` | passed — 15m47s: fmt, denied-warning Clippy, debug tests, doc tests, release tests, examples and disk CLI smoke |
| `check (windows-latest)` | passed — 23m54s: fmt, Clippy, debug/doc/release tests and examples |
| `check (macos-latest)` | passed — 23m0s: same steps as Ubuntu |
| `msrv` | passed — 14s: Rust 1.89 `cargo check --all-targets` |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — 48s/40s/56s/37s |

New deterministic tests in `tests/analyze_explain.rs` (5 tests) cover
`EXPLAIN` and `EXPLAIN QUERY PLAN` access-path output without executing the
inner statement, `ANALYZE` statistics driving scan/probe path choices,
DDL/DML invalidation, transaction and savepoint rollback, legacy
`FORMAT 3`/`STATS` and v2/disk `stats:` reopen persistence, snapshot
read-only behavior, explicit errors, and differential plans across the legacy
memory, v2 memory and disk engines. Existing planner, persistence, WAL, disk
and interchange suites remain green.

Behavior added in this change:

- `ANALYZE [table]` computes and persists main-table row counts and, for every
  declared or constraint-backed index, indexed row counts plus per-leading-
  prefix non-NULL and distinct normalized key cardinalities. Legacy catalog
  storage emits `STATS` records with `FORMAT 3`; v2/disk WAL and checkpoints
  carry `stats:` metadata keys. Older files without statistics load unchanged
  and use fixed defaults. Temporary and attached tables are rejected
  explicitly.
- Statistics are transactional: transactions and savepoints restore prior
  statistics on rollback. DDL removes affected table statistics; DML clears
  statistics for the catalog (including triggers and cascades) so stale
  cardinalities are never used.
- The shared cost planner uses fresh row counts and prefix cardinalities for
  scan, probe, unique-probe and range costs and falls back to the previous
  fixed selectivity defaults for missing statistics. Plans still recheck the
  full predicate.
- `EXPLAIN QUERY PLAN` returns `(id, parent, notused, detail)` rows describing
  scans, index searches/ranges, constant rows, UPDATE/DELETE target paths and
  command descriptions; `EXPLAIN` returns an eight-column plan trace (`Init`,
  `Rewind`, `SeekGE`, `Result`, `Halt`). Neither executes the inner statement.
  `EXPLAIN` is a compact plan trace, not SQLite VM bytecode, and subquery
  plans are not itemized.
- No SQL evaluation or result ordering changed; catalog `STATS`/`FORMAT 3`
  records and `stats:` metadata are additive and old files remain readable.

# GitHub Pages site, release archive and discoverability (2026-12-22)

The static site under `site/` was deployed by the `Deploy GitHub Pages` workflow
([run 50963171787](https://github.com/TheHamiX/RUSQL/actions/runs/50963171787))
from commit `5743eb4e86cdb8231e7970aa43e66c893682de9e`. The build job validated
6 HTML pages, `robots.txt`, `sitemap.xml`, `manifest.webmanifest`, CSS, SVG
assets and bundled fonts, then configured and uploaded the Pages artifact; the
deploy job completed successfully. Live checks confirmed the home page,
`docs.html`, `compatibility.html`, `architecture.html`, `fa.html`, `robots.txt`,
`sitemap.xml` and `llms.txt` at `https://thehamix.github.io/RUSQL/`.

The `Release` workflow
([run 50963546550](https://github.com/TheHamiX/RUSQL/actions/runs/50963546550))
built `v0.5.0` from commit `ec71b8c90fe3a609c43c9c2be6f8861b8e75156e`:
`cargo build --release --locked`, the binary `--help` smoke test, archive
creation and `sha256sum -c` all passed. It published the GitHub release with
`rusql-v0.5.0-x86_64-unknown-linux-gnu.tar.gz` (1,528,233 bytes) and
`SHA256SUMS`; the recorded SHA-256 is
`d1f8b654103f7f5a00245b2f51ab6547586eb0dd82ec8cf5f59b7889eab149a0`. This
workflow change does not alter SQL behavior, file formats or metadata.

# GROUPS/EXCLUDE, FILTER and date/time/JSON functions (2026-12-22)

Commit `c7c14da22954668437bd6addd5fe674d795d59ec` on `main` passed the
complete GitHub Actions matrix
([run 50935640412](https://github.com/TheHamiX/RUSQL/actions/runs/50935640412)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed — 18s |
| `check (ubuntu-latest)` | passed — 18m9s: fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (windows-latest)` | passed — 21m5s: same steps with Unix-only disk CLI/example steps skipped |
| `check (macos-latest)` | passed — 21m37s: same steps as Ubuntu |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — 35s/39s/25s/35s: locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

The targeted diagnostic jobs on the same commit also passed: check-report
reported `CLIPPY_STATUS=0` and test-report ran the completion suite (15/15),
step6 suite (7/7), window_frames_filter (3/3) and date_time_json (3/3).
Those temporary workflows were removed after this run; the final docs commit
only records this validation.

SQL behavior added in this change:

- `GROUPS` window frames count peer groups and `EXCLUDE NO OTHERS`,
  `EXCLUDE CURRENT ROW`, `EXCLUDE GROUP` and `EXCLUDE TIES` filter frame rows
  after boundary calculation. Peers use all ORDER BY values (or the whole
  partition without ORDER BY), including for ROWS frames; ranking functions
  ignore frames as before.
- `FILTER (WHERE expr)` applies to aggregate calls and aggregate window
  functions in the memory, v2 and disk engines. Only rows whose predicate is
  true enter the aggregate; NULL and false rows are skipped. Scalar and
  ranking calls reject FILTER explicitly, and FILTER expressions reject
  aggregate or window calls. Grouped and empty-input aggregates return
  0/NULL as appropriate.
- `date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime` and
  `timediff` parse ISO-8601/Julian/Unix time values, timezone suffixes and
  documented modifiers (field shifts, `±HH:MM`, `±YYYY-MM-DD[ HH:MM...]`,
  `start of`/`end of` month/year/day, `weekday`, `subsec`, `unixepoch`,
  `julianday`, `auto`, `floor`, `ceiling` and timediff output). Invalid
  values, out-of-range components and unknown modifiers return NULL; `now`
  and omitted time values use UTC. `timediff` uses reversible calendar
  month/day/time differences.
- JSON scalar functions `json`, `jsonb`, `json_array`, `jsonb_array`,
  `json_object`, `jsonb_object`, `json_extract`, `jsonb_extract`,
  `json_insert`, `jsonb_insert`, `json_replace`, `jsonb_replace`, `json_set`,
  `jsonb_set`, `json_array_insert`, `jsonb_array_insert`, `json_remove`,
  `jsonb_remove`, `json_patch`, `jsonb_patch`, `json_pretty`, `json_quote`,
  `json_type`, `json_valid`, `json_error_position` and `json_array_length`
  parse RFC-8259/JSON5 input, preserve duplicate object labels, quote value
  arguments, embed direct JSON-function results as JSON, and return
  SQLite-style SQL values/NULLs. Malformed JSON, invalid paths, non-JSONB
  BLOBs and invalid flags throw explicit errors. `jsonb_*` variants use a
  private RUSQL BLOB envelope. JSON `->`/`->>` operators, aggregate JSON
  functions, table-valued JSON functions and timezone-aware `localtime`
  remain outside this change. No disk format or metadata fields changed.

New deterministic tests in `tests/window_frames_filter.rs` (3 tests) cover
GROUPS/EXCLUDE results (including NULLs and ties), aggregate and window
FILTER success/NULL/empty/rollback behavior, grouping, explicit rejection of
scalar/ranking FILTER and parser errors for malformed frames/EXCLUDE. New
tests in `tests/date_time_json.rs` (3 tests) cover date/time conversions,
timezone offsets, modifiers, `strftime` fields, timediff examples and the
roundtrip invariant, JSON arrays/objects/extraction/edits/patch/pretty/quote,
JSON5 input, JSONB envelope roundtrips, NULL and empty inputs, error cases
and memory-vs-disk equality. Existing `tests/completion.rs` window
expectations were updated for GROUPS; completion 15/15, step6 7/7 and the
new suites passed. Disk cases ran on Ubuntu, macOS and Windows.

Explicit limits: JSONB is a private RUSQL envelope rather than SQLite's
binary JSONB format; JSON `->`/`->>` operators, aggregate/table-valued JSON
functions and timezone-aware `localtime` are not implemented; `json_valid`
flags cover 1/2/4/8 combinations; date/time results outside years 0000-9999
return NULL; ranking functions still ignore frames; FILTER remains limited
to aggregate and aggregate window calls. `disk-memory` manual acceptance was
not run.

---

# INSTEAD OF view triggers and 0.5.0 release docs (2026-12-22)

Commit `805a9315ed5278537aba2d799b930a9e208b21e5` on `main` passed the
complete GitHub Actions matrix
([run 50904217363](https://github.com/TheHamiX/RUSQL/actions/runs/50904217363)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed — 18s |
| `check (ubuntu-latest)` | passed — 16m3s: fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (windows-latest)` | passed — 19m48s: same steps with Unix-only disk CLI/example steps skipped |
| `check (macos-latest)` | passed — 21m44s: same steps as Ubuntu (includes Unix disk tests and examples) |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — 40s/34s/26s/24s: locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

The preceding release/docs commit `66d74b9ab4bb157dfe828c2a06ac85af5a47cc93`
ran the same code with Ubuntu and Windows checks green; its macOS job was
cancelled before runner acquisition by GitHub hosted capacity
([run 50899053268](https://github.com/TheHamiX/RUSQL/actions/runs/50899053268)).
The validation commit `805a931` adds only this record and has the complete
matrix above.

SQL behavior added in this change:

- `INSTEAD OF INSERT|UPDATE|DELETE` triggers target views in the memory, v2
  and disk engines. `BEFORE`/`AFTER` require tables and `INSTEAD OF` requires
  existing views; missing or mismatched targets fail explicitly
  (`cannot create INSTEAD OF trigger on table '...'`,
  `cannot create BEFORE trigger on view '...'`,
  `cannot create AFTER trigger on view '...'`, `no such view: ...`,
  `no such table: ...`). `UPDATE OF` columns and `WHEN` expressions validate
  against view output columns, and temporary tables keep rejecting triggers.
- View DML requires a matching `INSTEAD OF` trigger for the event; otherwise
  `INSERT`, `UPDATE` and `DELETE` fail with
  `cannot modify view '...' because it is a view`. `INSERT` maps its column
  list onto view output columns (omitted columns are `NULL`), supports
  `INSERT ... SELECT` and `RETURNING` of the `NEW` view row; `UPDATE` supports
  `SET`, `WHERE`, `ORDER BY`, `LIMIT/OFFSET` and target aliases, returns the
  `NEW` row and reports changed columns for `UPDATE OF`; `DELETE` supports
  `WHERE`, `ORDER BY`, `LIMIT/OFFSET` and returns the `OLD` row. Affected
  counts report view rows processed. View columns are output metadata with no
  defaults, constraints or value coercion; `UPDATE ... FROM` and conflict
  clauses (`OR ...`/`ON CONFLICT`) are rejected on views.
- Triggers fire per view row with view output columns for `OLD`/`NEW`;
  `INSERT` `OLD` columns and `DELETE` `NEW` columns are `NULL`. Triggers nest
  across tables and views and fail with `trigger recursion depth exceeded`
  past 64 levels. `DROP VIEW` drops its triggers, catalog storage validates
  trigger targets on load, `schema_sql` and `.schema` emit triggers after
  views, and `dump_sql` and `.dump` emit triggers after table rows so restore
  can load data first. Disk restore parses trigger bodies with `CASE`/`END`
  and semicolons as one statement. No disk format or metadata fields changed.
- Disk view-trigger recursion fits the default 2 MiB debug test-thread stack:
  `mutate` delegates table DML to `mutate_table` and disk view DML dispatches
  to per-statement helpers (`view_insert`, `view_insert_select`, `view_update`,
  `view_delete`), so 64 levels return the documented depth error without
  `RUST_MIN_STACK`.
- The same commit prepares the 0.5.0 release: crate and lockfile versions move
  to 0.5.0, the README is restructured and updated for view DML, view triggers
  and trigger-aware dumps, and READINESS, ROADMAP, CHANGELOG and DISK notes
  describe the new behavior and limits. The temporary diagnostic workflows
  were removed so the standard CI matrix is authoritative.

New deterministic tests in `tests/view_triggers.rs` (11 tests) cover parser
forms and rejection of `INSTEAD` without `OF`, `OLD`/`NEW` scope on view rows,
UPDATE/DELETE filtering/aliases/limits/`RETURNING`, explicit rejection of
impossible trigger and view DML forms, NULL/empty inputs and rollback, nested
triggers and views over views, 64-level recursion in memory, v2 and disk
engines, catalog/dump persistence, disk WAL/reopen/dump restore and v2 WAL
recovery. Memory and v2 cases run on every host; disk cases are `cfg(unix)` and
ran on Ubuntu and macOS in this matrix. The Ubuntu and macOS all-target tests
ran the full 11-test suite plus the existing trigger, view, constraint,
migration, pager and crash suites; Windows ran the same non-disk checks.
Clippy is clean after the recursion test's `vec!` was replaced with an array.

Explicit limits: view columns have no defaults or constraints and view DML
values are not coerced to declared view column types; view DML requires a
matching `INSTEAD OF` trigger for the exact event; `UPDATE ... FROM` and
`INSERT` conflict clauses are rejected on views; triggers remain unsupported on
temporary and attached tables; the recursion depth remains 64. `disk-memory`
remains manual and was not run; the Linux, macOS and Windows checks all passed
in the complete matrix above.

---

# COLLATE, expression and partial indexes (2026-12-21)

Commit `330c63b1c69772c4124daa629beec6aef01619e1` on `main` passed the
complete GitHub Actions matrix
([run 50688967329](https://github.com/TheHamiX/RUSQL/actions/runs/50688967329)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

SQL behavior added in this change:

- `COLLATE BINARY|NOCASE|RTRIM` applies to TEXT values in comparisons
  (`=`, `!=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, `IS`, `CASE` and join
  equality), `ORDER BY`, `GROUP BY` and index keys; non-TEXT values keep their
  normal order and NULLs remain distinct/unknown. Declared column `COLLATE`
  becomes the default for comparisons, ordering and index definitions; postfix
  `expr COLLATE name` overrides it (explicit COLLATE wins, right explicit over
  column defaults, then left column collation, otherwise BINARY). NOCASE folds
  ASCII A-Z only and RTRIM strips trailing ASCII spaces only. Unknown names,
  duplicate column `COLLATE` and `COLLATE` in `ON CONFLICT` targets fail
  explicitly. UNIQUE/PRIMARY KEY constraints and unique indexes compare under
  effective collations while NULL keys stay distinct, and rollback restores
  index maps and rows. `ColumnDef` gained `collation` and `Expr` gained
  `Collate`.
- `CREATE [UNIQUE] INDEX name ON table (expr [COLLATE name], ...) [WHERE
  predicate]` accepts deterministic scalar expressions over the target table's
  columns (no parameters, subqueries, aggregates, windows, `*` or other-table
  qualifiers) and partial predicates with the same restrictions. Index maps
  and disk index pages normalize keys by effective collation, include only
  predicate-true partial rows, and update on INSERT/UPDATE/DELETE/ALTER
  RENAME/rollback. The resident and disk cost planners use an index only when
  the predicate has a matching expression and effective collation and, for a
  partial index, a top-level query conjunct matching its predicate; mismatches
  scan safely. Expression keys report cid -2/NULL in `PRAGMA index_info`,
  `ALTER TABLE DROP COLUMN` rejects columns used by index
  expressions/predicates, and RENAME rewrites them. `IndexDef` gained
  `keys`/`where_clause` and `Statement::CreateIndex` gained
  `keys`/`where_clause`.
- Catalog storage keeps legacy `COL`/`IDX` records readable and adds optional
  trailing AUTOINCREMENT/`COLLATE` column fields, `FORMAT` versions 1/2 and
  `IDX2` expression/predicate records only when needed; plain catalogs keep
  their legacy bytes. Disk index layout marker `3` replaces `2`; files with
  marker `2` remain readable through scans and rebuild as `3` on first write,
  and unmarked hashed-layout files keep legacy probes and upgrade on first
  write. Dumps, restores and schema export preserve column `COLLATE`,
  expression keys and partial `WHERE` clauses.
- The full matrix caught and fixed two regressions from the index rewrite:
  resident candidate lookups now iterate composite index key prefixes and
  non-final range components instead of exact-key lookups, and CREATE INDEX
  charges work per scanned row before publishing the index.

New deterministic tests in `tests/collation_indexes.rs` (11 tests) cover
parser acceptance/rejection, comparison/order/group and override precedence,
collated unique constraints/indexes/expressions, expression index
use/maintenance/rollback, partial-index filtering and unique scope,
NULL/empty/rollback cases, validation errors, `PRAGMA index_info` and schema
changes, disk persistence and marker-2 upgrade, schema dump/restore roundtrip,
and legacy catalog format compatibility. Disk persistence cases are
`cfg(unix)` and ran on Linux and macOS. The `v2::plan` unit suite (3 tests)
includes `planner_handles_collations_expressions_and_partial_indexes`, which
asserts normalized probe keys, collation/expression mismatches and partial
conjunct planning. `tests/blobs.rs` covers composite index prefix probes,
non-final range bounds and unique/composite update conflicts. Existing suites
passed unchanged.

SQLite differences kept explicit: partial-index planner use requires a
matching top-level query conjunct, expression matching is structural (no
algebraic rewrites), expression/partial index keys reject parameters,
subqueries, aggregates, windows, `*` and foreign-table qualifiers, and
`ON CONFLICT` targets cannot name a `COLLATE` column. Old marker-2 and
unmarked disk layouts are read through scans and rebuilt on first write.

---

# CTAS, temporary tables and UPDATE FROM (2026-12-20)

Commit `bf779e006f50bae8d3b128520daf6bbe3bf347b7` on `main` passed the
complete GitHub Actions matrix
([run 50675646105](https://github.com/TheHamiX/RUSQL/actions/runs/50675646105)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked companion clippy/check targets |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

SQL behavior added in this change:

- `CREATE TABLE ... AS SELECT` parses with optional `IF NOT EXISTS`,
  `TEMP/TEMPORARY` and `temp.name`/`main.name`. The read query runs first,
  output names must be non-empty and unique, and values are coerced into types
  inferred from source columns/expressions (TEXT fallback). Empty results keep
  the typed columns, NULLs remain NULL, and query/coercion/output-limit errors
  leave no partial table. CTAS tables persist in catalog storage, dumps and
  schema export. `Statement::CreateTableAs` is new.
- Connection-local `CREATE TEMP/TEMPORARY TABLE` stores `TempCatalog` outside
  serialized catalog/WAL/checkpoint/dump state. Unqualified names resolve the
  temp shadow; `temp.name` and `main.name` plus qualified columns/stars select
  the namespace. Temp tables support DDL, DML, CTAS, indexes, AUTOINCREMENT,
  PRIMARY KEY/UNIQUE/NOT NULL/CHECK constraints, savepoints and transaction
  rollback; triggers on temp tables are rejected. `PRAGMA table_list` reports
  the `temp` schema and `table_info`/`index_list` resolve the shadow.
  `Catalog` gained a `temp` field; `CreateTable`/`CreateConstrainedTable`
  gained `temporary`.
- `UPDATE ... FROM` parses and executes with target aliases, joins, derived and
  aggregate sources, `WHERE`, `ORDER BY`/`LIMIT/OFFSET`, `RETURNING`, triggers
  and constraints. Each target row updates at most once from one arbitrary
  matching source row; duplicate target/source aliases are rejected and a
  self-join needs a distinct source alias. NULL assignments stay NULL, empty
  sources/unmatched rows affect zero rows, and errors, constraint failures,
  triggers and output limits roll back the statement or transaction.
  `Statement::Update` gained `alias` and `from`. No disk format or metadata
  fields changed.

New deterministic tests in `tests/ctas_temp_update_from.rs` (13 tests) cover
parser acceptance/rejection, CTAS typing/aliases/NULL/empty/duplicate names,
`IF NOT EXISTS`, query and output row/byte rollback, temp shadowing with
qualified names, connection isolation between `connect()` handles, temp DDL/DML/
CTAS/savepoint rollback, temp constraints/indexes/ALTER/AUTOINCREMENT/trigger
rejection, `PRAGMA table_list` temp reporting, UPDATE FROM joins/derived
aggregates/NULL/empty/unmatched/arbitrary-one matching, target aliases/self-
joins/duplicate aliases, RETURNING/triggers/constraints/transaction rollback,
ORDER BY/LIMIT, prepared parameters and validation errors, and UPDATE FROM
output-limit rollback. Disk reopen, dump/restore and schema export plus legacy
schema_text/dump temp exclusion are also covered; disk persistence cases are
`cfg(unix)` and ran on Linux and macOS. Existing suites passed unchanged.

SQLite differences kept explicit: UPDATE FROM chooses the first matching source
row here, and triggers remain unsupported on temporary tables.

---

# DML RETURNING (2026-12-20)

Commit `b2ab7345743e57d65fd7d668c273b358b1468769` on `main` passed the
complete GitHub Actions matrix
([run 50583214021](https://github.com/TheHamiX/RUSQL/actions/runs/50583214021)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

SQL behavior added in this change:

- `RETURNING {* | table.* | expr [AS alias], ...}` parses, renders and executes
  on top-level `INSERT ... VALUES`, `INSERT ... SELECT`, `UPDATE` and `DELETE`
  in the memory, v2 and disk engines, including `WITH` bodies, ordered/limited
  UPDATE/DELETE, `INSERT OR ...` conflict clauses and `ON CONFLICT` UPSERT.
  `Statement::Insert`, `Statement::InsertSelect`, `Statement::Update` and
  `Statement::Delete` gained a `returning` field (empty when absent). Trigger
  bodies reject `RETURNING` at parse time and in `create_trigger` for
  constructed ASTs; empty returning lists and trailing `RETURNING` on non-DML
  statements fail explicitly. No disk format or metadata fields changed.
- Shared validation/evaluation in `src/returning.rs` expands `*`/`table.*` and
  validates expressions against the target table using SELECT-compatible output
  names. Top-level aggregate and window functions are rejected while subqueries
  may use them; unknown columns/table qualifiers fail before any row is changed.
  RETURNING expressions participate in parameter preflight and prepared
  statement slots (positional and named), work stepping, and output row/byte
  limits, counting star-expanded columns and value payload bytes.
- `INSERT`/`UPDATE` return the post-change row (defaults, generated
  AUTOINCREMENT keys and the updated row for `ON CONFLICT DO UPDATE`), and
  `DELETE` returns the removed row. `INSERT OR IGNORE`, skipped `DO NOTHING`
  and false `DO UPDATE ... WHERE` rows produce no result row. Empty
  `INSERT ... SELECT` sources and zero-row UPDATE/DELETE return an empty
  `Select` with the validated columns. Rows are buffered in memory and emitted
  only after all modifications, triggers and constraints succeed; scalar/IN/
  EXISTS subqueries use the statement-start snapshot, AFTER triggers do not
  alter returned values, and trigger/constraint/limit errors roll back the
  statement. `OR FAIL` retains earlier rows in the statement but returns the
  error without partial RETURNING rows. The disk engine compares returned-row
  counts for `changes()` and preserves `last_insert_rowid()` behavior, and its
  attached-table rewrite preserves the RETURNING field.
- README, CHANGELOG, READINESS and ROADMAP now document RETURNING syntax,
  output naming, snapshot/trigger/rollback behavior, prepared-parameter and
  limit interactions, trigger-body rejection and the AST field addition.
  RETURNING on attached tables is routed through the attached rewrite path but
  has no dedicated test in this change.

New deterministic tests in `tests/returning.rs` (13 tests) cover parser
acceptance and rejection (trigger bodies, empty lists, non-DML trailing
clauses), INSERT/UPDATE/DELETE column names and values, defaults,
AUTOINCREMENT, NULLs, qualified stars, validation errors (unknown column/table,
aggregate, window), empty inputs and conflict skips, UPSERT/REPLACE affected
rows, statement snapshot visibility for subqueries across INSERT/UPDATE/DELETE
and INSERT SELECT, trigger value/side-effect behavior plus BEFORE/AFTER trigger
failure rollback, unique/CHECK/NOT NULL/foreign-key failures and `OR FAIL`,
transaction/savepoint rollback, ordered UPDATE/DELETE limits, prepared
parameter binding/reuse and unbound/mismatch errors, output row/byte limit
rollback, and disk reopen persistence with `changes()`/`last_insert_rowid()`.
Memory and v2 cases run on every host; disk cases are `cfg(unix)` and ran on
Linux and macOS in this matrix. Existing constraint, trigger, migration, pager
and crash suites passed unchanged.

---

# INSERT conflict clauses and UPSERT (2026-12-20)

Commit `179ecbbe5189f0b35797269f4ffdb6335cb7c31c` on `main` passed the
complete GitHub Actions matrix
([run 50578894758](https://github.com/TheHamiX/RUSQL/actions/runs/50578894758)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

SQL behavior added in this change:

- `INSERT OR REPLACE|IGNORE|FAIL|ABORT|ROLLBACK` and
  `ON CONFLICT [(columns)] DO NOTHING|DO UPDATE SET ... [WHERE ...]` parse,
  render and execute for `INSERT ... VALUES` and `INSERT ... SELECT` in the
  memory, v2 and disk engines, including WITH/trigger bodies and attached
  table routing. `Statement::Insert` and `Statement::InsertSelect` gained
  optional `or_conflict` and `on_conflict` fields; disk files and metadata
  retain their existing format.
- Conflict targets must be plain column lists matching a PRIMARY KEY or UNIQUE
  constraint (column indexes and table constraints are both covered).
  Expression, `COLLATE`, ordered and partial-index targets, missing columns,
  duplicate target/assignment columns, non-unique targets and targetless
  `DO UPDATE` fail explicitly at parse or validation time, including empty
  `INSERT ... SELECT` sources.
- `DO UPDATE` exposes existing columns unqualified or with the table name and
  the proposed row through `excluded.*`; parameters, view expansion and
  scalar/EXISTS/IN subqueries use the existing statement-start snapshot,
  validation and work accounting. The updated row is revalidated for local
  NOT NULL/CHECK constraints and all unique keys before firing update triggers.
- NULL keys remain distinct for UNIQUE conflicts; PRIMARY KEY NULL and NOT
  NULL/CHECK violations remain local errors. `REPLACE` deletes every row
  conflicting on any PRIMARY KEY/UNIQUE key and fills a NULL NOT NULL column
  from its default when present. `IGNORE` skips conflicting or locally invalid
  rows. `ABORT` rolls back the statement, `FAIL` preserves rows inserted before
  the conflict in the statement and commits them in autocommit mode, and
  `ROLLBACK` ends and rolls back the active transaction. `AUTOINCREMENT`
  counters advance only for rows actually inserted or updated.
- The disk engine probes its persisted index prefixes for unique conflicts
  instead of scanning every row, and keeps row/index removal, UPDATE triggers,
  cascade/reference validation and partial-FAIL commit behavior on the private
  transaction root.

New deterministic tests in `tests/upsert.rs` cover parser acceptance and
explicit unsupported-target rejection, REPLACE multi-key conflicts and NOT NULL
defaults, NULL-distinct unique keys, IGNORE local/CHECK/NOT NULL/unique and
composite table-key conflicts, ABORT/FAIL/IGNORE/ROLLBACK in explicit
transactions and autocommit, DO NOTHING/DO UPDATE targets, `excluded` and
unqualified/table-qualified existing columns, WHERE filters, multi-row
conflicts, INSERT ... SELECT upserts, constraint failures during upsert updates,
AUTOINCREMENT counters, execution work-limit aborts without partial rows, and
disk reopen persistence. Memory and v2 cases run on every host; disk cases are
`cfg(unix)` and ran on Linux and macOS in this matrix. Existing constraint,
trigger, migration, pager and crash suites passed unchanged.

---

# Atomic backup, restore and migration publication (2026-12-20)

Commit `f05f475174ddd4c9ab1eeeb9f909d36718e9a5b1` on `main` passed the
complete GitHub Actions matrix
([run 50572587399](https://github.com/TheHamiX/RUSQL/actions/runs/50572587399)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

Publication and recovery hardening in this change:

- A shared create-only protocol writes a uniquely named sibling temporary file
  (private mode on Unix), streams and syncs it, closes it, publishes it with a
  hard link that cannot replace an existing destination, syncs the parent
  directory (no-op fallback where the standard library cannot sync directories)
  and removes the temporary file. Before publication errors map to
  `NotCommitted`; after the link they map to `OutcomeUnknown`. Ordinary errors,
  cancellation, stream errors and disk-full failures remove the temporary file
  and preserve any existing destination. `migration::export`,
  `migration::export_legacy` and CLI `--export-csv`/`--dump` file outputs use
  it; CLI file output is streamed through a buffered writer without buffering
  the whole export in memory.
- Migration normalizes source and destination leaf paths under canonical
  parents and rejects destinations whose main or sidecar paths overlap the
  source or any possible source sidecar. It creates, syncs and directory-syncs
  the `.migration-incomplete` marker before creating destination files, drops
  the marker handle before destination creation (required on Windows), and
  treats marker removal plus parent-directory sync as publication; a directory
  sync error after marker removal reports `OutcomeUnknown`. Failed destinations
  are retained with their synced marker so normal open refuses them and retry
  uses a fresh destination; source bytes are never rewritten.
- A destination used as a migration source cleans stale hidden
  `.<name>.<pid>.<counter>.new` hard-link siblings left by an interrupted
  create-only publication before the Unix hard-link alias check. Migration
  explicitly unlocks its source `.lock` on return so an inherited descriptor in
  a concurrently spawned process cannot keep the source busy.
- `save_as` already used the whole-file journal replacement protocol; a new
  regression covers a corrupt journal destination while preserving both the
  current database and existing destination bytes.

New deterministic tests in `src/v2/disk_migration.rs` cover child-process exits
at every export create barrier (write, sync, link and directory sync) and every
migration marker/publication step, observer-error destination state, cancelled
export temporary cleanup, stale publication-link cleanup during migration,
symlink and overlapping-sidecar rejection, and migration/export crash recovery
on Linux, macOS and Windows. `tests/disk_cli.rs` covers atomic create-only CLI
file export preserving existing destinations and leaving no temporary files;
`tests/recovery.rs` covers `save_as` failure preserving the current database
and existing destination. Existing legacy, old-v2, `RUSQLX1` and SQLite
migration fixtures continue to verify readable sources and preserved
identity/metadata; no disk format bytes or SQL behavior changed.
Tests exercise Linux, macOS and Windows runtime paths in the matrix, while the
symlink-specific assertions are Unix-only. This record makes no hardware
power-loss claim beyond the executed process-interruption and fault tests.

---

# Page validation, reuse and vacuum hardening (2026-12-20)

Commit `ff13f8a` on `main` passed the complete GitHub Actions matrix
([run 50566483452](https://github.com/TheHamiX/RUSQL/actions/runs/50566483452)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

Storage hardening in this change:

- Page-file headers and 4096-byte pages validate CRC-32 checksums, page type,
  reserved zero bytes, payload length and page identity; truncated page files
  and truncated headers classify as corruption. Checkpoint roots validate both
  their page-file identity and checksummed page layout while remaining valid
  after in-place reuse of old checkpoint root pages.
- Rewritten leaves drop deleted-key tombstones whenever a live entry remains;
  completely deleted leaves keep tombstones until a later live entry or vacuum.
  Live snapshot clones, cursors and pinned snapshots retain old pages and
  suppress reuse until the last reader drops; reopen discards the in-memory free
  list.
- `Database::vacuum` removes its temporary exact snapshot and all temporary
  sidecars on success, cancellation or error, rejects existing destinations and
  source sidecar aliases, preserves source bytes and pinned snapshots, and
  preserves live row identities, metadata, indexes, constraints and REAL bits.
- New tests in `tests/pager.rs` cover page header/page layout, identity,
  generation, frontier, manifest corruption, truncated files and manifest
  temporary-file cleanup. New tests in `tests/disk_reclaim.rs` cover
  reader-pinned reuse and snapshot retention across reopen, indexed
  delete/reinsert tombstone churn and bounded page reuse, vacuum compaction and
  temporary cleanup, and `StorageFull` overwrite faults on reused pages with
  recovery and retry. Existing 0.4 page files remain readable.

---

# WAL, checkpoint and recovery hardening (2026-12-20)

Commit `ab8d59d` on `main` passed the complete GitHub Actions matrix
([run 50562112744](https://github.com/TheHamiX/RUSQL/actions/runs/50562112744)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated\|bwtree\|replication\|uring)` | all passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 checks |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

The storage layer now has per-instance recovery observers on the WAL, pager
and disk-store open paths. Deterministic tests in `tests/wal_recovery.rs`,
`tests/wal_crash.rs` and `tests/disk_store.rs` add:

- WAL decoding rejection of duplicate commit sequences, sequence gaps, every
  single-byte frame mutation, oversized frames, complete garbage frames, torn
  tails at every final-frame cut and repeated tail truncation.
- Checkpoint decoding rejection of every byte flip, truncation prefix, trailing
  byte, oversized checkpoint and missing checkpoint frontier.
- Prewrite retryable failures and outcome-unknown commit/checkpoint retries
  after reopen, choosing the complete old or new root and continuing with a
  monotonic sequence.
- Injected `StorageFull` write/sync faults and short writes across WAL append,
  checkpoint/WAL rotation and pager publication, plus manifest-swap faults that
  preserve the WAL receipt and re-pin on reopen.
- Process kills at every WAL recovery truncation boundary, every disk-store
  recovery boundary (WAL tail, page tail, manifest re-pin and every replace
  barrier) and repeated crashes during recovery before a final clean recovery.

No file-format bytes or SQL behavior changed; DISK.md and STORAGE.md record the
protocol and tests.

---

# Current CI matrix verification (2026-12-20)

Commit `681a1583f99fafea9e0da827c2bf751880a376f8` on `main` passed the
complete GitHub Actions matrix
([run 50556107399](https://github.com/TheHamiX/RUSQL/actions/runs/50556107399)):

| Job | Measured result |
| --- | --- |
| `msrv` (`cargo +1.89.0 check --all-targets`) | passed |
| `check (ubuntu-latest)` | passed — fmt, denied-warning Clippy, debug/release all-target tests, doc tests, examples and CLI smoke |
| `check (macos-latest)` | passed — same steps |
| `check (windows-latest)` | passed — same steps |
| `optional (accelerated)` | passed — locked fmt, Clippy, tests, bench check, doc tests and Rust 1.89 check |
| `optional (bwtree)` | passed — same companion steps |
| `optional (replication)` | passed — same companion steps |
| `optional (uring)` | passed — same companion steps |
| `disk-memory` | skipped — manual `workflow_dispatch` 512 MiB/128 MiB acceptance |

This change is limited to test portability, CI matrix behavior and one
platform-stack correction:

- The `disk_rows` helpers in `tests/step2.rs`, `tests/step3.rs` and
  `tests/step3_triggers_attach.rs` are `cfg(unix)`, matching their only callers,
  without file-level or global `allow(dead_code)` suppressions.
- The `check` job strategy sets `fail-fast: false`, so one host failure no
  longer cancels the other platform jobs.
- The `rusql-memory` shell runs its command loop on a 16 MiB thread, so its
  documented 64-level parser nesting limit returns the normal limit error
  instead of overflowing the Windows main-thread stack in debug builds. No
  parser, SQL or storage semantics changed.

All three root hosts ran the stable-toolchain jobs; the MSRV and companion jobs
also ran Rust 1.89.0 checks. Windows CI now executes the enabled persistent-disk
paths covered by its suites at runtime. This record still makes no claim about
filesystems, hardware failure or durability beyond the executed CI tests.

---

# Current disk-engine verification (2026-12-12)

Primary API and CLI names select disk SQL. The final root source tree passed
all checks below without executable-source changes during the run.

| Check | Measured result |
| --- | --- |
| `cargo fmt --all -- --check` | passed |
| `cargo clippy --all-targets -- -D warnings` | passed |
| `cargo test --all-targets --quiet` | 561 passed, 0 failed, 5 ignored drivers |
| `cargo test --release --all-targets --quiet` | 561 passed, 0 failed, 5 ignored drivers |
| `cargo test --doc --quiet` | 3 passed |
| `cargo +1.89.0 check --all-targets` | passed |
| `cargo check --target x86_64-pc-windows-gnu --all-targets` | passed; compile only |

Exact receipts and before/after manifests are retained locally under
`.freebuff/orchestration/2026-12-12-disk-final/stable/`. Combined source digest:
`a759c1f501b142ffb359c4d0fcbd2aeb8c7c1fa16d5e04ee0d01fb7bfa335ea6`.
This pre-CI-fix digest covers root Rust sources, tests, examples, manifests and lockfile;
see the manifest for exact paths. The ignored tests are explicit subprocess or
large acceptance drivers, not silently passing cases. Regular suites execute
small hard-limit controls and parent-driven crash tests.

GitHub's first matrix found a Windows-only `unused_mut` lint in spill directory
setup. The follow-up scopes mutability inside the existing Unix branch and
preserves its 0700 mode. Local Linux and Windows-target denied-warning Clippy,
13 focused spill/memory tests and Rust 1.89 checks pass after the change. The
successor GitHub matrix is authoritative for completed platform jobs; see
[release CI](orchestration/release-ci.md). No operator/storage algorithm changed.

The expanded 512 MiB / 128 MiB hard-address-limit suite has completed wide
reads, external operators, all-row writes/indexes/delete and a separate
old-v2 import, exact export, portable reimport and count chain. The migration
child stayed below 7 MiB peak RSS and preserved its source bytes. The final full-width constraint/cascade/crash/recovery memory run also passed:
all ten phases completed under the same hard limit, including expected crash
exit 77 followed by recovery, rollback, mutation and reopen. The constraints
phase cascaded 8,192 rows and rejected three invalid writes. These large runs use
pinned executables; worker reports distinguish their source manifests from later
API/control changes. See [memory acceptance](orchestration/disk-memory-next.md)
and [migration acceptance](orchestration/disk-migration.md).

Fresh companion checks: acceleration 13 tests, replication 19 tests plus one
compile-fail doc test, BwTree 12 tests; the Linux WAL adapter has seven default
tests and two explicitly executed native tests. Acceleration and replication
Clippy and Rust 1.89 checks pass. The historical video project's ESLint and
TypeScript checks pass; its narrative remains explicitly labeled version 0.2.
Persistent runtime evidence is Linux-only. Cross-compilation does not establish
Windows runtime support; persistent directory sync requires Unix.

The older integrated-profile results below are historical, before authoritative
disk SQL, and do not substitute for current evidence.

---

# Integrated 0.3 + v2 validation

Date: 2026-12-11 (Asia/Tehran). Local host: x86_64 Linux, Rust 1.100.1;
minimum-version checks use Rust 1.89.0. This record covers the user's current
project folder, with the embedded candidate, v2 adaptation, SQL page adapter
and optional companion crates integrated together. Changes are local and
uncommitted; HEAD remains `742f5f3e32b4ed092f370e57de3e72151a0c41f0`.
No remote publication or release is implied.

## Combined gates

| Command / scope | Result |
| --- | --- |
| `cargo fmt --all -- --check` | passed |
| `cargo clippy --all-targets -- -D warnings` | passed |
| `cargo test --all-targets --quiet` | 443 passed, 0 failed, 1 intentionally ignored helper |
| `cargo test --doc --quiet` | 3 passed |
| `cargo test --release --all-targets --quiet` | 443 passed, 0 failed, 1 intentionally ignored helper |
| `cargo +1.89.0 check --all-targets` | passed |
| `cargo check --target x86_64-pc-windows-gnu --all-targets` | passed; compile only |
| Four optional crates: all-target tests, Clippy with denied warnings, Rust 1.89 | 49 default tests passed; all eight lint/MSRV commands passed |
| Explicit native io_uring/direct-page acceptance | 2 passed, native Uring selected |
| `git diff --check` | passed |

The root suite's ignored test is a subprocess crash driver invoked explicitly
by its parent tests. The optional io_uring suite's two native tests are ignored
by default and were then run explicitly with `--ignored`; both passed.
There are no observed failures. Persistent v2/pager tests require Unix directory
sync; in-memory v2 tests remain portable. The added review tests now apply the
same platform guards. Cross-compilation does not establish Windows runtime
behavior. macOS and Windows CI remains configured but was not run here.

Raw logs, exact command receipts, CLI output and source manifests live under
`.freebuff/orchestration/2026-12-11-final/` (ignored local evidence). The initial
core gate captured source hashes; the only subsequent test-source change added
Unix guards to four persistent `orchestration_v2` cases and their helpers.
The complete formatting/lint/debug/release/doc/MSRV gate was repeated after
that change with identical passing counts and no source changes during the run.
Optional verification recorded
unchanged hashes for all 72 core/experiment Rust, manifest and lock files in its
scope. The final 132-file executable-source/manifest/model digest is
`a479e290ac0fda28d9b5572021637aed638e060432e29ab92b2460de3d50cdce`
(sorted relative path, NUL, file bytes, NUL). Per-worker reports describe earlier
red/green evidence separately.

CI includes root MSRV, Linux/macOS/Windows root suites and examples, plus four
Linux jobs for optional crate formatting, lint, tests and MSRV. Native tests
need supported hosts and are deliberately not forced on generic hosted runners.

## Executed behavior

- Asserting examples: `prepared`, `embedded` and `v2`; SQL script
  `examples/embedded.sql`. v2 checks actual SQL/page equality, immutable snapshots,
  cascade row identities, checkpoint and reopen.
- Twelve final CLI steps matched exact expected outputs: constrained SQL,
  reopen, dump/restore into a fresh database, CSV export/delete/import, shared
  read-only query and rejected write. Final integration suites also cover the
  `rusql-v2` import/checkpoint/export/reopen workflow and preserved source bytes.
- Legacy journal and v2 WAL/checkpoint tests exercise injected I/O failures,
  bounded child-process exits, repeated recovery and indeterminate fencing.
  Page tests cover interruption before, during and after auxiliary publication,
  post-WAL page failure preserving success, explicit rebuild and concurrent
  complete multirow snapshot views.
- Eleven page integration cases prove reads decode real page values (corruption
  fails explicit page SQL), retain snapshots/identities through DDL and deletion,
  share cancellation/work limits, and clean normal generations after final use.
- Independent SQL review fixes cover nonlateral derived binding, cyclic and
  self-FK key swaps, exact REAL bits, schema/constraint recovery, malformed replay
  frontiers and read-only atomic work. Independent cascade readback passed all
  43 focused cases (16 new + 27 baseline) and the original delayed-deletion
  NOT NULL/UNIQUE repros; surviving invalid rows still reject and roll back.
- Optional default tests: acceleration 12, BwTree 12, replication 18, io_uring 7.
  Two explicit native tests cover required direct pages and native short-read /
  chunked-write / SQL-recovery paths on this host. Companion example runs from
  the integration wave are documented in `orchestration/experiments.md`.

## Bounded models and media

All three protocol models were freshly run on 2026-12-10; model sources have not
changed since. TLC jar provenance, checksum, tool version and exact command are
recorded in `orchestration/experiments.md`. Generated/distinct states and depth:
commit 64/33/11, checkpoint 297/120/14, directory 113/48/8. All completed without
errors or queued states. These finite models do not prove the Rust implementation
or arbitrary device failures. Fresh logs are `models/*/verification.txt`.

The retained project-intro video describes the historical 0.2 baseline, labeled
in its README. Its ESLint/TypeScript check passed and all 12 referenced media/font
assets were present; no updated video was requested or represented as delivered.

## Practical boundaries

The embedded 0.3 contract is in [READINESS.md](READINESS.md); additive behavior is
in [V2.md](V2.md). The existing v2 implementation and all four optional crates
are integrated, and SQL commits now maintain an actual page projection. General
SQL catalogs, indexes, staging and snapshots still reside in RAM. Explicit page
SQL materializes all live tables within configured bounds. It is not beyond-RAM
SQL planning. Each changed row currently syncs a pager root; no new throughput
claim follows from correctness tests.

WAL/checkpoint state is authoritative; auxiliary page failure cannot revoke a
successful WAL receipt. Crash-orphaned page generations are ignored on reopen
and need offline housekeeping. Persistent v2 is unsupported on Windows until a
directory-sync durability profile exists. Replication is the specified bounded
row-register protocol and SQL projection, not arbitrary schema/FK conflict
resolution or a network service. BwTree/SIMD/direct I/O remain explicit opt-ins.

No local suite certifies every filesystem/controller, hardware power loss,
all-process memory/time isolation, full SQLite conformance or the entire
aspirational NEXTGEN roadmap. These are explicit limits, not failed local gates.

## Final-source workload observations (2026-12-11)

Built optimized `bench_cursor` and `bench_topk` examples against the exact final
source above. Commands, outputs and exits are in `bench-results.json` and
`bench-*.log` under the final evidence directory. All exited successfully.

The 50,000-row cursor workload verified 256-byte payloads and checksum
1,262,775,000 in separate processes. Query time excludes construction; process
peak RSS includes the full in-memory catalog and allocator behavior.

| Mode | Query elapsed | Peak RSS |
| --- | ---: | ---: |
| Eager SELECT | 25.316 ms | 63,896 KiB |
| Streaming cursor | 4.523 ms | 22,720 KiB |

One sample per mode does not establish a performance guarantee or memory quota.
The 20,000-row top-k workload used six warmup pairs and 21 alternating measured
pairs with equal first-ten checksums 11,840,266,464,162,558,918.

| Ordering | Median | Nearest-rank p95 |
| --- | ---: | ---: |
| Full sort + first ten | 10.056 ms | 11.308 ms |
| SQL LIMIT 10 | 4.185 ms | 5.117 ms |

These observations compare two paths within this engine on this host only.
Reproduce with `cargo build --release --example bench_cursor --example bench_topk`,
then `/usr/bin/time -f 'max_rss_kib=%M' target/release/examples/bench_cursor eager`
(and `cursor`), and `target/release/examples/bench_topk`.

## Historical workload observations (2026-12-07)

Built with `cargo build --release --examples --bin rusql`. These are local
observations, with no comparisons to another database or speed guarantees.

`bench_cursor` generates 50,000 rows with one INTEGER and a 256-byte TEXT field.
Each mode runs in a separate process, verifies all rows and the same checksum
1,262,775,000, and consumes/discards the query rows. Query elapsed time excludes
data generation; `/usr/bin/time` peak RSS includes the whole process and catalog.

| Mode | Query elapsed | Peak RSS |
| --- | ---: | ---: |
| Eager SELECT | 31.316 ms | 64,068 KiB |
| Streaming cursor | 6.864 ms | 22,760 KiB |

One sample per mode; RSS includes allocator behavior and retained database memory.
This does not establish a total-memory bound. Reproduce with:

```sh
cargo build --release --example bench_cursor
/usr/bin/time -f 'max_rss_kib=%M' target/release/examples/bench_cursor eager
/usr/bin/time -f 'max_rss_kib=%M' target/release/examples/bench_cursor cursor
```

`bench_topk`: 20,000 rows, k=10, six warmup pairs and 21 measured alternating
pairs; both paths verified checksum 11,840,266,464,162,558,918.

| Ordering | Median | Nearest-rank p95 |
| --- | ---: | ---: |
| Full sort + Rust first ten | 16.549 ms | 26.339 ms |
| SQL LIMIT 10 | 6.837 ms | 10.589 ms |

`bench` also completed indexed/scanned/prepared reads, DML, grouping, joins and
file writes. Parse-included/prepared 2,000 PK queries had identical checksums.
500 single-row autocommit inserts into a 1,000-row file took 921.45 ms, including
whole-file journal/snapshot writes; reopen of the resulting 1,500 rows took
1.08 ms. These measurements include final prepublication validation. Rerun after
implementation or host changes.

## PRAGMA setter validation (2026-12-22)

`tests/pragmas.rs` adds six integration cases covering success, validation
errors, NULL behavior, transaction/savepoint/atomic rollback, connection-local
reset, writable reopen and read-only legacy connections across the legacy
memory, v2 memory, persistent v2, disk, snapshot and CLI paths, plus
`USER_VERSION` catalog roundtrips and malformed records. `tests/step3.rs`
now expects `PRAGMA foreign_keys = OFF` to succeed and verifies the
query/set/query cycle.

Code/test commit `75265af` passed the quick all-target job `157297231919`
(4m50s: check, Clippy with `-D warnings`, `cargo test --all-targets`,
`cargo test --doc`) and full CI run
[50953148986](https://github.com/TheHamiX/RUSQL/actions/runs/50953148986):
MSRV `157297231767` (20s); optional accelerated `157297232387` (41s), BwTree
`157297232292` (28s), replication `157297232144` (31s), io_uring
`157297232284` (35s); Ubuntu `157297232109` (14m13s), Windows
`157297232299` (17m0s), macOS `157297232318` (22m49s). The temporary quick
workflow is removed after this validation without changing source or tests.
