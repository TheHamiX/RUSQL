# Task 2 implementation report

Base: `59743eb` (reviewed Task 1 BLOB implementation). Scope: typed parameters, reusable immutable prepared syntax, and bounded syntax cache. Only the attached rusql-expansion checkout was changed. No external dependencies or unsafe code were added.

## Delivered

- Canonical `Expr::Parameter(Parameter)` nodes compare by one-based slot, with original occurrence spelling retained for stable labels. Lexer supports anonymous, explicit numbered, and exact case/prefix-sensitive Unicode named parameters. Parser collects per-statement metadata during its one parse; slot range is checked before metadata resizing. Highest-slot count, sparse slots, named ownership, aliases and exact lookup follow the approved rules.
- Public cloneable `PreparedStatement` owns `Arc<PreparedInner>` containing exact SQL, AST and metadata. Preparation requires exactly one nonempty statement and does not resolve schema. Execution borrows its AST, INSERT/UPDATE/DELETE expressions and SELECT projection expressions (Cow owns only synthesized star columns). It does not clone the complete AST or substitute literals.
- Fresh immutable bindings borrow positional values or hold indexed borrowed named references. Binding validation rejects incorrect positional count and missing/extra/duplicate/unnameable named inputs before dispatch. Explicit NULL remains supplied.
- Internal binding context reaches recursive evaluation, aggregate arguments, lazy functions, CASE, validators, JOINs, DML, predicates, grouping/having, ordering, LIMIT/OFFSET, and equality-index selection. Indexed keys use raw typed values. Parameter labels retain spelling; integer ORDER BY bindings remain value expressions.
- Iterative depth/parameter preflight covers every expression root at database and direct executor boundaries, and entire expressions at public evaluation boundaries. Both batch APIs preflight every statement before the first operation. Existing public entry points and Scope remain compatible.
- Database prepared/convenience/named APIs use existing transaction and persistence dispatch, validate current schema each execution, and enforce the receiving database's SQL byte limit. Handles survive eviction, clearing and database destruction.
- Exact SQL LRU defaults to 32 entries and aggregate 1 MiB SQL bytes. Zero clears/disables, shrinking evicts immediately, oversized statements bypass insertion without displacing useful entries. Values/results/schema plans are absent from cache state.

## Evidence and test sequence

The first file written was the exact compiling parser regression requested in the brief. `cargo test --test parameters` on the unchanged engine compiled and failed at the assertion in `placeholders_parse_outside_quotes_and_comments`: **0 passed, 1 failed**. Production changes followed that failure.

The broader public API tests were added alongside the implementation once the interfaces existed; their initial run was green (7 parameter + 3 prepared tests). This is not a claim that every individual API regression had an observed pre-implementation red run. Additional preflight/depth and failed-save cases brought the focused suite to 13 tests. A deliberate temporary mutation making parameter equality depend on spelling caused `slots_names_gaps_and_alias_identity` to fail on grouped `n + ?1` versus `n + ?01` (**0 passed, 1 failed, 8 filtered**); restoring slot-only equality immediately passed the same test. The temporary mutation was removed.

Final validation after restoring the mutation:

- `cargo test --test parameters --test prepared`: **13 passed** (9 + 4).
- `cargo test --release --test parameters --test prepared`: **13 passed**.
- `cargo test --all-targets`: **130 passed**, no failures. Includes 2 private cache tests, existing parser/query/schema/transaction/storage/numeric/NULL/depth regressions, and all 11 Task 1 BLOB tests.
- `cargo test --doc`: **1 passed**.
- `cargo fmt --all -- --check`: passed.
- `cargo clippy --all-targets -- -D warnings`: passed. Initial Clippy run found needless borrows introduced during borrowing conversion; fixed. A subsequent run found one cloned test slice; fixed with `slice::from_ref`.
- `cargo +1.89.0 check --all-targets`: passed.
- `git diff --check`: passed.

Tests exercise mixed/sparse/named aliases and prefix/case/Unicode names; exact arity and errors; SQL-injection-shaped values; quoted/comment markers; zero/overflow/max slots and nonvalue positions; missing bindings in empty/lazy/batch/direct paths; every SELECT preflight root; direct AST depth; changing values and stable labels; bound SELECT/DML/JOIN/aggregates/LIMIT/OFFSET/ORDER BY; indexed/scan NULL/BLOB/large numeric parity; schema evolution and rollback; cross-database ownership and SQL limits; transaction mutation preservation; failed autocommit and failed commit retry/reopen; cache exact keys, LRU, shrinking, disabling, aggregate byte budget, oversize bypass and owned-handle lifetime.

## Files and remaining concerns

Runtime: `src/ast.rs`, `src/lexer.rs`, `src/parser.rs`, `src/params.rs`, `src/statement.rs`, `src/statement_cache.rs`, `src/eval.rs`, `src/validate.rs`, `src/exec.rs`, `src/db.rs`, `src/lib.rs`.

Regressions: `tests/parameters.rs`, `tests/prepared.rs`. This report is the only retained task-control addition; local scripts/logs are ignored development artifacts.

No known implementation blocker. The cache budget counts SQL bytes, as specified, not total AST allocation. Existing grouped validation still clones normalized expression subtrees for comparison; prepared execution does not clone the whole statement. No benchmark or compatibility/performance claim is made here; milestone documentation and checksummed benchmark work belong to the next task. Review should independently inspect all propagation and ownership seams.

Commit: recorded by the controller from the commit containing this report (message `feat: add typed parameters and reusable prepared execution`).
