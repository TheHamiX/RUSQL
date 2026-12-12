# rusql-replication (experimental)

A bounded row register protocol and a durable adapter for the disk-backed `rusql::Database`. This crate is
separate from the dependency-free core. It does not provide networking, peer
identity authentication, consensus, automatic membership discovery, or arbitrary
SQL replication.

Run the complete two-database SQL example:

```sh
cargo run --manifest-path experimental/rusql-replication/Cargo.toml --example two_replicas
cargo test --manifest-path experimental/rusql-replication/Cargo.toml
```

`Replica::local` returns an in-memory envelope. `DurableReplica::local` and
`SqlReplica::local` return an envelope only after the core WAL has durably stored
rows, outbox, sequence, HLC, membership, rejection frontier and protocol state.
`receive` returns its ACK after this same atomic commit. An uncertain storage
outcome fences the adapter until reopen/recovery; do not synthesize an ACK from
an error. A protocol integrity/skew error can itself durably record quarantine.

`SqlReplica` owns a dedicated table with the schema
`(identity TEXT PRIMARY KEY, payload BLOB NOT NULL)`. `identity` is the immutable
global row identity; `Schema::decode_payload` decodes the canonical BLOB. Updates
preserve the SQL engine's row identity. Snapshot readers see complete SQL and
protocol metadata commits. Ordinary writes/DDL to this table, or changing its
reserved metadata keys through another connection, are outside this profile.
The adapter verifies persisted projection rows through a disk query cursor when
reopening, comparing one SQL row and one expected payload at a time. SQL rows
remain in pages; the protocol state is explicitly bounded resident metadata.
`MemoryDatabase` cannot be passed to the durable adapter.

All participants must use the same nonzero database identity, epoch, schema and
explicit membership. Allocate globally unique, nonzero incarnation IDs outside
this library. Restarting one process may reopen its existing identity; making an
independent clone or restoring a backup as another writer requires coordinated
`reconfigure` / `install_resnapshot` with a higher epoch and entirely new member
incarnations. The caller authenticates envelopes, ACK senders and complete epoch
handoffs. Wire checksums and schema hashes are not authentication.

The conflict order is `(HLC, origin, sequence)` per complete row. A received
envelope is atomic locally, but different rows can win independently under
concurrent envelopes. A later `Put` on an existing tombstone can intentionally
make the row live again. Same-dot changes are integrity errors and quarantine
the origin. Delivery may reorder and duplicate envelopes; ACK frontiers only
advance over contiguous accepted dots.

`Envelope::encode/decode` provide a versioned checksummed transport. Enforce the
configured transport byte limit before receiving/allocating a frame. Static
limits cover members, row versions (including tombstones), history, pending gap
entries, envelope rows and bytes, payload bytes, and the complete protocol state.
Limit exhaustion rejects the change without publishing partial rows. The core
metadata and WAL limits must also accommodate the entire encoded protocol state
and the schema/metadata checkpoint record. SQL row changes are published in the
same disk root as the metadata. The adapter persists one bounded full protocol state, so its cost
scales with retained replication history; it is not an unbounded durable queue.

`collect_stable` requires durable authenticated ACK evidence from every member
covering every origin's advertised own contiguous cut. It persists a clock floor
and rejection frontiers before forgetting covered receipts and tombstones. TTL
alone never permits collection. An offline member can therefore stall GC and
cause backpressure. Rejoin through a coordinated full snapshot when necessary.

Supported cells are NULL, integer, text, bytes and boolean with a fixed schema.
Arbitrary primary keys, secondary unique constraints, foreign keys, cross-row
checks, offline DDL, and automatic conflict resolution for those constraints are
rejected. The P9 deployment gate remains open: this is a tested SQL profile and
protocol model, without a production authenticated transport, distributed fault
campaign or membership coordinator.
