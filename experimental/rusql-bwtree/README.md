# RUSQL immutable delta index experiment

Standalone crate: `cargo test --manifest-path experimental/rusql-bwtree/Cargo.toml`.
Core RUSQL does not depend on this crate. Rust 1.89; crossbeam-epoch 0.9.18 and
crossbeam-utils 0.8.21 are exactly pinned. Upstream epoch 0.9.18 declares MSRV 1.61:
https://github.com/crossbeam-rs/crossbeam/blob/crossbeam-epoch-0.9.18/crossbeam-epoch/Cargo.toml

## Algorithm and scope

The mapping directory holds stable monotonically allocated page IDs, page generations,
immutable base pages, bounded insert/delete delta chains, and parent lower separators.
An update copies one leaf and the directory, then CAS-publishes the directory. At the
chain length/inline byte threshold it consolidates the leaf. An overflowing leaf splits
at its median and installs the new child and parent separator in **one CAS**. Conflicting
writers retry against the newer generation. There is no partially installed structural
operation for another thread to help. Delete produces a delta tombstone; consolidation
removes the entry. Empty leaves remain mapped; structural merge/page reuse is absent.

This is a deliberate variation from the original Bw-Tree: publication is at directory
level, **not independent per-leaf mapping-slot CAS**. Directory copying is O(page count),
so unrelated writes contend. It is a real concurrent delta/split index, not a claim to
original Bw-Tree write scalability. The optional `DurableIndex` wrapper persists bounded
byte-key batches through the core WAL and replays checkpoint plus commits, but the generic
index still has no transaction visibility, CommitSeq/MVCC or SQL integration. Generic allocation/Clone/Ord work
and epoch reclamation are not claimed lock-free; the publication retry loop is lock-free
under allocator/epoch progress assumptions. A stalled writer does not block other writers.

## Snapshot and memory safety

`get` and `snapshot` acquire an owned immutable directory Arc under a short epoch pin.
Range materialization, key comparison/cloning, and user-visible work occur after unpinning.
A snapshot is an exact linearizable mapping cut, and remains valid across splits/deletes.
It is a memory snapshot, not a transaction snapshot. Page IDs are never reused; overflow
of generation or page ID returns an error. There is no ABA from a recycled mapping ID.

Only three local unsafe patterns exist: protected pointer dereference, deferring exactly
one successfully replaced allocation, and destroying the current head under exclusive
Drop. Each site documents ownership, initialization, and lifetime invariants. Failed CAS
owns and drops its unpublished allocation. Directory Arcs share immutable leaves and
retain them while any snapshot needs them. Long-lived snapshots deliberately retain their
cut; applications must bound retained snapshots themselves. No hidden version history is
kept. EBR delay is distinct from snapshot retention and from disk-page reuse.

`max_delta_bytes` bounds published **inline** generic delta vector capacity (including
unused slots), not heap allocations owned by
keys/values. `retired_directory_bytes` similarly estimates only queued directory bytes;
it excludes shared page allocations and snapshot retention. Chain length is a hard bound
for each published page. These counters must not be advertised as a total RAM bound.

## Durable owner ordering and bounds

`DurableIndex` serializes writes and checkpoints with one owner mutex. A checkpoint
captures its mapping snapshot while holding that mutex, so its WAL sequence cannot
cover a commit absent from the checkpoint. An operation waiting for the owner
rechecks fencing before changing storage. Final key/page count, generation/page ID
space, and inline retirement capacity are checked before appending a batch; a
predictable capacity rejection leaves both the WAL and the map untouched. Any
unexpected failure to publish after a durable append returns `OutcomeUnknown` and
fences the owner until recovery. The capacity preflight adds an O(row count) key-set
copy to this already copying experimental batch path.

Recovery still publishes each recovered batch through the generic EBR index.
A long replay or another thread pinning the shared epoch collector can exhaust
`max_retired_directory_bytes` during open even when the original writes had time
to reclaim directories. Recovery then returns backpressure rather than opening a
partial index; reopening with a larger retirement cap may be required. Bounding
recovery independently of collector progress remains an experimental limitation.

## Evidence

Tests compare 10,000 seeded insert/delete/range operations with BTreeMap, force repeated
splits and consolidation, preserve snapshots through deletion, and exercise four competing
writers plus concurrent range readers. This is stress evidence, not a memory model proof;
Loom/TLC/Miri/sanitizer and throughput/p95 acceptance remain separate gates before any
production adoption. Primary API safety reference:
https://docs.rs/crossbeam-epoch/0.9.18/crossbeam_epoch/
