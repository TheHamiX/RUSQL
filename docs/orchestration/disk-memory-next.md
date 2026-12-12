# Bounded memory acceptance

Worker `disk_memory_finish` owns `tests/disk_memory.rs`, this report and memory
evidence only. Production source is untouched by this worker.

## Current result: remaining phases running

The full-width write phase is PASS. The current `constraints` phase is
still running; it is not yet passing evidence. Durable process status and
`/proc` limits/status/I/O are captured in
`.freebuff/orchestration/disk-memory/final-resume/checkpoint.json`.
The runner remains attached until every requested phase exits.

The dataset contains 8,192 distinct pseudorandom 65,536-byte BLOBs:
536,870,912 live payload bytes (512 MiB), four times each child process's
134,217,728-byte soft **and hard** RLIMIT_AS (128 MiB). Every phase runs in a
fresh `prlimit` process, asserts both limits and zero resident catalog rows,
and verifies expected values. Normal phases also assert peak RSS below the
address ceiling. The page cache is eight pages; spill runs are 1 MiB, row size
is bounded at 256 KiB and merge fan-in is four. Query/work/output quotas are
unlimited for this memory-specific acceptance. Scratch is on ext4
`/dev/nvme0n1p3`, not tmpfs.

The original build phase completed before the overnight interruption:
307.934 s, peak RSS 6,628 KiB, under the same hard limit. It created the
preserved fixture `target/disk-acceptance/77521-0/database`. Its pinned
executable SHA-256 was
`ac86d471e8f6ecea5a1b0205d3fcd41a529448c7ba9138d02010896d1a2e8699`;
source manifest SHA-256
`f93ec6b3e932866ea86276ee8c951ce5d6468912ac0f859a783443fcc7ded4a6`.
`extended-large-executing.json`, `extended-large.log` and `large-77521/`
preserve that evidence. Its unfinished `full_writes` phase supplies no result.

The fresh resumed executable below reverified every original payload and all
wide operators, then completed all-row UPDATE/rollback, INSERT SELECT, exact
copied payloads, wide UNIQUE index construction and bound lookup, all-row
DELETE, commit, drop and checkpoint. Exact expected original checksum is
`10159174824241663214`.

| Fresh phase | Result | Seconds | Peak RSS KiB | Sampled peak scratch bytes |
| --- | --- | ---: | ---: | ---: |
| resume_prepare | PASS | 21.773 | 6072 | 1,043,544,652 |
| read | PASS | 70.103 | 43152 | 2,671,289,647 |
| operators | PASS | 393.099 | 6620 | 5,345,052,015 |
| full_writes | PASS | 2307.845 | 7968 | 2,646,689,272 |

`constraints`, abnormal exit, recovery, rollback, mutation and final reopen are
queued in the same attached driver; completed receipts alone count as passing.
A final report will replace this checkpoint after all phase exits.

## Pinned executable and reproduction

Pinned release executable:
`.freebuff/orchestration/disk-memory/final-resume/disk_memory-release`

SHA-256: `a6c018c13f75c7ca8738d30c0e9aaf1bbbe467aa4451180a463d39d17172346c`.
Source manifest SHA-256: `c0009e8a0757ae3ac2c3c145aeb68b312b5fb2e365052c37d226d5342bcec94a`.
`final-resume/manifest.json` records every source/configuration hash, exact
build command, rustc and mount identity. `status.json`, individual
`<phase>.json/stdout/stderr` and `run.log` preserve exact per-phase argv/env,
exit status, elapsed time and scratch sampling. A representative child command
is:

```text
RUSQL_DISK_MEMORY_PHASE=constraints
RUSQL_DISK_MEMORY_PATH=<workspace>/target/disk-acceptance/77521-0/database
RUSQL_DISK_MEMORY_ROWS=8192
RUSQL_DISK_MEMORY_BLOB_BYTES=65536
RUSQL_TEMP_DIR=<workspace>/target/disk-acceptance/77521-0/scratch
prlimit --as=134217728:134217728 -- <pinned-executable> --exact disk_memory_child --nocapture --test-threads=1
```

The ignored full ten-phase driver is reproducible from an empty test fixture:

```text
CARGO_TARGET_DIR=target/disk-memory-final cargo test --release --offline --locked --test disk_memory -- --ignored --exact disk_database_larger_than_process_memory --nocapture
```

For this interrupted fixture, `resume_prepare` verified the original 8,192 rows,
found no copied table requiring cleanup, rejected unexpected constrained/crash
marker tables, and checkpointed. No production data was involved. The first
external operator sampler raced with scratch-file deletion and stopped;
`sampler-race-operators.*` and `run-sampler-race.log` preserve it. It supplies no
completed result. The sampler was corrected to ignore vanished scratch files
and the operator phase reran successfully. Scratch cleanup occurred only after
the previous child was absent.

## Verification and limits

Pinned release small control passed all ten phases (9.52 s); Rust 1.89 small
control passed all ten phases (11.26 s). Test-target Clippy with denied warnings,
owned rustfmt and focused whitespace checks passed. Logs are under
`final-resume/control.log`, `msrv.log` and `clippy.log`.

The executable is intentionally immutable while repository integration proceeds.
Current changed/new source paths relative to its manifest are:
- `src/bin/rusql-v2.rs`
- `src/cursor.rs`
- `src/disk_cli.rs`
- `src/lib.rs`
- `src/main.rs`
- `src/query/cursor.rs`
- `src/statement.rs`
- `src/v2/codec.rs`
- `src/v2/disk.rs`
- `src/v2/disk_migration.rs`
- `src/v2/disk_store.rs`
- `src/v2/mod.rs`
- `src/v2/write_batch.rs`
- `src/bin/rusql-memory.rs`
- `src/bin/rusql-memory-v2.rs`
- `src/v2/disk_interchange.rs`

The coordinator identifies these subsequent changes as migration rejection,
interchange registration, metadata controls, export cancellation and one bounded
path-provenance object/path check. They are outside this pinned evidence. No
full large rerun is being represented for those later deltas; source rechecks
are saved verbatim in `latest-source-recheck.json`.

The operator relation retains all wide BLOBs and consumes one row at a time:
GROUP BY, DISTINCT, UNION, lexical CTE + derived source, and a singleton inner
join each verified all 8,192 rows and full checksum. The join has a singleton
inner source; this is not a large-large join measurement. Scratch peaks are
sampled total logical file lengths every 250 ms, not internal allocation/cache
counter telemetry. The run does not measure CSV/dump interchange beyond RAM,
separate 1x/8x scaling, a large join inner side or non-Linux runtime. Large
migration evidence belongs to its separate worker/report. Historical original
seven-phase debug evidence remains in `large-run-evidence.json`; it does not
substitute for the running expanded acceptance.
