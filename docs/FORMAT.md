# RUSQL file format specification

This document is the normative description of format generation 5, exposed by
`PRAGMA format_version` as `5`. The machine-readable wire layouts live in
[STORAGE-CONTRACT.md](STORAGE-CONTRACT.md); this file is the versioning and
compatibility index.

## Generation 5 (current)

| Component | Magic | Format |
| --- | --- | --- |
| Journal | `RUSQLW2\0` | 64-byte header, checksummed frames, `TXN2` frame headers, `CMIT` trailers |
| Journal payload | `DPR1` / `DPR2` | 44-byte root record or root prefix plus sorted row-level deltas (max 64 KiB) |
| Checkpoint | `RUSQLC2\0` | header, root descriptor, `DONE`, CRC-32C |
| Page file | `RUSQLPG2` | 4096-byte pages with 48-byte headers and CRC-32C |
| Root manifest | `RUSQLP2\0` | 52-byte redundant root cache |
| Packed leaf/branch nodes | kinds 4/5 | inline values up to 384 bytes, overflow chains for larger values |
| Logical row records | `MVC1` | commit-sequence version chain per row or index key |
| Metadata markers | keys `[3]`..`[6]` | layout `4`, index digest flags, `m1` versioning marker, history flag |

Sidecars: `NAME.lock` (writer owner), `NAME.pages.lock` (shared reader
presence), `NAME.gate.lock` (commit gate), `NAME.checkpoint`,
`NAME.pages.root`. `NAME.migration-incomplete` is transient during migration.
`NAME.journal` and `NAME.wal` are legacy inputs.

## Compatibility matrix

| Generation / marker | Reader support | Upgrade |
| --- | --- | --- |
| Unmarked row/page layout (legacy 0.4) | readable | converted on first versioned write |
| Layout marker `2` / `3` | readable; index layout rebuilt on first write | upgraded to `4` |
| Layout marker `4` | current | none |
| Row values `MVC1` (`m1` marker) | current | written on first write; earlier binaries cannot read it |
| Journal `DPR1` | current | accepted on every open |
| Journal `DPR2` | current | emitted when a commit delta fits 64 KiB |
| Checkpoint/root manifest | current | rewritten by checkpoint/close/open |

Earlier binaries cannot read `MVC1` records, packed pages, or `DPR2` frames.
Back up with `--export` before upgrading a database that older tools must read.

## Golden files

Committed golden fixtures under `tests/golden/format-v5/` are tiny canonical
serializations (hex-encoded) for each format generation. `tests/format_version.rs`
opens every fixture, reports its declared generation and checks that the
current `PRAGMA format_version` matches the newest fixture.
