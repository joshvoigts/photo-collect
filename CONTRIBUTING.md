# Contributing to photo-collect

Thanks for helping improve photo-collect. Please keep changes focused and include tests for behavior changes.

## Setup

Install a stable Rust toolchain with `rustfmt` and `clippy`. SQLite is bundled by the Rust dependency, so no separate database server is needed.

## Checks

Run these commands from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --no-default-features
cargo check --all-features
```

The first three commands are the default development check. The feature checks ensure that optional decoder configurations still compile. Tests that change the working directory or environment variables must restore them before finishing.

## Changes

Follow the existing module boundaries and error-handling style. Update the README or current documents in `docs/` when behavior changes. Files in `docs/archive/` are historical and are not specifications.

Please include a clear description of the problem, the change, and how it was tested. Do not include private photos, source paths, credentials, or other personal data in issues or pull requests.
