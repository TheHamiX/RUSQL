# Bounded models

The checked-in `verification.txt` files were freshly generated on 2026-12-10
with the official TLA+ tools 1.8.0 jar against this integrated checkout. All
three models completed without errors; generated/distinct state counts are
commit 64/33, checkpoint 297/120 and directory 113/48, with no states queued.
Exact tool provenance and integration checks are recorded in
`docs/orchestration/experiments.md` at the repository root. The runner overwrites
these logs when explicitly run; preserve earlier logs before a fresh run.

These models check the protocol abstractions, not Rust memory ordering, unsafe
pointer correctness, the complete SQL implementation or actual device sync.
`commit` explores two transactions, one active at a time, whose two row changes
publish atomically;
`checkpoint` explores three durable commit positions and crash at each root/WAL
phase; `bwtree` models the experiment's single immutable-directory CAS publication
and stable snapshot cuts with two one-shot insert writers (not original
per-page split helping, deletion or reclamation).

Run with Java and a TLA+ tools jar:

```sh
TLA2TOOLS_JAR=/absolute/path/tla2tools.jar python3 models/check.py
```

No network access or installation occurs in the runner. Logs record tool version,
state counts and invariant checks. The models deliberately permit stuttering;
no liveness or unbounded mathematical proof is claimed. The fault model assumes
successful sync persists the relevant bytes and does not model silent deletion
of an entire previously durable log suffix.
