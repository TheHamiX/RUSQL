# Benchmark suite report — 2026-12-23 (ci)

Reproducible disk benchmarks for the primary engine, compared against SQLite under the same workloads. One run on one host: these are observations, not a promise of a guaranteed speedup, and they do not predict other hardware, larger datasets or future revisions.

## Run

- Profile: `ci` — 1000 rows per table, 2 warmup samples, 11 measured samples, 25 operations per sample.
- Seed: `20261222` (selects the access order; the dataset is derived from row ids).
- Engines: RUSQL 0.5.0 and SQLite 3.46.1.
- RUSQL build: release profile with LTO, `rustc 1.100.1 (20ddd0171 2026-11-25)`.
- SQLite build: `journal_mode=WAL`, `synchronous=FULL`, `page_size=4096`, `cache_size=-256` (256 KiB, matching the engine's 64-page cache).
- Host: AMD EPYC 7763 64-Core Processor, 15.6 GiB RAM, 4 logical CPUs, linux x86_64, kernel 7.0.0-1024-azure.
- Peak resident set size of the benchmark process: 8.5 MiB.

## RUSQL

| Workload | Unit | Ops/s | P50 ms | P95 ms | P99 ms | µs/op | Write MiB | WA | Disk MiB | Cache hit | Checksum |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| read_seq | 25 | 487770 | 0.050 | 0.065 | 0.065 | 1.99 | 0.00 | — | 0.22 | 99.5% | 15239424794292159516 |
| read_random | 25 | 282161 | 0.101 | 0.113 | 0.113 | 4.05 | 0.00 | — | 0.22 | 99.8% | 2701661185208291482 |
| index_scan | 25 | 41675 | 0.596 | 0.617 | 0.617 | 23.86 | 0.00 | — | 0.22 | 100.0% | 13633952980519552586 |
| join | 1 | 9467 | 0.107 | 0.112 | 0.112 | 107.25 | 0.00 | — | 0.22 | 99.6% | 3101009818421460522 |
| aggregate | 1 | 454 | 2.199 | 2.274 | 2.274 | 2198.99 | 2.79 | — | 0.22 | 100.0% | 946600347349152344 |
| sort | 1 | 479 | 2.082 | 2.112 | 2.112 | 2082.30 | 2.79 | — | 0.22 | 100.0% | 6978010963432454564 |
| window | 1 | 331 | 3.007 | 3.074 | 3.074 | 3007.20 | 3.35 | — | 0.22 | 100.0% | 499097280 |
| insert | 25 | 14015 | 1.706 | 2.507 | 2.507 | 68.23 | 0.43 | 59.05 | 0.26 | 90.3% | 16997371776592771791 |
| update | 25 | 5789 | 4.372 | 4.580 | 4.580 | 174.88 | 2.64 | 629.29 | 0.43 | 86.5% | 18203338587599972840 |
| delete | 25 | 4890 | 5.194 | 6.086 | 6.086 | 207.78 | 3.91 | 1863.68 | 0.50 | 78.2% | 16375149349658787528 |
| wal_commit | 25 | 608 | 42.191 | 44.644 | 44.644 | 1687.66 | 10.22 | 1392.11 | 0.30 | 70.0% | 16997371776592771791 |
| checkpoint | 1 | 861 | 1.101 | 1.530 | 1.530 | 1101.06 | 10.29 | 9.91 | 0.27 | 70.0% | 16997371776592771791 |
| vacuum | 1 | 10 | 94.288 | 104.744 | 104.744 | 94287.56 | 8.18 | 7.88 | 0.63 | 99.4% | 16375149349958931853 |
| export | 1 | 30 | 33.847 | 33.994 | 33.994 | 33847.44 | 2.59 | 2.49 | 0.42 | 99.7% | 16375149349958931853 |
| import | 1 | 16 | 60.482 | 70.753 | 70.753 | 60482.35 | 5.59 | 5.38 | 0.83 | 99.4% | 16375149349958931853 |
| recovery | 1 | 508 | 1.951 | 3.104 | 3.104 | 1951.11 | 13.78 | — | 0.23 | 68.1% | 17834335142893699014 |

Write MiB includes setup within a workload, warmup and verification. WA divides that total by the measured logical payload.

## SQLite comparison

| Workload | Unit | Ops/s | P50 ms | P95 ms | P99 ms | µs/op | Write MiB | WA | Disk MiB | Checksum |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| read_seq | 25 | 127238 | 0.193 | 0.220 | 0.220 | 7.72 | 0.00 | — | 0.16 | 15239424794292159516 |
| read_random | 25 | 127466 | 0.192 | 0.218 | 0.218 | 7.69 | 0.00 | — | 0.16 | 2701661185208291482 |
| index_scan | 25 | 86803 | 0.285 | 0.300 | 0.300 | 11.41 | 0.00 | — | 0.16 | 13633952980519552586 |
| join | 1 | 55484 | 0.016 | 0.035 | 0.035 | 16.37 | 0.00 | — | 0.16 | 3101009818421460522 |
| aggregate | 1 | 2180 | 0.457 | 0.467 | 0.467 | 457.03 | 0.00 | — | 0.16 | 946600347349152344 |
| sort | 1 | 762 | 1.311 | 1.324 | 1.324 | 1310.58 | 0.00 | — | 0.16 | 6978010963432454564 |
| window | 1 | 439 | 2.266 | 2.402 | 2.402 | 2265.77 | 0.00 | — | 0.16 | 499097280 |
| insert | 25 | 66871 | 0.357 | 0.436 | 0.436 | 14.29 | 0.12 | 17.02 | 0.23 | 16997371776592771791 |
| update | 25 | 55625 | 0.438 | 0.519 | 0.519 | 17.54 | 0.48 | 113.57 | 0.58 | 18203338587599972840 |
| delete | 25 | 69111 | 0.349 | 0.496 | 0.496 | 13.95 | 0.14 | 65.16 | 0.24 | 16375149349658787528 |
| wal_commit | 25 | 2803 | 8.820 | 9.639 | 9.639 | 352.80 | 2.56 | 348.96 | 1.45 | 16997371776592771791 |
| checkpoint | 1 | 2835 | 0.302 | 0.616 | 0.616 | 302.10 | 2.68 | 2.58 | 0.14 | 16997371776592771791 |
| vacuum | 1 | 608 | 1.610 | 1.823 | 1.823 | 1609.91 | 1.78 | 1.71 | 0.26 | 16375149349958931853 |
| export | 1 | 253 | 3.948 | 3.965 | 3.965 | 3948.23 | 2.08 | 2.00 | 0.29 | 16375149349958931853 |
| import | 1 | 118 | 8.469 | 8.556 | 8.556 | 8469.28 | 1.78 | 1.71 | 0.42 | 16375149349958931853 |
| recovery | 1 | 1315 | 0.737 | 0.941 | 0.941 | 736.83 | 13.79 | — | 0.23 | 17834335142893699014 |

| Workload | RUSQL ops/s | SQLite ops/s | SQLite / RUSQL | Parity |
| --- | ---: | ---: | ---: | :---: |
| read_seq | 487770 | 127238 | 0.26× | match |
| read_random | 282161 | 127466 | 0.45× | match |
| index_scan | 41675 | 86803 | 2.08× | match |
| join | 9467 | 55484 | 5.86× | match |
| aggregate | 454 | 2180 | 4.81× | match |
| sort | 479 | 762 | 1.59× | match |
| window | 331 | 439 | 1.32× | match |
| insert | 14015 | 66871 | 4.77× | match |
| update | 5789 | 55625 | 9.61× | match |
| delete | 4890 | 69111 | 14.13× | match |
| wal_commit | 608 | 2803 | 4.61× | match |
| checkpoint | 861 | 2835 | 3.29× | match |
| vacuum | 10 | 608 | 57.93× | match |
| export | 30 | 253 | 8.57× | match |
| import | 16 | 118 | 7.24× | match |
| recovery | 508 | 1315 | 2.59× | match |

Parity compares the cross-engine checksum over the same logical results: a match indicates equal checksums and sample counts. The ratio describes this run only.

## Method

- Every workload runs against a freshly seeded database: 1000 rows in `users`, 1000 in `orders` and 1000 in `events`, with indexes on `users.group_id` and `orders.user_id`.
- One sample is one measured unit: a group of lookups or statements, one analytical query, or one administrative operation. µs/op divides P50 by the unit's operation count.
- Percentiles are nearest-rank over the recorded samples; throughput divides the total operations by the summed sample time.
- `insert`, `update` and `delete` run each batch inside one transaction; `wal_commit` runs one transaction per statement, so it measures the durable commit path.
- `checkpoint` grows the log with an unmeasured batch before each measured checkpoint, so every sample checkpoints a comparable log.
- `recovery` copies the database and its log outside the timer, then measures reopening and verifying the copy: the work is log replay plus view rebuild.
- `vacuum`, `export` and `import` write a fresh destination per sample; earlier destinations are removed outside the timer. SQLite exports its SQL text dump and imports it into a fresh file, which is its documented interchange path rather than a byte-identical format.
- Checksums chain values inside a row and sum rows, so aggregate and window results compare without depending on row order.
- Write volume comes from the process write counter on both sides, so one measurement applies to each engine. Cache hit reads the engine's own page-cache counters and has no SQLite counterpart.

## Reproduce

```sh
cargo run --release --example bench_suite -- \
    --profile ci --seed 20261222 --rows 1000 --samples 11 --warmup 2 --batch 25 \
    --sqlite-driver benchmarks/sqlite_driver.py --require-sqlite \
    --report docs/benchmarks/2026-12-23-bench-suite-ci.md
```

Compare results only across the same profile, seed and host class. Timing varies with CPU frequency, page cache, filesystem and background load.
