# Replication (supported)

The `experimental/rusql-replication` crate is now a supported companion of the
1.0 line: it tests its wire protocol, durable replay, catch-up and bounded
SQL projection in the same CI matrix as the core crates (`optional (replication)`).

Scope:

- Primary/replica row-register protocol with bounded lag (`lib.rs`, `codec.rs`).
- Durable base snapshot plus append-only catch-up (`durable.rs`).
- SQL projection for read replicas; explicit non-goals are unrestricted schema
  merge and automatic conflict resolution.
- Failure modes: a replica that falls behind beyond its configured buffer must
  resynchronise from a new durable base; divergent local writes are rejected
  and reported rather than merged.
- Tests cover protocol round-trips, durable crash replay, SQL projection and
  two-replica example (`tests/protocol.rs`, `tests/durable.rs`,
  `tests/sql_projection.rs`, `examples/two_replicas.rs`).

The root crate remains dependency-free; replication is an optional companion
crate selected by hosts that need it.
