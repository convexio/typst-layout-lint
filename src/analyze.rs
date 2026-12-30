// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, HashMap, HashSet};

use ecow::EcoString;
use serde::Serialize;
use typst::diag::SourceDiagnostic;
use typst::foundations::{Smart, StyleChain};
use typst::introspection::{Location, Tag};
use typst::layout::{Frame, FrameItem, GridCell, GridElem, Point, Size, Sizing, Transform};
use typst::model::{HeadingElem, TableCell, TableElem};
use typst::pdf::{ArtifactElem, ArtifactKind};
use typst::syntax::Span;
use typst::text::TextItem;
use typst::utils::Numeric;
use typst::visualize::Geometry;
use typst_layout::{Page, PagedDocument};

/// Individual layout lint checks.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckKind {
    /// Text inside a table/grid cell extends past its allocated column boundary.
    CellOverflow,
    /// Text crosses a vertical border stroke (table line or stroked box).
    BorderCrossing,
    /// Two distinct text runs have intersecting 2D bounding boxes.
    TextOverlap,
    /// Body content extends past the page's content area / margins.
    MarginOverflow,
    /// A narrow table/grid cell wraps into many stacked lines (starved column).
    CollapsedColumn,
    /// An `auto`-sized table column expands too wide and starves `fr` prose column(s).
    AutoColumnBloat,
    /// A table column wraps deeply while a shallow sibling column receives much more width.
    ColumnImbalance,
    /// A heading sits at the bottom of a page with no body content following it on that page.
    OrphanHeading,
    /// A page has no visible body text or images (e.g. stray pagebreak).
    BlankPage,
}

/// Configuration knobs for [`analyze_document`].
#[derive(Debug, Clone)]
pub struct LintConfig {
    /// Overflow tolerance in points before reporting cell or vertical-border overflow.
    pub tolerance_pt: f64,
    /// Page-margin overflow tolerance in points (higher than cell tolerance to ignore
    /// Typst's optical punctuation/hyphen overhang and bottom-line glyph descenders).
    pub margin_tolerance_pt: f64,
    /// Minimum horizontal overlap in points to flag text-to-text overlap.
    pub overlap_x_pt: f64,
    /// Minimum vertical overlap in points to flag text-to-text overlap.
    pub overlap_y_pt: f64,
    /// Maximum width (pt) of a cell to be considered collapsed/starved.
    pub max_collapsed_width_pt: f64,
    /// Minimum number of visual lines in a narrow cell to flag as collapsed.
    pub min_collapsed_lines: usize,
    /// Maximum share of table width (0.0..1.0) allowed for a single `auto` column alongside
    /// wrapping `fr` prose column(s).
    pub max_auto_col_share: f64,
    /// Minimum visual line count in an `fr` column before flagging a wide sibling `auto` column.
    pub min_auto_bloat_prose_lines: usize,
    /// Maximum combined share of table width (0.0..1.0) allowed for all `auto` columns together
    /// when an `fr` prose column is squeezed below `min_starved_fr_width_pt`.
    pub max_total_auto_share: f64,
    /// Minimum width (pt) of an `fr` prose column before combined `auto` columns are flagged as starving it.
    pub min_starved_fr_width_pt: f64,
    /// Minimum visual line count in a prose column to evaluate `ColumnImbalance`.
    pub min_imbalance_prose_lines: usize,
    /// Maximum width ratio (`shallow_col_width / prose_col_width`) allowed when a shallow column
    /// (<= 2 lines) sits alongside a deeply wrapping prose column.
    pub max_imbalance_width_ratio: f64,
    /// Set of disabled checks.
    pub disabled: HashSet<CheckKind>,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            tolerance_pt: 0.75,
            margin_tolerance_pt: 3.0,
            overlap_x_pt: 0.5,
            overlap_y_pt: 1.5,
            max_collapsed_width_pt: 45.0,
            min_collapsed_lines: 6,
            max_auto_col_share: 0.35,
            min_auto_bloat_prose_lines: 3,
            max_total_auto_share: 0.60,
            min_starved_fr_width_pt: 150.0,
            min_imbalance_prose_lines: 8,
            max_imbalance_width_ratio: 1.5,
            disabled: HashSet::new(),
        }
    }
}

impl LintConfig {
    pub fn disable(&mut self, check: CheckKind) {
        self.disabled.insert(check);
    }

    pub fn is_enabled(&self, check: CheckKind) -> bool {
        !self.disabled.contains(&check)
    }
}

/// A single layout diagnostic produced by [`analyze_document`].
#[derive(Debug, Clone)]
pub struct Finding {
    pub check: CheckKind,
    pub page: usize,
    pub span: Span,
    pub secondary_span: Option<Span>,
    pub secondary_label: Option<String>,
    pub message: String,
    pub hint: Option<String>,
}

impl Finding {
    /// Convert into a Typst [`SourceDiagnostic`] for terminal rendering via `typst-kit`.
    pub fn to_source_diagnostic(&self, warn_only: bool) -> SourceDiagnostic {
        let msg = format!("[{:?}] (page {}) {}", self.check, self.page, self.message);
        let mut diag = if warn_only { SourceDiagnostic::warning(self.span, msg) } else { SourceDiagnostic::error(self.span, msg) };
        if let Some(hint) = &self.hint {
            diag = diag.with_hint(hint.clone());
        }
        if let (Some(sec_span), Some(sec_label)) = (self.secondary_span, &self.secondary_label)
            && !sec_span.is_detached()
        {
            diag = diag.with_spanned_hint(sec_label.clone(), sec_span);
        }
        diag
    }
}

#[derive(Debug, Copy, Clone)]
struct Rect2D {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect2D {
    fn width(&self) -> f64 {
        (self.x1 - self.x0).max(0.0)
    }

    fn intersect_dims(&self, other: &Rect2D) -> (f64, f64) {
        let ix = self.x1.min(other.x1) - self.x0.max(other.x0);
        let iy = self.y1.min(other.y1) - self.y0.max(other.y0);
        (ix, iy)
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
struct TableId(usize);

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
struct CellId(usize);

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
struct HeadingId(usize);

#[derive(Debug, Clone)]
struct TextBox {
    rect: Rect2D,
    baseline_y: f64,
    text: EcoString,
    span: Span,
    cell_id: Option<CellId>,
    heading_id: Option<HeadingId>,
    is_repeated_cell: bool,
    is_artifact: bool,
    clipped: bool,
    rotated: bool,
}

#[derive(Debug, Clone)]
struct ImageBox {
    rect: Rect2D,
    span: Span,
    is_artifact: bool,
    clipped: bool,
}

#[derive(Debug, Clone)]
struct HeadingRecord {
    span: Span,
    text_indices: Vec<usize>,
}

#[derive(Debug, Copy, Clone)]
struct VStroke {
    x: f64,
    y0: f64,
    y1: f64,
}

#[derive(Debug, Clone)]
struct TableRecord {
    id: TableId,
    is_grid: bool,
    location: Option<Location>,
    span: Span,
    columns: Vec<Sizing>,
    /// Bounding box of the table's enclosing group frame (if available).
    frame_rect: Option<Rect2D>,
    /// Cell start X coordinates observed per column index.
    col_starts: BTreeMap<usize, Vec<f64>>,
    /// Vertical stroke X coordinates seen inside this table.
    stroke_xs: Vec<f64>,
    cells: Vec<CellId>,
}

#[derive(Debug, Clone)]
struct CellRecord {
    table_id: TableId,
    location: Option<Location>,
    col: usize,
    row: usize,
    colspan: usize,
    origin_x: f64,
    span: Span,
    is_repeated: bool,
    text_indices: Vec<usize>,
}

#[derive(Debug, Clone)]
struct CellTemplate {
    table_loc: Option<Location>,
    col: usize,
    row: usize,
    colspan: usize,
    span: Span,
    is_repeated: bool,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
enum TableKey {
    Located(Location),
    Local(usize, TableId),
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
enum CellKey {
    Located(Location),
    Local(usize, CellId),
}

#[derive(Debug, Clone)]
struct AggCellStats {
    col: usize,
    lines: usize,
    max_text_width_pt: f64,
    span: Span,
    first_page: usize,
    snippet: String,
}

#[derive(Debug, Clone)]
struct DocTableStats {
    is_grid: bool,
    first_page: usize,
    span: Span,
    columns: Vec<Sizing>,
    table_width_pt: f64,
    col_widths: BTreeMap<usize, f64>,
    cells: HashMap<CellKey, AggCellStats>,
    cell_order: Vec<CellKey>,
}

/// Cross-page registry so multi-page split tables and cells retain their metadata
/// on continuation pages (where Typst attaches `FrameParent::location` instead of
/// re-emitting `Tag::Start`).
#[derive(Default)]
struct DocContext {
    table_is_grid: HashMap<Location, bool>,
    table_span: HashMap<Location, Span>,
    table_columns: HashMap<Location, Vec<Sizing>>,
    /// Currently open non-artifact `TableElem`/`GridElem` locations that started on an
    /// earlier page and have not yet emitted `Tag::End(loc)`.
    open_tables: Vec<Location>,
    cell_meta: HashMap<Location, CellTemplate>,
    tables: HashMap<TableKey, DocTableStats>,
    table_order: Vec<TableKey>,
}

/// Analyze every page in a compiled [`PagedDocument`] and return all findings.
pub fn analyze_document(doc: &PagedDocument, config: &LintConfig) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut doc_ctx = DocContext::default();
    for (idx, page) in doc.pages().iter().enumerate() {
        let page_no = idx + 1;
        analyze_page(page, page_no, config, &mut doc_ctx, &mut findings);
    }
    analyze_doc_tables(&doc_ctx, config, &mut findings);
    findings.sort_by_key(|f| f.page);
    findings
}

struct PageExtractor {
    page_size: Size,
    inner_rect: Option<Rect2D>,
    tables: Vec<TableRecord>,
    cells: Vec<CellRecord>,
    headings: Vec<HeadingRecord>,
    texts: Vec<TextBox>,
    images: Vec<ImageBox>,
    vstrokes: Vec<VStroke>,

    // Active traversal stacks
    table_stack: Vec<(Option<Location>, TableId)>,
    cell_stack: Vec<(Option<Location>, CellId)>,
    heading_stack: Vec<(Option<Location>, HeadingId)>,
    artifact_depth: usize,
    loc_to_table: HashMap<Location, TableId>,
    loc_to_cell: HashMap<Location, CellId>,
}

impl PageExtractor {
    fn new(page: &Page) -> Self {
        Self {
            page_size: page.frame.size(),
            inner_rect: None,
            tables: Vec::new(),
            cells: Vec::new(),
            headings: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
            vstrokes: Vec::new(),
            table_stack: Vec::new(),
            cell_stack: Vec::new(),
            heading_stack: Vec::new(),
            artifact_depth: 0,
            loc_to_table: HashMap::new(),
            loc_to_cell: HashMap::new(),
        }
    }

    fn current_table(&self) -> Option<TableId> {
        self.table_stack.last().map(|(_, id)| *id)
    }

    fn current_cell(&self) -> Option<CellId> {
        self.cell_stack.last().map(|(_, id)| *id)
    }

    fn current_heading(&self) -> Option<HeadingId> {
        self.heading_stack.last().map(|(_, id)| *id)
    }

    fn alloc_table(&mut self, is_grid: bool, frame_rect: Option<Rect2D>, location: Option<Location>, span: Span, columns: Vec<Sizing>) -> TableId {
        let id = TableId(self.tables.len());
        self.tables.push(TableRecord {
            id,
            is_grid,
            location,
            span,
            columns,
            frame_rect,
            col_starts: BTreeMap::new(),
            stroke_xs: Vec::new(),
            cells: Vec::new(),
        });
        id
    }

    fn handle_tag(&mut self, tag: &Tag, item_ts: Transform, enclosing_frame: Rect2D) {
        let default_styles = StyleChain::default();
        match tag {
            Tag::Start(elem, _) => {
                if elem.to_packed::<ArtifactElem>().is_some() {
                    return;
                }

                if let Some(table) = elem.to_packed::<TableElem>() {
                    let columns = table.columns.get_ref(default_styles).0.to_vec();
                    let tid = self.alloc_table(false, None, elem.location(), elem.span(), columns);
                    if let Some(loc) = elem.location() {
                        self.loc_to_table.insert(loc, tid);
                    }
                    self.table_stack.push((elem.location(), tid));
                    return;
                }

                if let Some(grid) = elem.to_packed::<GridElem>() {
                    let columns = grid.columns.get_ref(default_styles).0.to_vec();
                    let tid = self.alloc_table(true, None, elem.location(), elem.span(), columns);
                    if let Some(loc) = elem.location() {
                        self.loc_to_table.insert(loc, tid);
                    }
                    self.table_stack.push((elem.location(), tid));
                    return;
                }

                if let Some(cell) = elem.to_packed::<TableCell>() {
                    let tid = match self.current_table() {
                        Some(tid) => tid,
                        None => {
                            let tid = self.alloc_table(false, Some(enclosing_frame), None, Span::detached(), Vec::new());
                            self.table_stack.push((None, tid));
                            tid
                        }
                    };
                    let col = match cell.x.get(default_styles) {
                        Smart::Custom(x) => x,
                        Smart::Auto => 0,
                    };
                    let row = match cell.y.get(default_styles) {
                        Smart::Custom(y) => y,
                        Smart::Auto => 0,
                    };
                    let colspan = cell.colspan.get(default_styles).get();
                    let is_repeated = cell.is_repeated.get(default_styles);
                    let origin = Point::zero().transform(item_ts);
                    let cid = self.push_cell(tid, col, row, colspan, origin, elem.span(), is_repeated, elem.location());
                    self.cell_stack.push((elem.location(), cid));
                    return;
                }

                if let Some(cell) = elem.to_packed::<GridCell>() {
                    // Only track GridCells belonging to an explicit GridElem.
                    if let Some(tid) = self.current_table()
                        && self.tables[tid.0].is_grid
                    {
                        let col = match cell.x.get(default_styles) {
                            Smart::Custom(x) => x,
                            Smart::Auto => 0,
                        };
                        let row = match cell.y.get(default_styles) {
                            Smart::Custom(y) => y,
                            Smart::Auto => 0,
                        };
                        let colspan = cell.colspan.get(default_styles).get();
                        let is_repeated = cell.is_repeated.get(default_styles);
                        let origin = Point::zero().transform(item_ts);
                        let cid = self.push_cell(tid, col, row, colspan, origin, elem.span(), is_repeated, elem.location());
                        self.cell_stack.push((elem.location(), cid));
                    }
                    return;
                }

                if elem.to_packed::<HeadingElem>().is_some() {
                    let hid = HeadingId(self.headings.len());
                    self.headings.push(HeadingRecord { span: elem.span(), text_indices: Vec::new() });
                    self.heading_stack.push((elem.location(), hid));
                }
            }
            Tag::End(loc, _, _) => {
                if let Some(pos) = self.heading_stack.iter().rposition(|(l, _)| l.as_ref() == Some(loc)) {
                    self.heading_stack.remove(pos);
                }
                if let Some(pos) = self.cell_stack.iter().rposition(|(l, _)| l.as_ref() == Some(loc)) {
                    self.cell_stack.remove(pos);
                }
                if let Some(pos) = self.table_stack.iter().rposition(|(l, _)| l.as_ref() == Some(loc)) {
                    self.table_stack.remove(pos);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_cell(
        &mut self,
        table_id: TableId,
        col: usize,
        row: usize,
        colspan: usize,
        origin: Point,
        span: Span,
        is_repeated: bool,
        loc: Option<Location>,
    ) -> CellId {
        let id = CellId(self.cells.len());
        self.cells.push(CellRecord { table_id, location: loc, col, row, colspan, origin_x: origin.x.to_pt(), span, is_repeated, text_indices: Vec::new() });
        let table = &mut self.tables[table_id.0];
        table.col_starts.entry(col).or_default().push(origin.x.to_pt());
        table.cells.push(id);
        if let Some(loc) = loc {
            self.loc_to_cell.insert(loc, id);
        }
        id
    }

    fn record_text(&mut self, text: &TextItem, ts: Transform, clipped: bool) {
        if text.text.trim().is_empty() || text.glyphs.is_empty() {
            return;
        }
        let rotated = ts.kx.get().abs() > 1e-3 || ts.ky.get().abs() > 1e-3;
        let bbox = text.bbox();
        if !bbox.min.x.is_finite() || !bbox.max.x.is_finite() || !bbox.min.y.is_finite() || !bbox.max.y.is_finite() {
            return;
        }

        // Transform the 4 corners of the tight ink bbox into page coordinates.
        let corners = [
            Point::new(bbox.min.x, bbox.min.y).transform(ts),
            Point::new(bbox.max.x, bbox.min.y).transform(ts),
            Point::new(bbox.min.x, bbox.max.y).transform(ts),
            Point::new(bbox.max.x, bbox.max.y).transform(ts),
        ];
        let x0 = corners.iter().map(|p| p.x.to_pt()).fold(f64::INFINITY, f64::min);
        let x1 = corners.iter().map(|p| p.x.to_pt()).fold(f64::NEG_INFINITY, f64::max);
        let y0 = corners.iter().map(|p| p.y.to_pt()).fold(f64::INFINITY, f64::min);
        let y1 = corners.iter().map(|p| p.y.to_pt()).fold(f64::NEG_INFINITY, f64::max);

        if (x1 - x0) <= 0.01 || (y1 - y0) <= 0.01 {
            return;
        }

        let baseline_y = Point::zero().transform(ts).y.to_pt();
        let glyph_span = text.glyphs.iter().map(|g| g.span.0).find(|s| !s.is_detached()).unwrap_or_else(Span::detached);
        let cell_id = self.current_cell();
        let span = if !glyph_span.is_detached() { glyph_span } else { cell_id.map(|cid| self.cells[cid.0].span).unwrap_or_else(Span::detached) };

        let idx = self.texts.len();
        let is_artifact = self.artifact_depth > 0;
        let is_repeated_cell = cell_id.is_some_and(|cid| self.cells[cid.0].is_repeated);
        let heading_id = self.current_heading();
        self.texts.push(TextBox {
            rect: Rect2D { x0, y0, x1, y1 },
            baseline_y,
            text: text.text.clone(),
            span,
            cell_id,
            heading_id,
            is_repeated_cell,
            is_artifact,
            clipped,
            rotated,
        });
        if let Some(cid) = cell_id {
            self.cells[cid.0].text_indices.push(idx);
        }
        if let Some(hid) = heading_id {
            self.headings[hid.0].text_indices.push(idx);
        }
    }

    fn record_image(&mut self, size: Size, span: Span, ts: Transform, clipped: bool) {
        let rect = frame_abs_rect(size, ts);
        if rect.width() <= 0.5 || (rect.y1 - rect.y0) <= 0.5 {
            return;
        }
        self.images.push(ImageBox { rect, span, is_artifact: self.artifact_depth > 0, clipped });
    }

    fn record_stroke(&mut self, geometry: &Geometry, ts: Transform) {
        // Ignore rotated strokes or header/footer artifact strokes for vertical border checks.
        if self.artifact_depth > 0 || ts.kx.get().abs() > 1e-3 || ts.ky.get().abs() > 1e-3 {
            return;
        }
        let tid = self.current_table();
        match geometry {
            Geometry::Line(end) => {
                let p0 = Point::zero().transform(ts);
                let p1 = (*end).transform(ts);
                let dx = (p1.x - p0.x).to_pt().abs();
                let dy = (p1.y - p0.y).to_pt().abs();
                if dx < 0.25 && dy > 4.0 {
                    let x = 0.5 * (p0.x.to_pt() + p1.x.to_pt());
                    let y0 = p0.y.to_pt().min(p1.y.to_pt());
                    let y1 = p0.y.to_pt().max(p1.y.to_pt());
                    self.vstrokes.push(VStroke { x, y0, y1 });
                    if let Some(tid) = tid {
                        self.tables[tid.0].stroke_xs.push(x);
                    }
                }
            }
            Geometry::Rect(size) => {
                let r = frame_abs_rect(*size, ts);
                if (r.y1 - r.y0) > 4.0 {
                    self.vstrokes.push(VStroke { x: r.x0, y0: r.y0, y1: r.y1 });
                    self.vstrokes.push(VStroke { x: r.x1, y0: r.y0, y1: r.y1 });
                    if let Some(tid) = tid {
                        self.tables[tid.0].stroke_xs.push(r.x0);
                        self.tables[tid.0].stroke_xs.push(r.x1);
                    }
                }
            }
            Geometry::Curve(_) => {}
        }
    }
}

/// Inspect whether a top-level page group frame starts with a page marginal `ArtifactElem`.
fn group_starts_with_artifact(frame: &Frame) -> bool {
    for (_, item) in frame.items().take(3) {
        if let FrameItem::Tag(Tag::Start(elem, _)) = item
            && let Some(artifact) = elem.to_packed::<ArtifactElem>()
        {
            let kind = artifact.kind.get(Default::default());
            if matches!(kind, ArtifactKind::Header | ArtifactKind::Footer | ArtifactKind::Watermark | ArtifactKind::PageNumber) {
                return true;
            }
        }
    }
    false
}

fn frame_abs_rect(size: Size, ts: Transform) -> Rect2D {
    let corners = [
        Point::zero().transform(ts),
        Point::new(size.x, typst::layout::Abs::zero()).transform(ts),
        Point::new(typst::layout::Abs::zero(), size.y).transform(ts),
        Point::new(size.x, size.y).transform(ts),
    ];
    Rect2D {
        x0: corners.iter().map(|p| p.x.to_pt()).fold(f64::INFINITY, f64::min),
        y0: corners.iter().map(|p| p.y.to_pt()).fold(f64::INFINITY, f64::min),
        x1: corners.iter().map(|p| p.x.to_pt()).fold(f64::NEG_INFINITY, f64::max),
        y1: corners.iter().map(|p| p.y.to_pt()).fold(f64::NEG_INFINITY, f64::max),
    }
}

/// Fix artifact tracking by using a location stack for `ArtifactElem`.
struct ArtifactTracker {
    stack: Vec<Location>,
}

impl ArtifactTracker {
    fn new() -> Self {
        Self { stack: Vec::new() }
    }

    fn on_start(&mut self, elem: &typst::foundations::Content) {
        if let Some(artifact) = elem.to_packed::<ArtifactElem>() {
            let kind = artifact.kind.get(Default::default());
            if matches!(kind, ArtifactKind::Header | ArtifactKind::Footer | ArtifactKind::Watermark | ArtifactKind::PageNumber | ArtifactKind::LineNumber)
                && let Some(loc) = elem.location()
            {
                self.stack.push(loc);
            }
        }
    }

    fn on_end(&mut self, loc: &Location) {
        if let Some(pos) = self.stack.iter().rposition(|l| l == loc) {
            self.stack.remove(pos);
        }
    }

    fn is_active(&self) -> bool {
        !self.stack.is_empty()
    }
}

fn analyze_page(page: &Page, page_no: usize, config: &LintConfig, doc_ctx: &mut DocContext, findings: &mut Vec<Finding>) {
    let mut extractor = PageExtractor::new(page);
    let mut artifacts = ArtifactTracker::new();
    extract_page_with_artifacts(page, &mut extractor, &mut artifacts, doc_ctx);

    // Track which text indices already produced a cell-overflow diagnostic so we
    // don't spam duplicate border-crossing diagnostics on the exact same text run.
    let mut cell_overflow_texts: HashSet<usize> = HashSet::new();
    // Track text pairs already reported as overlap inside a cell-overflow finding.
    let mut reported_overlap_pairs: HashSet<(usize, usize)> = HashSet::new();

    // Precompute column right boundaries per table.
    let table_col_bounds = compute_table_col_bounds(&extractor);
    record_page_tables(&extractor, &table_col_bounds, page_no, doc_ctx);

    // -------------------------------------------------------------------------
    // 1. Cell horizontal overflow (both left and right; works even for empty neighbors!)
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::CellOverflow) {
        for cell in &extractor.cells {
            if cell.is_repeated || cell.text_indices.is_empty() {
                continue;
            }
            let Some(col_map) = table_col_bounds.get(&cell.table_id) else {
                continue;
            };
            let Some(&cell_right) = col_map.get(&(cell.col, cell.colspan)) else {
                continue;
            };
            let cell_left = cell.origin_x;

            // Group overflowing text boxes by visual line inside this cell, then
            // report one consolidated diagnostic per cell (the worst line + count).
            let mut overflowing_lines: Vec<(f64, usize, f64, &'static str)> = Vec::new();
            for &ti in &cell.text_indices {
                let tb = &extractor.texts[ti];
                if tb.clipped || tb.rotated {
                    continue;
                }
                let right_excess = tb.rect.x1 - cell_right;
                let left_excess = cell_left - tb.rect.x0;
                let (excess, side) = if right_excess >= left_excess && right_excess > config.tolerance_pt {
                    (right_excess, "right")
                } else if left_excess > config.tolerance_pt {
                    (left_excess, "left")
                } else {
                    continue;
                };

                cell_overflow_texts.insert(ti);
                if let Some(existing) = overflowing_lines.iter_mut().find(|(by, _, _, _)| (*by - tb.baseline_y).abs() < 2.0) {
                    if excess > existing.2 {
                        existing.1 = ti;
                        existing.2 = excess;
                        existing.3 = side;
                    }
                } else {
                    overflowing_lines.push((tb.baseline_y, ti, excess, side));
                }
            }

            if overflowing_lines.is_empty() {
                continue;
            }

            // Mark all colliding pairs from any overflowing line in this cell so
            // TextOverlap doesn't emit redundant duplicates for the same cell.
            let mut best_overlap: Option<(usize, usize)> = None;
            for &(_, ti, _, _) in &overflowing_lines {
                let tb = &extractor.texts[ti];
                for (oj, other) in extractor.texts.iter().enumerate() {
                    if oj == ti || other.clipped || other.rotated || other.cell_id == tb.cell_id {
                        continue;
                    }
                    let (ix, iy) = tb.rect.intersect_dims(&other.rect);
                    if ix > config.overlap_x_pt && iy > config.overlap_y_pt {
                        let pair = if ti < oj { (ti, oj) } else { (oj, ti) };
                        reported_overlap_pairs.insert(pair);
                        if best_overlap.is_none() {
                            best_overlap = Some((ti, oj));
                        }
                    }
                }
            }

            // Pick the worst overflowing line (preferring one that also overlaps another cell).
            let worst_idx = overflowing_lines.iter().enumerate().max_by(|(_, a), (_, b)| a.2.total_cmp(&b.2)).map(|(idx, _)| idx).unwrap_or(0);
            let (_, primary_ti, excess, side) = overflowing_lines[worst_idx];
            let extra_lines = overflowing_lines.len().saturating_sub(1);

            let tb = &extractor.texts[primary_ti];
            let snippet = truncate_snippet(&tb.text, 36);
            let extra_suffix = if extra_lines > 0 { format!(" (+{extra_lines} more overflowing line(s) in this cell)") } else { String::new() };

            let overlapped_other = best_overlap.map(|(_, oj)| &extractor.texts[oj]);
            let (message, sec_span, sec_label) = if let Some(other) = overlapped_other {
                let other_snip = truncate_snippet(&other.text, 28);
                (
                    format!(
                        "table cell (col {}, row {}) overflows {} boundary by {:.1}pt (\"{}\") and overlaps \"{}\"{}",
                        cell.col + 1,
                        cell.row + 1,
                        side,
                        excess,
                        snippet,
                        other_snip,
                        extra_suffix,
                    ),
                    Some(other.span),
                    Some(format!("overlapped by overflowing cell (\"{}\")", other_snip)),
                )
            } else {
                (
                    format!(
                        "table cell (col {}, row {}) overflows {} boundary by {:.1}pt (\"{}\"){}",
                        cell.col + 1,
                        cell.row + 1,
                        side,
                        excess,
                        snippet,
                        extra_suffix,
                    ),
                    None,
                    None,
                )
            };

            findings.push(Finding {
                check: CheckKind::CellOverflow,
                page: page_no,
                span: tb.span,
                secondary_span: sec_span,
                secondary_label: sec_label,
                message,
                hint: Some("widen this column, enable hyphenation / soft hyphens, or avoid long prose in `auto` columns".into()),
            });
        }
    }

    // -------------------------------------------------------------------------
    // 2. Vertical border crossing (catches stroked boxes & tables without next col)
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::BorderCrossing) {
        let mut reported_lines: Vec<(Span, f64, f64)> = Vec::new();
        for (ti, tb) in extractor.texts.iter().enumerate() {
            if tb.clipped || tb.rotated || tb.is_artifact || tb.is_repeated_cell || cell_overflow_texts.contains(&ti) {
                continue;
            }
            for stroke in &extractor.vstrokes {
                let y_overlap = tb.rect.y1.min(stroke.y1) - tb.rect.y0.max(stroke.y0);
                if y_overlap <= 1.5 {
                    continue;
                }
                if tb.rect.x0 + config.tolerance_pt < stroke.x && stroke.x < tb.rect.x1 - config.tolerance_pt {
                    let dedup = reported_lines.iter().any(|(s, by, sx)| *s == tb.span && (*by - tb.baseline_y).abs() < 2.0 && (*sx - stroke.x).abs() < 1.0);
                    if !dedup {
                        reported_lines.push((tb.span, tb.baseline_y, stroke.x));
                        let excess = tb.rect.x1 - stroke.x;
                        findings.push(Finding {
                            check: CheckKind::BorderCrossing,
                            page: page_no,
                            span: tb.span,
                            secondary_span: None,
                            secondary_label: None,
                            message: format!("text \"{}\" crosses vertical border at x={:.1}pt by {:.1}pt", truncate_snippet(&tb.text, 36), stroke.x, excess,),
                            hint: Some("widen the enclosing column or box, or allow line breaking / hyphenation".into()),
                        });
                    }
                    break;
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 3. 2D text-to-text bounding-box overlap (sweep-line)
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::TextOverlap) {
        let mut order: Vec<usize> = (0..extractor.texts.len()).filter(|&i| !extractor.texts[i].clipped && !extractor.texts[i].rotated).collect();
        order.sort_by(|&a, &b| {
            extractor.texts[a].rect.y0.total_cmp(&extractor.texts[b].rect.y0).then_with(|| extractor.texts[a].rect.x0.total_cmp(&extractor.texts[b].rect.x0))
        });

        let mut reported_cell_pairs: HashSet<(Option<CellId>, Option<CellId>, i64)> = HashSet::new();

        for pos_a in 0..order.len() {
            let i = order[pos_a];
            let a = &extractor.texts[i];
            for &j in &order[(pos_a + 1)..] {
                let b = &extractor.texts[j];
                // Sweep-line early exit: since `order` is sorted by y0, no later box can intersect `a`.
                if b.rect.y0 >= a.rect.y1 - config.overlap_y_pt {
                    break;
                }

                let pair = if i < j { (i, j) } else { (j, i) };
                if reported_overlap_pairs.contains(&pair) {
                    continue;
                }

                let same_cell = a.cell_id.is_some() && a.cell_id == b.cell_id;
                let both_outside_tables = a.cell_id.is_none() && b.cell_id.is_none();

                // Stricter threshold within the same cell/paragraph to avoid flagging
                // italic kerning overhang or inline superscripts/subscripts.
                let (min_ix, min_iy) = if same_cell || both_outside_tables {
                    if (a.baseline_y - b.baseline_y).abs() < 1.5 && a.span == b.span {
                        continue;
                    }
                    (config.overlap_x_pt.max(2.0), config.overlap_y_pt.max(3.0))
                } else {
                    (config.overlap_x_pt, config.overlap_y_pt)
                };

                let (ix, iy) = a.rect.intersect_dims(&b.rect);
                if ix > min_ix && iy > min_iy {
                    let y_bucket = (a.baseline_y / 3.0).round() as i64;
                    let key = if a.rect.x0 <= b.rect.x0 { (a.cell_id, b.cell_id, y_bucket) } else { (b.cell_id, a.cell_id, y_bucket) };
                    if a.cell_id.is_some() && !reported_cell_pairs.insert(key) {
                        continue;
                    }
                    reported_overlap_pairs.insert(pair);

                    let (left, right) = if a.rect.x0 <= b.rect.x0 { (a, b) } else { (b, a) };
                    findings.push(Finding {
                        check: CheckKind::TextOverlap,
                        page: page_no,
                        span: left.span,
                        secondary_span: Some(right.span),
                        secondary_label: Some(format!("overlaps with \"{}\"", truncate_snippet(&right.text, 28))),
                        message: format!(
                            "text \"{}\" overlaps \"{}\" by {:.1}pt × {:.1}pt",
                            truncate_snippet(&left.text, 32),
                            truncate_snippet(&right.text, 32),
                            ix,
                            iy,
                        ),
                        hint: Some("adjust column widths, spacing, or `#place` coordinates to prevent collision".into()),
                    });
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 4. Page content-area / margin overflow
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::MarginOverflow) {
        let bounds = extractor.inner_rect.unwrap_or(Rect2D { x0: 0.0, y0: 0.0, x1: extractor.page_size.x.to_pt(), y1: extractor.page_size.y.to_pt() });

        // Deduplicate per cell (or per span+y-band outside tables) keeping the worst excess.
        let mut reported_margin_cells: HashSet<(CellId, &'static str)> = HashSet::new();
        let mut reported_margin_spans: HashSet<(Span, i64)> = HashSet::new();
        for (ti, tb) in extractor.texts.iter().enumerate() {
            if tb.clipped || tb.rotated || tb.is_artifact || tb.is_repeated_cell || cell_overflow_texts.contains(&ti) || tb.text.as_str() == "\u{00AD}" {
                continue;
            }
            let right_excess = tb.rect.x1 - bounds.x1;
            let left_excess = bounds.x0 - tb.rect.x0;
            let bottom_excess = tb.rect.y1 - bounds.y1;

            let (edge, excess) = if right_excess > config.margin_tolerance_pt {
                ("right", right_excess)
            } else if left_excess > config.margin_tolerance_pt {
                ("left", left_excess)
            } else if bottom_excess > config.margin_tolerance_pt {
                ("bottom", bottom_excess)
            } else {
                continue;
            };

            if let Some(cid) = tb.cell_id {
                if !reported_margin_cells.insert((cid, edge)) {
                    continue;
                }
            } else {
                let y_bucket = (tb.baseline_y / 4.0).round() as i64;
                if !reported_margin_spans.insert((tb.span, y_bucket)) {
                    continue;
                }
            }

            findings.push(Finding {
                check: CheckKind::MarginOverflow,
                page: page_no,
                span: tb.span,
                secondary_span: None,
                secondary_label: None,
                message: format!("content \"{}\" overflows the {} page margin by {:.1}pt", truncate_snippet(&tb.text, 36), edge, excess,),
                hint: Some("replace `auto` prose columns with `fr` tracks or constrain element width to 100%".into()),
            });
        }

        // Check non-artifact images against page margins as well.
        for img in &extractor.images {
            if img.clipped || img.is_artifact {
                continue;
            }
            let right_excess = img.rect.x1 - bounds.x1;
            let left_excess = bounds.x0 - img.rect.x0;
            let bottom_excess = img.rect.y1 - bounds.y1;
            let (edge, excess) = if right_excess > config.margin_tolerance_pt {
                ("right", right_excess)
            } else if left_excess > config.margin_tolerance_pt {
                ("left", left_excess)
            } else if bottom_excess > config.margin_tolerance_pt {
                ("bottom", bottom_excess)
            } else {
                continue;
            };
            findings.push(Finding {
                check: CheckKind::MarginOverflow,
                page: page_no,
                span: img.span,
                secondary_span: None,
                secondary_label: None,
                message: format!("image overflows the {} page margin by {:.1}pt", edge, excess),
                hint: Some("constrain image width/height to <= 100% of available space".into()),
            });
        }
    }

    // Check image-to-text overlap when TextOverlap is enabled.
    if config.is_enabled(CheckKind::TextOverlap) {
        for img in &extractor.images {
            if img.clipped || img.is_artifact {
                continue;
            }
            for tb in &extractor.texts {
                if tb.clipped || tb.rotated || tb.is_artifact {
                    continue;
                }
                let (ix, iy) = img.rect.intersect_dims(&tb.rect);
                if ix > config.overlap_x_pt.max(2.0) && iy > config.overlap_y_pt.max(2.0) {
                    findings.push(Finding {
                        check: CheckKind::TextOverlap,
                        page: page_no,
                        span: img.span,
                        secondary_span: Some(tb.span),
                        secondary_label: Some(format!("overlapped by image (\"{}\")", truncate_snippet(&tb.text, 28))),
                        message: format!("image overlaps text \"{}\" by {:.1}pt × {:.1}pt", truncate_snippet(&tb.text, 32), ix, iy,),
                        hint: Some("adjust image placement, width, or spacing to prevent overlapping text".into()),
                    });
                    break;
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 5. Collapsed / starved table column
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::CollapsedColumn) {
        let mut reported_table_cols: HashSet<(TableId, usize)> = HashSet::new();
        for cell in &extractor.cells {
            if cell.is_repeated || cell.text_indices.is_empty() {
                continue;
            }
            let mut line_ys: Vec<f64> = Vec::new();
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut first_span = cell.span;

            for &ti in &cell.text_indices {
                let tb = &extractor.texts[ti];
                if tb.rotated {
                    continue;
                }
                if first_span.is_detached() && !tb.span.is_detached() {
                    first_span = tb.span;
                }
                min_x = min_x.min(tb.rect.x0);
                max_x = max_x.max(tb.rect.x1);
                if !line_ys.iter().any(|y| (*y - tb.baseline_y).abs() < 2.5) {
                    line_ys.push(tb.baseline_y);
                }
            }

            let text_width = (max_x - min_x).max(0.0);
            if line_ys.len() >= config.min_collapsed_lines
                && text_width < config.max_collapsed_width_pt
                && reported_table_cols.insert((cell.table_id, cell.col))
            {
                findings.push(Finding {
                    check: CheckKind::CollapsedColumn,
                    page: page_no,
                    span: first_span,
                    secondary_span: None,
                    secondary_label: None,
                    message: format!(
                        "collapsed table column {} (row {}): {} stacked lines inside {:.1}pt width",
                        cell.col + 1,
                        cell.row + 1,
                        line_ys.len(),
                        text_width,
                    ),
                    hint: Some("give prose columns an `fr` width and keep `auto` only for short fixed tokens".into()),
                });
            }
        }
    }

    // -------------------------------------------------------------------------
    // 6. Orphaned heading at page bottom (content above, no body below on same page)
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::OrphanHeading) {
        for heading in &extractor.headings {
            if heading.text_indices.is_empty() {
                continue;
            }
            let h_y0 = heading.text_indices.iter().map(|&ti| extractor.texts[ti].rect.y0).fold(f64::INFINITY, f64::min);
            let h_y1 = heading.text_indices.iter().map(|&ti| extractor.texts[ti].rect.y1).fold(f64::NEG_INFINITY, f64::max);

            let has_content_above = extractor.texts.iter().any(|tb| !tb.is_artifact && tb.rect.y1 < h_y0 - 2.0)
                || extractor.images.iter().any(|img| !img.is_artifact && img.rect.y1 < h_y0 - 2.0);
            if !has_content_above {
                continue;
            }

            let has_body_below = extractor.texts.iter().any(|tb| !tb.is_artifact && tb.heading_id.is_none() && tb.rect.y0 > h_y1 - 2.0)
                || extractor.images.iter().any(|img| !img.is_artifact && img.rect.y0 > h_y1 - 2.0);

            if !has_body_below {
                let heading_text: String = heading.text_indices.iter().map(|&ti| extractor.texts[ti].text.as_str()).collect::<Vec<_>>().join(" ");
                let span = if !heading.span.is_detached() { heading.span } else { extractor.texts[heading.text_indices[0]].span };
                findings.push(Finding {
                    check: CheckKind::OrphanHeading,
                    page: page_no,
                    span,
                    secondary_span: None,
                    secondary_label: None,
                    message: format!("orphaned heading \"{}\" at bottom of page with no following body content", truncate_snippet(&heading_text, 40)),
                    hint: Some("use `sticky: true` on heading show rules (default in Typst) or avoid wrapping headings in non-sticky blocks".into()),
                });
            }
        }
    }

    // -------------------------------------------------------------------------
    // 7. Blank page (zero visible body text or images)
    // -------------------------------------------------------------------------
    if config.is_enabled(CheckKind::BlankPage) {
        let has_body_text = extractor.texts.iter().any(|tb| !tb.is_artifact);
        let has_body_image = extractor.images.iter().any(|img| !img.is_artifact);
        if !has_body_text && !has_body_image {
            findings.push(Finding {
                check: CheckKind::BlankPage,
                page: page_no,
                span: Span::detached(),
                secondary_span: None,
                secondary_label: None,
                message: "page has no visible body text or images".into(),
                hint: Some("remove stray `#pagebreak()` calls or trailing `#v(1fr)` spacing pushing an empty page".into()),
            });
        }
    }
}

/// Wrapper that walks the page while accurately tracking `ArtifactElem` scopes
/// and preserving multi-page table/cell metadata via `doc_ctx`.
fn extract_page_with_artifacts(page: &Page, extractor: &mut PageExtractor, artifacts: &mut ArtifactTracker, doc_ctx: &mut DocContext) {
    // Identify inner page content area first (non-artifact top-level group frame).
    for (pos, item) in page.frame.items() {
        if let FrameItem::Group(group) = item
            && !group_starts_with_artifact(&group.frame)
            && pos.x.to_pt() >= 0.0
            && pos.y.to_pt() >= 0.0
            && group.frame.width().to_pt() > 0.0
            && group.frame.height().to_pt() > 0.0
            && (pos.x.to_pt() > 0.5 || pos.y.to_pt() > 0.5)
        {
            let rect = Rect2D { x0: pos.x.to_pt(), y0: pos.y.to_pt(), x1: (pos.x + group.frame.width()).to_pt(), y1: (pos.y + group.frame.height()).to_pt() };
            let replace = extractor.inner_rect.is_none_or(|cur| rect.width() * (rect.y1 - rect.y0) > cur.width() * (cur.y1 - cur.y0));
            if replace {
                extractor.inner_rect = Some(rect);
            }
        }
    }

    // Rehydrate any multi-page tables/grids still open from previous pages so
    // continuation-page cells inherit their TableElem Location, Span, and columns.
    for &loc in &doc_ctx.open_tables {
        let is_grid = doc_ctx.table_is_grid.get(&loc).copied().unwrap_or(false);
        let span = doc_ctx.table_span.get(&loc).copied().unwrap_or_else(Span::detached);
        let columns = doc_ctx.table_columns.get(&loc).cloned().unwrap_or_default();
        let tid = extractor.alloc_table(is_grid, None, Some(loc), span, columns);
        extractor.loc_to_table.insert(loc, tid);
        extractor.table_stack.push((Some(loc), tid));
    }

    walk_frame_tracked(&page.frame, Transform::identity(), false, extractor, artifacts, doc_ctx);
}

fn walk_frame_tracked(frame: &Frame, ts: Transform, clipped: bool, extractor: &mut PageExtractor, artifacts: &mut ArtifactTracker, doc_ctx: &mut DocContext) {
    let frame_rect = frame_abs_rect(frame.size(), ts);
    for (pos, item) in frame.items() {
        let item_ts = ts.pre_concat(Transform::translate(pos.x, pos.y));
        match item {
            FrameItem::Tag(tag) => {
                match tag {
                    Tag::Start(elem, _) => artifacts.on_start(elem),
                    Tag::End(loc, _, _) => artifacts.on_end(loc),
                }
                extractor.artifact_depth = usize::from(artifacts.is_active());
                extractor.handle_tag(tag, item_ts, frame_rect);
                match tag {
                    Tag::Start(elem, _) => {
                        if let Some(loc) = elem.location() {
                            if let Some(table) = elem.to_packed::<TableElem>() {
                                doc_ctx.table_is_grid.insert(loc, false);
                                doc_ctx.table_span.insert(loc, elem.span());
                                doc_ctx.table_columns.insert(loc, table.columns.get_ref(StyleChain::default()).0.to_vec());
                                if !artifacts.is_active() {
                                    doc_ctx.open_tables.push(loc);
                                }
                            } else if let Some(grid) = elem.to_packed::<GridElem>() {
                                doc_ctx.table_is_grid.insert(loc, true);
                                doc_ctx.table_span.insert(loc, elem.span());
                                doc_ctx.table_columns.insert(loc, grid.columns.get_ref(StyleChain::default()).0.to_vec());
                                if !artifacts.is_active() {
                                    doc_ctx.open_tables.push(loc);
                                }
                            } else if let Some(&cid) = extractor.loc_to_cell.get(&loc) {
                                let c = &extractor.cells[cid.0];
                                let table_loc = extractor.table_stack.last().and_then(|(tl, _)| *tl);
                                doc_ctx.cell_meta.insert(
                                    loc,
                                    CellTemplate { table_loc, col: c.col, row: c.row, colspan: c.colspan, span: c.span, is_repeated: c.is_repeated },
                                );
                            }
                        }
                    }
                    Tag::End(loc, _, _) => {
                        if let Some(pos) = doc_ctx.open_tables.iter().rposition(|l| l == loc) {
                            doc_ctx.open_tables.remove(pos);
                        }
                    }
                }
            }
            FrameItem::Group(group) => {
                let group_ts = item_ts.pre_concat(group.transform);
                let group_clipped = clipped || group.clip.is_some();

                let mut pushed_parent_table = false;
                let mut pushed_parent_cell = false;
                if let Some(parent) = &group.parent {
                    // Rehydrate continuation table on a subsequent page if needed.
                    if let Some(&tid) = extractor.loc_to_table.get(&parent.location) {
                        if extractor.current_table() != Some(tid) {
                            extractor.table_stack.push((Some(parent.location), tid));
                            pushed_parent_table = true;
                        }
                    } else if let Some(&is_grid) = doc_ctx.table_is_grid.get(&parent.location) {
                        let span = doc_ctx.table_span.get(&parent.location).copied().unwrap_or_else(Span::detached);
                        let columns = doc_ctx.table_columns.get(&parent.location).cloned().unwrap_or_default();
                        let tid = extractor.alloc_table(is_grid, None, Some(parent.location), span, columns);
                        extractor.loc_to_table.insert(parent.location, tid);
                        extractor.table_stack.push((Some(parent.location), tid));
                        pushed_parent_table = true;
                    }

                    // Rehydrate continuation cell on a subsequent page if needed.
                    if let Some(&cid) = extractor.loc_to_cell.get(&parent.location) {
                        if extractor.current_cell() != Some(cid) {
                            extractor.cell_stack.push((Some(parent.location), cid));
                            pushed_parent_cell = true;
                        }
                    } else if let Some(tmpl) = doc_ctx.cell_meta.get(&parent.location) {
                        let tid = if let Some(cur) = extractor.current_table() {
                            cur
                        } else if let Some(tloc) = tmpl.table_loc {
                            if let Some(&existing) = extractor.loc_to_table.get(&tloc) {
                                existing
                            } else {
                                let is_grid = doc_ctx.table_is_grid.get(&tloc).copied().unwrap_or(false);
                                let span = doc_ctx.table_span.get(&tloc).copied().unwrap_or_else(Span::detached);
                                let columns = doc_ctx.table_columns.get(&tloc).cloned().unwrap_or_default();
                                let tid = extractor.alloc_table(is_grid, None, Some(tloc), span, columns);
                                extractor.loc_to_table.insert(tloc, tid);
                                tid
                            }
                        } else {
                            extractor.alloc_table(false, Some(frame_rect), None, Span::detached(), Vec::new())
                        };
                        let origin = Point::zero().transform(group_ts);
                        let cid = extractor.push_cell(tid, tmpl.col, tmpl.row, tmpl.colspan, origin, tmpl.span, tmpl.is_repeated, Some(parent.location));
                        extractor.cell_stack.push((Some(parent.location), cid));
                        pushed_parent_cell = true;
                    }
                }

                let g_rect = frame_abs_rect(group.frame.size(), group_ts);
                if !artifacts.is_active()
                    && let Some(tid) = extractor.current_table()
                {
                    let table = &mut extractor.tables[tid.0];
                    if table.frame_rect.is_none() && g_rect.width() > 1.0 {
                        table.frame_rect = Some(g_rect);
                    }
                }

                walk_frame_tracked(&group.frame, group_ts, group_clipped, extractor, artifacts, doc_ctx);

                if pushed_parent_cell {
                    extractor.cell_stack.pop();
                }
                if pushed_parent_table {
                    extractor.table_stack.pop();
                }
            }
            FrameItem::Text(text) => {
                extractor.artifact_depth = usize::from(artifacts.is_active());
                extractor.record_text(text, item_ts, clipped);
            }
            FrameItem::Shape(shape, _) => {
                if shape.stroke.is_some() {
                    extractor.artifact_depth = usize::from(artifacts.is_active());
                    extractor.record_stroke(&shape.geometry, item_ts);
                }
            }
            FrameItem::Image(_, size, span) => {
                extractor.artifact_depth = usize::from(artifacts.is_active());
                extractor.record_image(*size, *span, item_ts, clipped);
            }
            FrameItem::Link(..) => {}
        }
    }
}

/// For each table on the page, compute the right X boundary of `(col, colspan)`.
fn compute_table_col_bounds(extractor: &PageExtractor) -> HashMap<TableId, HashMap<(usize, usize), f64>> {
    let mut result = HashMap::new();
    for table in &extractor.tables {
        if table.col_starts.is_empty() {
            continue;
        }

        // Median start X per column index (robust against any stray tag).
        let mut col_x: BTreeMap<usize, f64> = BTreeMap::new();
        for (&col, xs) in &table.col_starts {
            let mut sorted = xs.clone();
            sorted.sort_by(f64::total_cmp);
            col_x.insert(col, sorted[sorted.len() / 2]);
        }

        // Determine rightmost X of the table from strokes, frame rect, or page inner rect.
        let max_stroke_x = table.stroke_xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let table_right = if max_stroke_x.is_finite() {
            Some(max_stroke_x)
        } else if let Some(fr) = table.frame_rect {
            Some(fr.x1)
        } else {
            extractor.inner_rect.map(|r| r.x1)
        };

        let mut bounds: HashMap<(usize, usize), f64> = HashMap::new();
        for &cid in &table.cells {
            let cell = &extractor.cells[cid.0];
            let key = (cell.col, cell.colspan);
            if bounds.contains_key(&key) {
                continue;
            }
            let next_col = cell.col + cell.colspan;
            if let Some(&nx) = col_x.get(&next_col) {
                // Only use next column start as right boundary if it is strictly to the right (LTR).
                if nx > cell.origin_x + 1.0 {
                    bounds.insert(key, nx);
                }
            } else if let Some(tr) = table_right
                && tr > cell.origin_x + 1.0
            {
                bounds.insert(key, tr);
            }
        }
        result.insert(table.id, bounds);
    }
    result
}

fn record_page_tables(extractor: &PageExtractor, table_col_bounds: &HashMap<TableId, HashMap<(usize, usize), f64>>, page_no: usize, doc_ctx: &mut DocContext) {
    for table in &extractor.tables {
        if table.is_grid || table.col_starts.is_empty() {
            continue;
        }
        let Some(col_map) = table_col_bounds.get(&table.id) else {
            continue;
        };

        let mut col_x: BTreeMap<usize, f64> = BTreeMap::new();
        for (&col, xs) in &table.col_starts {
            let mut sorted = xs.clone();
            sorted.sort_by(f64::total_cmp);
            col_x.insert(col, sorted[sorted.len() / 2]);
        }

        let Some(&table_left) = col_x.values().min_by(|a, b| a.total_cmp(b)) else {
            continue;
        };
        let table_right = col_map.values().copied().fold(f64::NEG_INFINITY, f64::max);
        if !table_right.is_finite() || table_right <= table_left + 1.0 {
            continue;
        }

        let tkey = table.location.map(TableKey::Located).unwrap_or(TableKey::Local(page_no, table.id));
        if !doc_ctx.tables.contains_key(&tkey) {
            doc_ctx.table_order.push(tkey);
            doc_ctx.tables.insert(
                tkey,
                DocTableStats {
                    is_grid: table.is_grid,
                    first_page: page_no,
                    span: table.span,
                    columns: table.columns.clone(),
                    table_width_pt: 0.0,
                    col_widths: BTreeMap::new(),
                    cells: HashMap::new(),
                    cell_order: Vec::new(),
                },
            );
        }
        let stats = doc_ctx.tables.get_mut(&tkey).expect("table stats inserted");
        if stats.span.is_detached() && !table.span.is_detached() {
            stats.span = table.span;
        }
        if stats.columns.is_empty() && !table.columns.is_empty() {
            stats.columns = table.columns.clone();
        }
        stats.table_width_pt = stats.table_width_pt.max(table_right - table_left);

        for (&col, &left_x) in &col_x {
            if let Some(&right_x) = col_map.get(&(col, 1))
                && right_x > left_x + 1.0
            {
                let width = right_x - left_x;
                stats.col_widths.entry(col).and_modify(|w| *w = w.max(width)).or_insert(width);
            }
        }

        for &cid in &table.cells {
            let cell = &extractor.cells[cid.0];
            if cell.is_repeated || cell.colspan != 1 || cell.text_indices.is_empty() {
                continue;
            }
            let mut line_ys: Vec<f64> = Vec::new();
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut first_span = cell.span;
            let mut parts: Vec<&str> = Vec::new();

            for &ti in &cell.text_indices {
                let tb = &extractor.texts[ti];
                if tb.rotated {
                    continue;
                }
                if first_span.is_detached() && !tb.span.is_detached() {
                    first_span = tb.span;
                }
                min_x = min_x.min(tb.rect.x0);
                max_x = max_x.max(tb.rect.x1);
                if !line_ys.iter().any(|y| (*y - tb.baseline_y).abs() < 2.5) {
                    line_ys.push(tb.baseline_y);
                }
                if parts.len() < 8 {
                    parts.push(tb.text.as_str());
                }
            }
            if line_ys.is_empty() {
                continue;
            }

            let text_width = (max_x - min_x).max(0.0);
            let snippet = truncate_snippet(&parts.join(" "), 36);
            let ckey = cell.location.map(CellKey::Located).unwrap_or(CellKey::Local(page_no, cid));
            if let Some(existing) = stats.cells.get_mut(&ckey) {
                existing.lines += line_ys.len();
                existing.max_text_width_pt = existing.max_text_width_pt.max(text_width);
                if existing.span.is_detached() && !first_span.is_detached() {
                    existing.span = first_span;
                }
            } else {
                stats.cell_order.push(ckey);
                stats.cells.insert(
                    ckey,
                    AggCellStats { col: cell.col, lines: line_ys.len(), max_text_width_pt: text_width, span: first_span, first_page: page_no, snippet },
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ColSummary {
    col: usize,
    width_pt: f64,
    sizing: Option<Sizing>,
    max_lines: usize,
    widest_text_pt: f64,
    widest_span: Span,
    widest_page: usize,
    widest_snippet: String,
    tallest_span: Span,
    tallest_page: usize,
    tallest_snippet: String,
}

fn analyze_doc_tables(doc_ctx: &DocContext, config: &LintConfig, findings: &mut Vec<Finding>) {
    let check_bloat = config.is_enabled(CheckKind::AutoColumnBloat);
    let check_imbalance = config.is_enabled(CheckKind::ColumnImbalance);
    if !check_bloat && !check_imbalance {
        return;
    }

    for tkey in &doc_ctx.table_order {
        let stats = &doc_ctx.tables[tkey];
        if stats.is_grid || stats.table_width_pt <= 10.0 || stats.col_widths.len() < 2 {
            continue;
        }

        let mut col_map: BTreeMap<usize, ColSummary> = BTreeMap::new();
        for (&col, &width_pt) in &stats.col_widths {
            col_map.insert(
                col,
                ColSummary {
                    col,
                    width_pt,
                    sizing: stats.columns.get(col).copied(),
                    max_lines: 0,
                    widest_text_pt: 0.0,
                    widest_span: Span::detached(),
                    widest_page: stats.first_page,
                    widest_snippet: String::new(),
                    tallest_span: Span::detached(),
                    tallest_page: stats.first_page,
                    tallest_snippet: String::new(),
                },
            );
        }

        for ckey in &stats.cell_order {
            let cell = &stats.cells[ckey];
            let Some(summary) = col_map.get_mut(&cell.col) else {
                continue;
            };
            if cell.lines > summary.max_lines {
                summary.max_lines = cell.lines;
                summary.tallest_span = cell.span;
                summary.tallest_page = cell.first_page;
                summary.tallest_snippet = cell.snippet.clone();
            }
            if cell.max_text_width_pt > summary.widest_text_pt {
                summary.widest_text_pt = cell.max_text_width_pt;
                summary.widest_span = cell.span;
                summary.widest_page = cell.first_page;
                summary.widest_snippet = cell.snippet.clone();
            }
        }

        let cols: Vec<ColSummary> = col_map.into_values().collect();
        let mut bloat_reported = false;

        // ---------------------------------------------------------------------
        // 8. Bloated `auto` column(s) starving sibling `fr` prose column(s)
        // ---------------------------------------------------------------------
        if check_bloat {
            let auto_cols: Vec<&ColSummary> = cols.iter().filter(|c| c.sizing.is_some_and(Sizing::is_auto)).collect();
            let fr_cols: Vec<&ColSummary> = cols.iter().filter(|c| c.sizing.is_some_and(Sizing::is_fractional)).collect();

            if !auto_cols.is_empty() && !fr_cols.is_empty() {
                let worst_fr = fr_cols.iter().copied().max_by(|a, b| a.max_lines.cmp(&b.max_lines).then_with(|| b.width_pt.total_cmp(&a.width_pt)));

                if let Some(wfr) = worst_fr {
                    // 8a. Single `auto` column consumes too much of the table width while an `fr` column wraps.
                    if wfr.max_lines >= config.min_auto_bloat_prose_lines {
                        for ac in &auto_cols {
                            let share = ac.width_pt / stats.table_width_pt;
                            if share > config.max_auto_col_share {
                                let primary_span = if !ac.widest_span.is_detached() { ac.widest_span } else { stats.span };
                                let (sec_span, sec_label) = if !stats.span.is_detached() && stats.span != primary_span {
                                    (
                                        Some(stats.span),
                                        Some(format!(
                                            "table declared here (`fr` col {} squeezed to {:.0}pt, {} lines)",
                                            wfr.col + 1,
                                            wfr.width_pt,
                                            wfr.max_lines
                                        )),
                                    )
                                } else {
                                    (None, None)
                                };
                                findings.push(Finding {
                                    check: CheckKind::AutoColumnBloat,
                                    page: ac.widest_page,
                                    span: primary_span,
                                    secondary_span: sec_span,
                                    secondary_label: sec_label,
                                    message: format!(
                                        "`auto` table column {} consumes {:.0}% ({:.0}pt) of table width (widest cell \"{}\"), squeezing `fr` column {} to {:.0}pt ({} lines)",
                                        ac.col + 1,
                                        share * 100.0,
                                        ac.width_pt,
                                        ac.widest_snippet,
                                        wfr.col + 1,
                                        wfr.width_pt,
                                        wfr.max_lines,
                                    ),
                                    hint: Some("replace `auto` with an `fr` track (e.g. `columns: (1fr, 2.5fr)`); keep `auto` strictly for short tokens".into()),
                                });
                                bloat_reported = true;
                            }
                        }
                    }

                    // 8b. Multiple `auto` columns together exceed the budget and starve an `fr` prose column.
                    if !bloat_reported {
                        let total_auto_width: f64 = auto_cols.iter().map(|c| c.width_pt).sum();
                        let total_auto_share = total_auto_width / stats.table_width_pt;
                        let starved_fr = fr_cols
                            .iter()
                            .copied()
                            .filter(|c| c.width_pt < config.min_starved_fr_width_pt && c.max_lines >= 4)
                            .min_by(|a, b| a.width_pt.total_cmp(&b.width_pt).then_with(|| b.max_lines.cmp(&a.max_lines)));

                        if total_auto_share > config.max_total_auto_share
                            && let Some(sfr) = starved_fr
                            && let Some(widest_auto) = auto_cols.iter().copied().max_by(|a, b| a.width_pt.total_cmp(&b.width_pt))
                        {
                            let primary_span = if !widest_auto.widest_span.is_detached() { widest_auto.widest_span } else { stats.span };
                            let (sec_span, sec_label) = if !stats.span.is_detached() && stats.span != primary_span {
                                (
                                    Some(stats.span),
                                    Some(format!("table declared here (`fr` col {} squeezed to {:.0}pt, {} lines)", sfr.col + 1, sfr.width_pt, sfr.max_lines)),
                                )
                            } else {
                                (None, None)
                            };
                            findings.push(Finding {
                                check: CheckKind::AutoColumnBloat,
                                page: widest_auto.widest_page,
                                span: primary_span,
                                secondary_span: sec_span,
                                secondary_label: sec_label,
                                message: format!(
                                    "{} `auto` columns combine to {:.0}% ({:.0}pt) of table width (widest col {}: \"{}\"), starving `fr` column {} ({:.0}pt, {} lines)",
                                    auto_cols.len(),
                                    total_auto_share * 100.0,
                                    total_auto_width,
                                    widest_auto.col + 1,
                                    widest_auto.widest_snippet,
                                    sfr.col + 1,
                                    sfr.width_pt,
                                    sfr.max_lines,
                                ),
                                hint: Some("convert verbose `auto` columns to `fr` shares so prose columns keep adequate width".into()),
                            });
                            bloat_reported = true;
                        }
                    }
                }
            }
        }

        // ---------------------------------------------------------------------
        // 9. Geometric column width-vs-wrapping imbalance (track-agnostic)
        // ---------------------------------------------------------------------
        if check_imbalance && !bloat_reported {
            let mut best_pair: Option<(f64, &ColSummary, &ColSummary)> = None;
            for prose in &cols {
                if prose.max_lines < config.min_imbalance_prose_lines || prose.width_pt <= 1.0 {
                    continue;
                }
                for shallow in &cols {
                    if shallow.col == prose.col || shallow.max_lines == 0 || shallow.max_lines > 2 {
                        continue;
                    }
                    let ratio = shallow.width_pt / prose.width_pt;
                    if ratio > config.max_imbalance_width_ratio {
                        let replace = best_pair
                            .is_none_or(|(best_r, best_p, _)| ratio > best_r + 1e-6 || ((ratio - best_r).abs() <= 1e-6 && prose.max_lines > best_p.max_lines));
                        if replace {
                            best_pair = Some((ratio, prose, shallow));
                        }
                    }
                }
            }

            if let Some((ratio, prose, shallow)) = best_pair {
                let primary_span = if !shallow.widest_span.is_detached() { shallow.widest_span } else { stats.span };
                let (sec_span, sec_label) = if !prose.tallest_span.is_detached() && prose.tallest_span != primary_span {
                    (Some(prose.tallest_span), Some(format!("prose col {} wraps to {} lines inside {:.0}pt", prose.col + 1, prose.max_lines, prose.width_pt)))
                } else if !stats.span.is_detached() && stats.span != primary_span {
                    (Some(stats.span), Some("table declared here".into()))
                } else {
                    (None, None)
                };
                findings.push(Finding {
                    check: CheckKind::ColumnImbalance,
                    page: prose.tallest_page,
                    span: primary_span,
                    secondary_span: sec_span,
                    secondary_label: sec_label,
                    message: format!(
                        "imbalanced table columns: shallow col {} ({:.0}pt, max {} line(s)) is {:.1}× wider than wrapping col {} ({:.0}pt, {} lines)",
                        shallow.col + 1,
                        shallow.width_pt,
                        shallow.max_lines,
                        ratio,
                        prose.col + 1,
                        prose.width_pt,
                        prose.max_lines,
                    ),
                    hint: Some("rebalance `columns:` `fr` weights so long prose columns get more width than short label columns".into()),
                });
            }
        }
    }
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{prefix}…") } else { prefix }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{FontConfig, LintWorld, discover_fonts};
    use std::sync::OnceLock;
    use typst::diag::Warned;
    use typst_kit::fonts::FontStore;

    fn test_fonts() -> std::sync::Arc<FontStore> {
        static FONTS: OnceLock<std::sync::Arc<FontStore>> = OnceLock::new();
        FONTS.get_or_init(|| discover_fonts(&FontConfig { font_paths: vec![], ignore_system_fonts: true, ignore_embedded_fonts: false })).clone()
    }

    fn lint_source(src: &str) -> Vec<Finding> {
        let world = LintWorld::from_source_string(src, test_fonts());
        let Warned { output, .. } = typst::compile::<PagedDocument>(&world);
        let doc = output.expect("test document should compile cleanly");
        analyze_document(&doc, &LintConfig::default())
    }

    #[test]
    fn clean_table_passes() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #table(
              columns: (auto, 1fr, 1fr, auto),
              [ID], [Objective], [Owner], [Status],
              [Q1], [Maintain high service availability], [Managing Director], [Active],
            )
            "#,
        );
        assert!(findings.is_empty(), "expected 0 findings, got: {findings:#?}");
    }

    #[test]
    fn detects_cell_overflow_and_overlap() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (auto, 3fr, 3fr, 0.7fr, auto),
              [ID], [Objective], [Metric], [Owner], [Status],
              [Q1], [Maintain availability], [>= 99.5%], [Geschäftsführer], [Active],
            )
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::CellOverflow && f.message.contains("Geschäftsführer")),
            "expected CellOverflow on Geschäftsführer, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_overflow_into_empty_neighbor_cell() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #table(
              columns: (40pt, 1fr),
              [Supercalifragilisticexpialidocious], [],
            )
            "#,
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::CellOverflow), "expected CellOverflow into empty neighbor cell, got: {findings:#?}");
    }

    #[test]
    fn detects_starved_auto_column_overflow() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #table(
              columns: (auto, 1fr),
              [Identity & internal services (Zitadel, Kanidm, OpenBao, Zammad, Mattermost, Paperless, Kanboard, OpenClaw, VeryLongUnbrokenServiceName)],
              [Container stdout logs forwarded to VictoriaLogs],
            )
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::CellOverflow && f.message.contains("VictoriaLogs")),
            "expected CellOverflow on starved 1fr column, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_margin_overflow_outside_table() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            = Heading
            Paragraph one.

            Paragraph two.

            `very_long_unbroken_identifier_spilling_past_the_right_page_margin_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa`
            "#,
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::MarginOverflow), "expected MarginOverflow, got: {findings:#?}");
    }

    #[test]
    fn respects_intentional_clip_true() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #block(width: 30pt, clip: true)[Supercalifragilisticexpialidocious]
            "#,
        );
        assert!(findings.is_empty(), "expected clipped block to pass, got: {findings:#?}");
    }

    #[test]
    fn detects_centered_cell_overflow() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #table(
              columns: (1fr, 30pt, 1fr),
              align: (left, center, left),
              [Left], [decommissioning], [Right],
            )
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::CellOverflow && f.message.contains("decommissioning")),
            "expected CellOverflow on centered overflowing cell, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_collapsed_column() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #table(
              columns: (1fr, 25pt),
              [Wide prose], [one two three four five six seven eight],
            )
            "#,
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::CollapsedColumn), "expected CollapsedColumn finding, got: {findings:#?}");
    }

    #[test]
    fn allows_justified_optical_hyphen_overhang() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #set par(justify: true)
            #set text(lang: "en", hyphenate: true)
            This document establishes comprehensive organizational governance, telecommunications infrastructure, internationalization standards, and documentation verification requirements across every software engineering department.
            "#,
        );
        assert!(findings.is_empty(), "expected optical hyphen overhang not to trigger MarginOverflow, got: {findings:#?}");
    }

    #[test]
    fn detects_orphan_heading() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            #show heading: set block(sticky: false)
            = Intro
            #v(235mm)
            == Lonely Section
            #pagebreak()
            Body content starts on next page.
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::OrphanHeading && f.message.contains("Lonely Section")),
            "expected OrphanHeading on page 1, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_blank_page() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            Page one content.
            #pagebreak()
            #pagebreak()
            Page three content.
            "#,
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::BlankPage && f.page == 2), "expected BlankPage on page 2, got: {findings:#?}");
    }

    #[test]
    fn detects_image_margin_overflow() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: 20mm)
            = Figure Test
            Body paragraph before image.

            #image(bytes("<svg xmlns='http://www.w3.org/2000/svg' width='100' height='20'><rect width='100' height='20' fill='black'/></svg>"), width: 200mm)
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::MarginOverflow && f.message.contains("image")),
            "expected MarginOverflow for wide image, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_auto_column_bloat() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (auto, 1fr),
              [Topic], [Summary],
              [Environmental sustainability (Standard 2022/Amd 1:2024 & Guideline 2015/Amd 1:2024)],
              [As a remote-first digital software business with no physical offices or manufacturing, direct environmental footprint is minimal while cloud datacenter resilience remains relevant to interested parties.],
            )
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::AutoColumnBloat && f.message.contains("Environmental sustainability")),
            "expected AutoColumnBloat on wide auto column, got: {findings:#?}"
        );
    }

    #[test]
    fn detects_combined_auto_columns_starving_fr() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (auto, 1fr, auto, auto),
              [\#], [Decision / Action], [Owner], [Status],
              [1],
              [Execute internal review wave and finalize Stage 1 and Stage 2 verification dates with external accredited assessment body across all products and shared platform infrastructure.],
              [Alice / Bob / Charlie / Dave],
              [Deferred to Q1 2027 (review-approved)],
            )
            "#,
        );
        assert!(
            findings.iter().any(|f| f.check == CheckKind::AutoColumnBloat),
            "expected AutoColumnBloat for combined auto columns starving fr, got: {findings:#?}"
        );
    }

    #[test]
    fn allows_short_auto_metadata_and_raci_tables() {
        let findings_meta = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (auto, 1fr),
              [*Specification v2.4*], [Sections 4.1–4.4, 6.3 — Context, interested parties, scope, processes, and planning of documentation updates across all software products and shared infrastructure.],
              [*Document owner*], [Jane Example],
              [*Last updated*], [2026-12-15],
            )
            "#,
        );
        assert!(findings_meta.is_empty(), "expected 0 findings for metadata table, got: {findings_meta:#?}");

        let findings_raci = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (1fr, auto, auto, auto, auto, auto),
              [Activity], [Lead], [Sec], [QA], [Dev], [Ops],
              [Annual management review and policy sign-off], [A], [R], [R], [C], [I],
            )
            "#,
        );
        assert!(findings_raci.is_empty(), "expected 0 findings for RACI table, got: {findings_raci:#?}");
    }

    #[test]
    fn deduplicates_multipage_auto_column_bloat() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (auto, 1fr),
              table.header([Topic], [Summary]),
              ..range(12).map(i => (
                [Topic #i],
                [Detailed multi-sentence explanation covering regulatory compliance, operational resilience, supply chain security, and customer contractual commitments across EU cloud infrastructure.],
              )).flatten(),
              [Environmental sustainability (Standard 2022/Amd 1:2024 & Guideline 2015/Amd 1:2024)],
              [As a remote-first digital software business with no physical offices, direct environmental footprint is minimal while cloud datacenter resilience remains relevant to interested parties.],
            )
            "#,
        );
        let table_balance: Vec<_> = findings.iter().filter(|f| matches!(f.check, CheckKind::AutoColumnBloat | CheckKind::ColumnImbalance)).collect();
        assert_eq!(table_balance.len(), 1, "expected exactly 1 merged finding across pages, got: {table_balance:#?}");
        assert_eq!(table_balance[0].check, CheckKind::AutoColumnBloat);
        assert!(
            table_balance[0].message.contains("Environmental sustainability"),
            "expected merged multi-page finding to pinpoint widest cell on final page, got: {:?}",
            table_balance[0].message
        );
    }

    #[test]
    fn detects_geometric_column_imbalance_without_auto() {
        let findings = lint_source(
            r#"
            #set page(paper: "a4", margin: (left: 25mm, right: 20mm))
            #table(
              columns: (3fr, 1fr),
              [Topic], [Detailed Description],
              [Short label],
              [This column receives only one quarter of the table width even though it holds a long multi-sentence explanation that wraps into many stacked vertical lines while the neighboring column sits mostly empty underneath a single short heading label.],
            )
            "#,
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::ColumnImbalance), "expected ColumnImbalance on lopsided fr table, got: {findings:#?}");
    }
}
