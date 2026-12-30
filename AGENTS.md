# AGENTS.md

`typst-layout-lint` is an open-source (Apache-2.0) post-layout geometric linter for Typst documents, maintained in Forgejo and mirrored to `github.com/convexio/typst-layout-lint`.

## Rules

- Keep the repository **100% public-hygiene clean** — zero internal hostnames, private IPs, customer names, or proprietary references anywhere in tracked files (enforced by `scripts/check-public-hygiene.sh`).
- Every `.rs` source file must start with `// SPDX-License-Identifier: Apache-2.0` and every `.sh` script with `# SPDX-License-Identifier: Apache-2.0`.
- Keep `unsafe_code = "forbid"`, `Cargo.lock` committed, and `deny.toml` passing (`cargo deny check`).
- Run `mise run check` before opening a PR.
- Work on a feature branch, open a PR to `main`, and comment `/merge` to land via the merge queue. Never push directly to `main`.
