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

The first run failed at `src/v2/spill.rs:74` with `unused_mut` on Windows:
the builder is mutable only for Unix `mode(0o700)`. The fix preserved Unix
permissions and passed a successor Clippy job, but exposed the next issue.

Run [48940269709](https://github.com/TheHamiX/RUSQL/actions/runs/48940269709)
for `95110f0642b56ceed1357bb7fd85aff30201e393` also failed. MSRV and all four
optional jobs succeeded. Linux/macOS cancelled after Windows fail-fast. Windows
Clippy passed; Windows `cargo test --all-targets` then failed in
`tests/disk_query.rs::with_insert_select_keeps_disk_lexical_definitions`:
the test opens a persistent disk DB, but the implementation intentionally
reports `NotCommitted` on Windows because it lacks directory-sync support.
The `disk_query` test binary had already passed 7 of 8 cases. Gate just the
persistent-database case on Unix to retain its synthetic in-memory spill and
query coverage on Windows, then rerun the root workflow. No production source
or Git changes were made by this observer. The coordinator owns the guard and
successor verification.

## Follow-up on commit 95110f0

The Windows Clippy fix passed. The next all-target Windows run then reached a
Unix-only persistent-database integration in `tests/disk_query.rs` and failed
with the intentional `NotCommitted` unsupported-platform error. That single test
now has `#[cfg(unix)]`; the synthetic `DiskRead` spill/operator cases in the same
target continue to run everywhere. Local disk-query (8), denied-warning Linux
and Windows-target Clippy and Rust 1.89 checks pass after the adjustment. The
next full GitHub run is pending.
