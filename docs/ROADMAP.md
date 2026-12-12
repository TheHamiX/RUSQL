# Primary disk architecture — 2026-12-12

The primary Database API and CLI now execute from authoritative disk pages.
Whole-database RAM dependence has been removed from those paths; resident engines
have explicit MemoryDatabase names for reference testing. [DISK.md](DISK.md)
describes the implementation, bounds and remaining operational work (notably
online page reclamation and broader platform support). Final hard-memory and
combined validation are in progress in the delivery ledger.

---

# RUSQL roadmap

The 0.3 embedded contract is implemented locally and tracked by
[READINESS.md](READINESS.md) and [IMPLEMENTATION.md](IMPLEMENTATION.md).
Safe Rust, zero external dependencies and Rust 1.89 remain project constraints.

| Milestone | Delivered behavior |
| --- | --- |
| Stabilization | Mixed-case persisted index identity, hash/general equivalence and existing regression preservation |
| Compound queries | UNION/UNION ALL, global tails and parameter/output validation |
| Interchange | Atomic CSV and portable SQL dump/restore in Rust and CLI |
| Integrity | Composite/named keys, CHECK, foreign-key actions, schema evolution and replay |
| Query composition | Correlated scalar/EXISTS/IN, derived tables, nonrecursive CTEs, INSERT SELECT and WITH writes |
| Recovery | Versioned checksum envelope, page I/O, redo journal and crash/restart tests |
| Coordination | Shared read-only readers, exclusive writers and busy timeouts |
| Controls | Output/key/work ceilings, cancellation and simple SELECT streaming cursors |
| Integration | Debug/release/MSRV/Clippy/doc checks, examples and documented compatibility boundaries |

Further releases may select disk-resident indexes/incremental commits, broader
streaming operators, index joins/cost planning, recursive CTEs, windows,
INTERSECT/EXCEPT, savepoints or stronger platform/hardware durability certification.
The additive v2 profile below supplies immutable committed snapshot readers and
bounded replication through its companion crate. Multiple concurrent writers,
network server protocols, arbitrary replicated SQL conflict resolution and
SQLite compatibility still need separate designs and conformance targets.
No future feature is implied by the current release's completion.

Each future milestone should preserve old data or define a tested migration,
cover success/error/NULL/empty/rollback cases, validate optimized paths against
references, and update the supported contract only after fresh verification.

## Exploratory next-generation architecture

The [Persian architecture proposal](NEXTGEN_ARCHITECTURE.fa.md) and its
[staged implementation roadmap](NEXTGEN_ROADMAP.fa.md) are historical design
inputs. The [integrated v2 profile](V2.md) adds RUSQLW2 storage, snapshot readers,
SQL page projections and optional companion crates alongside the 0.3 API.
[The integration ledger](orchestration/STATE.md) and [fresh validation](VALIDATION.md)
identify implemented paths and evidence. The original proposals do not imply
beyond-RAM SQL planning, automatic BwTree/direct-I/O query selection or arbitrary
offline SQL replication; those need their own acceptance work.
