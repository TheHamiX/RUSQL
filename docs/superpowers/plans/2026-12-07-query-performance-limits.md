# Query performance and limits implementation plan

> **For agentic workers:** Use superpowers:subagent-driven-development for independent implementation tasks and final review.

**Goal:** Reduce small LIMIT sorting work and stop runaway SELECT source growth.

**Architecture:** Per-SELECT source budgets travel through executor source construction; Database owns their configuration. A private generic fallible ordering helper retains stable top-k entries while consuming every input error. Existing parser, storage, bindings and transaction paths remain authoritative.

**Tech Stack:** Rust 1.89+, standard library, Cargo integration tests.

**Spec:** `docs/superpowers/specs/2026-12-07-query-performance-limits-design.md`.

## Global Constraints

- Keep the independent Rust engine, zero external dependencies and `#![forbid(unsafe_code)]`.
- Preserve old storage files, bindings, schema validation and failed-save atomicity.
- Work in `/home/thehamix/.codex/worktrees/rusql-performance-limits/rusql` on `codex/rusql-performance-limits`, based on `13d53bd`.
- Do not edit other checkouts, merge, push or claim complete SQL/security parity.

## Task 1: SELECT source budgets

Files: `src/query_limits.rs`, `src/db.rs`, `src/exec.rs`, `src/lib.rs`, `tests/query_limits.rs`.
Produces exported `QueryLimits { max_intermediate_rows: usize, max_join_pairs: usize }`,
`Database::set_query_limits(&mut self, QueryLimits)` and fresh statement budgets.

- [x] Write and run a failing integration test using a three-row source with a
  two-row budget; it must return an error, then an indexed one-row lookup must
  still work. Introduce the API as needed to obtain a behavioral failure.
- [x] Implement row checks before base source allocation and before every join
  output push, plus a decrementing pair budget before pair construction.
- [x] Thread configuration through SQL, prepared, direct-AST and atomic SELECT
  paths. Use default configuration for low-level public execution.
- [x] Test exact and zero boundaries; rejecting ON predicates; LEFT and chained
  joins; batch budget reset; active transaction and file-backed atomic failure.
- [x] Run `cargo test --test query_limits` and the full debug suite. Report red
  and green evidence, touched files and limitations for review.

## Task 2: Stable fallible bounded ordering helper

Files: new `src/topk.rs` with private tests; controller integrates `src/exec.rs`
and module registration after Task 1 to avoid overlapping edits.
Produces `pub(crate) fn ordered_limit<T, E, F>(items: impl IntoIterator<Item = Result<T, E>>, compare: F, retain: Option<usize>) -> Result<Vec<T>, E> where F: Fn(&T, &T) -> std::cmp::Ordering`.

- [x] Write helper tests first: best-k with duplicate keys preserves encounter
  order, zero retention still propagates a late error, and enormous retention
  does not preallocate. Compile with `rustc --test src/topk.rs` while unregistered.
- [x] Implement stable full ordering for None and a worst-first BinaryHeap for
  Some(k), with encounter sequence as the final comparator component. Consume
  every Result item; discard only after evaluating the iterator item.
- [x] Compare against an independent stable sort across deterministic permutations
  and several k values. Check comparison work for descending 10,000 items / k=10.
- [x] Integrate fallible ORDER BY key generation into the helper and pass
  `offset.saturating_add(limit)` only when LIMIT exists. Move final result values
  into results instead of cloning them. Keep DISTINCT/grouping unchanged.
- [x] Add `tests/topk.rs` for limited/full equivalence, aliases, tie order, NULL,
  mixed numeric/BLOB keys, aggregates, DISTINCT, joins and prepared LIMIT/OFFSET;
  late arithmetic/ORDER errors must survive LIMIT 0 and discarded rows.

## Task 3: Measurement, documentation and review

Files: `examples/bench_topk.rs`, `README.md`, `CHANGELOG.md`, `docs/ARCHITECTURE.md`,
`docs/HARDENING.md`; optional benchmark result artifact under `docs/benchmarks/`.

- [x] Create a prebuilt 20,000-row dataset with duplicate sort keys. Warm up full
  ORDER BY and ORDER BY LIMIT 10, take repeated samples, compare the same top-ten
  checksum, and report median/p95 without timing data generation.
- [x] Document defaults, all enforced entry points, reset/error behavior and
  remaining byte/time/memory limits. Explain source materialization and heap bounds.
- [x] Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --all-targets`, `cargo test --doc`, `cargo test --release --all-targets`
  and `cargo run --release --example bench_topk`.
- [x] Independently review the complete diff, address material findings with
  regressions, and report measured results and the local branch/worktree.
