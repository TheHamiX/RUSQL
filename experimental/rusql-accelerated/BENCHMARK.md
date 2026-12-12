> Historical evidence below used the resident v2 adapter. The current benchmark
> now opens the primary disk engine and streams setup through bulk_insert. Rerun
> it before comparing performance; these timings do not describe the disk path.

# Local end-to-end measurement, 2026-12-09

Historical reference evidence imported from the next-generation worktree.
These measurements predate integration with the 0.3 core and are not fresh
performance results for this checkout. Current integration checks are recorded
in `docs/orchestration/experiments.md` at the repository root.

Command: `cargo bench --manifest-path experimental/rusql-accelerated/Cargo.toml --bench pipeline`

Environment: Linux x86_64, runtime AVX-512 available, stable Rust optimized bench
profile, in-memory v2 snapshot. Data: 20,000 rows, INTEGER/TEXT/BLOB columns, 1,024
rows and 256 KiB per batch, 16 MiB shared query budget, integer `x >= 10000`
post-filter. One warmup and 30 timed samples per mode, including cursor binding,
validation, scanning, scheduling, terminal iteration and per-query pool creation.
Each run consumes all batches and asserts exactly 10,000 selected rows. It does
not materialize a collecting QueryResult. Dataset and durability are identical.

| Mode | p50 ms | p95 ms | p99 ms | Input rows/s at p50 | Peak accounted bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| P5 scalar cursor + row filter | 7.004 | 7.635 | 7.916 | 2,855,625 | 495,455 |
| One worker, scalar integer kernel | 7.434 | 9.181 | 9.642 | 2,690,512 | 592,719 |
| Three workers, runtime SIMD | 7.147 | 8.217 | 9.920 | 2,798,256 | 1,777,871 |

This workload does not justify automatic acceleration: the three-worker path is
about 2% slower at p50 and retains more execution buffers, while p99 is noisier
and slower. The portable scalar path stays the default. SIMD arithmetic itself
can be cheaper without making an end-to-end SQL scan faster; scalar source
scanning, row/column construction, pool creation and wave barriers remain costs.

These are local observations, not portable speedup guarantees or benchmark CI
thresholds. The percentile estimates use 30 samples. Accounted bytes include the
conservative shared Budget reservations described in README, not RSS or snapshot
storage. Runs under debug/MSRV test profiles are correctness smoke checks only.
Hardware without AVX-512 and physical ARM runtime measurements were not run here.
The implementation's explicit scalar override and Rust 1.89 all-targets
`aarch64-unknown-linux-gnu` compile check passed. These are reported as such,
not equivalent hardware performance evidence.
