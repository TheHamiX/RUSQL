# rusql-accelerated (experimental)

Optional Rayon scheduling and runtime AVX-512 INTEGER comparison/filter kernels.
The portable `rusql` crate remains dependency-free, safe Rust with MSRV 1.89.
This independent crate pins Rayon 1.11 and also supports Rust 1.89. It is never
selected automatically by the core SQL executor.

```sh
cargo test --manifest-path experimental/rusql-accelerated/Cargo.toml --lib --tests --examples
cargo check --manifest-path experimental/rusql-accelerated/Cargo.toml --benches
cargo run --manifest-path experimental/rusql-accelerated/Cargo.toml --example read_snapshot
cargo bench --manifest-path experimental/rusql-accelerated/Cargo.toml --bench pipeline
```

`ParallelCursor::from_snapshot` binds one immutable disk snapshot SQL cursor, then
processes explicit `ComparisonFilter`s over output batches. Filters apply **after**
the SQL cursor's WHERE, projection and LIMIT/OFFSET. They are not SQL predicate
pushdown. Results keep the source ordinal, selected physical-row indices and
encounter order, including wave boundaries. No result collector is hidden inside
the scheduler. The example opens the primary `rusql::Database` and prints one row at a time.
The source query spools through bounded disk operators before its owned result
cursor supplies batches; table and result rows are not retained in a catalog.

Every `next()` fills at most a configured wave of batches, joins parallel filter
work and yields that wave in order before reading another. No producer runs while
the caller pauses. Worker count is capped by both `workers` and wave capacity.
Admission uses the smaller of `max_in_flight_batches` and the capacity allowed by
`max_in_flight_bytes`. Per slot, admission allows `3 * batch_bytes + bitmap +
size_of::<Batch>()`: twice the batch byte cap for core's conservative payload
reservation, one batch cap for fallback row scratch, and fixed bitmap/queue slots.
Scratch and queue slots are reserved from the cursor's shared `Budget` before
source pulls or allocations. Each Batch retains its own payload reservation.

`max_in_flight_bytes` bounds scheduler-owned payload, scratch and queue storage.
The cursor's transient source-row staging is additionally charged to the same
`max_query_bytes` Budget. Caller-retained batches remain charged after yielding;
holding enough of them can cause a deterministic resource error. Snapshot storage,
SQL/parser/binding/filter metadata, allocator metadata and Rayon runtime/thread
stacks are outside this execution-buffer budget, as in the scalar cursor. No RSS
or total database memory limit is claimed. `cancel()` and early drop discard
queued work; iterator exhaustion distinguishes terminal success from early cancel.

Disk SQL source validation runs before scheduling, including on empty input and
with LIMIT 0. Existing SQL WHERE/projection validation order is preserved. The workers only
perform infallible comparisons and never reserve variable memory, avoiding a race
between worker failures. Errors from the serial source are emitted after earlier
batches once, then the iterator is fused. There are no worker arithmetic,
aggregates, expression callbacks, reductions, writes, joins or sort operators.
Fallible SQL expressions retain the disk executor's validation barriers.

INTEGER/INTEGER uses exact signed comparisons, with runtime AVX-512 dispatch for
at least eight lanes. `Dispatch::Scalar` unconditionally disables SIMD. Missing
ISA support and non-x86 targets use scalar code. NULL bits always clear WHERE
selection bits, including `<>`. Other values use core `Value::cmp`, preserving
exact mixed integer/real order near 2^53, NaNs, signed zero, BOOLEAN and BLOB.
No integer-to-float coercion is used by the integer kernel.

This is a composition runner over disk-backed snapshot query output. It does **not** yet
partition Bw-Tree scans into parallel key ranges, plan SQL predicates into SIMD,
or make P6's entire release gate complete. Disk SQL supports joins, grouping and sorting through bounded spills before
batch scheduling. The collecting execute_sql API retains explicit output caps. Acceleration is opt-in
and should be chosen only for workloads with measured benefit. See `SAFETY.md`
for the isolated unsafe implementation and `BENCHMARK.md` for local evidence.
