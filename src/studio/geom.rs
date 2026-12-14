use super::{
    actions::{ActionId, ActionScope, RibbonTabId, ACTION_REGISTRY},
    layout::StudioLayout,
};
use crate::ops::{ExternalChangeStatus, SheetTabInfo, WorkbookSession};
use bitefoundry_pixel_ui::StudioPalette;
use bitefoundry_theme::SemanticStyles;
use bitefoundry_tui_chrome::{
    ActionRegistry, ConfirmSpec, ContextMenuState, HelpModalConfig, ListModalState, PaletteState,
    PathInputState, ToastLevel,
};
use bitefoundry_tui_mouse::{HorizontalScrollbarGeom, ScrollbarGeom};
use bitefoundry_xlsx::{CellCoord, CellRange, CellValue, SheetGridData, SheetViewMeta};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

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
    pub row_heights: BTreeMap<u32, f64>,
    pub col_widths: BTreeMap<u32, f64>,
}
impl Default for SheetViewState {
    fn default() -> Self {
        Self::from(SheetViewMeta::default())
    }
}
impl From<SheetViewMeta> for SheetViewState {
    fn from(meta: SheetViewMeta) -> Self {
        let anchor = meta.top_left.filter(|c| c.is_valid()).unwrap_or(A1);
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
            row_heights: BTreeMap::new(),
            col_widths: BTreeMap::new(),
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

pub enum ModalView {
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
    for (&(r, c), cell) in &grid.cells {
        if !view.selection.contains(cell.coord)
            || view.hidden_rows.contains(&r)
            || view.hidden_cols.contains(&c)
        {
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
    SheetPrev,
    SheetNext,
    ZoomSlider(Rect),
    ModalArea,
    ModalItem(usize),
    ConfirmYes,
    ConfirmNo,
    Grid,
    Cell(CellCoord),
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
#[derive(Debug, Default)]
pub struct GridGeom {
    pub area: Rect,
    pub cell: (u16, u16),
    pub header_width: u32,
    pub header_height: u32,
    pub rows: Vec<AxisBand>,
    pub cols: Vec<AxisBand>,
    pub vertical: Option<ScrollbarGeom>,
    pub horizontal: Option<HorizontalScrollbarGeom>,
}
impl GridGeom {
    pub fn hit_test(&self, col: u16, row: u16) -> Option<StudioHit> {
        if !self.area.contains((col, row).into()) {
            return None;
        }
        let (w, h) = (u32::from(self.cell.0), u32::from(self.cell.1));
        self.hit_test_pixel(
            u32::from(col - self.area.x) * w + w / 2,
            u32::from(row - self.area.y) * h + h / 2,
            w / 4,
            h / 4,
        )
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
            (false, false) => Some(Cell(CellCoord {
                row: band(&self.rows, y, 0)?.0,
                col: band(&self.cols, x, 0)?.0,
            })),
        }
    }
}

pub struct StudioUiState {
    pub view: SheetViewState,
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
    pub modal: Option<ModalView>,
    pub keytips: Option<KeyTipView>,
    pub hangul: bool,
    pub mouse_captured: bool,
    pub files_dir: PathBuf,
    pub file_entries: Vec<PathBuf>,
    pub visible_sheets: Vec<SheetTabInfo>,
    pub array_ranges: Vec<(CellCoord, CellRange, bool)>,
}

impl Default for StudioUiState {
    fn default() -> Self {
        Self {
            view: SheetViewState::default(),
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
            modal: None,
            keytips: None,
            hangul: false,
            mouse_captured: true,
            files_dir: ".".into(),
            file_entries: vec!["..".into()],
            visible_sheets: Vec::new(),
            array_ranges: Vec::new(),
        }
    }
}

impl StudioUiState {
    pub fn from_session(session: &WorkbookSession) -> Self {
        let pos = &session.position;
        let meta = session
            .view_meta()
            .sheets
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
            visible_sheets: session.visible_sheets(),
            array_ranges: session.array_ranges(pos.active_sheet_id),
            ..Self::default()
        }
    }
}

pub struct StudioFrameView<'a> {
    pub grid: &'a SheetGridData,
    pub active_sheet_id: u32,
    pub file_entries: &'a [PathBuf],
    pub visible_sheets: &'a [SheetTabInfo],
    pub array_ranges: &'a [(CellCoord, CellRange, bool)],
    pub view: &'a SheetViewState,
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
        let id = session.position.active_sheet_id;
        let grid = session.active_grid(id).expect("active sheet");
        Self {
            grid,
            active_sheet_id: id,
            file_entries: &ui.file_entries,
            visible_sheets: &ui.visible_sheets,
            array_ranges: &ui.array_ranges,
            view: &ui.view,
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
