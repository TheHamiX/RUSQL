# Threat model (1.0)

Scope: the `rusql` library, CLI, agent/MCP sessions and server binary.

## Trust boundaries

- Database files and sidecars are trusted local input; untrusted files are
  parsed defensively (bounded lengths, checksums, symlink/hardlink rejection,
  no panics on corrupt input).
- SQL text and bound values are untrusted data. Results must be treated as
  untrusted data by hosts.
- Agent sessions receive SQL, values and preview ids, never file paths or
  permission grants; the host chooses the `Policy`.
- Network transport (rusql-server) is plain TCP by default; token auth is
  optional. Run behind a TLS tunnel or trusted network.
- Importers accept untrusted SQLite files, SQL dumps, CSV and portable
  snapshots behind explicit size/row/work limits.

## Mitigations covered by tests/fuzzing

- Deterministic fuzz targets for lexer/parser, SQL evaluation, WAL/page
  decoders, DPR2 deltas, SQLite import, malformed files and paths.
- Checksummed frames/pages, torn-tail handling, open-time verification and
  read-only storage inspection.
- Agent preview/approval, row/SQL budgets, cancellation, insert-only and table
  grants, stale snapshot detection.
- Zero third-party dependencies in the core crate (`cargo tree`), no unsafe code.

## Non-goals

Encryption at rest, authentication for the embedded API, hostile same-user
processes rewriting live files, and side-channel resistance.
