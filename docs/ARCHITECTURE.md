# rusql architecture

rusql is a single-process, in-memory SQL engine with optional whole-file persistence. No external crates or unsafe Rust are used.

```mermaid
flowchart LR
    CLI[CLI or Rust caller] --> DB[Database facade]
    DB --> Parser[Parser]
    Parser --> Lexer[Lexer]
    Parser --> AST[Statement and Expr]
    DB --> Exec[Executor]
    Exec --> Bind[Schema and aggregate validation]
    Exec --> Eval[Expression evaluator]
    Exec --> Catalog[Tables and indexes]
    DB --> Catalog
    Catalog --> Disk[RUSQL file]
    Eval --> Value[Values and types]
    Catalog --> Value
```

## Files and responsibilities

- `src/lib.rs`: public library exports and the unsafe-code prohibition.
- `src/main.rs`: interactive shell, argument parsing, files/stdin, result printing and exit status.
- `src/lexer.rs`: tokens, comments, quoted names and literal range checks.
- `src/parser.rs`: recursive descent and operator precedence, bounded to 64 recursive parsing levels and 128 expression-tree depth to reject stack-exhausting input. `Statement::Select` boxes its larger payload.
- `src/ast.rs`: statements, expressions and query clause structures.
- `src/statement.rs`: owned, cloneable `PreparedStatement` sharing immutable syntax and parameter metadata through Arc.
- `src/params.rs`: bounded slot allocation, exact named/positional binding validation and preflight of all parameter expressions.
- `src/statement_cache.rs`: per-database exact-SQL LRU (32 entries by default, fixed 1 MiB SQL-text budget).
- `src/validate.rs`: binds column names against schema before scanning, checks aggregate placement and GROUP BY coverage, and rejects ambiguous sources.
- `src/exec.rs`: DDL/DML dispatch, index candidate selection, row scopes and the SELECT pipeline.
- `src/query_limits.rs`: per-SELECT source row, value payload and attempted join-pair budgets.
- `src/topk.rs`: stable fallible ordering with bounded retention for LIMIT.
- `src/schema.rs`: staged ALTER TABLE and DROP INDEX, index dependency protection, default backfill and schema rename propagation.
- `src/eval.rs`: expression evaluation, three-valued SQL logic, lazy branches, functions and aggregates. LIKE uses dynamic programming with linear working memory.
- `src/value.rs`: typed values, coercion, exact integer/float comparison, consistent ordering/hashing and tagged encoding.
- `src/catalog.rs`: row/index mutations, constraint plans, strict file loading and file replacement.
- `src/db.rs`: transaction routing, staged persistence, atomic batches and replayable schema output.
- `src/error.rs`: shared `Error`/`Result`.

## Execution and atomicity

`execute_sql` parses the whole input first, then executes statements one at a time. A syntax error or any unbound parameter prevents the whole batch from executing. A runtime error stops the batch; earlier statements remain applied. Use `execute_atomic` or explicit transaction control for all-or-nothing writes.

Each DML statement collects/validates its row and index changes before publishing them. File-backed autocommit stages a cloned catalog, executes into it, saves it, and only then replaces the committed in-memory state. Failed saves leave the prior memory/file state intact. Memory-only autocommit avoids the clone.

BEGIN shares the committed catalog through an Arc snapshot; the first write clones shared data. All statements see that snapshot. A successful commit saves it if dirty, then publishes it. A failed save keeps the snapshot active; rollback discards it. Read-only commits skip saving. Explicit save/save_as operate on committed data only. The Rust atomic-batch API stages a clone and saves once; within a transaction it replaces only the snapshot after success. Read-only atomic batches skip cloning and saving.

There are no implicit nested transactions. A failed ordinary statement leaves a transaction usable, unlike PostgreSQL's aborted-transaction model. `execute_atomic` prohibits transaction-control statements.

## Prepared execution and bindings

`prepare` parses exactly one nonempty statement; it resolves no schema and owns
no connection borrow. `prepare_cached`, `execute_params` and `execute_named`
reuse syntax through an exact-text LRU. Setting capacity to zero disables it;
shrinking or clearing evicts entries without invalidating existing handles.
Statements exceeding the fixed SQL-text budget bypass caching. Neither values,
results nor schema-bound plans are cached. Binding/schema failures are execution
errors, not successful cached plans. Handles also obey the executing database's
SQL input limit.

The parser allocates 1-based canonical parameter slots with a maximum of 32,766;
metadata retains original names and expressions retain spelling for labels.
Positional binding requires the highest slot count including gaps. Named binding
requires every used slot to be name-addressable, using prefix/case-exact names.
See [the complete slot rules](../README.md#parameters-and-prepared-statements).
Execution passes immutable bindings separately through preflight, validation,
evaluation and index candidate planning. It never rewrites parameters as literal
AST nodes: an integer parameter remains a value in ORDER BY, labels stay stable,
and slot aliases compare equally during grouped-expression checks. Binding and
schema validation run on every execution, including after DDL or rollback.
Bound writes use the same staging, transaction and failed-save paths as other
writes. Legacy batches preflight every statement before any mutation.

## Schema evolution

ALTER TABLE clones only its affected table, applies one action and calls `rebuild_indexes` to validate the entire candidate schema, rows and constraints before replacing the original. Table/column renames update canonical constraint index names and indexed column references; unrelated custom names are preserved. ADD coerces a constant default once and fills existing rows; a failed uniqueness/NOT NULL check publishes nothing. DROP COLUMN refuses the last column and columns used by constraints or indexes.

DROP INDEX resolves table-local names; an unqualified name matching several tables is an error. Removing a constraint's only backing unique index fails validation; a redundant single-column unique index can continue enforcing it. All schema writes use the existing Database transaction/atomic-batch/file staging paths. The record structure and exact `RUSQL` header are retained; binary values add a type/tag as described below.

Schema export recreates column constraints and the original index definitions. If a generated index name was reused, the script temporarily creates collision-free unique backing indexes, replaces the conflicting generated indexes, then removes temporary/regenerated extras. This preserves both column constraints and exact index metadata on replay.

## Query pipeline

Schema binding and function/group checks precede data scans, so empty results cannot hide invalid references. Then the executor builds sources and joined scopes, filters WHERE, groups and evaluates HAVING, projects values, applies DISTINCT, sorts ORDER BY, and slices OFFSET/LIMIT. An ungrouped aggregate over no input rows still has one group; COUNT returns zero and other aggregates return NULL.

Source construction checks the executing database's `QueryLimits` before base
scope allocation and each joined output. Every nested-loop pair consumes the
shared statement pair budget before building/evaluating its combined scope,
including pairs rejected by ON. Each stage is also charged the payload bytes of
its values (integer/real 8, boolean 1, text/blob contents, NULL zero), so wide values hit the
byte budget without growing the row count. Each SELECT gets fresh budgets; an
atomic batch uses the same configured limits without publishing changes when a
later SELECT exhausts its budget. These limits do not bound elapsed time or
total process memory.

An ON clause made entirely of equalities between columns of the base table and
the current right table can use a hash join, including composite and reversed
keys. The right-side map retains all row positions for each key, so duplicates
multiply matching rows. NULL keys are excluded. Value hashing and comparison
share the same exact integer/real semantics. Unrecognized predicates, residual
conditions, CROSS joins and joins keyed on an earlier joined table use the
nested-loop path. The hash path charges the potential left-row/right-row product
to the pair budget even when no keys match. It also allocates right-side key
copies and a hash table; those allocations are not covered by the source-stage
payload budget. Hash construction currently visits the right side even when
the left source is empty.

For ORDER BY with LIMIT, a worst-first heap retains the best OFFSET + LIMIT
entries and sorts only that subset. Encounter sequence breaks ties, preserving
the previous stable-sort behavior. OFFSET + LIMIT uses saturating arithmetic and
heap capacity grows from actual input, not the requested limit. The iterator
still computes every row's order keys and propagates errors, including LIMIT 0
and rows discarded from the heap. DISTINCT/grouping run before selection. When
OFFSET + LIMIT covers the complete output, the executor uses the stable full
sort to avoid heap overhead; unbounded ORDER BY also retains that path. Source
and projection materialization remains; only ordering retention and comparison
work are reduced.

`BTreeMap<Vec<Value>, Vec<usize>>` indexes map keys to row positions. Equality terms from conjunctions can fill complete composite keys. Single-column indexes also restrict comparisons using `<`, `<=`, `>` and `>=` to a key range, including reversed operands and bound parameters. Candidate selection can also use one indexed branch of AND, or union indexed OR branches. Every candidate is checked against the original predicate before projection/update/delete. Deleting rows compacts the vector and remaps positions. Updates validate all new unique keys together so swapping unique values in one statement works.

## Storage format

The writer uses exactly `RUSQL` as the header and TABLE/COL/IDX/ROW/ENDTABLE records, with tagged escaped identifiers and values. Other headers are rejected. It validates record boundaries, field arity, flags, duplicate names, row shape/types, defaults, constraints and index columns. Derived maps are rebuilt from rows and checked for uniqueness.

BLOB adds the column type `BLOB` and an `x` value tag followed by validated hex
(written lowercase), without changing the header or record structure. New readers
retain old encodings; older readers reject the new type/tag. Binary bytes are
never implicitly decoded. Shell/schema/diagnostic output uses uppercase
`X'HEX'`, including replayable binary defaults. Binary comparison and hashing
share lexicographic bytes and a type rank after TEXT. Assignment accepts BLOB or
NULL only; explicit text/binary casts use UTF-8 validation. See
[binary semantics](../README.md#binary-values). The additive public value/type,
parameter AST and lexer variants can affect exhaustive downstream matches.

Saving uses `create_new` on a unique same-directory temporary path, writes/syncs contents, and renames over the destination. Failures before rename clean up only the temporary file owned by that operation. On Unix new files are private and existing permissions are preserved. Directory syncing is best effort after rename; there is no universal power-loss guarantee. `Database` holds an exclusive OS sidecar lock for its connection lifetime. Low-level catalog saves still require caller coordination. See [hardening](HARDENING.md).

## Scope for future development

Further work would require explicit design for a pager, journal/WAL and crash recovery, reader/writer coordination, streaming execution, joins using indexes, IN candidate planning, richer diagnostics and a broader SQL grammar. Subqueries, CTEs and complete Turso parity remain unimplemented. The [readiness criteria](READINESS.md) distinguish delivered behavior from proposed completion gates. These features are not implied by the current test suite. Benchmarks report elapsed time on the running host; no cross-machine speed guarantee is made.
