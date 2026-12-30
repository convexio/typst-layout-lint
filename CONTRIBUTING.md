# Contributing to typst-layout-lint

Contributions are welcome under the [Apache License, Version 2.0](LICENSE).

## Local Development

Run the full verification suite via `mise` or directly with Cargo:

```sh
mise run check
```

Or with Cargo directly:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo deny check
cargo nextest run --locked
bash scripts/check-public-hygiene.sh
```

## Pull Request Guidelines

1. Keep `typst-layout-lint` **100% standalone** and free of organization-specific or document-specific heuristics.
2. Add regression unit tests in `src/analyze.rs` for every new geometric check or edge-case fix.
3. Include `// SPDX-License-Identifier: Apache-2.0` headers on new Rust source files and `# SPDX-License-Identifier: Apache-2.0` on shell scripts.
4. Keep `cargo deny check` and `scripts/check-public-hygiene.sh` passing.
