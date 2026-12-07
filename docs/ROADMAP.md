# rusql roadmap

rusql 0.2.0 is an embedded, single-process SQL engine with a deliberately limited dialect. It does not claim complete SQL or SQLite compatibility. This roadmap lists future work, not implemented capabilities or release commitments.

## Current baseline

- Safe Rust with no external dependencies.
- Embedded library, interactive shell, SQL files and stdin execution.
- Queries, joins, grouping, aggregates and equality indexes.
- Atomic statement mutations, explicit transactions and atomic batches.
- Schema changes, constraint validation and replayable schema exports.
- Local file persistence, regression tests and Linux/macOS/Windows CI.

## Suggested delivery order

1. **Parameterized execution.** Define placeholder syntax and typed bindings for the Rust API. Test missing/extra bindings, NULL, repeated placeholders and transaction behavior. Keep values separate from SQL syntax.
2. **Compound queries.** Implement UNION and UNION ALL, specifying column-count validation, duplicate handling and final ORDER BY/LIMIT semantics.
3. **Data interchange.** Add CSV import/export with explicit quoting, headers, NULL representation and transactional import failures.
4. **Broader query grammar.** Design subqueries and CTEs separately, including name binding, correlation rules and recursion limits before implementation.
5. **Query performance.** Measure range/IN index planning, indexed joins and stable row identifiers against representative workloads. Preserve indexed/scanned result equivalence and residual predicate validation.
6. **Storage durability and concurrency.** Design file locking, a journal/WAL and crash recovery together with compatibility and recovery tests. The current whole-file, single-writer model remains the documented contract until those guarantees are implemented.

## Completion criteria for each milestone

- Define supported syntax, API behavior and explicit exclusions.
- Add success, error, empty-input, NULL and transaction regression tests as applicable.
- Preserve existing persisted data or document and test a migration.
- Pass formatting, Clippy, debug/release tests and documentation tests.
- Update the supported dialect, examples and changelog with actual behavior.

SQLite compatibility would need its own versioned compatibility target and conformance suite; completing this roadmap alone would not establish it.
