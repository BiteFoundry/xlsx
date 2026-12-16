//! Formatting choices, painter, document-unit measurements and sheet controls.
use super::format_inspector::{
    font_families, style_patch, BorderPreset, Field, FormatInspector, NumberCategory,
};
pub use super::geom::{FormatPainterMode, FormatPainterState};
use crate::ops::{OpsError, StyleCache, WorkbookSession};
use bitefoundry_tui_mouse::{
    ClickTracker, DragDropOutcome, DragDropState, DropFeedback, DropPosition,
};
use bitefoundry_xlsx::{
    styles::{mdw_width_from_chars, mdw_width_from_px, px_from_mdw_width, row_pt_from_px},
    BorderEdge, BorderLineStyle, CellCoord, CellRange, FontStyle, HorizontalAlign, NormalFontSpec,
    PaneEdit, ResolvedStyle, SheetEdit, SheetViewMeta, SheetVisibility, StyleColor, VerticalAlign,
    WorkbookViewMeta, XlsxEdit,
};
use cosmic_text::{
    fontdb, Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, Weight, Wrap,
};
use ratatui::layout::{Position, Rect};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickPopoverKind {
    FontFamily,
    FontSize,
    FontColor,
    FillColor,
    Borders,
    NumberFormat,
    Alignment,
    FreezePanes,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuickItem {
    Family(String),
    Size(f64),
    Color(Option<StyleColor>),
    Border(BorderPreset),
    Number(NumberCategory),
    Horizontal(HorizontalAlign),
    Vertical(VerticalAlign),
    Wrap,
    FirstRow,
    FirstColumn,
    AtCell,
    Unfreeze,
}

#[derive(Debug)]
pub struct QuickPopover {
    pub kind: QuickPopoverKind,
    pub items: Vec<QuickItem>,
    pub selected: usize,
}

impl QuickPopover {
    pub fn new(kind: QuickPopoverKind, fonts: &FontSystem, recent: &[StyleColor]) -> Self {
        use NumberCategory as N;
        use QuickItem::*;
        use QuickPopoverKind::*;
        let items = match kind {
            FontFamily => font_families(fonts, "").into_iter().map(Family).collect(),
            FontSize => [8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72]
                .map(|pt| Size(pt as f64))
                .into(),
            FontColor | FillColor => std::iter::once(Color(None))
                .chain((0..12).map(|theme| Color(Some(StyleColor::Theme { theme, tint: None }))))
                .chain(
                    [
                        "000000", "FFFFFF", "C00000", "FF0000", "FFC000", "FFFF00", "92D050",
                        "00B050", "00B0F0", "0070C0", "002060", "7030A0",
                    ]
                    .map(|rgb| Color(Some(StyleColor::Rgb(format!("FF{rgb}"))))),
                )
                .chain(recent.iter().cloned().map(|c| Color(Some(c))))
                .collect(),
            Borders => [
                BorderPreset::None,
                BorderPreset::All,
                BorderPreset::Outline,
                BorderPreset::Bottom,
                BorderPreset::DoubleBottom,
            ]
            .map(Border)
            .into(),
            NumberFormat => [
                N::General,
                N::Number,
                N::Currency('₩'),
                N::Currency('$'),
                N::Currency('€'),
                N::Accounting('₩'),
                N::Percent,
                N::Date,
                N::Time,
                N::Scientific,
            ]
            .map(Number)
            .into(),
            Alignment => vec![
                Horizontal(HorizontalAlign::General),
                Horizontal(HorizontalAlign::Left),
                Horizontal(HorizontalAlign::Center),
                Horizontal(HorizontalAlign::Right),
                Vertical(VerticalAlign::Top),
                Vertical(VerticalAlign::Center),
                Vertical(VerticalAlign::Bottom),
                Wrap,
            ],
            FreezePanes => vec![FirstRow, FirstColumn, AtCell, Unfreeze],
        };
        Self {
            kind,
            items,
            selected: 0,
        }
    }
    pub fn navigate(&mut self, delta: isize) {
        if !self.items.is_empty() {
            self.selected =
                (self.selected as isize + delta).rem_euclid(self.items.len() as isize) as usize
        }
    }
    /// Apply to the same pending patch used by Ctrl+1, or return a pane edit.
    pub fn choose(
        &self,
        inspector: &mut FormatInspector,
        sheet_id: u32,
        active: CellCoord,
    ) -> Option<PaneEdit> {
        use QuickItem::*;
        match self.items.get(self.selected)?.clone() {
            Family(s) => inspector.set_family(s),
            Size(pt) => inspector.set_size(pt),
            Color(c) => inspector.set_color(self.kind == QuickPopoverKind::FillColor, c),
            Border(p) => inspector.border_preset(
                p,
                BorderEdge {
                    style: BorderLineStyle::Thin,
                    color: None,
                },
            ),
            Number(n) => inspector.set_number(n),
            Horizontal(h) => inspector.horizontal(h),
            Vertical(v) => inspector.vertical(v),
            Wrap => inspector.toggle(Field::Wrap),
            pane => {
                let (rows, cols) = match pane {
                    FirstRow => (1, 0),
                    FirstColumn => (0, 1),
                    AtCell => (active.row - 1, active.col - 1),
                    _ => (0, 0),
                };
                return Some(PaneEdit::Freeze {
                    sheet_id,
                    rows,
                    cols,
                });
            }
        }
        None
    }
}

#[derive(Default)]
pub struct FormatPainterController {
    clicks: ClickTracker,
    pub state: Option<FormatPainterState>,
}
impl FormatPainterController {
    pub fn click(&mut self, pos: Position, source_sheet_id: u32, source_range: CellRange) {
        let mode = if self.clicks.record(pos).is_double() {
            FormatPainterMode::Locked
        } else {
            FormatPainterMode::Once
        };
        self.state = Some(FormatPainterState {
            source_sheet_id,
            source_range,
            mode,
        })
    }
    pub fn cancel(&mut self) {
        self.clicks.reset();
        self.state = None
    }
    pub fn target(&mut self) -> Option<FormatPainterState> {
        let state = self.state?;
        if state.mode == FormatPainterMode::Once {
            self.cancel()
        }
        Some(state)
    }
}

pub fn plan_format_paint(
    session: &WorkbookSession,
    state: &FormatPainterState,
    dst_sheet_id: u32,
    dst_range: CellRange,
) -> Result<Vec<XlsxEdit>, OpsError> {
    let src = state.source_range;
    let id = state.source_sheet_id;
    let mut styles = StyleCache::default();
    let mut paint = |from: CellCoord, range| {
        let style = match session.active_grid(id) {
            Some(grid) => match grid.cells.get(&(from.row, from.col)) {
                Some(c) => styles.at(session.workbook(), c.style_index),
                None => styles.blank(session, id, from),
            },
            None => session
                .cell_style(id, from)
                .map_err(|e| OpsError::BadRequest(e.to_string()))?
                .into(),
        };
        Ok::<_, OpsError>(XlsxEdit::Format {
            sheet_id: dst_sheet_id,
            range,
            patch: style_patch(ResolvedStyle::clone(&style)),
        })
    };
    if src.is_single() {
        return Ok(vec![paint(src.start, dst_range)?]);
    }
    let mut edits = Vec::new();
    for row in dst_range.start.row..=dst_range.end.row {
        for col in dst_range.start.col..=dst_range.end.col {
            let from = CellCoord {
                row: src.start.row
                    + (row - dst_range.start.row) % (src.end.row - src.start.row + 1),
                col: src.start.col
                    + (col - dst_range.start.col) % (src.end.col - src.start.col + 1),
            };
            edits.push(paint(from, CellRange::single(CellCoord { row, col }))?);
        }
    }
    Ok(edits)
}

pub fn px_delta_to_col_width(width_px: f64, scale: f64, mdw: f64) -> f64 {
    mdw_width_from_px(width_px / scale, mdw)
}
pub fn px_delta_to_row_pt(height_px: f64, scale: f64) -> f64 {
    row_pt_from_px(height_px / scale)
}

/// Width and line box height in logical pixels at 96 dpi.
fn measure(fonts: &mut FontSystem, font: &FontStyle, text: &str, width: Option<f64>) -> (f64, f64) {
    let pt = if font.size_pt > 0. { font.size_pt } else { 11. };
    let px = pt * 96. / 72.;
    let line = px * 1.25;
    if fonts.db().faces().next().is_none() {
        use unicode_width::UnicodeWidthStr;
        return text.split('\n').fold((0., 0.), |(w, h), s| {
            let length = s.width() as f64 * 7. * pt / 11.;
            (
                w.max(length),
                h + line * width.map_or(1., |v| (length / v.max(1.)).ceil().max(1.)),
            )
        });
    }
    let mut buffer = Buffer::new_empty(Metrics::new(px as f32, line as f32));
    let attrs = Attrs::new()
        .family(Family::Name(&font.name))
        .weight(if font.bold {
            Weight::BOLD
        } else {
            Weight::NORMAL
        })
        .style(if font.italic {
            Style::Italic
        } else {
            Style::Normal
        });
    buffer.set_wrap(if width.is_some() {
        Wrap::WordOrGlyph
    } else {
        Wrap::None
    });
    buffer.set_size(width.map(|w| w.max(1.) as f32), None);
    buffer.set_text(text, &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    buffer
        .lines
        .iter()
        .filter_map(|l| l.layout_opt())
        .flatten()
        .fold((0., 0.), |(w, h), r| {
            let metrics = f64::from(r.max_ascent + r.max_descent);
            (
                w.max(r.w.into()),
                h + if metrics > 0. { metrics } else { line },
            )
        })
}

pub fn measure_mdw(fonts: &mut FontSystem, normal: &NormalFontSpec) -> f64 {
    let family = Family::Name(&normal.family);
    if fonts
        .db()
        .query(&fontdb::Query {
            families: &[family],
            ..Default::default()
        })
        .is_none()
    {
        return 7.;
    }
    let font = FontStyle {
        name: normal.family.clone(),
        size_pt: normal.size_pt,
        ..Default::default()
    };
    measure(fonts, &font, "0\n1\n2\n3\n4\n5\n6\n7\n8\n9", None).0
}

pub(super) fn contains(range: CellRange, c: CellCoord) -> bool {
    (range.start.row..=range.end.row).contains(&c.row)
        && (range.start.col..=range.end.col).contains(&c.col)
}

fn sheet_view(session: &WorkbookSession, sheet_id: u32) -> SheetViewMeta {
    session
        .view_meta()
        .sheets
        .into_iter()
        .find(|s| s.sheet_id == sheet_id)
        .unwrap_or_default()
}
const FILTER_ARROW_PX: f64 = 16.;
fn padding(sheet: &SheetViewMeta, c: CellCoord, indent: u32, mdw: f64) -> f64 {
    let arrow = sheet
        .auto_filters
        .iter()
        .any(|f| f.header_row_count > 0 && f.range.start.row == c.row && contains(f.range, c));
    5. + 3. * indent as f64 * mdw + if arrow { FILTER_ARROW_PX } else { 0. }
}

pub fn autofit_column_width(
    session: &WorkbookSession,
    fonts: &mut FontSystem,
    sheet_id: u32,
    col: u32,
) -> f64 {
    let mdw = measure_mdw(fonts, &session.normal_font_spec());
    let view = sheet_view(session, sheet_id);
    // A filter's header may be absent from the sparse cell map.
    let has_filter = view
        .auto_filters
        .iter()
        .any(|f| f.header_row_count > 0 && (f.range.start.col..=f.range.end.col).contains(&col));
    let mut width = if has_filter { 5. + FILTER_ARROW_PX } else { 0. };
    let mut styles = StyleCache::default();
    let mut sizes = HashMap::new();
    if let Some(grid) = session.active_grid(sheet_id) {
        for cell in grid
            .cells
            .values()
            .filter(|c| c.coord.col == col && !c.display.is_empty())
        {
            if view
                .merges
                .iter()
                .any(|m| m.start.col != m.end.col && contains(*m, cell.coord))
            {
                continue;
            }
            let style = styles.at(session.workbook(), cell.style_index);
            let w = *sizes
                .entry((cell.style_index, cell.display.as_str()))
                .or_insert_with(|| measure(fonts, &style.font, &cell.display, None).0);
            width = width.max(w + padding(&view, cell.coord, style.alignment.indent, mdw));
        }
    }
    if width == 0. {
        mdw_width_from_chars(8., mdw)
    } else {
        mdw_width_from_px(width.ceil(), mdw)
    }
}

pub fn autofit_row_height(
    session: &WorkbookSession,
    fonts: &mut FontSystem,
    sheet_id: u32,
    row: u32,
    col_widths_px: &BTreeMap<u32, f64>,
) -> f64 {
    let mdw = measure_mdw(fonts, &session.normal_font_spec());
    let view = sheet_view(session, sheet_id);
    let col_width = |c: &u32| {
        col_widths_px.get(c).copied().unwrap_or_else(|| {
            let width = view
                .col_widths
                .get(c)
                .copied()
                .unwrap_or_else(|| mdw_width_from_chars(8., mdw));
            px_from_mdw_width(width, mdw) as f64
        })
    };
    let mut height = 0f64;
    let mut styles = StyleCache::default();
    let mut sizes = HashMap::new();
    if let Some(grid) = session.active_grid(sheet_id) {
        for (_, cell) in grid.cells.range((row, 1)..=(row, CellCoord::MAX_COL)) {
            let c = cell.coord;
            let style = styles.at(session.workbook(), cell.style_index);
            let wrap = style.alignment.wrap_text.then(|| {
                let range = view
                    .merges
                    .iter()
                    .find(|m| m.start == c)
                    .copied()
                    .unwrap_or(CellRange::single(c));
                (range.start.col..=range.end.col)
                    .map(|col| col_width(&col))
                    .sum::<f64>()
                    - padding(&view, c, style.alignment.indent, mdw)
            });
            let key = (
                cell.style_index,
                cell.display.as_str(),
                wrap.map(f64::to_bits),
            );
            let h = *sizes
                .entry(key)
                .or_insert_with(|| measure(fonts, &style.font, &cell.display, wrap).1);
            height = height.max(h);
        }
    }
    if height == 0. {
        15.
    } else {
        row_pt_from_px(height + 2.)
    }
}

#[derive(Default)]
pub struct SheetTabDrag(pub DragDropState<u32, usize>);
impl SheetTabDrag {
    pub fn begin(&mut self, sheet: &SheetViewMeta, at: Position) {
        if sheet.visibility == SheetVisibility::Visible {
            self.0.begin_pending(sheet.sheet_id, &sheet.name, at)
        }
    }
    pub fn drag(&mut self, cursor: Position, target: Option<(&SheetViewMeta, Rect)>) {
        self.0.on_drag(cursor);
        self.0.set_feedback(
            target
                .filter(|(s, _)| s.visibility == SheetVisibility::Visible)
                .map(|(s, r)| {
                    DropFeedback::valid(DropPosition::Into(s.workbook_tab_index), r, &s.name)
                }),
        );
    }
    pub fn release(&mut self, cursor: Position) -> Option<XlsxEdit> {
        match self.0.on_up(cursor) {
            DragDropOutcome::Dropped { payload, target } => {
                Some(XlsxEdit::Sheet(SheetEdit::Reorder {
                    sheet_id: payload,
                    to_index: *target.target(),
                }))
            }
            _ => None,
        }
    }
}

pub fn add_sheet(name: String, after_sheet_id: Option<u32>) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::Add {
        name,
        after_sheet_id,
        sheet_id: None,
    })
}
pub fn duplicate_sheet(source_sheet_id: u32, new_name: String) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::Duplicate {
        source_sheet_id,
        new_name,
        sheet_id: None,
    })
}
pub fn rename_sheet(sheet_id: u32, new_name: String) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::Rename { sheet_id, new_name })
}
pub fn delete_sheet(sheet_id: u32) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::Delete { sheet_id })
}
pub fn hide_sheet(sheet_id: u32) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::SetVisibility {
        sheet_id,
        visibility: SheetVisibility::Hidden,
    })
}
pub fn unhide_candidates(view: &WorkbookViewMeta) -> impl Iterator<Item = &SheetViewMeta> {
    view.sheets
        .iter()
        .filter(|s| s.visibility == SheetVisibility::Hidden)
}
pub fn unhide_sheet(view: &WorkbookViewMeta, sheet_id: u32) -> Option<XlsxEdit> {
    unhide_candidates(view)
        .find(|s| s.sheet_id == sheet_id)
        .map(|_| {
            XlsxEdit::Sheet(SheetEdit::SetVisibility {
                sheet_id,
                visibility: SheetVisibility::Visible,
            })
        })
}
pub fn set_tab_color(sheet_id: u32, color: Option<StyleColor>) -> XlsxEdit {
    XlsxEdit::Sheet(SheetEdit::SetTabColor { sheet_id, color })
}

#[cfg(test)]
mod tests {
    use super::super::geom::A1;
    use super::*;
    use bitefoundry_xlsx::{
        CellValue, EditValue, FilterEdit, FilterOwner, MergeEdit,
        PatchField::{Clear, Set},
        StylePatch,
    };

    fn range(s: &str) -> CellRange {
        CellRange::parse(s).unwrap()
    }
    fn apply(s: &mut WorkbookSession, edits: &[XlsxEdit]) {
        s.apply_edits(edits, Default::default(), s.position.clone())
            .unwrap()
    }
    fn headless() -> FontSystem {
        FontSystem::new_with_locale_and_db("en-US".into(), fontdb::Database::new())
    }

    #[test]
    fn palette_choices_and_panes() {
        let fonts = headless();
        let mut i = FormatInspector::default();
        let mut pop = QuickPopover::new(QuickPopoverKind::FillColor, &fonts, &[]);
        pop.choose(&mut i, 1, A1);
        assert_eq!(i.patch.fill_color, Clear);
        pop.navigate(1);
        pop.choose(&mut i, 1, A1);
        assert_eq!(
            i.patch.fill_color,
            Set(StyleColor::Theme {
                theme: 0,
                tint: None
            })
        );
        let mut pop = QuickPopover::new(QuickPopoverKind::FreezePanes, &fonts, &[]);
        pop.navigate(-2);
        assert_eq!(
            pop.choose(&mut i, 1, range("C3").start),
            Some(PaneEdit::Freeze {
                sheet_id: 1,
                rows: 2,
                cols: 2
            })
        );
    }

    #[test]
    fn painter_click_modes_tile_both_axes_without_setting_values() {
        let mut s = WorkbookSession::blank().unwrap();
        let mut painter = FormatPainterController::default();
        let pos = Position::new(1, 1);
        let src = range("A1:B2");
        painter.click(pos, 1, src);
        assert_eq!(painter.target().unwrap().mode, FormatPainterMode::Once);
        assert!(painter.target().is_none());
        painter.click(pos, 1, src);
        painter.click(pos, 1, src);
        assert_eq!(painter.target().unwrap().mode, FormatPainterMode::Locked);
        apply(
            &mut s,
            &[
                XlsxEdit::Format {
                    sheet_id: 1,
                    range: range("A1"),
                    patch: StylePatch {
                        bold: Set(true),
                        ..Default::default()
                    },
                },
                XlsxEdit::Format {
                    sheet_id: 1,
                    range: range("B2"),
                    patch: StylePatch {
                        italic: Set(true),
                        ..Default::default()
                    },
                },
                XlsxEdit::Set {
                    sheet_id: 1,
                    coord: range("E5").start,
                    value: EditValue::Number(7.),
                },
            ],
        );
        let edits = plan_format_paint(&s, &painter.target().unwrap(), 1, range("C3:E5")).unwrap();
        assert!(edits.iter().all(|e| matches!(e, XlsxEdit::Format { .. })));
        apply(&mut s, &edits);
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(5, 5)].value,
            CellValue::Number(7.)
        );
        for addr in ["C3", "E3", "C5", "E5"] {
            assert!(s.cell_style(1, range(addr).start).unwrap().font.bold)
        }
        assert!(s.cell_style(1, range("D4").start).unwrap().font.italic);
        assert!(!s.cell_style(1, range("C4").start).unwrap().font.bold);
        painter.cancel();
        assert!(painter.target().is_none());
        painter.click(pos, 1, range("A1"));
        let target = range("C3:E5");
        let single = plan_format_paint(&s, &painter.target().unwrap(), 1, target).unwrap();
        assert!(matches!(single.as_slice(),[XlsxEdit::Format{range,..}] if *range==target));
    }

    #[test]
    fn sparse_fit_filter_arrow_wrapping_and_scaled_drag() {
        let mut s = WorkbookSession::blank().unwrap();
        let mut fonts = headless();
        assert_eq!(measure_mdw(&mut fonts, &s.normal_font_spec()), 7.);
        for scale in [0.5, 1.25, 2.] {
            assert_eq!(px_delta_to_col_width(61. * scale, scale, 7.), 8.7109375);
            assert_eq!(px_delta_to_row_pt(20. * scale, scale), 15.);
        }
        let text = |addr: &str, t: &str| XlsxEdit::Set {
            sheet_id: 1,
            coord: range(addr).start,
            value: EditValue::Text(t.into()),
        };
        apply(
            &mut s,
            &[
                text("A1", "x"),
                text("A2", "this merged text must not determine the width"),
                XlsxEdit::Merge(MergeEdit::Merge {
                    sheet_id: 1,
                    range: range("A2:B2"),
                    allow_data_loss: false,
                }),
                text("A5000", "12345678"),
                text("C1", "12345678"),
                text("D2", "x"),
                XlsxEdit::Format {
                    sheet_id: 1,
                    range: range("A5000"),
                    patch: StylePatch {
                        wrap_text: Set(true),
                        ..Default::default()
                    },
                },
                XlsxEdit::Filter(FilterEdit::Toggle {
                    sheet_id: 1,
                    owner: FilterOwner::Worksheet,
                    range: range("C1:D2"),
                }),
            ],
        );
        assert_eq!(autofit_column_width(&s, &mut fonts, 1, 1), 8.7109375);
        assert_eq!(
            autofit_column_width(&s, &mut fonts, 1, 4),
            mdw_width_from_px(21., 7.)
        );
        assert_eq!(
            autofit_column_width(&s, &mut fonts, 1, 3),
            mdw_width_from_px(77., 7.)
        );
        let height = |fonts: &mut FontSystem, w| {
            autofit_row_height(&s, fonts, 1, 5000, &BTreeMap::from([(1, w)]))
        };
        assert!(height(&mut fonts, 20.) > height(&mut fonts, 90.));
        let mut system = FontSystem::new();
        if let Some(name) = font_families(&system, "").first() {
            let normal = NormalFontSpec {
                family: name.clone(),
                size_pt: 11.,
            };
            assert!(measure_mdw(&mut system, &normal) > 0.);
            assert!(height(&mut system, 20.) > height(&mut system, 200.));
        }
    }

    #[test]
    fn sheet_drag_uses_workbook_indices_and_unhide_excludes_very_hidden() {
        let mut s = WorkbookSession::blank().unwrap();
        apply(
            &mut s,
            &[
                add_sheet("Hidden".into(), Some(1)),
                duplicate_sheet(2, "Third".into()),
                hide_sheet(2),
            ],
        );
        let mut view = s.view_meta();
        assert_eq!(unhide_candidates(&view).count(), 1);
        let mut drag = SheetTabDrag::default();
        let end = Position::new(12, 1);
        drag.begin(&view.sheets[0], Position::new(1, 1));
        drag.drag(end, Some((&view.sheets[2], Rect::new(10, 1, 6, 1))));
        let edit = drag.release(end).unwrap();
        assert_eq!(
            edit,
            XlsxEdit::Sheet(SheetEdit::Reorder {
                sheet_id: 1,
                to_index: 2
            })
        );
        apply(&mut s, &[edit]);
        assert_eq!(s.view_meta().sheets[2].sheet_id, 1);
        assert!(unhide_sheet(&view, 2).is_some());
        view.sheets[1].visibility = SheetVisibility::VeryHidden;
        assert_eq!(unhide_candidates(&view).count(), 0);
        assert!(unhide_sheet(&view, 2).is_none());
    }
}
