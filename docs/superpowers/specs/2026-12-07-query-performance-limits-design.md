# Query performance and bounded source construction

The user selected an independent embedded Rust database. Continue the existing
parameters/prepared/BLOB implementation at `d07ccb1`; do not modify the other
development checkouts or merge into main. SQL remains the query language and
Rust remains the implementation language.

## Scope and contracts

1. Export an additive `QueryLimits` configuration, separate from input `Limits`,
   with `max_intermediate_rows: usize` (default 100,000) and
   `max_join_pairs: usize` (default 1,000,000). `Database::set_query_limits` applies
   to subsequent executions, including previously prepared handles and atomic
   batches. Each SELECT receives a fresh budget. Low-level public execution uses
   the same default limits.
2. Check the number of base/index candidate source rows before constructing
   scopes. Check each joined output before growing its vector beyond the row
   limit. Count every attempted nested-loop pair, including rejected ON pairs,
   across all joins in a statement; stop before constructing an excess pair.
   LEFT JOIN null extensions consume the row budget but no attempted pair.
   Zero limits are valid. Empty sources need no source rows or pair attempts;
   SELECT without FROM constructs one source row. Exhaustion returns an error,
   leaves the connection usable, and respects existing atomic-batch rollback.
3. ORDER BY with LIMIT retains at most OFFSET + LIMIT sort entries in a max heap,
   then sorts only retained entries. Ties retain original encounter order, matching
   the existing stable sort. Use saturating addition and no allocation based only
   on a caller-supplied LIMIT. Unbounded ORDER BY retains its stable full sort.
4. Evaluate all previously evaluated source/projection/order expressions even
   when LIMIT is zero or the heap discards a row. Errors must remain visible.
   DISTINCT and grouping occur before ordering/limiting. Keep parameter identity,
   aliases, mixed numeric/NULL/BLOB ordering and existing validation behavior.
5. These changes bound source row counts, join pair work and retained sort keys;
   they are not global memory-byte, CPU-time or output-byte quotas. Rows, groups
   and projections remain materialized. Input size limits and trusted-directory
   requirements remain necessary. No WAL, encryption, authentication, networking
   or new dependency is part of this milestone.

## Evidence

Test exact boundary and zero budgets, rejected ON predicates, chained/LEFT joins,
indexed candidates, prepared/direct/atomic execution and file/transaction state
after failure. Compare limited SQL results against slices of unlimited sorted
results and hand-checked tie/NULL/BLOB fixtures. Test that late expression errors
remain visible. Independently test heap selection and its comparison count against
a stable full sort. Run formatting, Clippy, debug/release tests and doctests.

Add a release benchmark with prebuilt identical data/SQL, warmups, multiple
samples, median/p95 and equal result checksums. Compare full ordering with top-k
on the same data and record compiler/host context. Report improvements only for
the measured workload; neither fastest-database nor strongest-security claims
follow from these tests.
