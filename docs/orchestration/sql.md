# SQL acceptance review

Objective: independent acceptance review of the imported 0.3 SQL/composition and
integrity implementation. Current ownership is this report and
`tests/orchestration_sql.rs`; production changes belong to the coordinator.

Source choice: inspected feat/v0.3 (9324387) and the newer uncommitted
`/home/thehamix/.codex/worktrees/embedded-completion/RUSQL` read-only. The latter
contains the compatible prepared/BLOB/resource APIs and has been imported by the
coordinator. No source/test edits were made before that import. The old graphify
map was checked but predates these features; source is authoritative.

Reviewed: flat compound planning/left fold/UNION keys/tails/bounds; parameter
allocation/preflight; query schema/execution, EXISTS rewrite, lexical contexts,
CTE/derived materialization; constraint validation and referential-action queue;
staged DML, schema dependencies; existing compound/subquery/CTE/constraint tests.

Repros being verified in `tests/orchestration_sql.rs`:

- Derived tables inside scalar queries inherit outer row bindings. Parser lowers
  derived sources to ordinary WITH definitions (`src/parser.rs:847`), and query
  child contexts retain parent correlation without an outer barrier
  (`src/query.rs:435`, `src/query.rs:95`). Contract says derived tables cannot
  correlate. Test expects a binding error.
- Self-referential ON UPDATE CASCADE may rematch already updated keys:
  `src/constraints.rs:352` uses the post-statement catalog as matching snapshot;
  matching `row` at line 404 can undo/reapply the original parent update. Test
  swaps two keys while retaining labels and expects swapped label/key pairs.

Observed findings (reported to coordinator):

1. **P1: cascade matching uses post-update child keys.** Confirmed silent wrong
   result: create `t(id INT PRIMARY KEY, parent INT REFERENCES t(id) ON UPDATE
   CASCADE, label TEXT)`; insert `(1,1,'a'),(2,2,'b')`; run
   `UPDATE t SET id=3-id,parent=3-parent`. Expected `(2,2,'a'),(1,1,'b')`; actual
   `(2,1,'a'),(1,2,'b')`. `src/constraints.rs:352` clones `after` and lines
   398–438 match old parent transitions against already-updated child values.
   When the FK is the primary-key column itself, a key swap oscillates until
   `foreign key cascade depth limit exceeded`. New regressions cover both.
2. **P2: derived sources inherit outer correlation.**
   `CREATE TABLE t(n INT); INSERT INTO t VALUES(7); SELECT (SELECT d.n FROM
   (SELECT t.n AS n) d) FROM t` succeeds with 7, contradicting the nonlateral
   contract. Parser erases derived provenance at `src/parser.rs:847`; schema/run
   WITH child contexts in `src/query.rs:435` / `src/query.rs:320` retain outer
   scopes. Preserve derived-source identity and install a row-correlation barrier
   for that source while retaining lexical CTE lookup. The new rejection test
   fails because the invalid query is accepted.

Exact checks/outcomes: `cargo test --test orchestration_sql` (2026-12-10) ran
5 tests: 2 pass, 3 fail, all failures above. Passing tests cover EXISTS compound
projection elision and prepared CTE/scalar/UNION composition with named/sparse
numbered slots, exact BLOB/NULL keys and final ordering. Only this test file was
formatted with `rustfmt --edition 2021 tests/orchestration_sql.rs`. No build or
test ran before the coordinator's import-complete signal.

## Bounded derived fix (authorized follow-up)

Ownership expanded to ast/parser/query/params plus
`tests/orchestration_derived.rs`. Other source remains coordinator-owned.
Implementation adds `Statement::Derived(Box<Statement>)` around generated
derived-source definitions. This preserves CommonTableExpr/Select/TableRef
public struct literals, unlike adding an origin field. The wrapper installs
`outer_barrier=true` for schema binding and runtime execution; parent contexts
remain visible for lexical CTE tables. Shared read classification, parameter
preflight, EXISTS rewrite and grouped-correlation traversal recognize it.

RED: `cargo test --test orchestration_derived` before the fix: 4 tests,
1 pass / 3 fail as expected (invalid correlation accepted via ordinary,
prepared and atomic APIs). Controls already passed for lexical CTE lookup,
internal scalar correlation, compound sources and explicit correlated CTEs.

Cross-file request integrated by coordinator: recursive Derived classification
in db/cursor read-query helpers and inclusion in exec's exhaustive query arm.
No worker edits to constraints or orchestration_sql after reassignment.

GREEN: `cargo test --test orchestration_derived --test subqueries --test ctes
--test compound --test prepared --test cursor`: **52 passed, 0 failed**
(6 derived + 13 subquery + 3 CTE + 16 compound + 4 prepared + 10 cursor).
The first post-fix run exposed an incorrect new-test output-label expectation
(`d.n` is preserved without an alias); the fixture now explicitly uses `AS n`.
No production adjustment was needed for that expectation.

Barrier checks include qualified/unqualified outer names, two ancestor scopes,
empty outer sources, CTE and scalar subqueries inside a derived source, UNION
arms and joined derived sources. Controls preserve outer lexical CTE lookup,
correlation internal to a derived query, explicit correlated CTE definitions,
and materialized correlated CTE rows consumed by derived queries. Both schema
and runtime handlers install the same barrier. No remaining barrier loophole
was found in the reviewed contexts. This is bounded regression evidence, not
universal SQL conformance.

Files changed for the bounded fix: src/ast.rs, src/parser.rs, src/query.rs,
src/params.rs, tests/orchestration_derived.rs and this report. Public struct
literals remain unchanged; exhaustive Statement matches need the new variant.

Additional compatibility: `cargo test --test parameters --test parser --test
schema_parser`: **25 passed, 0 failed**. Combined focused evidence: 77 passed.
`rustfmt --edition 2021 --check src/ast.rs src/parser.rs src/query.rs
src/params.rs tests/orchestration_derived.rs` and owned-file
`git diff --check` passed. No full-repository formatting or commits performed.

Next action: coordinator combined full-suite/v2 checks. If v2 introduces another
Statement classifier or traversal, include Derived recursively. FK fixes remain
assigned separately; the earlier failing orchestration_sql results above are
historical RED evidence, not a claim about their current state.

## v2 / 0.3 compatibility review (read-only)

Reviewed original `codex/rusql-nextgen` **37af1ba** write_batch.rs, codec.rs,
mod.rs/ids.rs, identity/durability tests, plus current Catalog constraints,
constraint execution and the v2 integration report. Line numbers below refer
to that original commit unless prefixed `current`. No builds/tests or production
edits were performed in this review; v2 source is actively landing elsewhere.

Required adaptations, consistent with the v2 worker's existing plan:

- `write_batch.rs:266–309`: remove the special DELETE evaluator and execute
  every mutation through current `exec::execute_stmt_bound`. The reference
  directly removes rows, bypassing FK RESTRICT/NO ACTION/CASCADE/SET actions,
  statement-snapshot subqueries, work steps and staged validation. Do not derive
  deleted identities by comparing values/PKs: duplicate rows are legal and
  PK updates retain identity. Record exact removal offsets in operation order
  from `Table::remove_rows` and every cascade round, then filter the parallel
  RowId vectors at each event. Record/discard events within a successful
  statement scope; failed staged statements must publish neither IDs nor rows.
  Current `constraints.rs:479` directly compacts cascade rows and needs the same
  exact-offset hook (or delegation to `remove_rows`). UPDATE and cascaded UPDATE
  retain positions/RowIds; SET NULL/DEFAULT are puts, never delete+new identity.
- `write_batch.rs:311–370`: cover CreateConstrainedTable (allocate table/column
  IDs and bump schema), InsertSelect and WITH INSERT (allocate appended RowIds),
  WITH UPDATE/DELETE (same observer as ordinary DML), AddConstrainedColumn (one
  ColumnId), AddConstraint/DropConstraint (bump schema, no row/column ID changes).
  Renames preserve IDs. Constraint ALTER/renames may change FK/CHECK metadata on
  other tables, so include the **complete** schema catalog, not only the target.
  Missing CreateConstrainedTable handling can otherwise return success yet emit
  an empty batch because the new table never enters `identities`.
- `TableSchema` (`write_batch.rs:30–34`) and `State::schemas` (`:121–157`) contain
  Table only; table constraints live separately in current Catalog.constraints.
  `codec.rs:144–147` builds a fresh Catalog with one table and no constraints,
  dropping composite PK/UNIQUE, CHECK and FK metadata from WAL/checkpoint/import.
  Store full schema constraints in versioned R2B2, continue reading R2B1 as
  explicitly constraint-free. Decode one complete schema catalog before
  reference validation; independent one-table validation cannot resolve FK
  target keys/cross-table dependencies. Replacement must clear stale constraint
  entries for dropped/renamed tables. `codec::checkpoint` uses the same schemas,
  so both WAL-only reopen and checkpoint reopen need acceptance evidence.
- `State::apply` (`write_batch.rs:487`) only rebuilds local indexes. After all
  schema changes, deletes and puts, validate the **whole reconstructed catalog**
  with current constraint validation; do not rerun cascades on replay, because
  their final row deltas are already logged. Validate at batch end so valid key
  swaps and cyclic atomic inserts are not rejected halfway through replay.
- Atomic batches must reproduce current NO ACTION final-state validation and
  immediate RESTRICT. Propagate a deferred binding control through WITH DML;
  final validation must occur for atomic savepoints inside explicit transactions,
  even before COMMIT. Ordinary explicit-transaction statements remain immediate.
  Shared read classification must include Derived/With/Compound for both live
  connections and snapshots; this is already in the integration worker's plan.

Additional concrete defect in the original, outside its stated plan:

- **Payload comparison must preserve storage identity, not SQL equality.**
  `write_batch.rs:94` uses Row/Value equality when deciding whether a put exists;
  current `value.rs:325` deliberately treats signed REAL zeros and NaN payloads
  as equal for SQL collection keys. Create REAL `-0.0`, then UPDATE it to `0.0`:
  the row is SQL-equal so `between` emits no put; `mod.rs:681–688` treats the
  transaction as empty and drops the actual storage change. If another row is
  changed too, the new float may appear in memory but revert on WAL reopen.
  Compare exact typed payloads (REAL `to_bits`, separate enum variants) for WAL
  delta detection; keep SQL Value equality for UNION/UNIQUE/FK semantics.
  Assert `to_bits()` in regression tests since Value equality hides this defect.
- `State::estimated_bytes` (`write_batch.rs:159`) omits constraints, including
  legal CHECK text/AST allocations up to 16 MiB per clause and named/FK vectors.
  Include those in retained-version estimates to avoid unaccounted pinned
  schema snapshots under `max_retained_bytes`.

Meaningful acceptance additions for v2 worker: stable RowId vectors before and
after root+multi-level cascade DELETE with duplicate child rows; self-FK key
swaps; WITH/INSERT SELECT; SET NULL/DEFAULT retaining IDs; constrained DDL and
constraint-only ALTER then WAL reopen and checkpoint reopen; legacy import of
composite keys/CHECK/cyclic FKs; rollback after rejected cascade/CHECK; exact REAL
zero/NaN payload updates alone and mixed with another row change. Validate that
old R2B1 fixtures still load and counters never reuse surviving identities.

Next action: coordinator relay adaptations to v2 worker and integrate exact
removal hooks with the in-flight FK fix. No SQL worker production changes are
needed for this read-only review.

## Adapted v2 independent acceptance (2026-12-10)

Read current adapted codec/write_batch/mod/identity_tracking plus current
cascade/Table removal hooks. Worker is still editing; source locations are
provisional. Only new `tests/orchestration_v2.rs` and this report were edited.

**P2 confirmed:** `v2::Database::execute_atomic` always calls final full-catalog
constraint validation, including all-read batches (`src/v2/mod.rs`, final
`validate_constraints` call in execute_atomic). With a valid 30-parent/30-child
catalog reopened using max_work_steps=20, `execute_sql("SELECT 1")` passes but
`execute_atomic("SELECT 1")` fails `execution work limit exceeded`. The 0.3
facade deliberately shortcuts read-only atomic batches; they neither mutate
constraints nor need a full FK scan. Add a shared `query::is_read` all-read path
before beginning/staging/final validation, retaining active-transaction reads.
Reported exact repro to coordinator; production untouched.

`cargo test --test orchestration_v2`: **6 passed, 1 failed** (the finding above).
New passing evidence covers:

- Named CHECK addition/drop, composite FK/PK, parent table/column rename,
  constrained-column add/drop; stable TableId/ColumnId/RowId through WAL-only
  reopen then checkpoint reopen; restored constraints still reject violations.
- WITH DELETE cascades across two child tables containing duplicate rows;
  failed atomic savepoint discards removal events and preserves previous work.
- Multiple self-cascade deletion rounds compact one table while preserving
  exact survivor IDs; later parent/self-link update retains those IDs.
- Atomic savepoint inside explicit transaction rejects missing final FK parent
  before returning; valid child-before-parent succeeds with NO ACTION deferral.
- Final atomic **write** validation honors low work limits and restores schema
  state in both autocommit and explicit-transaction savepoint paths.
- Mixed REAL signed-zero/NaN-bit changes plus another row update survive WAL,
  constrained schema renames and checkpoint; assertions use to_bits().

No other concrete codec/recovery/identity defect found in that reviewed scope.
Receipt capture saves/restores an enclosing thread-local recorder with a Drop
guard; current SQL execution offers no callback that nests another v2 execute.
WITH and correlated subqueries stay inside one capture; failed staged mutations
discard their captured removals. This is source inspection plus observable
identity evidence, not a claim to have directly unit-tested private reentrancy.

Next action: coordinator/v2 worker fix all-read atomic shortcut, then rerun
`cargo test --test orchestration_v2`. No pager adapter review or broad test run
was performed.
