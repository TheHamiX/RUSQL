# Benchmark suite

`examples/bench_suite.rs` is a reproducible disk benchmark suite for the primary
engine. When a Python interpreter is available it runs the same workloads
against SQLite's standard `sqlite3` module and writes both results into one
dated report. The committed runs live in [docs/benchmarks](benchmarks/).

The suite measures the engine, not a promise. Every number in a report is one
run on one host: it says what happened there, and nothing about your machine,
your data or a future revision.

## Running it

```sh
cargo run --release --example bench_suite -- \
    --profile ci --seed 20261222 \
    --sqlite-driver benchmarks/sqlite_driver.py \
    --report docs/benchmarks/2026-12-22-bench-suite-ci.md
```

Release mode matters: the debug profile is roughly an order of magnitude slower
and says nothing useful about the engine. `--require-sqlite` turns a missing or
broken comparison into an error. It also fails after writing the report if a workload is missing or the sample counts or checksums differ. `--keep` leaves
the scratch directory in place for inspection; without it the suite removes its
temporary trees.

Run Python regression tests with `python3 -B -m unittest discover -s benchmarks`.
To exercise a physical filesystem, point `TMPDIR` and `RUSQL_TEMP_DIR` at the same
existing directory on that filesystem. Temporary directories on Linux may be on tmpfs.

## Hot-path decode checks

Packed rows now decode through `Reader::values_into` with a reusable row buffer
(used by ANALYZE scans and repeated decodes), and `Batch::from_rows` builds typed
columns in a single classification pass without separate null or text-size
passes. Both paths preserve the existing batch-equivalence and disk-query
tests. To measure the `read_seq`, `read_random` and `index_scan` workloads on a
given host, run the standard suite and compare the dated report:

```sh
cargo run --release --example bench_suite -- \
    --profile local --seed 20261222 \
    --report docs/benchmarks/$(date +%F)-bench-suite-local.md
```

## Profiles

| Profile | Rows per table | Warmup | Samples | Batch | Use |
| --- | ---: | ---: | ---: | ---: | --- |
| `smoke` | 400 | 1 | 5 | 10 | a quick local check |
| `ci` | 1,000 | 2 | 11 | 25 | the published dated report |
| `local` | 10,000 | 5 | 31 | 100 | a longer local run |

`--rows`, `--samples`, `--warmup` and `--batch` override any field
individually. The profile must satisfy `(warmup + samples) * batch <= rows`,
because the delete workload removes a fresh row for every statement; the suite
refuses to run otherwise rather than silently reusing rows.

## Seed

`--seed` selects the access order. Every id the workloads touch comes from

```
slot(index, step) = (index * index_stride + step * step_stride + seed) % modulus
```

so the same seed produces the same sequence of lookups, updates and deletes in
both engines, with no random number generator and no platform-dependent
behaviour. The dataset itself is derived from row ids and does not depend on the
seed.

## Dataset

Three tables, `rows` rows each, plus one index per reference column:

```sql
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL,
                    group_id INTEGER NOT NULL, score REAL NOT NULL);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL,
                     amount REAL NOT NULL, note TEXT NOT NULL);
CREATE TABLE events (id INTEGER PRIMARY KEY, payload TEXT NOT NULL,
                     at INTEGER NOT NULL);
CREATE INDEX users_group_idx ON users (group_id);
CREATE INDEX orders_user_idx ON orders (user_id);
```

`users.id` and `orders.id` run from 1 to `rows`; `users.group_id` is
`id % 64`; `users.score` is `id * 0.5`; `orders.user_id` comes from the slot
formula; text columns are zero padded so their lengths are fixed.

## Workloads

| Workload | Unit | What it measures |
| --- | --- | --- |
| `read_seq` | `batch` lookups | point lookups on ascending primary keys |
| `read_random` | `batch` lookups | point lookups on scattered primary keys |
| `index_scan` | `batch` queries | `count/min/max` over an index range on one group |
| `join` | 1 query | indexed join of `orders` to `users` filtered by group |
| `aggregate` | 1 query | `count/min/max` grouped over every group |
| `sort` | 1 query | full `ORDER BY score DESC, id` projection |
| `window` | 1 query | `ROW_NUMBER()` partitioned by group over every row |
| `insert` | `batch` statements | insert batch inside one transaction |
| `update` | `batch` statements | primary-key update inside one transaction |
| `delete` | `batch` statements | primary-key delete inside one transaction |
| `wal_commit` | `batch` statements | one durable commit per statement |
| `checkpoint` | 1 checkpoint | checkpoint of a log grown by an unmeasured batch |
| `recovery` | 1 reopen | replay of a copied database and its log, then verify |
| `vacuum` | 1 copy | compact full copy through a temporary snapshot |
| `export` | 1 file | stream every row into the interchange file |
| `import` | 1 file | rebuild a database from that file |

Each workload gets a freshly seeded database. `prepare` work that is not part of
the measurement — copying a database for `recovery`, growing the log before
`checkpoint`, removing the previous destination — happens outside the timer.

## Metrics

- **Ops/s** — total operations divided by the summed sample time.
- **P50 / P95 / P99** — nearest-rank percentiles over the recorded samples: the
  `ceil(p/100 * n)`-th smallest sample. `µs/op` divides P50 by the unit's
  operation count.
- **Write MiB** — bytes written during the workload, including warmup and work outside the timer such as copying files, from
  `/proc/self/io` on both sides so one measurement applies to each engine.
- **WA** — write amplification: that write volume divided by the value payload
  bytes the workload touched. Above 1 means the engine wrote more than the data
  it changed, which is what pages, log frames and index entries cost.
- **Disk MiB** — bytes the workload left on disk in its scratch directory.
- **Cache hit** — the engine's own page-cache hit ratio from its pager counters.
- **Checksum** — a cross-engine checksum of the logical result: values are
  chained inside a row and rows are summed, so aggregate and window results
  compare without depending on row order. A `match` in the parity table means
  the sample counts and checksums agree. This is a sanity check. It cannot
  detect arbitrary row differences or permutations. Recovery sums the verification
  checksum of every measured reopen modulo 2^64, excluding warmup.

Limits worth knowing: RUSQL reports cache counters and SQLite's standard module
exposes none, so the cache column exists only for RUSQL. Peak RSS is the
process high-water mark from `/proc/self/status`, so it covers a whole engine
run rather than one workload. On a platform without `/proc`, the engine falls
back to its own backend byte counters and the SQLite driver reports no write
volume.

## SQLite comparison

`benchmarks/sqlite_driver.py` is standard library only. It mirrors the schema,
the data generation, the slot arithmetic, the checksum and the workload order,
and prints one `@meta` line plus one `@workload` line per workload with raw
nanosecond samples, so the Rust side computes percentiles from exactly what was
measured.

The comparison configures SQLite the way the engine is configured: WAL journal,
`synchronous=FULL`, 4096-byte pages and a 256 KiB page cache that matches the
engine's 64-page default. `recovery` disables SQLite's auto-checkpoint so its log
still holds the commits that have to be replayed, which is the state the engine
is left in by default.

Some workloads are deliberate analogues rather than identical file formats:

| Workload | RUSQL | SQLite |
| --- | --- | --- |
| `vacuum` | compact copy through a temporary snapshot | `VACUUM INTO` |
| `export` | portable binary snapshot | SQL text dump from `iterdump()` |
| `import` | rebuild from the portable snapshot | replay the dump into a fresh file |

That makes those three rows a comparison of each engine's own interchange path,
not of a shared file format. Everything else runs the same SQL with the same
bindings against the same rows.

## Publishing

`.github/workflows/benchmark.yml` runs the `ci` profile on Ubuntu, refuses a
report with a checksum mismatch or a skipped workload, uploads the report and
raw output as artifacts, and commits `docs/benchmarks/<date>-bench-suite-<profile>.md`
on `main`. A manual dispatch can pick another profile or seed.

Compare reports only within the same profile, seed and host class. CPU
frequency, page cache, filesystem and background load all move these numbers.
