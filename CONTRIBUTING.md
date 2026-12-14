# Contributing

Issues and focused pull requests are welcome. Please describe the problem and expected behavior, and keep repository content in English. Avoid secrets, personal data and deployment-specific configuration in examples or logs.

Install Rust 1.89 or newer with `rustfmt` and `clippy`. From a clean clone:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

For a focused change, run the relevant tests while developing. CI also checks the minimum supported Rust version and dependency policy. Never remove or weaken existing tests to make a change pass. Use short imperative commit subjects and explain behavior and verification in the pull request. Follow the [code of conduct](CODE_OF_CONDUCT.md) and report security problems privately as described in [SECURITY.md](SECURITY.md).
