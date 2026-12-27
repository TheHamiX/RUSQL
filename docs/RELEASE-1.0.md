# Release 1.0.0

Release checklist and verification record for the stable 1.0 line.

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --release --all-targets
cargo test --doc
cargo +1.89.0 check --all-targets
```

## Artifacts

- Linux x86_64 binary archive and SHA256SUMS produced by `.github/workflows/release.yml`.
- Python SDK: `sdk/python`; Node SDK: `sdk/node`.
- Server: `cargo build --release --bin rusql-server`; migration tool: `rusql-migrate`.
- Format goldens: `tests/golden/format-v*.txt`.

## Upgrade notes

Keep a backup (`rusql DB --backup backup.snapshot`) before first write with
1.0.0 because `MVC1` records and `DPR2` delta frames are not readable by
earlier binaries. `rusql-migrate --dry-run` reports the detected source
generation first.

## Verification

Record the commit SHA, CI run URL and platform matrix results here when the
release tag is cut. The checks above correspond to the CI jobs in
`.github/workflows/ci.yml` and `.github/workflows/release.yml`.
