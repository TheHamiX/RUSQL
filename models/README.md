# Bounded models

These models check the protocol abstractions, not Rust memory ordering, unsafe
pointer correctness, the complete SQL implementation or actual device sync.
`commit` explores two transactions whose two row changes publish atomically;
`checkpoint` explores three durable commit positions and crash at each root/WAL
phase; `bwtree` models the experiment's single immutable-directory CAS publication
and stable snapshot cuts (not original per-page split helping).

Run with Java and a TLA+ tools jar:

```sh
TLA2TOOLS_JAR=/absolute/path/tla2tools.jar python3 models/check.py
```

No network access or installation occurs in the runner. Logs record tool version,
state counts and invariant checks. The models deliberately permit stuttering;
no liveness or unbounded mathematical proof is claimed. The fault model assumes
successful sync persists the relevant bytes and does not model silent deletion
of an entire previously durable log suffix.
