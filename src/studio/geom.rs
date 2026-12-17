use super::{
    actions::{ActionId, ActionScope, RibbonTabId, ACTION_REGISTRY},
    clipboard::PasteSpecial,
    filter_sort::{AutoFilterPopover, SortModal},
    find_names::{FindState, NamesState},
    format_inspector::FormatInspector,
    formula_ux::ErrorInspector,
    layout::StudioLayout,
};
use crate::ops::{ExternalChangeStatus, SheetTabInfo, WorkbookSession};
use bitefoundry_pixel_ui::StudioPalette;
use bitefoundry_theme::{SemanticStyles, ThemePickerState};
use bitefoundry_tui_chrome::{
    ActionRegistry, ConfirmSpec, ContextMenuState, HelpModalConfig, ListModalState, PaletteState,
    PathInputState, ToastLevel,
};
use bitefoundry_tui_mouse::{HorizontalScrollbarGeom, ScrollbarGeom};
use bitefoundry_xlsx::{
    charts::{ChartDisplay, SparklineAxes},
    rules::EvaluatedCf,
    ChartInfo, HyperlinkInfo, PageSetupInfo, SparklineGroupInfo,
};
use bitefoundry_xlsx::{
    AutoFilterMeta, CellCoord, CellRange, CellValue, FreezePane, SheetGridData, SheetViewMeta,
    StyleColor,
};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

pub const A1: CellCoord = CellCoord { row: 1, col: 1 };

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellSelection {
    pub active: CellCoord,
    pub anchor: CellCoord,
    pub range: CellRange,
    pub additional: Vec<CellRange>,
}

impl CellSelection {
    pub fn single(active: CellCoord) -> Self {
        Self {
            active,
            anchor: active,
            range: CellRange::single(active),
            additional: Vec::new(),
        }
    }
    pub fn all_ranges(&self) -> impl Iterator<Item = CellRange> + '_ {
        std::iter::once(self.range).chain(self.additional.iter().copied())
    }
    pub fn contains(&self, c: CellCoord) -> bool {
        self.all_ranges().any(|r| {
            (r.start.row..=r.end.row).contains(&c.row) && (r.start.col..=r.end.col).contains(&c.col)
        })
    }
}

impl Default for CellSelection {
    fn default() -> Self {
        Self::single(A1)
    }
}

/// One-based indices, zero-based offsets. Each override stores the delta *before* it.
#[derive(Debug, Clone)]
pub struct AxisMetrics {
    base: f64,
    overrides: Vec<(u32, f64, f64)>,
}
impl AxisMetrics {
    pub fn new(base: f64, sizes: impl IntoIterator<Item = (u32, f64)>) -> Self {
        assert!(base.is_finite() && base > 0.);
        let mut delta = 0.;
        let overrides = sizes
            .into_iter()
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .map(|(index, size)| {
                let entry = (index, size, delta);
                delta += size - base;
                entry
            })
            .collect();
        Self { base, overrides }
    }
    pub fn size_of(&self, index: u32) -> f64 {
        self.overrides
            .binary_search_by_key(&index, |o| o.0)
            .map_or(self.base, |i| self.overrides[i].1)
    }
    pub fn offset_of(&self, index: u32) -> f64 {
        let p = self.overrides.partition_point(|&(i, _, _)| i < index);
        let delta = if p == 0 {
            0.
        } else {
            let (_, s, d) = self.overrides[p - 1];
            d + (s - self.base)
        };
        f64::from(index.saturating_sub(1)) * self.base + delta
    }
    pub fn index_at(&self, px: f64) -> u32 {
        let px = px.max(0.);
        let start = |i: u32, d: f64| f64::from(i - 1) * self.base + d;
        let p = self
            .overrides
            .partition_point(|&(i, _, d)| start(i, d) <= px);
        let (first, delta) = if p == 0 {
            (1, 0.)
        } else {
            let (i, size, before) = self.overrides[p - 1];
            let delta = before + (size - self.base);
            if size > 0. && px < f64::from(i) * self.base + delta {
                return i;
            }
            (i.saturating_add(1), delta)
        };
        // Test the nearest gridline with the same arithmetic as offset_of.
        // Flooring a fractional quotient can land one row before an exact boundary.
        let line = ((px - delta) / self.base).round() as u32;
        let past_line = f64::from(line) * self.base + delta <= px;
        first.max(line.saturating_add(u32::from(past_line)))
    }
}

#[derive(Debug, Clone)]
pub struct SheetViewState {
    pub selection: CellSelection,
    pub top_row: u32,
    pub left_col: u32,
    pub hidden_rows: BTreeSet<u32>,
    pub hidden_cols: BTreeSet<u32>,
    pub freeze: Option<FreezePane>,
    pub merges: Vec<CellRange>,
    pub row_outline: BTreeMap<u32, (u8, bool)>,
    pub col_outline: BTreeMap<u32, (u8, bool)>,
    pub auto_filters: Vec<AutoFilterMeta>,
    pub tab_color: Option<StyleColor>,
    pub row_heights: BTreeMap<u32, f64>,
    pub col_widths: BTreeMap<u32, f64>,
    /// `sheetFormatPr` defaults: points and characters.
    pub default_row_height: Option<f64>,
    pub default_col_width: Option<f64>,
    pub show_grid_lines: bool,
}
impl Default for SheetViewState {
    fn default() -> Self {
        Self::from(SheetViewMeta {
            show_grid_lines: true,
            ..Default::default()
        })
    }
}
impl From<SheetViewMeta> for SheetViewState {
    fn from(meta: SheetViewMeta) -> Self {
        let anchor = meta
            .freeze
            .and_then(|f| f.top_left)
            .or(meta.top_left)
            .filter(|c| c.is_valid())
            .unwrap_or(A1);
        let range = meta.selection.filter(|r| r.is_valid());
        let active = meta
            .active_cell
            .filter(|c| c.is_valid())
            .or(range.map(|r| r.start))
            .unwrap_or(A1);
        let mut selection = CellSelection::single(active);
        if let Some(r) = range {
            selection.range = r;
            if !selection.contains(active) {
                selection.range = CellRange::single(active);
            }
        }
        Self {
            selection,
            top_row: anchor.row,
            left_col: anchor.col,
            hidden_rows: meta.hidden_rows,
            hidden_cols: meta.hidden_cols,
            freeze: meta.freeze,
            merges: meta.merges,
            row_outline: meta.row_outline,
            col_outline: meta.col_outline,
            auto_filters: meta.auto_filters,
            tab_color: meta.tab_color,
            row_heights: meta.row_heights,
            col_widths: meta.col_widths,
            default_row_height: meta.default_row_height,
            default_col_width: meta.default_col_width,
            show_grid_lines: meta.show_grid_lines,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EditMode {
    #[default]
    Ready,
    Enter {
        origin: CellCoord,
        sheet_id: u32,
    },
    Edit {
        origin: CellCoord,
        sheet_id: u32,
        original_text: String,
    },
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FocusArea {
    #[default]
    Grid,
    FormulaBar,
    NameBox,
    Drawer,
    Modal,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    Files,
    Sheets,
    Find,
    Names,
    Review,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Normal,
    PageBreak,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawerState {
    pub kind: DrawerKind,
    pub width: Option<u16>,
    pub selected: usize,
    pub offset: usize,
}
impl DrawerState {
    pub fn new(kind: DrawerKind) -> Self {
        Self {
            kind,
            width: None,
            selected: 0,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointState {
    pub origin: CellCoord,
    pub origin_sheet_id: u32,
    pub token_start: usize,
    pub token_end: usize,
    pub active_ref: Option<(u32, CellRange)>,
    pub colored_refs: Vec<ColoredRef>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColoredRef {
    pub sheet_id: u32,
    pub range: CellRange,
    pub color_index: u8,
    pub label: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteItem {
    pub name: String,
    pub signature: String,
    pub summary: String,
    pub is_defined_name: bool,
}
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AutocompleteView {
    pub items: Vec<AutocompleteItem>,
    pub selected: usize,
    pub replace_from: usize,
    pub active_arg: Option<(String, usize)>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceOverlay {
    pub origin: (u32, CellCoord),
    pub precedents: Vec<(u32, CellRange)>,
    pub dependents: Vec<(u32, CellRange)>,
    pub has_cycle: bool,
    pub notes: Vec<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardMarker {
    pub sheet_id: u32,
    pub range: CellRange,
    pub is_cut: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoFillOption {
    CopyCells,
    FillSeries,
    FormatsOnly,
    WithoutFormats,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFillPreview {
    pub source: CellRange,
    pub target: CellRange,
    pub end_label: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatPainterMode {
    Once,
    Locked,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatPainterState {
    pub source_sheet_id: u32,
    pub source_range: CellRange,
    pub mode: FormatPainterMode,
}

/// The live theme picker; Esc or an outside click restores `original_styles`.
pub struct ThemePickerModal {
    pub state: ThemePickerState,
    pub original_styles: SemanticStyles,
    /// The filtered row under the pointer.
    pub hover: Option<usize>,
}

pub enum ModalView {
    ThemePicker(Box<ThemePickerModal>),
    CfRulesManager(super::rules_ui::CfRulesManager),
    ValidationEditor(super::rules_ui::ValidationEditor),
    ValidationDropdown(super::rules_ui::ValidationDropdown),
    CommentEditor(super::review_drawer::CommentEditor),
    HyperlinkEditor(super::review_drawer::HyperlinkEditor),
    ChartInspector(super::charts_render::ChartInspector),
    ProtectionDialog(super::rules_ui::ProtectionDialog),
    PrintPreview(super::print_preview::PrintPreviewState),
    ExportDialog(super::print_preview::ExportDialog),
    CsvImportDialog(super::print_preview::CsvImportDialog),
    QuickPopover(super::popovers::QuickPopover, ActionId),
    Input(ActionId, String),
    FormatInspector(Box<FormatInspector>),
    SortModal(SortModal),
    AutoFilterPopover(AutoFilterPopover),
    PasteSpecial(PasteSpecial),
    ErrorInspector(ErrorInspector),
    Confirm(ConfirmSpec),
    PathInput(PathInputState),
    Palette(PaletteState),
    List(ListModalState),
    Help(HelpModalConfig<'static>),
    ContextMenu(ContextMenuState),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct KeyTipView {
    pub leader: Option<char>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SelectionStats {
    pub count: usize,
    pub numeric_count: usize,
    pub sum: f64,
    pub avg: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub has_stale_values: bool,
}

/// Scan populated cells once, even for overlapping whole-sheet selections.
pub fn compute_selection_stats(
    grid: &SheetGridData,
    view: &SheetViewState,
    deferred: bool,
) -> SelectionStats {
    let mut stats = SelectionStats::default();
    let sel = &view.selection;
    let small = sel.additional.is_empty() && sel.range.cell_count() <= 1024;
    let r = sel.range;
    let lookups = small
        .then(|| {
            (r.start.row..=r.end.row)
                .flat_map(move |row| (r.start.col..=r.end.col).map(move |col| (row, col)))
        })
        .into_iter()
        .flatten()
        .filter_map(|key| grid.cells.get_key_value(&key));
    // Rows between the corners of a bounding box hold every column; keep selected cells.
    let lo = sel
        .all_ranges()
        .map(|r| (r.start.row, r.start.col))
        .min()
        .unwrap();
    let hi = sel
        .all_ranges()
        .map(|r| (r.end.row, r.end.col))
        .max()
        .unwrap();
    let scan = (!small && lo <= hi)
        .then(|| grid.cells.range(lo..=hi))
        .into_iter()
        .flatten()
        .filter(|(_, cell)| sel.contains(cell.coord));
    for (&(r, c), cell) in lookups.chain(scan) {
        if view.hidden_rows.contains(&r) || view.hidden_cols.contains(&c) {
            continue;
        }
        if cell.value != CellValue::Empty {
            stats.count += 1;
        }
        if deferred && (cell.formula.is_some() || cell.formula_hidden) {
            stats.has_stale_values = true;
        } else if let CellValue::Number(n) = cell.value {
            stats.numeric_count += 1;
            stats.sum += n;
            stats.min = Some(stats.min.map_or(n, |v| v.min(n)));
            stats.max = Some(stats.max.map_or(n, |v| v.max(n)));
        }
    }
    if stats.numeric_count > 0 {
        stats.avg = Some(stats.sum / stats.numeric_count as f64);
    }
    stats
}

pub fn zoom_from_slider_offset(offset: u16, width: u16) -> u16 {
    let span = u32::from(width.saturating_sub(1).max(1));
    50 + ((150 * u32::from(offset).min(span) + span / 2) / span) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudioHit {
    Action(ActionId),
    RibbonTab(RibbonTabId),
    RibbonOverflow,
    NameBox,
    FormulaBar,
    CancelEdit,
    CommitEdit,
    DrawerItem(usize),
    DrawerResize,
    SheetTab(u32),
    SheetAdd,
    StatusStatsCopy,
    AutoFillHandle,
    FilterArrow { owner_idx: usize, col_id: u32 },
    OutlineToggle { is_row: bool, index: u32 },
    PopoverArea,
    PopoverItem(usize),
    FormatTab(usize),
    SheetPrev,
    SheetNext,
    ZoomSlider(Rect),
    ModalArea,
    ModalFilter,
    ModalItem(usize),
    ConfirmYes,
    ConfirmNo,
    Grid,
    Cell(CellCoord),
    ChartObject(usize),
    ChartHandle { chart: usize, handle: u8 },
    LinkCell(CellCoord),
    CommentBadge(CellCoord),
    PageBreakLine { is_row: bool, index: u32 },
    SelectAll,
    RowHeader(u32),
    ColumnHeader(u32),
    RowResize(u32),
    ColumnResize(u32),
    VerticalThumb,
    VerticalTrack,
    HorizontalThumb,
    HorizontalTrack,
}

/// Visible (sheet index, inclusive start, exclusive end) in grid-local device pixels.
/// Text rendering uses one pixel per terminal cell.
pub type AxisBand = (u32, u32, u32);
/// Projected in the renderer's grid-local units (device pixels or terminal cells).
/// Quadrants are ordered top-left, top-right, bottom-left, bottom-right.
#[derive(Debug)]
pub struct FreezeGeom<'a> {
    pub frozen_rows: u32,
    pub frozen_cols: u32,
    pub quadrants: [Rect; 4],
    pub rows: Vec<AxisBand>,
    pub cols: Vec<AxisBand>,
    merges: &'a [CellRange],
}

impl<'a> FreezeGeom<'a> {
    /// Pass the cell area without headers and metrics with hidden entries sized to zero.
    pub fn new(
        area: Rect,
        view: &'a SheetViewState,
        rows: &AxisMetrics,
        cols: &AxisMetrics,
    ) -> Self {
        fn project(
            axis: &AxisMetrics,
            start: u16,
            end: u16,
            frozen: u32,
            first: u32,
            max: u32,
        ) -> (Vec<AxisBand>, u16) {
            let mut bands = Vec::new();
            let mut pos = u32::from(start);
            let mut split = start;
            for (mut i, last) in [
                (1, frozen.min(max)),
                (first.max(frozen.saturating_add(1)), max),
            ] {
                let origin = axis.offset_of(i);
                let base = pos;
                while i <= last && pos < u32::from(end) {
                    let edge = axis.offset_of(i + 1);
                    if axis.size_of(i) == 0. {
                        i = axis.index_at(edge).max(i + 1);
                        continue;
                    }
                    let next = (base + (edge - origin).round() as u32).clamp(pos + 1, end.into());
                    bands.push((i, pos, next));
                    pos = next;
                    if i <= frozen {
                        split = pos as u16;
                    }
                    i += 1;
                }
            }
            (bands, split)
        }
        let FreezePane {
            rows: frozen_rows,
            cols: frozen_cols,
            ..
        } = view.freeze.unwrap_or_default();
        let (rows, y) = project(
            rows,
            area.y,
            area.bottom(),
            frozen_rows,
            view.top_row,
            CellCoord::MAX_ROW,
        );
        let (cols, x) = project(
            cols,
            area.x,
            area.right(),
            frozen_cols,
            view.left_col,
            CellCoord::MAX_COL,
        );
        let (left, right) = (x - area.x, area.right() - x);
        let (top, bottom) = (y - area.y, area.bottom() - y);
        Self {
            frozen_rows,
            frozen_cols,
            rows,
            cols,
            merges: &view.merges,
            quadrants: [
                Rect::new(area.x, area.y, left, top),
                Rect::new(x, area.y, right, top),
                Rect::new(area.x, y, left, bottom),
                Rect::new(x, y, right, bottom),
            ],
        }
    }

    pub fn hit_test(&self, col: u16, row: u16) -> Option<CellCoord> {
        let c = cell_at(&self.cols, &self.rows, col.into(), row.into())?;
        Some(merged(self.merges, c).start)
    }
    /// Visible extent of a cell or merge. Intersect with each quadrant for clipping.
    pub fn cell_rect(&self, coord: CellCoord) -> Option<Rect> {
        fn span(bands: &[AxisBand], first: u32, last: u32) -> Option<(u16, u16)> {
            let visible = &bands
                [bands.partition_point(|b| b.0 < first)..bands.partition_point(|b| b.0 <= last)];
            let start = visible.first()?.1;
            Some((start as u16, (visible.last()?.2 - start) as u16))
        }
        let r = merged(self.merges, coord);
        let (x, w) = span(&self.cols, r.start.col, r.end.col)?;
        let (y, h) = span(&self.rows, r.start.row, r.end.row)?;
        Some(Rect::new(x, y, w, h))
    }
}

fn cell_at(cols: &[AxisBand], rows: &[AxisBand], x: u32, y: u32) -> Option<CellCoord> {
    fn index(bands: &[AxisBand], p: u32) -> Option<u32> {
        let &(i, start, _) = bands.get(bands.partition_point(|b| b.2 <= p))?;
        (start <= p).then_some(i)
    }
    Some(CellCoord {
        col: index(cols, x)?,
        row: index(rows, y)?,
    })
}

#[derive(Debug, Default)]
pub struct GridGeom {
    pub axes: Option<(AxisMetrics, AxisMetrics, f32)>,
    pub merges: Vec<CellRange>,
    pub area: Rect,
    pub cell: (u16, u16),
    pub header_width: u32,
    pub header_height: u32,
    pub rows: Vec<AxisBand>,
    pub cols: Vec<AxisBand>,
    pub vertical: Option<ScrollbarGeom>,
    pub horizontal: Option<HorizontalScrollbarGeom>,
}
pub(super) fn merged(merges: &[CellRange], c: CellCoord) -> CellRange {
    merges
        .iter()
        .copied()
        .find(|r| super::popovers::contains(*r, c))
        .unwrap_or(CellRange::single(c))
}
impl GridGeom {
    pub fn hit_test(&self, col: u16, row: u16) -> Option<StudioHit> {
        use StudioHit::*;
        if !self.area.contains((col, row).into()) {
            return None;
        }
        let (w, h) = (u32::from(self.cell.0), u32::from(self.cell.1));
        let (x, y) = (
            u32::from(col - self.area.x) * w,
            u32::from(row - self.area.y) * h,
        );
        let hit = self.hit_test_pixel(x + w / 2, y + h / 2, w / 4, h / 4);
        // A pixel border is thinner than a terminal cell, so the one cell holding it
        // grabs it, and the header's last cell sizes rows only a cell tall.
        let border = |bands: &[AxisBand], p: u32, size: u32, min: u32| {
            let b = bands.iter().find(|b| p < b.2 && b.2 <= p + size)?;
            (b.2 - b.1 >= min).then_some(b.0)
        };
        let resize = match hit {
            _ if w < 2 || h < 2 => None,
            Some(ColumnHeader(_)) => border(&self.cols, x, w, w + 1).map(ColumnResize),
            Some(RowHeader(r)) if x >= w && x + w >= self.header_width => Some(RowResize(r)),
            Some(RowHeader(_)) => border(&self.rows, y, h, 2 * h).map(RowResize),
            _ => None,
        };
        resize.or(hit)
    }
    pub fn hit_test_pixel(
        &self,
        x: u32,
        y: u32,
        tolerance_x: u32,
        tolerance_y: u32,
    ) -> Option<StudioHit> {
        fn band(bands: &[AxisBand], p: u32, tol: u32) -> Option<(u32, bool)> {
            let &(i, start, end) = bands.get(bands.partition_point(|b| {
                if tol == 0 {
                    b.2 <= p
                } else {
                    b.2.saturating_add(tol) < p
                }
            }))?;
            (p >= start).then_some((i, tol > 0 && p.abs_diff(end) <= tol))
        }
        use StudioHit::*;
        match (x < self.header_width, y < self.header_height) {
            (true, true) => Some(SelectAll),
            (true, false) => {
                band(&self.rows, y, tolerance_y)
                    .map(|(r, b)| if b { RowResize(r) } else { RowHeader(r) })
            }
            (false, true) => band(&self.cols, x, tolerance_x).map(|(c, b)| {
                if b {
                    ColumnResize(c)
                } else {
                    ColumnHeader(c)
                }
            }),
            (false, false) => {
                cell_at(&self.cols, &self.rows, x, y).map(|c| Cell(merged(&self.merges, c).start))
            }
        }
    }
}

pub struct StudioUiState {
    pub view: SheetViewState,
    pub view_mode: ViewMode,
    pub selected_chart: Option<String>,
    /// Zero-based page index in the current preview.
    pub page_preview_page: usize,
    pub mode: EditMode,
    pub draft: String,
    pub focus: FocusArea,
    pub zoom: u16,
    pub show_formulas: bool,
    pub ribbon_tab: RibbonTabId,
    pub ribbon_full: Option<bool>,
    pub ribbon_collapsed: bool,
    pub formula_expanded: bool,
    pub drawer: Option<DrawerState>,
    pub point: Option<PointState>,
    pub autocomplete: Option<AutocompleteView>,
    pub trace: Option<TraceOverlay>,
    pub clipboard_marker: Option<ClipboardMarker>,
    pub autofill_preview: Option<AutoFillPreview>,
    pub autofill_option: Option<AutoFillOption>,
    pub format_painter: Option<FormatPainterState>,
    pub find_state: FindState,
    pub names_state: NamesState,
    pub modal: Option<ModalView>,
    pub keytips: Option<KeyTipView>,
    pub hangul: bool,
    pub mouse_captured: bool,
    pub files_dir: PathBuf,
    pub search_hits: Vec<crate::index::SearchHit>,
    pub file_query: Option<String>,
    pub file_entries: Vec<PathBuf>,
    pub tab_colors: BTreeMap<u32, StyleColor>,
    pub visible_sheets: Vec<SheetTabInfo>,
    pub array_ranges: Vec<(CellCoord, CellRange, bool)>,
}

impl Default for StudioUiState {
    fn default() -> Self {
        Self {
            view: SheetViewState::default(),
            view_mode: ViewMode::Normal,
            selected_chart: None,
            page_preview_page: 0,
            mode: EditMode::Ready,
            draft: String::new(),
            focus: FocusArea::Grid,
            zoom: 100,
            show_formulas: false,
            ribbon_tab: RibbonTabId::Home,
            ribbon_full: None,
            ribbon_collapsed: false,
            formula_expanded: false,
            drawer: None,
            point: None,
            autocomplete: None,
            trace: None,
            clipboard_marker: None,
            autofill_preview: None,
            autofill_option: None,
            format_painter: None,
            find_state: FindState::default(),
            names_state: NamesState::default(),
            modal: None,
            keytips: None,
            hangul: false,
            mouse_captured: true,
            files_dir: ".".into(),
            search_hits: vec![],
            file_query: None,
            file_entries: vec!["..".into()],
            tab_colors: Default::default(),
            visible_sheets: Vec::new(),
            array_ranges: Vec::new(),
        }
    }
}

impl StudioUiState {
    pub fn from_session(session: &WorkbookSession) -> Self {
        let pos = &session.position;
        let sheets = session.view_meta().sheets;
        let tab_colors = sheets
            .iter()
            .filter_map(|s| Some((s.sheet_id, s.tab_color.clone()?)))
            .collect();
        let meta = sheets
            .into_iter()
            .find(|s| s.sheet_id == pos.active_sheet_id)
            .unwrap();
        Self {
            view: SheetViewState {
                selection: pos.selection.clone(),
                top_row: pos.anchor.row,
                left_col: pos.anchor.col,
                ..meta.into()
            },
            tab_colors,
            visible_sheets: session.visible_sheets(),
            array_ranges: session.array_ranges(pos.active_sheet_id),
            ..Self::default()
        }
    }
}

/// Per-sheet overlays that change only with the workbook, kept across frames.
#[derive(Default)]
pub struct SheetOverlay {
    /// Session generation, sheet and page break view the overlays were read for.
    pub key: Option<(u64, u32, bool)>,
    pub cf: Arc<BTreeMap<CellCoord, EvaluatedCf>>,
    pub reviews: Arc<Vec<super::review_drawer::ReviewItem>>,
    pub links: Vec<HyperlinkInfo>,
    pub sparklines: Vec<(SparklineGroupInfo, SparklineAxes)>,
    pub charts: Vec<(ChartInfo, ChartDisplay)>,
    /// Read only for the page break view.
    pub page: Option<PageSetupInfo>,
}

impl SheetOverlay {
    /// The overlays of sheet `id`, and why conditional formatting could not be shown.
    pub fn load(session: &WorkbookSession, id: u32, page_break: bool) -> (Self, Option<String>) {
        let (cf, warning) = match session.evaluate_conditional_formats(id) {
            Ok(cf) => (cf, None),
            Err(e) => (
                BTreeMap::new(),
                Some(format!("Conditional formatting not shown: {e}")),
            ),
        };
        let sparklines = (session.sparklines(id).unwrap_or_default().into_iter())
            .filter_map(|g| Some((session.sparkline_axes(id, &g.id).ok()?, g)))
            .map(|(axes, g)| (g, axes))
            .collect();
        let charts = (session.charts(id).unwrap_or_default().into_iter())
            .map(|c| {
                let display = session.chart_display(id, &c.id).unwrap_or(ChartDisplay {
                    plot_visible_only: true,
                    data_labels: false,
                });
                (c, display)
            })
            .collect();
        let overlay = Self {
            key: Some((session.generation(), id, page_break)),
            cf: Arc::new(cf),
            reviews: Arc::new(
                super::review_drawer::collect_review_items(session, id).unwrap_or_default(),
            ),
            links: session.hyperlinks(id).unwrap_or_default(),
            sparklines,
            charts,
            page: page_break.then(|| session.page_setup(id).ok()).flatten(),
        };
        (overlay, warning)
    }
}

pub struct StudioFrameView<'a> {
    pub cf: Arc<BTreeMap<CellCoord, EvaluatedCf>>,
    pub reviews: Arc<Vec<super::review_drawer::ReviewItem>>,
    /// The studio's cached overlays; renderers read the session when absent.
    pub overlay: Option<&'a SheetOverlay>,
    pub session: &'a WorkbookSession,
    pub tab_colors: &'a BTreeMap<u32, StyleColor>,
    pub mdw: Option<f64>,
    pub resize: Option<(bool, u32, f64)>,
    pub phase: bool,
    pub ghost: Option<u32>,
    pub filter_index: usize,
    pub grid: &'a SheetGridData,
    pub active_sheet_id: u32,
    pub search_hits: &'a [crate::index::SearchHit],
    pub file_query: Option<&'a str>,
    pub hover: Option<(u16, u16)>,
    pub file_entries: &'a [PathBuf],
    pub visible_sheets: &'a [SheetTabInfo],
    pub array_ranges: &'a [(CellCoord, CellRange, bool)],
    pub view: &'a SheetViewState,
    pub view_mode: ViewMode,
    pub selected_chart: Option<&'a str>,
    pub page_preview_page: usize,
    pub mode: &'a EditMode,
    pub draft: &'a str,
    pub focus: FocusArea,
    pub zoom: u16,
    pub show_formulas: bool,
    pub ribbon_tab: RibbonTabId,
    pub ribbon_full: bool,
    pub ribbon_collapsed: bool,
    pub formula_bar_rows: u16,
    pub drawer: Option<DrawerState>,
    pub point: Option<&'a PointState>,
    pub autocomplete: Option<&'a AutocompleteView>,
    pub trace: Option<&'a TraceOverlay>,
    pub clipboard_marker: Option<&'a ClipboardMarker>,
    pub autofill_preview: Option<&'a AutoFillPreview>,
    pub autofill_option: Option<&'a AutoFillOption>,
    pub format_painter: Option<&'a FormatPainterState>,
    pub find_state: &'a FindState,
    pub names_state: &'a NamesState,
    pub modal: Option<&'a ModalView>,
    pub keytips: Option<&'a KeyTipView>,
    pub title: &'a str,
    pub is_dirty: bool,
    pub is_protected: bool,
    pub is_signed: bool,
    pub deferred_recalc: bool,
    pub external_status: ExternalChangeStatus,
    pub mouse_captured: bool,
    pub hangul: bool,
    pub stats: SelectionStats,
    pub undo_label: Option<&'a str>,
    pub redo_label: Option<&'a str>,
    pub toast: Option<(&'a str, ToastLevel)>,
    pub layout: StudioLayout,
    pub palette: &'a StudioPalette,
    pub styles: &'a SemanticStyles,
    pub actions: &'static ActionRegistry<ActionId, ActionScope>,
}

impl<'a> StudioFrameView<'a> {
    pub fn from_parts(
        session: &'a WorkbookSession,
        ui: &'a StudioUiState,
        layout: StudioLayout,
        palette: &'a StudioPalette,
        styles: &'a SemanticStyles,
    ) -> Self {
        Self::from_parts_with(session, ui, layout, palette, styles, None)
    }

    /// [`Self::from_parts`] reading conditional formats and comments from `overlay`.
    pub fn from_parts_with(
        session: &'a WorkbookSession,
        ui: &'a StudioUiState,
        layout: StudioLayout,
        palette: &'a StudioPalette,
        styles: &'a SemanticStyles,
        overlay: Option<&'a SheetOverlay>,
    ) -> Self {
        let id = session.position.active_sheet_id;
        let grid = session.active_grid(id).expect("active sheet");
        let (cf, reviews) = match overlay {
            Some(o) => (o.cf.clone(), o.reviews.clone()),
            None => (
                Arc::new(session.evaluate_conditional_formats(id).unwrap_or_default()),
                Arc::new(
                    super::review_drawer::collect_review_items(session, id).unwrap_or_default(),
                ),
            ),
        };
        Self {
            session,
            cf,
            reviews,
            overlay,
            mdw: None,
            resize: None,
            phase: false,
            ghost: None,
            filter_index: 0,
            tab_colors: &ui.tab_colors,
            grid,
            active_sheet_id: id,
            search_hits: &ui.search_hits,
            file_query: ui.file_query.as_deref(),
            hover: None,
            file_entries: &ui.file_entries,
            visible_sheets: &ui.visible_sheets,
            array_ranges: &ui.array_ranges,
            view: &ui.view,
            view_mode: ui.view_mode,
            selected_chart: ui.selected_chart.as_deref(),
            page_preview_page: ui.page_preview_page,
            mode: &ui.mode,
            draft: &ui.draft,
            focus: ui.focus,
            zoom: ui.zoom,
            show_formulas: ui.show_formulas,
            ribbon_tab: ui.ribbon_tab,
            ribbon_full: layout.ribbon_rows == 3,
            ribbon_collapsed: layout.ribbon_rows == 0,
            formula_bar_rows: layout.formula_rows,
            drawer: ui.drawer,
            point: ui.point.as_ref(),
            autocomplete: ui.autocomplete.as_ref(),
            trace: ui.trace.as_ref(),
            clipboard_marker: ui.clipboard_marker.as_ref(),
            autofill_preview: ui.autofill_preview.as_ref(),
            autofill_option: ui.autofill_option.as_ref(),
            format_painter: ui.format_painter.as_ref(),
            find_state: &ui.find_state,
            names_state: &ui.names_state,
            modal: ui.modal.as_ref(),
            keytips: ui.keytips.as_ref(),
            title: session.display_title(),
            is_dirty: session.is_dirty(),
            is_protected: session.is_protected(id),
            is_signed: session.is_signed(),
            deferred_recalc: session.deferred_recalc(),
            external_status: session.external_status(),
            mouse_captured: ui.mouse_captured,
            hangul: ui.hangul,
            stats: compute_selection_stats(grid, &ui.view, session.deferred_recalc()),
            undo_label: session.undo_label(),
            redo_label: session.redo_label(),
            toast: None,
            layout,
            palette,
            styles,
            actions: &ACTION_REGISTRY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_xlsx::CellData;
    #[test]
    fn frozen_quadrants_project_centers_and_merged_fragments() {
        let area = Rect::new(4, 2, 25, 10);
        let mut view = SheetViewState::from(SheetViewMeta {
            freeze: Some(FreezePane {
                rows: 2,
                cols: 1,
                top_left: Some(CellCoord { row: 8, col: 6 }),
            }),
            ..Default::default()
        });
        let rows = AxisMetrics::new(2., [(2, 0.)]);
        let cols = AxisMetrics::new(10., []);
        let g = FreezeGeom::new(area, &view, &rows, &cols);
        assert_eq!(g.quadrants[3], Rect::new(14, 4, 15, 8));
        for &(row, _, _) in &g.rows {
            for &(col, _, _) in &g.cols {
                let c = CellCoord { row, col };
                let r = g.cell_rect(c).unwrap();
                assert_eq!(g.hit_test(r.x + r.width / 2, r.y + r.height / 2), Some(c));
            }
        }
        assert_eq!(g.hit_test(29, 4), None);
        view.merges.push(CellRange {
            start: A1,
            end: CellCoord { row: 8, col: 6 },
        });
        let g = FreezeGeom::new(area, &view, &rows, &cols);
        assert_eq!(g.cell_rect(A1), Some(Rect::new(4, 2, 20, 4)));
        for q in g.quadrants {
            assert_eq!(g.hit_test(q.x, q.y), Some(A1));
        }
    }

    #[test]
    fn sparse_axes_skip_hidden_runs() {
        let last = CellCoord::MAX_ROW;
        let axis = AxisMetrics::new(
            20.,
            [
                (last, 30.),
                (2, 0.),
                (last - 1, 0.),
                (1, 0.),
                (4, 11.5),
                (6, 0.),
            ],
        );
        assert_eq!(axis.index_at(0.), 3);
        assert_eq!(axis.index_at(20.), 4);
        assert_eq!(axis.index_at(31.5), 5);
        assert_eq!(axis.index_at(51.5), 7);
        let px = axis.offset_of(last);
        assert_eq!(px, 20. * f64::from(last - 5) - 8.5);
        assert_eq!(axis.index_at(px - 0.5), last - 2);
        assert_eq!(axis.index_at(px), last);
        assert_eq!(axis.index_at(px + 29.5), last);
        assert_eq!(axis.size_of(last), 30.);
        assert_eq!(axis.overrides.len(), 6);
    }

    #[test]
    fn fractional_offsets_round_trip_at_default_row_boundaries() {
        for base in [19.2, 19.3, 12.8, 18.75] {
            let axis = AxisMetrics::new(base, [(1, 0.), (2, 0.), (5, base + 4.3)]);
            for i in [3, 4, 5, 6, 7, 9, 200, 230, CellCoord::MAX_ROW] {
                assert_eq!(axis.index_at(axis.offset_of(i)), i, "base {base}");
            }
        }
    }

    #[test]
    fn sparse_whole_sheet_statistics() {
        let last = CellCoord::new(CellCoord::MAX_ROW, CellCoord::MAX_COL).unwrap();
        let mut view = SheetViewState::default();
        view.selection.range = CellRange::new(A1, last);
        view.selection.additional.push(CellRange::single(A1));
        view.hidden_rows.insert(3);
        view.hidden_cols.insert(4);
        let mut grid = SheetGridData {
            name: "Test".into(),
            max_row: last.row,
            max_col: last.col,
            cells: BTreeMap::new(),
        };
        for (row, col, value, formula) in [
            (1, 1, CellValue::Number(2.), None),
            (1, 2, CellValue::Empty, None),
            (1, 3, CellValue::Text("3".into()), None),
            (3, 1, CellValue::Number(99.), None),
            (1, 4, CellValue::Number(99.), None),
            (
                last.row,
                last.col,
                CellValue::Number(4.),
                Some("A1*2".into()),
            ),
        ] {
            grid.cells.insert(
                (row, col),
                CellData {
                    coord: CellCoord { row, col },
                    value,
                    formula,
                    formula_hidden: false,
                    style_index: None,
                    num_fmt: None,
                    display: String::new(),
                },
            );
        }
        let s = compute_selection_stats(&grid, &view, false);
        assert_eq!(
            (s.sum, s.avg, s.count, s.min, s.max),
            (6., Some(3.), 3, Some(2.), Some(4.))
        );
        let stale = compute_selection_stats(&grid, &view, true);
        assert!(stale.has_stale_values);
        assert_eq!((stale.sum, stale.avg, stale.count), (2., Some(2.), 3));
        view.selection = CellSelection::single(CellCoord { row: 1, col: 3 });
        let text = compute_selection_stats(&grid, &view, false);
        assert_eq!(
            (text.count, text.sum, text.avg, text.min, text.max),
            (1, 0., None, None, None)
        );
        // Separate blocks scan their bounding rows once and count only selected cells.
        let b2 = CellCoord { row: 2, col: 2 };
        let mut unselected = grid.cells[&(1, 1)].clone();
        unselected.coord = b2;
        grid.cells.insert((2, 2), unselected);
        view.selection = CellSelection::single(A1);
        let c = |row| CellCoord { row, col: 3 };
        view.selection.additional.push(CellRange::new(c(1), c(2)));
        let multi = compute_selection_stats(&grid, &view, false);
        assert_eq!((multi.count, multi.sum), (2, 2.));
    }

    #[test]
    fn header_tolerances_never_steal_cell_hits() {
        use StudioHit::*;
        for h in [16u16, 19, 20] {
            let y = u32::from(h);
            let geom = GridGeom {
                area: Rect::new(4, 6, 20, 3),
                cell: (8, h),
                header_width: 40,
                header_height: y,
                rows: vec![(1, y, 2 * y), (2, 2 * y, 3 * y)],
                cols: vec![(1, 40, 112), (2, 112, 184)],
                ..Default::default()
            };
            assert_eq!(geom.hit_test(9, 7), Some(Cell(A1)));
            assert_eq!(geom.hit_test(4, 7), Some(RowHeader(1)));
            assert_eq!(geom.hit_test_pixel(1, 2 * y + 3, 1, 4), Some(RowResize(1)));
            assert_eq!(geom.hit_test_pixel(115, 2, 1, 4), Some(ColumnHeader(2)));
            assert_eq!(geom.hit_test_pixel(113, 2, 1, 4), Some(ColumnResize(1)));
            assert_eq!(
                geom.hit_test_pixel(113, 2 * y, 1, 4),
                Some(Cell(CellCoord { row: 2, col: 2 }))
            );
            assert_eq!(geom.hit_test(3, 7), None);
        }
    }

    #[test]
    fn terminal_cells_grab_pixel_borders() {
        use StudioHit::*;
        let mut geom = GridGeom {
            area: Rect::new(0, 0, 20, 6),
            cell: (10, 20),
            header_width: 40,
            header_height: 20,
            rows: vec![(1, 20, 40), (2, 40, 100)],
            cols: vec![(1, 40, 101), (2, 101, 170)],
            ..Default::default()
        };
        // Cell 10 holds the border at 101, though its center is 4 px away.
        assert_eq!(geom.hit_test(10, 0), Some(ColumnResize(1)));
        assert_eq!(geom.hit_test(11, 0), Some(ColumnHeader(2)));
        assert_eq!(geom.hit_test(0, 1), Some(RowHeader(1)));
        assert_eq!(geom.hit_test(3, 1), Some(RowResize(1)));
        assert_eq!(geom.hit_test(0, 3), Some(RowHeader(2)));
        assert_eq!(geom.hit_test(0, 4), Some(RowResize(2)));
        // Text cells are one pixel, so text hits keep their bands.
        geom.cell = (1, 1);
        geom.rows = vec![(1, 2, 3), (2, 3, 6)];
        geom.cols = vec![(1, 4, 10), (2, 10, 17)];
        geom.header_height = 2;
        geom.header_width = 4;
        assert_eq!(geom.hit_test(3, 2), Some(RowHeader(1)));
        assert_eq!(geom.hit_test(9, 0), Some(ColumnHeader(1)));
    }

    #[test]
    fn drawer_header_rows_match_titles_and_sheets_have_names() {
        use crate::studio::layout::drawer_header_rows;
        let session = WorkbookSession::blank().unwrap();
        let ui = StudioUiState::from_session(&session);
        let layout = StudioLayout::compute(Rect::new(0, 0, 80, 24), &ui);
        let styles = SemanticStyles::new(bitefoundry_theme::editorial_dark());
        let frame =
            StudioFrameView::from_parts(&session, &ui, layout, &StudioPalette::DARK, &styles);
        use DrawerKind::*;
        for kind in [Files, Sheets, Find, Names, Review] {
            let titles = frame.drawer_titles(kind).len() as u16;
            assert_eq!(drawer_header_rows(kind, true), titles);
            assert_eq!(drawer_header_rows(kind, false), titles + 1);
        }
        assert_eq!(frame.sheet_name(1), "Sheet1");
    }

    #[test]
    fn blank_frame_defaults_and_zoom() {
        let session = WorkbookSession::blank().unwrap();
        let ui = StudioUiState::from_session(&session);
        let layout = StudioLayout::compute(Rect::new(0, 0, 80, 24), &ui);
        let styles = SemanticStyles::new(bitefoundry_theme::editorial_dark());
        let frame =
            StudioFrameView::from_parts(&session, &ui, layout, &StudioPalette::DARK, &styles);
        assert_eq!(frame.title, "Untitled");
        assert_eq!(frame.grid.name, "Sheet1");
        assert_eq!(frame.visible_sheets.len(), 1);
        assert_eq!(frame.view.selection.active, A1);
        assert_eq!(
            (frame.zoom, frame.ribbon_tab, frame.mode),
            (100, RibbonTabId::Home, &EditMode::Ready)
        );
        assert_eq!(zoom_from_slider_offset(0, 0), 50);
        assert_eq!(zoom_from_slider_offset(5, 11), 125);
        assert_eq!(zoom_from_slider_offset(10, 11), 200);
    }
}
