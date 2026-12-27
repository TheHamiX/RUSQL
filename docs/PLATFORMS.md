# Platform support matrix

Evidence is taken from the repository's GitHub Actions matrix on the exact
branch tree; a platform without a passing run is marked untested.

| Capability | Linux x86_64 | macOS arm64 | Windows x64 |
| --- | --- | --- | --- |
| Debug/Release test suites | tested | tested | tested |
| Rust 1.89 MSRV | tested | n/a | n/a |
| Advisory locks and owner death | tested | tested | tested |
| Directory sync durability | tested (fsync dir) | tested (fsync dir) | tested (NTFS metadata journal, best effort) |
| Portable export/import round-trip | tested | tested | tested |
| SQLite read-only import | tested | tested | tested |
| 4 KiB page I/O and torn-write recovery | tested | tested | tested |
| Case-sensitive paths | tested | tested | tested (case-insensitive FS) |
| Experimental crates | tested (incl. uring) | compile checks | compile checks |

Known platform limits:

- POSIX advisory locks are released by the kernel on process death. On Windows
  locks use `LockFileEx` and are released on handle close or process death.
- Directory syncing is not available on every Windows filesystem; `db` commits
  rely on the file flush plus NTFS metadata journaling.
- Hard-link alias rejection applies on Unix only.
- `io_uring` acceleration is Linux-only and optional.

Cross-platform file-format round-trips are exercised by exporting on one
platform and importing on the same/another platform in CI fixtures.
