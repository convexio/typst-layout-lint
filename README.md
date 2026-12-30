# typst-layout-lint

Post-layout static/geometric linter for [Typst](https://typst.app/) documents.

`typst-layout-lint` compiles Typst entry points into a `PagedDocument` using the upstream `typst` crates and inspects the resulting `Frame` tree to catch layout defects that Typst compiles cleanly without warning. Every finding preserves exact `Span` locations so diagnostics render with file, line, column, and source snippets (or machine-readable JSON).

## Checks

| Check ID | What it catches |
| --- | --- |
| `cell-overflow` | Text overflowing its table/grid cell bounds (including into empty neighboring cells). |
| `border-crossing` | Text crossing vertical table or box border strokes. |
| `text-overlap` | 2D bounding-box collisions between distinct text runs. |
| `margin-overflow` | Content (text or images) extending past the page content area / margins. |
| `collapsed-column` | Narrow table columns wrapping into excessive vertical lines. |
| `auto-column-bloat` | Wide `auto` table columns starving sibling `fr` prose columns. |
| `column-imbalance` | Wide shallow columns sitting next to narrow deeply wrapping prose columns. |
| `orphan-heading` | Headings stranded near the bottom of a page without following body text. |
| `blank-page` | Unexpected empty pages in the rendered document. |
| `cramped-vertical-spacing` | Vertically stacked grid/table rows, list/enum items, or wrapped lines with cramped baseline-to-baseline spacing. |
| `spacing-hierarchy-inversion` | Grid/table row spacing or list/enum item spacing tighter than intra-cell / intra-item line spacing. |

## Installation

### Homebrew (macOS & Linux)

```sh
brew install convexio/tap/typst-layout-lint
```

### Cargo

```sh
cargo install --locked --git https://github.com/convexio/typst-layout-lint
```

Once published to crates.io:

```sh
cargo install --locked typst-layout-lint
```

### Prebuilt Binaries

Download signed macOS (`arm64`, `amd64`) or static Linux musl (`amd64`, `arm64`) archives and `SHA256SUMS` from [GitHub Releases](https://github.com/convexio/typst-layout-lint/releases).

## Usage

```sh
# Lint one or more Typst documents
typst-layout-lint --root . --font-path fonts doc.typ

# Pass sys.inputs and vendored package cache paths (mirrors `typst compile` flags)
typst-layout-lint \
  --root . \
  --font-path templates/fonts \
  --package-cache-path templates/typst-packages \
  --ignore-system-fonts \
  --input version=1.0.0 \
  manual.typ whitepaper.typ

# Emit machine-readable JSON diagnostics
typst-layout-lint --diagnostic-format json doc.typ

# Disable specific checks or run in non-failing audit mode
typst-layout-lint --disable blank-page --warn-only doc.typ
```

Run `typst-layout-lint --help` to see all geometric threshold flags (`--tolerance`, `--margin-tolerance`, `--overlap-x`, `--overlap-y`, `--max-collapsed-width`, `--min-collapsed-lines`, `--max-auto-col-share`, etc.).

## Library Usage

`typst-layout-lint` also exposes its frame analyzer and compilation world as a Rust library (`typst_layout_lint::analyze::analyze_document` and `typst_layout_lint::world::LintWorld`) for custom pipelines and test harnesses.

## Typst Version Compatibility

`typst-layout-lint` embeds the upstream `typst` compiler (`0.15.1` in the current release). Keep the `typst-layout-lint` release aligned with the `typst` CLI version used to compile your documents.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
