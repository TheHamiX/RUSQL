# Current wave — storage concurrency and recovery (2026-12-24)

Three roadmap tickets were implemented concurrently in this shared working
tree: MVCC versioned rows and snapshots (8b04dc45), multiple concurrent writers
(6b0983ba) and crash recovery for torn/reordered writes (e0c38995). All three
implementations and their worker reports are integrated and CI-verified on the
`storage-wave` branch, together with the read-snapshot coexistence work from
`main` and the shared verified-foreign-key cache from
`TheHamiX/rusql-engine`. The coordination contract, ownership map, integration
fixes and verification status are in [STORAGE-WAVE.md](STORAGE-WAVE.md);
per-ticket reports are [mvcc.md](mvcc.md), [writers.md](writers.md) and
[recovery.md](recovery.md). The historical ledger below is unchanged; the
coordinator integrates shared documentation and combined verification when the
wave completes.

---

# Current task — disk execution and primary API (2026-12-12)

The earlier integrated-profile completion below was superseded by the user's
explicit requirement that the database not fit in RAM. The user also clarified
that this is a development project with no prior applications: primary public
names may change. `rusql::Database`, `v2::Database`, `rusql` and `rusql-v2` now use
authoritative disk roots and external SQL. Resident implementations are explicitly
`MemoryDatabase`, `v2::MemoryDatabase`, `rusql-memory`, `rusql-memory-v2`.

Implemented: streamed descriptor recovery/private page roots, disk relations and
external operators, schema-only SQL state, disk DML/indexes/constraints/cascades,
prepared/named row and batch cursors, CSV/SQL interchange, exact portable export
and streamed development-format import. Primary routes have no resident fallback.
Independent correctness/facade reviews and their regressions are in disk worker
reports. Optional adapters now use primary disk snapshots/storage.

Hard-memory evidence uses real 512MiB rows under a 128MiB hard address-space cap.
Wide reads/operators and full writes/index/delete have passed. The separate large
old-v2 import/export/reimport chain passed at 512 MiB live payload under a 128 MiB
address-space limit; see the pinned-source caveat in its report. The final full-width constraint/cascade/crash/recovery memory run also passed all
ten phases, including expected crash exit 77 and successful recovery, rollback,
mutation and reopen. Passing small controls or earlier build snapshots do not
close those gates.
Root unchanged-source gates passed: 561 tests each debug/release, 3 docs,
fmt/Clippy/MSRV and Windows GNU compilation. See docs/VALIDATION.md, DISK-PLAN.md
and [the acceptance contract](disk-acceptance.md). Acceptance evidence is complete for the selected disk/v2 scope, subject to the
operational limits documented in DISK.md. The user authorized owner-attributed
commits, GitHub publication and the 0.3.0 release; the coordinator is completing
those actions.

---

# Historical integrated-profile ledger

# RUSQL coordinated delivery

Coordinator: current chat `01a2613a-fcba-7331-9c24-0ede2c90b788`.
Started: 2026-12-10 (Asia/Tehran).
Workspace: `/home/thehamix/.config/freebuff-desktop/local-projects/a525a6b9-c304-484d-ad8e-196bdd953dae`.

## Contract and safeguards

The user requested several new chats in this same folder, coordinated assignments,
skill selection, context handoffs and completion of the project. The measurable
completion contract is `docs/READINESS.md`, supported by `docs/ROADMAP.md`.
The user subsequently selected additive v2 integration as well. Its delivered
profile is documented in V2.md; optional experiments do not substitute for
SQL or release validation, and the aspirational NEXTGEN roadmap is broader.

Preserve safe Rust, zero dependencies in the core, Rust 1.89, the legacy public
API and storage compatibility. Do not reset, stash, overwrite or commit unrelated
existing work. Do not push, publish, merge remote PRs or change release versions
as part of a worker assignment. All workers operate in this workspace; the
coordinator alone integrates changes and updates shared documentation.

Initial HEAD: `742f5f3e32b4ed092f370e57de3e72151a0c41f0` (main).
Pre-existing tracked modifications: CHANGELOG.md, README.md,
docs/ARCHITECTURE.md, docs/HARDENING.md, docs/ROADMAP.md, src/exec.rs.
Pre-existing untracked work: docs/NEXTGEN_ARCHITECTURE.fa.md,
docs/NEXTGEN_ROADMAP.fa.md, docs/READINESS.md, project-intro/,
tests/index_names.rs, tests/joins.rs.

## Wave 1 ownership (updated after inventory)

| Worker | Owned paths | Assignment | State |
| --- | --- | --- | --- |
| SQL | docs/orchestration/sql.md; tests/orchestration_sql.rs | Independently review SQL/composition/integrity; reproduce concrete defects | Chat 01a2613e-50ce-7180-b397-0aa10bbac50d |
| Interchange | docs/orchestration/interchange.md; tests/orchestration_interchange.rs | Independently review CSV/dump/restore and CLI round trips/atomicity | Chat 01a2613f-3508-7800-aa22-26d9032c9b47 |
| Storage | docs/orchestration/storage.md; tests/orchestration_storage.rs | Independently review 0.3 recovery/concurrency and map v2 boundaries | Chat 01a2613f-6697-73c3-bebf-1b7410c0c5e4 |
| Coordinator | Production source, shared docs, CI and this directory | Central import/fixes, cross-worker review, acceptance verification | Finalized locally, 2026-12-11 |

Workers must not edit a path owned by another worker. Report production fixes
to the coordinator first. Avoid whole-repository formatting while other workers
are editing. Dedicated review tests are for meaningful acceptance/repros only.

Existing reusable branches: `feat/v0.3` (9324387; UNION and CSV built against an
older baseline), `codex/rusql-nextgen` (37af1ba; opt-in v2 and experiments),
`feat/rusql-expansion` (d07ccb1; parameters/BLOBs, already represented in main).
Inspect and port targeted changes; do not blindly merge older branches.

## Reconciliation checkpoint

The uncommitted `codex/embedded-completion` working tree contains the complete
selected 0.3 implementation, including the original index-name/join fixes.
Its source, tests, examples, CI, Cargo version and current documentation (51
files) were reconciled into this folder on 2026-12-10. The original exec.rs
changes merged cleanly and the result equals the incoming stabilized version;
existing index-name/join tests were byte-identical. Documentation uses the
current 0.3 behavior and retains links to the NEXTGEN proposals. project-intro/
and both NEXTGEN proposal files are untouched.

Recoverable originals, incoming files, status inventories, binary tracked diffs
and per-file hashes are under `.freebuff/orchestration/2026-12-10-baseline/`.
No branch, commit, remote or release publication was changed. Cargo's version
0.3.0 was imported from the existing candidate; it is not a published release.
Fresh combined validation is now recorded below; historical baseline results
are preserved separately and do not substitute for final-tree evidence.

## Handoff protocol

Each worker maintains its own `docs/orchestration/<worker>.md` with: objective,
owned files, decisions/API signatures, files changed, exact checks and outcomes,
open risks, and the next executable action. Update at meaningful milestones and
before ending a turn or requesting a replacement chat. Keep tool output concise.
Use relevant installed skills, not every available skill. Tests and fixes are
authorized; do not add an approval loop for routine implementation decisions.

The coordinator reads final messages and durable reports, then reviews and runs
combined checks. New chats receive this file, their report and only the relevant
spec/source pointers. Runtime compaction is managed by the host; no manual
compaction or exact context-percentage API is assumed. Replacement occurs only
after a durable handoff, and a completed chat receives follow-up work where useful.

## Required gates (closed by final local evidence below)

User selected **0.3 plus full v2 integration** on 2026-12-10. This broadens the
finish line beyond the original embedded contract. The v2 implementation chat
`01a26146-90f5-77f2-a7ab-7dfd0e274971` owns additive v2 source, storage/query
submodules and v2-specific tests. Existing storage.rs/query.rs remain module
roots to avoid ambiguity; coordinator registers submodules/reexports there.
Interchange chat now owns experimental/ and models/ imports/compatibility.
SQL chat owns the derived-table barrier fix; a bounded subagent owns only
constraints.rs and dedicated cascade regressions. Coordinator alone edits
shared routing/catalog hooks and final documentation/CI.

The Recovery verification chat was stopped twice by the host's possible-cyber
content classifier, including after a narrower existing-test-only assignment.
No approval was requested or granted; no further retries in that chat. Existing
storage/concurrency regressions are covered by coordinator baseline runs.

Fresh baseline before review fixes: 330 code tests passed in debug/release,
3 doc tests passed, fmt/Clippy/MSRV and example passed; 12 CLI smoke steps passed.
SQL review then added 5 meaningful tests, exposing two actual root defects
(derived outer correlation and self-FK cascade key transitions). Those were fixed and independently reviewed; the baseline evidence alone does
not establish the later final tree.

- [x] Additive v2 source/core SQL/catalog/constraint compatibility.
- [x] v2 WAL/checkpoint/migration and concurrent snapshot acceptance.
- [x] SQL access to pager with documented recovery/publication semantics.
- [x] Optional acceleration/BwTree/io_uring/replication integration and evidence.

- [x] Existing behavior/metadata integrity and all baseline checks.
- [x] Compound queries, including parameters, final ordering and output bounds.
- [x] CSV and portable dump/restore, including rollback and exact binary values.
- [x] Composite/table keys, CHECK, foreign keys and persisted validation.
- [x] Subqueries and nonrecursive CTEs with binding/cardinality/resource rules.
- [x] Recoverable persistence and format/crash compatibility.
- [x] Documented reader/writer coordination and cross-process evidence.
- [x] Query resource bounds and measured performance.
- [x] Local release compatibility and MSRV; Windows cross-compilation and explicit
  platform limits (macOS/Windows runtime verification remains external).

No global percentage or completion claim is valid until the selected gates have
fresh evidence. Linux-only local checks do not establish macOS/Windows results.


## Final local delivery — 2026-12-11

All assignments are closed and source is stable. Embedded 0.3, the existing v2
WAL/snapshot/batch implementation, full constraint/schema recovery, actual SQL
page projection and the four optional crates are integrated in this folder.
No identified correctness blocker remains in the reviewed scopes. Independent
cascade readback cleared the last transient NOT NULL/UNIQUE deletion cases.

Final whole-root gates: formatting and denied-warning Clippy passed; debug and
release each passed 443 tests with zero failures and one intentionally ignored
child crash driver; three doc tests passed; Rust 1.89 all-target checks passed.
All 56 root test targets were included. After adding Unix guards to persistent
review tests, the complete gate was repeated with identical results and no
source changes. Windows GNU all-target cross-compilation passed (not runtime).
The four optional crates passed 49 default tests, both explicit native uring
checks, four Clippy checks and four Rust 1.89 checks on unchanged source.

Asserting prepared/embedded/v2 examples, the SQL example and 12 exact-output CLI
round-trip/read-only steps passed. Three bounded models and the retained video's
lint/assets were verified during the integration wave. CI now includes optional
crate jobs as well as root platform/MSRV suites and asserting examples.

Exact command outputs, final source manifests and benchmark logs are under
`.freebuff/orchestration/2026-12-11-final/`; reproducible details and source digest
are in [VALIDATION.md](../VALIDATION.md). Confirmed defects, red/green evidence
and scope boundaries are in sql.md, constraints.md, v2.md, paged.md,
interchange.md and experiments.md. Completed worker chats remain available for
bounded follow-ups; none is running or editing source.

This closes the integrated local implementation profile, not every future
architecture proposal. General SQL catalogs/staging are still in RAM; explicit
page SQL materializes within limits; projection failure/rebuild and crash-orphan
cleanup are explicit. Optional replication is a bounded row-register/SQL
projection, not unrestricted schema/FK merge. Persistent v2 requires Unix
directory sync. Actual macOS/Windows runtime and universal hardware durability
are unverified. These boundaries must accompany any completion claim.

No commit, push, remote merge or published release was performed. Pre-existing
work and the original reference worktrees remain preserved. No credentials were
added to project source, reports, worker contexts or configuration.
