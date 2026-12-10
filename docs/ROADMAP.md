# rusql roadmap

rusql 0.2.0 is an embedded, single-process SQL engine with a deliberately limited dialect. It does not claim complete SQL or SQLite compatibility. This roadmap lists future work, not implemented capabilities or release commitments.

The selected direction is an embedded, file-backed engine. See the
[readiness contract](READINESS.md) for the current assessment, proposed completion
gates and the concrete next SQL milestone. Completion means satisfying that
versioned contract with evidence; it does not mean every SQL feature exists.

## Current baseline

- Safe Rust with no external dependencies.
- Embedded library, interactive shell, SQL files and stdin execution.
- Queries, joins, grouping, single-pass aggregates, equality and single-column range indexes.
- Hash joins for eligible equality ON clauses, with nested-loop fallback.
- Typed parameters, reusable prepared syntax, bounded AST caching and exact BLOB values.
- Stable bounded ORDER BY/LIMIT selection and configurable SELECT source/join budgets.
- Atomic statement mutations, explicit transactions and atomic batches.
- Schema changes, constraint validation and replayable schema exports.
- Local file persistence, regression tests and Linux/macOS/Windows CI.

## Suggested delivery order

1. **Stabilize current behavior.** Close known metadata/data-loss defects, keep all checks green, and preserve dedicated reference-path tests for new optimizations. Track actual capabilities rather than treating old graph/report output as the current implementation.
2. **Compound queries.** Implement UNION and UNION ALL with the [specified first milestone](READINESS.md#next-sql-milestone-union--union-all), including compound output budgets and prepared/atomic execution.
3. **Data interchange.** Add CSV import/export and portable data dump/restore with explicit quoting, headers, NULL/binary representation and transactional import failures.
4. **Relational integrity.** Design table/composite keys, CHECK and foreign keys, including update/delete actions, schema evolution, persisted validation and export/reload compatibility.
5. **Broader query grammar.** Design subqueries and CTEs separately, including name binding, correlation rules, cardinality errors and recursion limits before implementation.
6. **Recoverable storage.** Specify the durability contract, add deterministic I/O failure and subprocess crash tests, then design integrity metadata, journal/WAL, pager and migrations. The current whole-file model remains the documented contract until those guarantees are implemented. Begin recovery design/testing before broadening production-readiness claims, even while SQL milestones proceed.
7. **Reader/writer coordination.** Design read-only connections, busy behavior and concurrent readers with one writer under a stated isolation model; verify locking and recovery across processes.
8. **Query performance and resource bounds.** Measure IN planning, indexed joins and stable row identifiers. Bound hash-build and output/grouping allocations, avoid unnecessary empty-source work and develop streaming execution. Preserve indexed/scanned and hash/general result equivalence and residual predicate validation.
9. **Release acceptance.** Close every required readiness gate, verify minimum Rust and supported platforms, preserve migration fixtures and publish a precise supported-feature contract.

## Completion criteria for each milestone

- Define supported syntax, API behavior and explicit exclusions.
- Add success, error, empty-input, NULL and transaction regression tests as applicable.
- Preserve existing persisted data or document and test a migration.
- Pass formatting, Clippy, debug/release tests and documentation tests.
- Update the supported dialect, examples and changelog with actual behavior.

SQLite compatibility would need its own versioned compatibility target and conformance suite; completing this roadmap alone would not establish it.

## Exploratory next-generation architecture

The [Persian architecture proposal](NEXTGEN_ARCHITECTURE.fa.md) and its
[staged implementation roadmap](NEXTGEN_ROADMAP.fa.md) explore recoverable v2
storage, snapshot readers, bounded execution and optional Bw-Tree, Linux I/O and
replication experiments. These are proposals, not implemented capabilities or
release commitments. They preserve the current readiness gates and SQL track;
dependency, unsafe-boundary and format changes require their own explicit decisions.
