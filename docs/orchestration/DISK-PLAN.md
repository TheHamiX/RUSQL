# Disk-authoritative SQL implementation plan

**Goal:** execute persistent SQL independently of database size in RAM.
**Architecture:** disk roots and streaming recovery; shared SQL semantics;
external relations and disk mutation state. **Tech:** safe Rust, zero core
external dependencies, Rust 1.89. **Spec:** DISK-DESIGN.md.

- [x] Storage: write failing atomic private-root/lazy reopen/recovery tests;
  implement paged root transactions, descriptors, stream WAL replay and disk KV.
- [x] Spills: write bounded-run/sort/cleanup tests; implement row relation with
  fallible iterators and external stable sort/dedup using bounded fan-in.
- [x] Reads: connect schema-only binding and fallible row storage; implement
  disk joins/filter/projection/group/order/distinct/CTE/subqueries/compounds;
  compare values and failures with the reference engine, no materializing fallback.
- [x] Mutations: use original/private roots, stable IDs, streamed inserts and
  DDL rewrites; disk constraints/cascade work and exact final-state validation.
- [x] Routing/migration: preferred persistent v2 API/CLI and streaming cursor;
  primary Database/v2::Database and rusql/rusql-v2 names select disk execution;
  explicitly import development-format inputs with exact values. Implementation
  is complete; expanded large migration acceptance is counted in the next gate.
- [ ] Acceptance: hard-memory subprocess dataset >=4x memory, read/write/index/
  constraint/recovery/checkpoint; crash/failure and snapshot consistency.
- [ ] Independent review and full final checks; update current documentation.

Every task records RED/GREEN, exact signatures, files and next action in its
worker report before context handoff. Workers make no Git publication changes;
the user authorized the coordinator to commit/publish on 2026-12-12.

## Current closure status — 2026-12-12

Core storage, external SQL operators, constrained mutation, prepared/named row
and batch cursors, streamed migration/export and CSV/SQL APIs are implemented.
Resident engines have explicit MemoryDatabase names. Independent root/facade/
cascade review regressions passed. Optional acceleration/replication/io_uring
adapters now use disk primary routes. Wide 512MiB read and five operator outputs
pass under 128MiB; all-row writes/index/delete also pass. Constraints/recovery
and large streamed migration remain running. Unchanged-source final root gates
pass: 561 tests each debug/release, 3 docs, fmt/Clippy/MSRV and Windows compilation.
