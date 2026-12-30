// SPDX-License-Identifier: Apache-2.0
//! Post-layout geometric linter for Typst documents.
//!
//! Compiles a Typst entry point into a [`typst_layout::PagedDocument`] using
//! stock upstream `typst` crates and walks the resulting `Frame` tree to detect:
//!
//! - Table/grid cell horizontal overflow (including into empty neighbor cells)
//! - Text crossing vertical table/box border strokes
//! - 2D bounding-box overlaps between distinct text runs
//! - Page content-area / margin overflows
//! - Collapsed / starved narrow table columns
//! - Bloated `auto` columns starving sibling `fr` prose columns
//! - Geometrically imbalanced table columns (wide shallow column next to narrow wrapping prose)
//! - Cramped vertical spacing across grid/table rows, list/enum items, or wrapped lines
//! - Spacing hierarchy inversions (inter-row or inter-item gaps tighter than intra-cell/intra-item line leading)
//!
//! Every finding carries exact source [`typst::syntax::Span`]s so diagnostics
//! render with file, line, column, and code context via `typst-kit`.

pub mod analyze;
pub mod world;
