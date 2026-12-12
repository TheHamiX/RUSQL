# Release CI observation

Run: [48939981686](https://github.com/TheHamiX/RUSQL/actions/runs/48939981686)
Commit: `907d4cf47adb03bc17000d07a08d9e7ec39c65f9`.
Observed terminal result: **failure**, 2026-12-12.

| Job | Result |
| --- | --- |
| Rust 1.89 MSRV | success |
| Optional acceleration, BwTree, replication, io_uring | all four success |
| Windows | failed at denied-warning Clippy |
| Linux / macOS root matrix | cancelled by fail-fast while testing |
| Opt-in large disk-memory job | skipped (push event) |

The sole failed step reports `unused_mut` at `src/v2/spill.rs:74`:
`DirBuilder` is mutable only for the Unix `mode(0o700)` configuration. On
Windows that block is absent, so `-D warnings` rejects the binding. Preserve
Unix permissions while shadowing a mutable builder only inside `#[cfg(unix)]`,
then rerun Clippy for the Windows target and the GitHub matrix. This is a
platform compilation/lint defect; the cancelled jobs provide no completed
root-test evidence. No production source or Git changes were made by this
observer. The coordinator owns the fix and successor-run verification.
