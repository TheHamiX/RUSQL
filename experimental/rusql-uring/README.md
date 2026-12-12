# rusql-uring (experimental)

Optional Linux io_uring I/O adapter for RUSQL v2. The core continues to use safe
Rust and has no runtime dependency on this crate. This companion pins io-uring
0.7.10 and isolates unsafe submission behind owned buffers.

```sh
cargo run --manifest-path experimental/rusql-uring/Cargo.toml --example wal -- /tmp/example.rusql
# Require native operation; kernel/seccomp denial is an error:
cargo run --manifest-path experimental/rusql-uring/Cargo.toml --example wal -- /tmp/native.rusql require
cargo test --manifest-path experimental/rusql-uring/Cargo.toml
# Explicit native acceptance test, which fails if native I/O is unavailable:
cargo test --manifest-path experimental/rusql-uring/Cargo.toml --test backend required_native -- --ignored --nocapture
# Explicit fixed-page O_DIRECT acceptance test:
cargo test --manifest-path experimental/rusql-uring/Cargo.toml --test backend required_direct_pages -- --ignored --nocapture
```

Install the adapter before transaction writes:

```rust
let mut db = rusql::Database::open("database.rusql")?;
db.set_storage_backend(rusql_uring::wal_factory(
    rusql_uring::Config::default(),
    rusql_uring::Policy::PreferUring,
))?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`RequireUring` rejects missing ring/opcode capability. `PreferUring` selects the
portable backend when initial capability probing fails; `Portable` explicitly
uses the core file adapter. `Backend::new` returns a `Selection` explaining the
choice. The example logs selection for each factory call, including checkpoint
images and reopened WAL files. Runtime I/O errors never retry a transaction on a
fallback backend. Checkpoint rotation constructs fresh adapters using the same
factory; a later factory failure follows the core's uncertainty/recovery rules.

Requests are serialized: each write or read owns its stable allocation until a
matching completion, and sync barriers cannot overtake writes. Large transfers
are split by the core's exact-I/O loops; short reads/writes are handled explicitly.
Configuration bounds ring entries and rounded owned buffer capacity. Completion
IDs include a monotonically increasing operation generation. If submission or
waiting ends without a known matching completion, the backend fences itself,
tears down its ring, and permanently retains that one bounded buffer allocation
rather than allowing the kernel to access freed memory. There is no public async
request or cancellation API; this adapter does not add SQL-level concurrency.

Direct I/O is explicitly unsupported because WAL and checkpoint transfers have
variable, unaligned lengths. `Alignment` and `AlignedBuffer` are building blocks,
not a claim that a direct WAL profile is implemented. The standalone
`DirectPageFile` API is a separate Linux-only primitive for exactly 4096-byte
pages: it opens with `O_DIRECT`, requires `Policy::RequireUring`, holds the same
sidecar ownership lock, rejects sparse or unaligned operations, and serializes
each page transfer through the native ring. It is not connected to `DurableLog`,
checkpoint replacement, `PagedMap`, or SQL; callers must provide their own page
format, WAL ordering and recovery protocol. It assumes the filesystem accepts
4096-byte buffer, offset and length alignment; stricter alignment or denied
`O_DIRECT` fails with no buffered fallback. Hard-linked page files are rejected
because an alias would bypass sidecar ownership. The default buffer bound is 1 MiB
with 4096-byte allocation alignment.

P8 remains experimental. Normal tests exercise deterministic portable/fallback
paths and adapter factory rotation; these do not establish native acceptance.
The explicitly ignored native tests require a permissive Linux host and cannot
silently fall back. Native cancellation/error fault injection, kernel/device
coverage and comparative p95/p99 latency and throughput evidence are still
required before any production or performance claim.

The primary database uses authoritative COW pages and a fixed-size root WAL.
The factory controls that WAL and its checkpoint replacement I/O; page-file I/O
uses the core pager's portable backend. This does not imply all SQL disk I/O is
submitted through io_uring. Native WAL and direct-page tests are separate.
