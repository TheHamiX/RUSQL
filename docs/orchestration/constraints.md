# Foreign-key cascade correction

Objective: repair the independently reproduced self-reference/key-swap defects
under `docs/READINESS.md`. Owned files: `src/constraints.rs`,
`tests/orchestration_constraints.rs`, and this report. No other files changed by
this worker; no commits, branch changes, full-suite runs or release operations.

Root cause: `apply_references_bound` matched old parent keys against children in
the post-statement catalog. A child explicitly updated to another old parent
key was reassigned again, while self-FKs on the primary-key column repeatedly
undid the original swap until the depth limit. Matching later cascade rounds
against current child keys also oscillated for a three-table cyclic key swap.

The fix keeps each surviving row's statement-start index through deletion
compaction. Child relationships match statement-start keys; actions modify the
current row payload, preserving unrelated explicit UPDATE assignments. An
explicitly changed child key selects its own new reference and is left to final
FK validation. Cascaded events carry the same original row and latest payload;
an already-realized transition emits no further change. Cyclic swaps converge
without selecting the row that acquired somebody else's old key.

Cascade column demands retain the originating constraint and stable child
identity across rounds. At the fixed point, incompatible paths to surviving
cells fail with the existing conflicting action error, even if their path
lengths differ. Transient demands may differ while composite targets refine;
deleted children have no surviving column demands. Recording and comparing
demands charge execution steps and the existing 100,000-work guard; the 64-round
bound, caller staging, immediate RESTRICT and deferred NO ACTION validation
remain in place.

Cascade removals use `Table::remove_rows(&HashSet<usize>)`, then staged row
updates use positions remapped after compaction. This invokes the coordinator's
v2 identity hook with pre-removal positions and keeps this worker's original-row
mapping synchronized. Touched tables rebuild and validate indexes only after
the cascade reaches its fixed point; propagation consults rows, schema and
index definitions, never intermediate index maps. The existing public
signatures and schema format remain unchanged. The row mapping relies on the
existing DML invariants: UPDATE keeps row order; DELETE keeps survivor order.

RED evidence, 2026-12-10:

- `cargo test --test orchestration_sql self_referential`: 2 failed, showing the
  silent wrong `(id,parent)` pairs and the cascade-depth error.
- Initial `cargo test --test orchestration_constraints`: 4 passed / 2 failed;
  explicit reassignment was corrupted and the three-table swap hit the depth
  limit. The passing controls covered untouched links/payload, invalid-reference
  rollback, same-round conflict rollback and delete compaction.
- `cargo test --test orchestration_constraints
  conflicting_actions_at_different_depths`: failed because incompatible paths
  silently succeeded. The coordinator authorized consistent cross-round conflict
  rejection before the fix.

Initial GREEN evidence, 2026-12-10 (superseded by follow-up below):

- `cargo test --test orchestration_sql self_referential`: 2 passed / 0 failed.
- `cargo test --test orchestration_constraints --test constraints --test
  constraint_review --test schema_changes --test schema_export`: 60 passed /
  0 failed (9 + 27 + 6 + 15 + 3). Includes cyclic swaps with leaf propagation,
  invalid explicit-reference rollback, both conflict depths, composite targets
  changing over several rounds, mixed delete/SET NULL compaction, persisted
  constraints, immediate RESTRICT, and the existing depth-boundary success and
  depth-limit rollback checks.
- `rustfmt --edition 2021 --check src/constraints.rs
  tests/orchestration_constraints.rs`: passed.
- Owned-source/test `git diff --check`: passed. Both files are currently
  untracked in the coordinator's imported candidate, so rustfmt and actual test
  execution provide the direct content checks.

## Independent review follow-up

The reviewer found two edges in the initial demand check: a scalar and composite
path could temporarily disagree and later converge, and DELETE CASCADE could
arrive after incompatible SET NULL/SET DEFAULT demands on a child that should
be removed. The initial implementation rejected those transient conflicts.

RED: added three focused regressions, then ran
`cargo test --test orchestration_constraints`: 9 passed / 3 failed, all with the
existing conflicting-action error. They cover both scalar/composite declaration
orders, all six CASCADE/SET NULL/SET DEFAULT declaration orders, and a child
deleted one round after its transient conflicting demands.

The correction delays demand agreement until propagation reaches a fixed point.
A stable identity set records deleted children, whose obsolete column demands
are ignored. Surviving children still reject inconsistent final demands. Added
a passing control for surviving DELETE-action conflicts in both declaration
orders. Removal offsets still flow through `Table::remove_rows`; RESTRICT
remains immediate. The final demand scan also charges both work limits.

GREEN after the demand review correction, 2026-12-10:

- `cargo test --test orchestration_sql self_referential`: 2 passed / 0 failed.
- `cargo test --test orchestration_constraints --test constraints --test
  constraint_review --test schema_changes --test schema_export`: 64 passed /
  0 failed (13 + 27 + 6 + 15 + 3).
- Owned `rustfmt --edition 2021 --check` and `git diff --check`: passed.

## Intermediate local validation follow-up

The independent reviewer confirmed the prior corrections across 40 cases, then
found that `Table::apply_updates` rejected transient local NOT NULL and UNIQUE
violations before a later round could delete those children. Both exact cases
were reproduced: `cargo test --test orchestration_constraints` ran 14 passed /
2 failed with `column 'n' cannot be NULL` and duplicate `c_n_uniq` errors.

Cascade rounds now assign row payloads directly in the caller's private staged
catalog. Removals retain the normal identity-tracking API. After fixed-point
propagation and final surviving-demand checks, every modified table rebuilds
and validates its indexes before returning to the caller. Final table row
counts also charge execution steps and cascade work. No query runs against the
intermediate maps, and a failure still discards the complete staged catalog.

The new tests cover both delayed deletions, indexed lookup plus unique-key
reinsertion after compaction, and controls proving surviving NOT NULL/UNIQUE
violations roll back parent and child rows. Fresh final checks, 2026-12-10:

- `cargo test --test orchestration_sql self_referential`: 2 passed / 0 failed.
- `cargo test --test orchestration_constraints --test constraints --test
  constraint_review --test schema_changes --test schema_export`: 67 passed /
  0 failed (16 + 27 + 6 + 15 + 3).
- `cargo test --test v2_engine
  constraint_executor_preserves_cascades_and_row_identities`: 1 passed.
- `cargo test --test v2_paged
  page_sql_matches_composition_constraints_binary_and_stable_ids`: 1 passed.
- Owned `rustfmt --edition 2021 --check` and `git diff --check`: passed.

Temporary shared-tree compile failures in storage/query/v2 integration were
resolved outside this worker's ownership before the final runs. No unresolved
blocker remains for this bounded fix. Next action: independent reviewer readback
of the two local-validation cases, then coordinator combined full-repository
verification. These 71 focused passes do not establish the whole project's
acceptance status.

Coordinator readback, 2026-12-11: the independent reviewer reran
`cargo test --test orchestration_constraints --test constraints`: 43 passed
(16 + 27), and both exact delayed-deletion CLI repros succeeded with correct
rows and indexed lookups. Surviving NOT NULL/UNIQUE failures still roll back;
composite/scalar paths converge and surviving conflicting demands reject.
The prior bounded blockers are cleared. No files were changed by the reviewer.
