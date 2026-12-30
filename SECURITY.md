# Security Policy

## Supported Versions

Security fixes are released on the latest minor version line of `typst-layout-lint`.

## Reporting a Vulnerability

Please **do not** open public GitHub issues for security vulnerabilities.

Instead, report vulnerabilities privately to **security@convexio.de** with:

- Affected `typst-layout-lint` version
- Steps to reproduce or a minimal Typst input
- Expected vs. actual behavior

We acknowledge reports within 48 hours and aim to release coordinated fixes promptly.

## Security Design Principles

- **Memory-safe Rust:** Built with `unsafe_code = "forbid"` in crate sources.
- **Offline-friendly compilation:** Supports `--ignore-system-fonts` and vendored `--package-cache-path` without network access.
- **Supply-chain checks:** Enforced via `cargo-deny` and locked dependency builds (`Cargo.lock`).
