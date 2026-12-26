# Deterministic fuzz, property and differential suites

These suites are ordinary, zero-dependency Rust integration tests. They do not
require cargo-fuzz, libFuzzer or network access, and they run inside the regular
`cargo test --all-targets` matrix. Every target uses a deterministic SplitMix64
generator with a fixed default seed and prints the target name, effective seed,
case index and the mutation or query recipe when an assertion fails.

## Running and reproducing failures

Run all targets with their default seeds:

```sh
cargo test --test fuzz_targets --test fuzz_storage --test differential_fuzz \
  --test fuzz_stress --test fuzz_security --test fuzz_paths
```

Run every target with another seed (decimal or `0x` hexadecimal):

```sh
RUSQL_FUZZ_SEED=20261222 cargo test --test fuzz_targets --test fuzz_storage \
  --test differential_fuzz --test fuzz_stress --test fuzz_security \
  --test fuzz_paths
```

Scale the number of generated cases (positive integer, maximum 100000):

```sh
RUSQL_FUZZ_SEED=20261222 RUSQL_FUZZ_CASES=1000 \
  cargo test --test differential_fuzz sql_evaluation_fuzz_target -- --nocapture
```

A failure message has this form:

```text
fuzz failure: target=lexer_parser seed=5907183069513281537 case=42: sql="...".
reproduce with RUSQL_FUZZ_SEED=5907183069513281537 and the same test target
```

Seeds may be copied in decimal or `0x` form. `RUSQL_FUZZ_CASES` is printed too
when set, so scaled runs remain reproducible. Failures never depend on time,
addresses, hash iteration order or thread scheduling; the concurrency target
asserts deterministic invariants while thread interleaving remains free.

## Targets and default seeds

The default target seeds are defined in `tests/fuzz_support/mod.rs`. They are
fixed constants; CI runs the defaults and the alternate seeds `20261222` and
`424242`.

| Target / test | File | Default seed | Default cases | Coverage |
| --- | --- | --- | --- | --- |
| `lexer_parser_fuzz_target` | `tests/fuzz_targets.rs` | `0x51a700015eed0001` | 180 | Seeded truncation, insertion, deletion, duplication and swaps of a SQL corpus, random character soup and structured SQL. Asserts deterministic tokenization/parsing, EOF and token/parse error agreement, and that structured SQL parses. |
| `sqlite_import_fuzz_target` | `tests/fuzz_targets.rs` | `0x1a0900025eed0002` | 12 | Seeded truncation, bit flips, zeroing, appended bytes and header patches over the SQLite fixtures (`empty`, `basic`, `overflow`, UTF-16). Imports into a fresh disk database, asserts the source is unchanged, and that an accepted import answers `SELECT 1`. |
| `wal_decoder_fuzz_target` | `tests/fuzz_storage.rs` | `0x0a1d00035eed0003` | 12 | Unix only. Builds a valid WAL, then mutates truncation, byte flips, torn tails and seeded zeroed torn-sector ranges. Accepted recovery must be a stable committed prefix that reopens identically; rejected recovery returns an error. |
| `page_decoder_fuzz_target` | `tests/fuzz_storage.rs` | `0x9a9e00045eed0004` | 48 ops + 14 mutations | Unix only. Seeded put/remove/snapshot operations compared with a B-tree model, reopen checks, then page-file and `.root` manifest truncation, flips, zeroing and appended bytes. Accepted scans must be sorted; corruption must return errors instead of panicking. |
| `sql_evaluation_fuzz_target` | `tests/differential_fuzz.rs` | `0xe7a100055eed0005` | 120 | Generated expressions, predicates, aggregates, grouping, DISTINCT, ORDER BY/LIMIT, joins, compounds and deterministic invalid queries compared across legacy memory, v2 memory and disk. Results and error messages must match exactly. |
| `sqlite_fixture_differential` | `tests/differential_fuzz.rs` | `0x591700065eed0006` | all fixtures | Imports each SQLite fixture, replays its SQL dump into the legacy resident reference and compares fixture-specific queries with the imported disk database. Assertions are deterministic; fixture order is shuffled by the seed. |
| `randomized_transaction_sequences_match_resident_reference` | `tests/differential_fuzz.rs` | `0x7a2500075eed0007` | 4 sequences (20-40 steps) | Seeded begin/commit/rollback/savepoint/release/rollback-to-savepoint and DML sequences compared with the v2 resident engine. State is compared after every step and after reopening the disk database. |
| `resource_exhaustion_fuzz_target` | `tests/fuzz_stress.rs` | `0x1e5000085eed0008` | 16 memory + 8 disk | Seeded SQL-byte, query row/byte/join-pair, output row/byte, work-step, WAL payload and metadata limits; cancellation and reset; database/reopen usability after limit errors. |
| `concurrency_stress_fuzz_target` | `tests/fuzz_stress.rs` | `0xc0c000095eed0009` | writer steps + 3 readers | One writer commits paired increments while three reader connections take snapshots and run reads. Every observed value stays in the committed range and the final value/reopen state is exact. |
| `concurrent_writers_stress_target` | `tests/fuzz_stress.rs` | `0xc0c000095eed000d` | 3 writers, seeded steps | Three multi-writer connections stage and commit updates to disjoint rows of two tables behind a barrier. Asserts typed-conflict-free disjoint rebases, exact final sums and row counts, active-writer counts within `1..=3`, `PRAGMA integrity_check`, and exact state after reopen. |
| `malformed_database_files_fuzz_target` | `tests/fuzz_security.rs` | `0xc0a4000a5eed000a` | 10 | Empty, foreign-format and seeded random files opened as disk databases. Successful opens must answer `SELECT 1`; failures return nonempty errors and never panic. |
| `disk_corruption_fuzz_target` | `tests/fuzz_security.rs` | `0xc0a4000a5eed000a` | 10 | Copies a valid checkpointed disk database, mutates one main/checkpoint/page/manifest file (truncate, flip, zero, append) and reopens. Queries either return errors or valid rows without panicking. |
| `crash_recovery_fuzz_target` (`fuzz_crash_child`) | `tests/fuzz_security.rs` | `0xc7a5000b5eed000b` | 4 barriers | Unix only. A child process exits with code 73 at a shuffled WAL barrier while committing a row. Reopen must recover either the complete old or complete new row, accept later writes and stay stable on reopen. |
| `path_security_fuzz_target` | `tests/fuzz_paths.rs` | `0x9a7a000c5eed000c` | 6 | Directory and missing-parent rejection, `..` normalization, spaces, Unicode and dotted file names with reopen verification. |
| `malformed_sqlite_security_fuzz_target` | `tests/fuzz_paths.rs` | `0x9a7a000c5eed000c` | 8 | Malformed SQLite headers and random bytes, directory source and existing destination rejection; sources and existing destinations remain unchanged. |
| `symlink_and_hardlink_security_fuzz_target` | `tests/fuzz_paths.rs` | n/a | fixed cases | Unix only. Symlinked database path, lock sidecar, page sidecar, SQLite source and import destination, plus a hardlinked main-file alias, are rejected without modifying targets. |

## CI wiring

`.github/workflows/ci.yml` has a dedicated `fuzz` job on Ubuntu that runs all
six test binaries with the default seeds and then with seeds `20261222` and
`424242`. The regular Linux, macOS and Windows `check` jobs also execute the
portable targets through `cargo test --all-targets`; Unix-only storage, crash
and symlink targets are compiled out on Windows. The repository does not add a
new dependency or publish mutation artifacts.

## Scope and explicit limits

These are bounded deterministic properties and mutation tests, not exhaustive
coverage or a proof of SQLite compatibility:

- The lexer/parser targets sample corpus mutations, random character soup and a
  small structured SQL generator; they do not enumerate every byte string or
  every grammar production.
- SQL differential queries use a fixed two-table fixture and generated
  expressions/predicates; they do not generate recursive or window queries,
  every function, or arbitrary schemas. Invalid queries compare error text
  exactly within the generated shapes.
- WAL/page corruption samples seeded cut points and bit flips instead of every
  byte of every format; accepted states are checked for prefix, order and
  reopen invariants, not for a particular recovery implementation path.
- SQLite import mutations use the checked-in fixtures; random bytes are not a
  substitute for a generated SQLite writer.
- Resource tests assert documented limit errors and usability after failure;
  they are not process-memory or wall-clock benchmarks.
- The concurrency stress target asserts committed-value invariants under free
  thread scheduling; it is not a timed lock or throughput test.
- Crash tests use deterministic process exit at WAL barriers and filesystem
  syncs on the hosted CI filesystems; they make no hardware power-loss claim.
- Symbolic-link and hard-link checks are Unix-only; Windows runs the portable
  path and malformed-file cases. Temporary directories are created per case
  and removed on drop; failures retain the diagnostic message but no files.
