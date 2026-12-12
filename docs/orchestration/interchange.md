# Interchange acceptance handoff

Reviewed: 2026-12-10 (Asia/Tehran).
Worker chat: `01a2613f-3508-7800-aa22-26d9032c9b47`.
Status: review complete; no concrete correctness defect found in reviewed scope.

## Objective and ownership

Review strict UTF-8 CSV, portable SQL dump/restore, CLI routing and atomicity
against `docs/READINESS.md` and `docs/STORAGE.md`. Initially read the
`embedded-completion/RUSQL` candidate without edits or builds. After the
coordinator's import-complete message, used only the shared project folder for
execution. Production source and source worktree remain untouched.

Owned paths: this report and, after import, optional
`tests/orchestration_interchange.rs`. Only this report was created. No extra
test target was added: the existing suites already cover the reviewed contract,
and the additional probes below exposed no new defect needing a regression.
No build was run before import, and no commit, push, branch or version change
was made by this worker.

## Reviewed scope and decisions

- Read all of `src/csv.rs`, `src/dump.rs`, `tests/csv.rs`, `tests/dump.rs` and
  `tests/interchange_cli.rs`; reviewed Database interchange/current-snapshot,
  schema serialization, atomic execution and statement publication paths in
  `src/db.rs`; CLI parsing, input/output and export path protection in
  `src/main.rs`.
- Traced typed conversion and storage encoding in `src/value.rs`, CSV INSERT
  construction through `src/exec.rs`, schema/index replay and deferred foreign
  references through `src/constraints.rs`. Read relevant constraint,
  schema-export, read-only and connection CLI tests.
- Compared READINESS, STORAGE, HARDENING and README interchange wording with
  implementation. Existing graph output is explicitly historical in READINESS;
  targeted direct source inspection was used, following graphify guidance.
- CSV preserves field quotedness: only unquoted `\N` becomes NULL; empty text
  and literal `\N` export quoted. BLOB conversion accepts explicit `X'HEX'`
  and rejects malformed/implicit encodings. Header matching is ASCII-case
  insensitive; reordered/subset columns use the ordinary typed/default INSERT
  path. Parse/coercion completes before a single statement is published.
- Dump emits SQL literals from typed values, quotes identifiers/text, and emits
  schema/index definitions before data. Finite REALs use round-trippable
  decimals; NaN payload normalization is explicitly documented. Foreign keys
  follow schema/index creation; atomic restore defers NO ACTION to final
  validation, permitting cyclic relationships already covered by constraints
  tests.
- Export reads `self.current()` through an immutable borrow; schema and rows
  use the same committed or transaction catalog. File connections retain
  shared/exclusive lifetime locks, so cooperating writers cannot interleave a
  file-backed dump. Existing tests verify pending CSV export/dump and rollback.
- Restore uses a staged catalog through `execute_atomic`, rejects transaction
  control before execution, validates before publication and saves once. Failed
  save and transaction-preservation tests exist. CLI invalid UTF-8 and byte
  overflow fail before import/restore, and conflicting modes are rejected.

## Fresh execution evidence

The four reviewed production files matched the imported candidate byte-for-byte
after the coordinator's signal (`sha256sum`):

| File | SHA-256 |
| --- | --- |
| `src/csv.rs` | `140620b3f18efe303170b04539c744ed8506dd429b1cceae3c483c0c994337b6` |
| `src/dump.rs` | `06ce7350ef197fa9846d6f3638d1e78d7279d1a1b9b599c44d040727686fb43a` |
| `src/db.rs` | `493477e776a27cce2a897dbff012c3a580475e4d4d0cf00867ea83d3e5522e8d` |
| `src/main.rs` | `c31315b45d30fbe7b9ad26b1e3d55cc702eb0b258a01ddbb88dd0aa211fbb2db` |

Ran Python subprocess probes against the workspace's freshly imported
`target/debug/rusql` (checked `--version` = `rusql 0.3.0`). All database files
were isolated under auto-cleaned temporary directories. Exit codes and exact
output/database bytes were asserted, rather than inspected only visually.

1. Fifteen TEXT rows: empty, literal NULL sentinel, literal backslash-n, lower/
   upper NULL text, leading/trailing spaces, quote, comma, bare CR, LF, CRLF,
   apostrophe/semicolon/comment-like text, NUL/control/tab bytes, emoji/accented/
   Persian text and BLOB-shaped text. Each row also included bytes `0..=255`
   in BLOB, cycling BOOL/NULL, and REAL values `-0`, `5e-324`,
   `1.7976931348623157e308`, `1.0000000000000002`, `inf`, `-inf`, `NaN`.
   CSV import/export/delete/reimport and file-backed dump/restore preserved
   exact CSV and SQL dump bytes. Output: **PASS**. CSV length 9,317 bytes;
   dump 10,719 bytes; CSV SHA-256
   `d29c6cf2475af936bddf60c0e356f7628c8a8cea3b2f0521a018a2c983f0ade5`.
2. Three CSV failures (late unfinished quote, invalid UTF-8, bare CR) and four
   restore failures (late missing-table INSERT after staged schema/data,
   transaction control, unfinished SQL string, invalid UTF-8) each returned
   nonzero and preserved existing main database bytes exactly. **PASS**.
3. Seed `1703`: 160 REAL defaults and values, beginning with signed zero,
   minimum subnormal, maximum positive/negative finite values, adjacent-to-one,
   infinities and NaN, then random finite IEEE bit patterns. Created one table
   per value using quoted decimal defaults/rows, dumped, restored to a fresh
   file and compared dump bytes. **PASS**. Existing checked-in tests additionally
   compare `Value::encode` for exact finite REAL bit preservation.
4. Verified the documented export/input size mismatch below; rejected restore
   did not create a destination main database. **PASS** for bounded input and
   failed-restore publication behavior.

The coordinator owns the combined fresh cargo test, lint, release and platform
gates. This worker did not duplicate the running baseline suite or claim its
result.

## Concrete observations and limits

No implementation defect was established in the reviewed contract. One existing
operational limit is executable and relevant to backup usage:

**A successful CLI dump can exceed the CLI's fixed 16 MiB restore limit.**
`src/main.rs:152` reads restore using `Limits::default().max_sql_bytes`, while
`dump_sql`/export have no corresponding output ceiling. HARDENING already
documents unbounded exports. The library can raise `Limits.max_sql_bytes`; the
CLI exposes no input-limit override. This is a documented scope limit, not an
unreported atomicity or data-loss defect. Coordinator may choose to make the
CLI backup caveat more visible in README; no production edit was made.

Exact repro from project root (uses only temporary files):

```python
import pathlib, subprocess, tempfile
binary = str(pathlib.Path("target/debug/rusql").resolve())
with tempfile.TemporaryDirectory() as root:
    root = pathlib.Path(root)
    source, target = root / "source.db", root / "target.db"
    def run(db, *args, data=None):
        return subprocess.run([binary, str(db), *args], input=data, capture_output=True)
    assert run(source, "-e", "CREATE TABLE t(note TEXT)").returncode == 0
    csv = b"note\n" + b"'" * (9 * 1024 * 1024) + b"\n"
    assert run(source, "--import-csv", "t", "-", data=csv).returncode == 0
    dump = run(source, "--dump", "-")
    assert dump.returncode == 0
    backup = root / "backup.sql"
    backup.write_bytes(dump.stdout)
    result = run(target, "--restore", str(backup))
    assert result.returncode == 1 and b"input byte limit exceeded" in result.stderr
    assert not target.exists()
    print(len(csv), len(dump.stdout))  # 9437190 18874442
```

## Next executable action

Coordinator: consume this review alongside the fresh baseline results; no
interchange source fix or extra acceptance target is requested. Preserve the
documented input-limit caveat when summarizing backup/restore capabilities.
Linux probes do not establish Windows/macOS export or locking behavior.
