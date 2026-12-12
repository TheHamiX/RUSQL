# Independent disk constraint review

Date: 2026-12-11. Worker: cascade_review. Owned files:
`tests/disk_constraint_review.rs` and this report. All production fixes were
applied by the coordinator in `src/v2/disk.rs`. No commits or shared-document
edits were made. Review scope is disk referential actions, staging, identity
preservation and parity with the established in-memory semantics.

The previous cascade implementation and acceptance record are preserved in
`constraints.md`. That earlier review does not establish correctness of the new
disk executor. Current review read the complete disk cascade, mutation and
validation paths, plus stable row/index writes, savepoint restoration and the
reference constraint executor. The graphify map predates the new disk source;
current source and executable evidence are authoritative.

## Confirmed findings and coordinator corrections

1. **P2: missing child-column coercion during cascades.** Create
   `p(id INT PRIMARY KEY)` and
   `c(id REAL REFERENCES p(id) ON UPDATE CASCADE)`, insert `1` into both,
   then `UPDATE p SET id=2`. The reference succeeds with REAL `2.0`; disk failed
   with `column 'id' requires REAL, found INTEGER`. The cascade copied the
   parent's new key directly into the child payload and demand value. The
   coordinator added `coerce_to(child_table.columns[column].data_type)` before
   recording or applying each demand. The regression explicitly matches
   `Value::Real`; ordinary Value equality would conceal the storage-type error.

2. **P1: immediate RESTRICT could be bypassed by declaration order.** Give
   child `c(n)` both `FOREIGN KEY(n) REFERENCES p(id) ON DELETE CASCADE` and
   `FOREIGN KEY(n) REFERENCES p(id) ON DELETE RESTRICT`, with CASCADE first.
   After inserting parent/child `1`, disk `DELETE FROM p` silently succeeded;
   the reference rejects both declaration orders. Disk checked whether the
   latest child existed before checking RESTRICT, so the preceding CASCADE
   erased the evidence. The coordinator checks RESTRICT against the pinned
   current-round root before reading the mutable latest root. Direct child
   removal or explicit reassignment remains exempt, matching the reference.

3. **P2: empty forward references blocked unrelated DML.** After
   `CREATE TABLE later(n INT REFERENCES absent(id))`, ordinary DML on unrelated
   table `other(n)` failed with `no such table: absent`. The reference permits
   forward references without non-NULL child rows. Disk cascade eagerly resolved
   every parent on every mutation, including nonexistent parents with no rows
   to change. The coordinator skips those absent-parent action routes; final FK
   validation still rejects non-NULL rows until the parent exists.

RED evidence:

- Initial `cargo test --test disk_constraint_review`: 0 passed / 1 failed,
  exposing missing coercion with its exact type diagnostic.
- Expanded target before production corrections: 2 passed / 3 failed. The
  three failures were precisely the findings above; both rollback/identity
  controls passed. Reference controls were executed in each failing repro.

## Additional observable acceptance

The dedicated target also covers:

- A rejected cascaded CHECK within an explicit transaction preserves earlier
  successful work, active-transaction state, exact child RowIds and index probes.
  A snapshot pinned before that work sees the original rows after commit;
  WAL-only reopen retains the successful work and the unchanged child identity.
- Root DELETE CASCADE mixed with SET DEFAULT deletes only the intended child,
  keeps exact surviving RowIds, updates indexed lookup and survives WAL reopen.
- Direct self-child key reassignment and complete direct self-deletion do not
  falsely trigger RESTRICT.
- Child REAL values and stable RowIds survive checkpoint plus reopen.
- Forward references remain usable for NULL child rows, reject missing non-NULL
  parents, and become valid after creating/populating the referenced table.
- A 64-row delete chain succeeds; an over-limit 70-row chain rejects and
  preserves rows and exact IDs through reopen.

Before the new repros, fresh baseline
`cargo test --test disk_constraints --test disk_database` passed **19 tests**
(16 + 3), including cyclic key swaps, composite convergence, same/cross-round
conflicts, delayed deletion, final local constraints and basic reopen/snapshots.

`rustfmt --edition 2021 --check tests/disk_constraint_review.rs` and owned-file
`git diff --check` pass. The test is untracked in the imported candidate, so
the actual compiler/test result and rustfmt check establish its content.

GREEN after the coordinator corrections:

- `cargo test --test disk_constraint_review`: **7 passed, 0 failed**. The
  64/70-row depth-boundary test completed successfully; the whole target took
  85.80 seconds on this host. Its runtime reflects repeated disk cascade scans
  and is relevant when budgeting CI time.
- `cargo test --test disk_constraint_review --test disk_constraints --test
  disk_database -- --skip
  cascade_depth_boundary_and_rejected_chain_preserve_identity`: **25 passed,
  0 failed, 1 filtered**. Only the already completed 85-second test was skipped
  in this combined run. Unique verified coverage is 26 tests across these
  targets, rather than the sum of rerun counts.
- Owned rustfmt and diff checks passed after the final test edits.

Reviewed final disk source SHA-256:
`bf0ecdab767c043fbe8c6d928bcf71c5e9f2f8d70546b547b788327032844e32`.
Dedicated regression source SHA-256:
`5cd385d77b71eb99a6584ccd1b97e66d8ef05ae6d163d22cddec39dcbed1f10d`.

No confirmed blocker remains in this bounded review after the coordinator's
three corrections. Next action: coordinator combined all-target validation and
whole-database memory acceptance. This review does not establish those global
disk-memory or durability goals, and it is not a universal SQL conformance
claim. Disk cascades remain scan-based; this review establishes correctness on
the specified cases, not asymptotic performance.
