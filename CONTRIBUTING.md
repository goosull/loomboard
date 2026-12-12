# Contributing

Please open a focused pull request against `main` with a clear description and validation results. Keep discussions, documentation, commit messages and code in English.

Install the stable Rust toolchain with `rustfmt` and `clippy`, then run:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

CI also checks the minimum supported Rust version, dependency policy and repository history for secrets. Do not include credentials or private information in contributions.
