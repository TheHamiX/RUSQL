# Bounded memory acceptance

The fresh expanded hard-memory acceptance is complete. All ten requested
phases passed using the immutable release executable recorded below. The
worker changed only `tests/disk_memory.rs` and this report/evidence; no
production source was edited here.

The fixture contains 8,192 distinct pseudorandom 65,536-byte BLOBs:
536,870,912 live payload bytes (512 MiB). Each child is launched in a fresh
process with both soft and hard `RLIMIT_AS=134217728` (128 MiB), then asserts
those limits, zero resident catalog rows, and phase-specific exact values.
Normal phases assert peak RSS below the address ceiling. The page cache is
limited to eight pages; spill runs are 1 MiB with 256 KiB maximum row size and
merge fan-in four. Scratch is file-backed on ext4 (`/dev/nvme0n1p3`), not a
memory filesystem. The acceptance intentionally leaves query/work/output
quotas unlimited so this run isolates disk-memory behavior.

## Results

| Phase | Result | Exit | Seconds | Peak RSS KiB | Sampled peak scratch bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| resume_prepare | PASS | 0 | 21.773 | 6072 | 1,043,544,652 |
| read | PASS | 0 | 70.103 | 43152 | 2,671,289,647 |
| operators | PASS | 0 | 393.099 | 6620 | 5,345,052,015 |
| full_writes | PASS | 0 | 2307.845 | 7968 | 2,646,689,272 |
| constraints | PASS | 0 | 2676.698 | 38628 | 2,138,923,994 |
| crash | PASS | 77 | 78.569 | 6428 | 0 |
| recovery | PASS | 0 | 62.582 | 38528 | 2,683,097,827 |
| rollback | PASS | 0 | 66.323 | 6936 | 1,047,347,944 |
| mutate | PASS | 0 | 58.302 | 6664 | 0 |
| reopen | PASS | 0 | 17.268 | 5524 | 1,066,692,274 |

The expected full-payload checksum was `10159174824241663214` for every
full-width read/operator/recovery verification. `operators` verified GROUP BY,
DISTINCT, UNION, lexical CTE + derived source, and a singleton inner join,
all 8,192 rows with that checksum. `full_writes` completed full-width
UPDATE/rollback, INSERT SELECT, exact copied payload verification, a wide
UNIQUE index and bound BLOB lookup, all-row DELETE, commit, drop and
checkpoint. `constraints` inserted every wide row under PK/UNIQUE/NOT NULL/
CHECK/FK constraints, observed three expected rejection paths, and verified
8,192-row cascade deletion. `crash` intentionally exited 77 after an
acknowledged commit; `recovery` reopened and verified the commit plus all wide
rows. `rollback`, `mutate`, and `reopen` verified transactional undo, durable
update/delete/insert mutation and final payload identities. The driver ended
with no scratch files.

The constraints phase was deliberately expensive (2,676.698 s) because each
wide constrained row exercises spill/page persistence; it still stayed at
38,628 KiB peak RSS. The process remained CPU/I/O-active throughout and
completed successfully.

## Reproduction and evidence

Pinned executable:
`.freebuff/orchestration/disk-memory/final-resume/disk_memory-release`

Executable SHA-256: `a6c018c13f75c7ca8738d30c0e9aaf1bbbe467aa4451180a463d39d17172346c`.
Source manifest SHA-256: `c0009e8a0757ae3ac2c3c145aeb68b312b5fb2e365052c37d226d5342bcec94a`.
`final-resume/manifest.json` records all source/configuration hashes, exact
release build argv, rustc (`rustc 1.100.1 (20ddd0171 2026-11-25)`), database path and ext4 mount.
Per-phase JSON/stdout/stderr, the aggregate `run.log`, terminal
`status.json`, process checkpoints and scratch samples are in the same
`final-resume/` directory. The terminal checkpoint is
`final-resume/checkpoint.json`; it records all phases passing and no live
runner/child. The initial external scratch sampler race is preserved in
`run-sampler-race.log` and `sampler-race-operators.*`; it supplied no result,
and operators were rerun before mutation.

A representative child invocation is:

```text
RUSQL_DISK_MEMORY_PHASE=constraints
RUSQL_DISK_MEMORY_PATH=<workspace>/target/disk-acceptance/77521-0/database
RUSQL_DISK_MEMORY_ROWS=8192
RUSQL_DISK_MEMORY_BLOB_BYTES=65536
RUSQL_TEMP_DIR=<workspace>/target/disk-acceptance/77521-0/scratch
prlimit --as=134217728:134217728 -- <pinned-executable> --exact disk_memory_child --nocapture --test-threads=1
```

The complete ignored-driver command is:

```text
CARGO_TARGET_DIR=target/disk-memory-final cargo test --release --offline --locked --test disk_memory -- --ignored --exact disk_database_larger_than_process_memory --nocapture
```

`resume_prepare` safely verified the interrupted fixture had 8,192 original
rows, no constrained/crash marker tables and no copied table requiring reset,
then checkpointed. This run never touched production data.

## Controls, source caveats and boundaries

Pinned release small control passed all ten phases in 9.52 s. Rust 1.89 small
control passed all ten phases in 11.26 s. Test-target Clippy with denied
warnings, owned rustfmt and focused whitespace checks passed; logs are
`final-resume/control.log`, `msrv.log`, `clippy.log` and the source test hash
matches its pinned manifest entry.

The acceptance executable is intentionally pinned. Since it was built, the
coordinator has added migration schema-version rejection, streaming
interchange registration/APIs, metadata mutating-cancel/reopen controls,
export cancellation, and an `Arc<PathBuf>` path-provenance check. Those later
changes were not subjected to another 512 MiB run solely for those deltas.
The exact manifest comparison is in `final-resume/latest-source-recheck.json`;
changed/new paths are:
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
- `src/v2/spill.rs`
- `src/v2/write_batch.rs`
- `src/bin/rusql-memory.rs`
- `src/bin/rusql-memory-v2.rs`
- `src/v2/disk_interchange.rs`

Those changes add bounded control/provenance behavior around the tested disk
paths; this report makes no claim that the pinned executable is a test of those
new interfaces. The run does not measure CSV/dump interchange beyond RAM,
separate 1x/8x scaling, a large-large join, internal cache/overlay/allocation
counter telemetry, or non-Linux runtime. Migration evidence belongs to its
separate worker/report. The prior seven-phase debug run remains historical
context in `large-run-evidence.json` and is not substituted for this fresh
expanded result.
