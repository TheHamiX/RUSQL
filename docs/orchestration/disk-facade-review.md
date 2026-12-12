# Independent disk facade review

Date: 2026-12-11. Worker: disk_facade_review. Owned files are
`tests/disk_facade_review.rs` and this report; production source is coordinator
owned. Review covers API routing, implicit/explicit transaction cleanup, limits
and cancellation. Existing graphify map was consulted but predates the disk
facade, so current source and executable repros are authoritative.

## Confirmed defects and coordinator corrections

1. **P1: failed implicit commit retains private changes and writer.** Set
   `Options.max_wal_payload_bytes=1`, then execute `CREATE TABLE hidden(n INT)`.
   Mutation/final validation succeed, schema encoding during commit fails, but
   `execute_bound` returns via `self.commit()?` with `self.tx` still active.
   `query("SELECT * FROM hidden")` observes unpublished schema and other
   connections cannot begin. `execute_atomic` and `bulk_insert` have the same
   success-to-commit branch. With an existing persistent `t(n INT)`, reopening
   with the tiny codec limit and bulk inserting `7` leaves the private row
   visible after reporting failure. Every implicit wrapper must discard/release
   its owned transaction on failed commit. Explicit `commit` must keep a
   pre-publication failed transaction available for retry/rollback; that control
   already passes. Store commit consumes its root after durable error boundaries;
   cleanup must not reinterpret committed/unknown receipt semantics.

2. **P2: parameter/prepared routes bypass connection SQL bytes.** With
   `limits.max_sql_bytes=8`, `prepare` and `execute_sql` reject
   `SELECT 123456789 AS result`, but `execute_params` succeeds and
   `execute_prepared` accepts the same statement prepared by another connection.
   Route `execute_params` through `self.prepare(sql)` and check
   `super::check_sql(&p.inner.sql, &self.options)` in `execute_prepared`, matching
   reference v2 behavior. The public `execute(&Statement)` is intentionally AST
   based and has no SQL text to measure.

3. **P2: empty mutations bypass cancellation.** After creating empty `empty(n
   INT)`, cancel the configured shared token. `DELETE FROM empty` succeeds and
   increments the commit sequence. UPDATE and bulk with zero input also avoid
   work/cancellation calls because validation and mutation step only in loops.
   Check `control.step(0)` before entrypoint work/admission and at validation
   entry. Preserve the ability to rollback while cancellation is set. The repro
   requires no transaction/sequence advance after a cancelled empty mutation.

## Executed evidence

```text
cargo test --offline --locked --test disk_facade_review
```

Initial four-test target: **1 passed / 3 failed**, exposing implicit DDL cleanup,
bulk cleanup and parameter size bypass; explicit transaction rollback control
passed. The implicit DDL test currently stops at its first `atomic=false`
failure, while both relevant source success branches were inspected.

```text
cargo test --offline --locked --test disk_facade_review cancellation_rejects_empty_mutations_without_opening_a_transaction -- --exact --nocapture
```

The added fifth test failed at `DELETE FROM empty`, confirming cancellation
was ignored rather than producing a later unrelated error. The coordinator
implemented `commit_owned` cleanup for all three implicit wrappers, SQL text
checks on both prepared routes, entry cancellation checks and a zero-step check
at constraint validation entry. Explicit pre-publication commit failure still
retains its transaction.

## Final bounded verification

The initial five regressions passed after coordinator corrections. Two added
controls then verify that a cancelled explicit commit retains its transaction
and permits rollback, cancelled empty reads reject and can be reset, and
read-only atomic batches succeed under a small work budget while another
connection owns a private root. They neither acquire the writer nor scan the
100-row constrained catalog for final validation.

```text
cargo test --offline --locked --test disk_facade_review --test disk_database --test disk_query
```

**19 passed / 0 failed:** seven dedicated facade cases, four disk integration
cases and eight disk query cases. This includes the `atomic=true` branch that
the original failing test could not reach. Owned rustfmt and diff checks pass.

Reviewed disk facade SHA-256:
`581e1f0f6ce5857d59323e7036c4fea06c5128490751feabc244b9d8d75777cc`.
Dedicated test SHA-256:
`b503082d99bcc8fb94d1f993a7cb7b39bdcbf9cc7ddb731e7cc525a180bd13c1`.

No confirmed blocker remains in this bounded facade review. Global release,
MSRV, platform, storage crash and beyond-RAM acceptance remain coordinator
gates. Query cursors deliberately spool completed relations before delivering
rows and bypass collecting output-size limits; their fixed disk/spill/work
bounds are distinct from the explicit collecting result cap. This review does
not establish a complete SQL conformance or whole-database memory proof.
