# Optional experiments and protocol model integration

Date: 2026-12-10 (Asia/Tehran). Worker chat:
`01a2613f-3508-7800-aa22-26d9032c9b47`.
Status: import and compatibility acceptance complete for the tested integration
checkpoint, including page-adapter hooks. No unresolved experiment defect.
Owned source is stable; later coordinator core changes require the root's final
verification and are not retroactively covered by this worker's test runs.

## Objective and constraints

Import/adapt the four opt-in crates and bounded models from read-only reference
`/home/thehamix/.codex/worktrees/rusql-nextgen/RUSQL`. Owned paths are
`experimental/**`, `models/**`, and this report only. Keep core zero-dependency
and safe Rust; do not edit core source, root Cargo files, CI, shared docs or
other reports. Do not commit/push/change branches. No source worktree mutation.
Core API paths remain `rusql::storage`, `rusql::query`, `rusql::v2`.

## Plan/checkpoints

- [x] Inventory all candidate files, manifests, optional dependencies and core
  interfaces; exclude all target/cache/state artifacts.
- [x] Import source/manifests/lockfiles/docs/tests/examples/benches and models
  without overwriting any existing files (45 files imported).
- [x] Review model/native runtime prerequisites and historical evidence.
- [x] Await explicit core-build readiness before any crate check/test
  (coordinator confirmed fresh `cargo check --all-targets` success).
- [x] Run all four default crate targets, examples and meaningful opt-in
  native checks when self-reporting support permits; adapt only owned paths.
- [x] Record fresh results separately from historical benchmark/TLC/native
  evidence and provide durable final compatibility handoff.
- [x] Repeat default tests, Clippy, Rust 1.89 checks, native acceptance and all
  three examples after the page-adapter hooks landed; all passed.

## Boundaries and required hooks

These are standalone path-dependent crates; the root core does not depend on
them. Accelerated pins Rayon 1.11.0 and isolates x86 intrinsics in its kernel.
BwTree pins crossbeam-epoch 0.9.18 and crossbeam-utils 0.8.21; unsafe epoch pointer
operations remain in that companion crate. Replication is safe Rust with only
the core path dependency. io_uring pins io-uring 0.7.10 on Linux only; the
portable WAL backend remains selectable. None is selected automatically by
the core SQL executor.

Required public interfaces: accelerated consumes `query::{Batch, Budget,
ColumnData, Cursor, CursorLimits, Reservation, MAX_BATCH_ROWS}` and
`v2::Snapshot`; BwTree consumes `storage::wal::{DurableLog, CommitReceipt,
Observer, StorageError, StorageErrorKind}`; replication consumes v2 durable
SQL/metadata storage APIs; uring consumes the public WAL backend trait and
filesystem backend. Core files are coordinator/v2-worker owned.

Static compatibility review found no missing API hook. All four imported
lockfiles listed the path dependency as `rusql 0.2.0`; changed only that package
version to the integrated `0.3.0`, preserving every registry package/checksum.
All four `--offline --locked` test runs accepted the adapted resolution.
io_uring isolation is the independent manifest, not a Cargo feature: Linux selection compiles its
dependency even when runtime `Policy::Portable` is chosen. Two explicitly
ignored native acceptance tests require native operation and fail on denial.

## Evidence status

After readiness, all four exact commands passed (exit 0), using separate ignored
`CARGO_TARGET_DIR=target/experimental/<name>` outputs:

`cargo test --offline --locked --manifest-path experimental/rusql-<name>/Cargo.toml --all-targets -- --nocapture`

| Crate | Fresh default tests | Additional target evidence |
| --- | --- | --- |
| accelerated | 12 passed | benchmark main ran 20,000 rows, 30 samples/mode; debug correctness smoke only; `avx512=true`; example compiled |
| bwtree | 12 passed | concurrency, durable replay/fencing and bounded-memory tests passed |
| replication | 18 passed | durable ACK/outbox/restart and SQL projection identity/atomicity tests passed; example compiled |
| uring | 7 passed, 2 intentionally ignored native tests | self-report `backend selection: Uring`; example compiled |

No source compatibility change was required for these results. All four
adapted lockfiles were accepted by `--offline --locked`.

An initial lint attempt on all four crates encountered a concurrently introduced
core compile error at `src/constraints.rs:458`: `bindings.step(cell.len())`
passed `usize`, while `Bindings::step` requires `u64` (E0308, exit 101).
The coordinator corrected it to `cell.len() as u64`; this worker did not edit
core. The four full default target test commands above were then repeated and
passed again. These follow-up checks also passed with exit 0 for all four
manifests, using the same per-crate target directories:

```sh
cargo clippy --offline --locked --manifest-path experimental/rusql-<name>/Cargo.toml --all-targets -- -D warnings
cargo +1.89.0 check --offline --locked --manifest-path experimental/rusql-<name>/Cargo.toml --all-targets
```

`rustfmt --check --edition 2021` passed across all 19 owned experiment Rust
files without formatting/mutating core or sibling files. Stable tools were
rustc 1.100.1 and cargo 1.100.1; the explicit compatibility check used 1.89.0.

Final post-page-adapter pass repeated the default target tests, denied-warning
Clippy and MSRV checks across all four manifests with exit 0 and no warnings.
Full outputs are in ignored `target/experimental/<name>/acceptance-logs/{test,clippy,msrv}.log`.
Native acceptance and all three examples were then repeated with exit 0 as
described below. A transient earlier page-adapter edit emitted unused
`owner`/`with_owner` warnings; the core worker connected `with_owner` and these
warnings were absent from the final pass. Worker did not edit core.

Native support was first self-reported by the default uring test as `Uring`.
Then this explicit acceptance command passed both ignored tests, without host
configuration changes:

```sh
CARGO_TARGET_DIR=target/experimental/uring cargo test --offline --locked --manifest-path experimental/rusql-uring/Cargo.toml --test backend -- --ignored --nocapture
```

`required_direct_pages_roundtrip` and
`required_native_short_reads_chunked_writes_and_sql_recovery` both passed.
This establishes the exercised native buffered/recovery and fixed-page direct
I/O paths on this Linux host, not cancellation/error fault-injection or
comparative p95/p99 performance. DirectPageFile remains a standalone primitive.

Ran all three executable examples (exit 0) via
`cargo run --offline --locked --manifest-path ... --example ...`, with the same
target directories: accelerated `read_snapshot` retained the exact integer
9007199254740993 and reported 2,098,586 peak accounted execution bytes;
replication `two_replicas` reported one durable SQL row and reopened successfully;
uring `wal -- <fresh temporary path> require` reported six `Uring` factory
selections, no portable fallback, and commit sequence 2. Temporary example data
was cleaned up.

## Fresh bounded model evidence

The initial unconfigured runner correctly failed closed (exit 1) before the
coordinator supplied a jar. Preserved all three imported 2026-12-09 logs under
`.freebuff/orchestration/model-history-nextgen-2026-12-09/` before running fresh
verification. The accelerated `BENCHMARK.md` is still explicitly historical;
debug bench smoke above is not a replacement optimized performance measurement.

The coordinator supplied the official TLA+ tools release 1.8.0 jar (4,515,616
bytes), source `https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar`,
SHA-256 `28db9aefb82351b746c3d87cfab58a9c82ae704ebcc9ee7544b79e68462d6f1b`.
Python 3.15.2 and Java 25.0.5.1 were available.
The jar self-reports `TLC2 Version 2026.12.06.053005 (rev: ee917f6)`;
recorded here verbatim independently of its release download filename.
Ran:

```sh
TLA2TOOLS_JAR=/home/thehamix/.config/freebuff-desktop/local-projects/a525a6b9-c304-484d-ad8e-196bdd953dae/.freebuff/orchestration/tools/tla2tools-1.8.0.jar python3 models/check.py
```

Runner exit 0; all three models reported completion without errors and zero
states left queued. Fresh logs are now `models/*/verification.txt` and show
this checkout's source paths and 2026-12-10 execution date. Counts:

| Model | Generated | Distinct | Graph depth |
| --- | ---: | ---: | ---: |
| commit | 64 | 33 | 11 |
| checkpoint | 297 | 120 | 14 |
| directory | 113 | 48 | 8 |

The commit model allows one active transaction at a time, checkpoint models
three commit positions, and directory models two one-shot insert writers.
They are bounded protocol abstractions, not Rust memory ordering, unsafe
pointer, SQL refinement, torn-write or actual-device sync proofs. README
states the precise bounds and fresh evidence date.

## Next executable action

Coordinator: include the 49 default experiment tests plus two native acceptance
tests, four Clippy/MSRV checks, three examples and three fresh bounded model
results in combined acceptance. No experimental
source/core hook incompatibility remains from the checks above. No root source,
root Cargo/CI/shared docs or read-only reference files were changed by this
worker. No commit, push or branch action was performed.

Changed import adaptations beyond the 45 reference files: four lockfile core
version entries, historical benchmark annotation, model README bounds/fresh
evidence annotation, and three fresh TLC logs. All imported Rust source, tests,
benches, examples, manifests and TLA/config/runner files remain byte-identical
to reference. Core stays opt-in/dependency-free; platform-native tests cover
this Linux x86_64 host only. Historical optimized timings, cancellation fault
injection, physical ARM execution and universal device guarantees are not
claimed as fresh evidence.

## Final stable source and artifact checkpoint

No further source edits or broad tests after coordinator's final checkpoint
request. The 34 executable-source/manifest/lockfile/TLA/config/runner files
under owned paths hash to SHA-256
`28ff9f3094eb68340aff5ca69fe6e427b30ade104ab9f6301bd7ae69244dec7b`.
The digest hashes sorted relative path, NUL, file bytes, NUL for each file.
No generated target/state/cache files exist under `experimental/` or `models/`.
Build logs under `target/experimental/` and preserved historical model logs
under `.freebuff/orchestration/` are ignored by Git; no cleanup was necessary.
The three checked-in `models/*/verification.txt` files are intentional fresh
evidence artifacts.

Core changed after this worker's final test pass during the root's page
cancellation/cascade work. A read-only current checkpoint of 19 files
(`src/v2/**/*.rs`, `src/query/**/*.rs`, `src/storage/**/*.rs`, and the catalog,
constraints, query and storage module roots) is
`0c3ec66d446be72c0e2bc59ff15def135f041703e540110806d85ff2c6579695`.
This identifies observed current source, not a claim it was tested here.
No remaining action is assigned to this worker; coordinator owns final core
verification and CI integration.
