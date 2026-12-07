# Parameters, prepared statements and BLOB implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox syntax for tracking.

**Goal:** Deliver the approved first milestone: reusable bound execution and exact binary values in the independent RUSQL engine.

**Architecture:** Immutable shared parsed statements retain canonical parameter IDs. Per-execution binding contexts supply values to validation, evaluation and index candidate selection; an LRU caches syntax only. Binary values extend the existing tagged record format without changing prior encodings.

**Tech Stack:** Rust 1.89+, standard library only, existing Cargo tests and CLI.

**Spec:** `docs/superpowers/specs/2026-12-07-rusql-engine-expansion-design.md` (approved initial milestone).

## Global Constraints

- Keep RUSQL an independent engine, with its own parser, executor and storage.
- Retain Rust 1.89+, `#![forbid(unsafe_code)]` and zero external dependencies in the core.
- Keep existing public entry points and CLI behavior working; document additive enum variants.
- Existing RUSQL files remain readable; preserve old record encodings and the exact `RUSQL` header.
- Preserve atomic statement/batch mutations and existing failed-save behavior.
- Report only implemented and verified behavior in the README and changelog.
- Implement only the approved initial milestone in this plan; later program workstreams remain explicit future work.

## Task 1: Binary values end to end

**Files:** modify `src/value.rs`, `src/lexer.rs`, `src/parser.rs`, `src/catalog.rs`, `src/eval.rs`, `src/db.rs`; create `tests/blobs.rs`; amend existing affected matches only where necessary.

**Interfaces:** consumes existing `Value`, `DataType`, `Database` and schema export. Produces `Value::Blob(Vec<u8>)`, `DataType::Blob`, BLOB SQL type, hexadecimal literals, exact storage round trips and explicit binary CAST behavior for Task 2 to bind.

- [ ] Write an initially compiling SQL regression in `tests/blobs.rs` and observe failure before implementation:

```rust
use rusql::{Database, QueryResult};

#[test]
fn binary_literal_is_not_text_or_null() {
    let mut db = Database::new();
    let out = db.execute_sql("SELECT X'00ff', TYPEOF(X''), LENGTH(X'00ff');").unwrap();
    let QueryResult::Select { rows, .. } = &out[0] else { panic!("expected SELECT") };
    assert_eq!(rows[0][0].to_display(), "X'00FF'");
    assert_eq!(rows[0][1].to_display(), "blob");
    assert_eq!(rows[0][2].to_display(), "2");
}
```

Run `cargo test --test blobs` and record the missing-literal failure in the task report.

- [ ] Implement BLOB in every value operation: lexicographic byte equality/order/hash, type rank after TEXT, safe canonical diagnostic `X'HEX'` rendering. `as_i64/as_f64` do not treat binary values as numbers. Binary-to-TEXT column assignment and implicit text-to-BLOB assignment fail; NULL stays NULL. Explicit TEXT-to-BLOB CAST uses UTF-8; BLOB-to-TEXT CAST validates UTF-8; BLOB numeric/boolean casts fail. Use a separate cast helper so changing CAST does not weaken assignment.
- [ ] Recognize directly adjacent `X'hex'` and `x'hex'` before ordinary word lexing; empty is allowed, odd length/nonhex is rejected, spaces between prefix and quote do not form a BLOB literal. Preserve comments, quoting and depth guards.
- [ ] Encode BLOB as `x` plus lowercase hex; decode both hex cases only when length is even and every byte is hexadecimal. Keep all prior value encodings unchanged. Validate BLOB column/default types and emit canonical binary default literals from schema export.
- [ ] TYPEOF returns `blob`, LENGTH counts bytes, SUBSTR/SUBSTRING slices bytes using existing argument/index rules. Text and arithmetic functions reject BLOB unless explicitly binary-aware; do not use diagnostic rendering as an implicit conversion. Define boolean-context behavior explicitly and preserve old values' semantics.
- [ ] Add targeted tests for empty/all-byte/invalid-UTF8 values, malformed SQL/storage encodings, exact old storage roundtrips, byte slice bounds, numeric/cast/text rejection, hash/order consistency, PK/UNIQUE/multi-column indexes, DISTINCT/GROUP BY, defaults/schema replay, transactions and save/reopen. Use per-test unique temporary directories, drop connections before cleanup.
- [ ] Run `cargo test --test blobs`, affected tests and then `cargo test --all-targets`; format before committing. Commit runtime/tests as `feat: add exact binary values and SQL BLOB support`. Report exact red/green evidence and any design concerns.

## Task 2: Parameter binding, prepared statements and bounded syntax cache

**Files:** new `src/statement.rs`, `src/params.rs`, private cache module if useful; modify `src/ast.rs`, `src/lexer.rs`, `src/parser.rs`, `src/db.rs`, `src/eval.rs`, `src/exec.rs`, `src/validate.rs`, `src/lib.rs`; create `tests/parameters.rs`, `tests/prepared.rs`.

**Interfaces:** consumes Task 1's values. Produces public owned `PreparedStatement`, `Database::prepare(&self, &str)`, `prepare_cached(&mut self, &str)`, `execute_prepared(&mut self, &PreparedStatement, &[Value]) -> Result<QueryResult>`, `execute_prepared_named(&mut self, &PreparedStatement, &[(&str, Value)]) -> Result<QueryResult>`, `execute_params(&mut self, &str, &[Value]) -> Result<QueryResult>`, `execute_named(&mut self, &str, &[(&str, Value)]) -> Result<QueryResult>`, `set_statement_cache_capacity(usize)` and `clear_statement_cache()`. Inspectors: `parameter_count() -> usize`, `parameter_name(usize) -> Option<&str>`, `parameter_index(&str) -> Option<usize>`.

- [ ] Begin with a parser regression that compiles against the existing public parser, then observe its failure:

```rust
#[test]
fn placeholders_parse_outside_quotes_and_comments() {
    assert!(rusql::parser::parse_statements("SELECT ?1, :name, @name, $name, '?'; -- ?").is_ok());
}
```

Add the real API tests as the API is introduced, keeping test-first red/green evidence in the report.

- [ ] Add canonical `Expr::Parameter` slot IDs and metadata collected over one statement. Support `?`, `?NNN`, `:name`, `@name`, `$name`; names retain exact case/prefix. Anonymous and first-occurrence named parameters allocate after the highest used slot, explicit numbers reuse/select slots, repeated identical names share a slot. Maximum slot is 32,766, checked before allocation. Count is highest slot; gaps have no name. `:x, ?1` has count 1/name `:x`; `?1, ?01` has count 1/no name. Slot identity determines AST equality; names/display metadata does not alter grouped expression comparison.
- [ ] `PreparedStatement` owns shared immutable AST, original SQL and metadata, never a database borrow. Exactly one nonempty statement is allowed; trailing semicolons are accepted. Keep original public `parse_statements`, `eval_expr`, `exec::execute_stmt`, `Database::execute` signatures as wrappers with empty bindings. Do not put bindings into public `Scope`.
- [ ] Validate positional count exactly through highest slot, including gaps. Named execution requires every used slot to be named and rejects missing/extra/duplicate keys. Explicit NULL is supplied, not missing. Bind all values before mutation even if the expression is not visited. Existing SQL batch APIs preflight all statements for unbound parameters before running any statement. Parameters are rejected in schema/default/identifier/type positions.
- [ ] Pass immutable per-execution binding context through internal evaluation, validation and index candidate selection. Parameter expressions remain parameters: never substitute ordinary literal ASTs. Preserve stable labels and allow integer-valued `ORDER BY ?` as a value expression while keeping literal ordinal rejection. Resolve current schema on every execution; no stale bound plans after DDL/rollback. Indexed and scanned bound predicates must agree, including NULL/BLOB and large numeric comparisons.
- [ ] Cache only SQL/AST/metadata by exact SQL text, bounded LRU: default 32 entries and aggregate SQL text budget 1 MiB. Oversize SQL executes uncached; capacity zero disables and clears. Eviction/clear leave owned handles valid. Values and results never enter cache. Add introspection only if needed to test a public contract; use private unit tests for eviction internals.
- [ ] Cover repeated reuse/changing binds, SQL-injection-shaped text, quoted/comment markers, malformed/zero/oversized slots, sparse/mixed/named-prefix/case behavior, empty sources/lazy branches, parameters throughout DML/SELECT/JOIN/aggregates/LIMIT, schema evolution, cache budget/LRU, independent databases, and transaction/failed-save preservation.
- [ ] Run `cargo test --test parameters --test prepared`, all affected regressions and `cargo test --all-targets`; format and Clippy before committing `feat: add typed parameters and reusable prepared execution`. Report exact failures/passes and concerns.

## Task 3: Documentation, examples, compatibility and measurement

**Files:** modify `README.md`, `CHANGELOG.md`, `docs/ROADMAP.md`, `docs/ARCHITECTURE.md`, `examples/bench.rs`; add a focused `examples/prepared.rs` if it improves usability. No version bump is required by this plan.

**Interfaces:** document the exact Task 1/2 API and semantics; retain existing usage examples and known limitations. Fold test-driven fixes into the owning feature task rather than hiding them in documentation.

- [ ] Add a runnable example of prepared INSERT/repeated SELECT with positional/named values and binary data; assert returned data in the example so `cargo run --example prepared` checks real behavior. Add public doctests where appropriate.
- [ ] Document every placeholder/count/naming rule, cache bound, BLOB cast/assignment/rendering rule, old-reader limitation and additive enum impact. Remove only unsupported claims that are now actually implemented. Keep pager/WAL, streaming, CTEs and Turso parity explicitly unimplemented.
- [ ] Extend the release benchmark with equivalent parse-inclusive versus reusable-prepared queries and checksummed results. Keep data generation and SQL formatting outside timed loops, compare the same operation count/dataset, report host timings without an unconditional speedup promise.
- [ ] Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`, `cargo test --doc`, `cargo test --release --all-targets`, `cargo run --example prepared` and `cargo run --release --example bench`. Record counts/results and acknowledge only the running host/platform was tested locally.
- [ ] Commit docs/examples as `docs: describe bound execution and binary storage guarantees`. Request whole-branch review against the original implementation base; fix material findings with regression tests and covering validation.
