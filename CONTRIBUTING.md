# Contributing

Please open a focused pull request against `main` with a clear description and validation results. Keep discussions, documentation, commit messages and code in English.

Install the stable Rust toolchain with `rustfmt` and `clippy`, then run:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

CI also checks the minimum supported Rust version and dependency policy. Its secret scan covers every commit reachable from a pull request head since its merge base, or from the previous to the new main-branch commit on push; a new branch's full reachable history is scanned. Do not include credentials or private information in contributions.
