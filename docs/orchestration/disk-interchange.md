# Streaming disk interchange

## Files and integration

Owned: `src/v2/disk_interchange.rs`, `tests/disk_interchange.rs`, this report. No edits to parent disk.rs, CLI or migration code.

Coordinator registered in `src/v2/disk.rs`:

```rust
#[path = "disk_interchange.rs"]
pub mod interchange;
```

The child supplies public inherent methods directly; no wrapper hooks are needed:

- `disk::Database::import_csv(&mut self, table: &str, input: impl std::io::Read) -> v2::Result<usize>`
- `disk::Database::export_csv(&self, table: &str, output: impl std::io::Write) -> v2::Result<()>`
- `disk::Database::dump_sql(&self, output: impl std::io::Write) -> v2::Result<()>`
- `disk::Database::restore_sql(&mut self, input: impl std::io::Read) -> v2::Result<()>`
- `disk::Snapshot::{export_csv,dump_sql}` mirror read methods and pin one root throughout.
- `disk::interchange::statements(input: impl Read, max_statement_bytes: usize, callback: impl FnMut(&str) -> v2::Result<()>) -> v2::Result<()>` is the shared lexer-aware SQL splitter if CLI wants reuse. It supplies parsing only; caller owns transaction atomicity.

## Behavior and bounds

CSV retains one record, checks UTF-8 fieldwise and hands typed rows to existing `bulk_insert`. Header names are case-insensitive, reordered/subset headers use defaults, duplicate/unknown headers reject, unquoted `\\N` is NULL, quoted sentinel is text, BLOB requires X'HEX', quoted CSV fields support doubled quotes and multiline Unicode, and CR outside quotes requires LF. Header-only imports are true no-ops.

`options.limits.max_sql_bytes` bounds each CSV record (encoded bytes including quotes and terminators) and each SQL statement, not total volume. Parser allocations are proportional to this configured record/statement ceiling. SQL ASTs retain only the current bounded statement, including any multi-row INSERT. Record/statement buffers are reused/discarded as iteration advances; no complete input strings, output strings, relation row arrays, or result arrays are assembled.

CSV and SQL exports scan a single immutable root, write one decoded row at a time, escape borrowed text slices directly, and hex-encode BLOBs through a fixed 2 KiB buffer. Resident metadata remains proportional to schema, and schema rendering retains a table's constraints/index definitions rather than data. REAL uses roundtrippable decimal text including -0, subnormal/finite extremes, NaN and infinities, matching existing interchange semantics. SQL defaults use declared-column coercion.

SQL dump reproduces compatibility schema rules for canonical/custom constraint backing indexes (including name collisions), CHECK/named constraints and foreign keys. Foreign-key ALTERs follow every table/index definition so forward/cyclic schemas restore.

Restore establishes a private transaction/savepoint at the first mutation, uses deferred foreign-key execution, validates final constraints, then commits if it owns the transaction. Late parse/UTF-8/read/constraint/control/parameter errors restore original schema/row IDs/root while preserving preexisting private work. SELECT-only restore streams/discards query output without writer admission or full FK revalidation, including an active transaction with deferred pending references. Transaction control in restore is rejected. SELECT query work/output limits remain enforced by existing disk query behavior; CSV/dump use a work control and cancellation but do not impose SELECT result quotas on interchange volume.

Writer I/O and flush errors propagate. Output already written to an arbitrary caller-provided writer cannot be rolled back; callers wanting atomic files should stage/rename. SQL dumps are logical interchange and do not preserve disk row IDs/metadata/NaN payload bits; exact portable migration is separate.

## Verification

Test-first run of `cargo test --test disk_interchange` failed because all requested disk interchange methods were absent. After implementation, all 11 tests passed first in a scratch registered copy, then again in the real tree after coordinator registration:

```sh
CARGO_TARGET_DIR=target/disk-interchange cargo test --test disk_interchange
# 11 passed, 0 failed
CARGO_TARGET_DIR=target/disk-interchange cargo clippy --all-targets -- -D warnings
# passed after parent named/prepared API source stabilized
CARGO_TARGET_DIR=target/disk-interchange-msrv cargo +1.89.0 test --test disk_interchange
# 11 passed, 0 failed on the declared minimum Rust version
rustfmt --edition 2021 --check src/v2/disk_interchange.rs tests/disk_interchange.rs
# passed
git diff --check
# passed
```

Cases: bytewise reads across UTF-8/quote/CRLF boundaries; NULL/empty/sentinel/BLOB/default/header/REAL roundtrip and checkpoint reopen; CSV late malformed/duplicate/conversion errors preserve active savepoint and row IDs; cyclic FK SQL dump/restore; named checks and custom/colliding backing indexes; late schema/parse/comment/control/parameter/FK failures; read/write injected I/O errors; per-record/statement cap with larger total volume; SELECT-only active snapshot behavior; pinned exports across concurrent schema/data commit; generated 2048-row/2 MiB CSV input and streaming CSV/SQL counting writers with SELECT output quotas set to one row/one byte. Every database snapshot remains free of resident catalog rows.

Real-tree focused tests (current Rust and Rust 1.89), all-target Clippy with warnings denied, formatting and whitespace checks pass. Lint passed after coordinator parent named/prepared APIs stabilized. Root-owned CLI wiring and combined memory/release gates remain coordinator work. Implementation source is stable; no further owned mutations planned.
