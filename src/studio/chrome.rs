//! Region-local pixels and absolute terminal hits share a single cell layout.
use super::{
    actions::{ActionId, RibbonTabId, QUICK_ACCESS},
    geom::{zoom_from_slider_offset, DrawerKind, EditMode, FocusArea, StudioFrameView, StudioHit},
    LabelCache,
};
use crate::ops::{self, ExternalChangeStatus};
use bitefoundry_pixel_ui::{cell_pixels, ui_font_px, DrawCtx, PxRect, Rgba, Toast, UiFontRole};
use bitefoundry_tui_chrome::{middle_truncate, Editor};
use bitefoundry_tui_mouse::{visual_row_count, wrapped_click_to_byte_offset, HitMap};
use cosmic_text::Attrs;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

mod left_rail;
mod sheet_tabs;
mod top_status;

pub use left_rail::file_drawer_entries;

struct Chrome<'a, 'b> {
    ctx: &'a mut DrawCtx<'b>,
    labels: LabelCache<'a>,
    area: Rect,
    cell: (u16, u16),
    hits: &'a mut HitMap<StudioHit>,
}

fn columns(row: &mut Rect, width: u16) -> Rect {
    let span = Rect {
        width: width.min(row.width),
        ..*row
    };
    row.x = span.right();
    row.width -= span.width;
    span
}

fn trailing(row: &mut Rect, width: u16) -> Rect {
    let width = width.min(row.width);
    row.width -= width;
    Rect::new(row.right(), row.y, width, row.height)
}

fn rows(area: &mut Rect, height: u16) -> Rect {
    let band = Rect {
        height: height.min(area.height),
        ..*area
    };
    area.y = band.bottom();
    area.height -= band.height;
    band
}

impl Chrome<'_, '_> {
    fn px(&self, r: Rect) -> PxRect {
        cell_pixels(r, self.area, self.cell)
    }

    fn size(&self, role: UiFontRole) -> f32 {
        ui_font_px(self.cell, role, self.cell.1.into()) as f32
    }

    fn width(&mut self, text: &str, role: UiFontRole) -> u16 {
        let size = self.size(role);
        let (cache, font_gen) = (&mut *self.labels.0, self.labels.1);
        let advance = self
            .ctx
            .measure_text_cached(cache, font_gen, text, size, Attrs::new());
        (advance / f32::from(self.cell.0)).ceil() as u16
    }

    fn center(&mut self, r: Rect, text: &str, color: Rgba, role: UiFontRole) {
        let [x, y, w, h] = self.px(r);
        let size = self.size(role);
        let (cache, font_gen) = (&mut *self.labels.0, self.labels.1);
        let advance = self
            .ctx
            .measure_text_cached(cache, font_gen, text, size, Attrs::new());
        let pad = ((w - advance) / 2.).max(0.).floor();
        let rect = [x + pad, y, w - pad, h];
        self.ctx
            .draw_text_cached(cache, font_gen, text, rect, size, color, Attrs::new());
    }

    fn label(&mut self, r: Rect, text: &str, color: Rgba) {
        self.center(r, text, color, UiFontRole::Primary);
    }

    fn fill(&mut self, r: Rect, color: Rgba) {
        self.ctx.surf.fill_rect(self.px(r), color);
    }

    fn pill(&mut self, r: Rect, color: Rgba) {
        let [x, y, w, h] = self.px(r);
        let pad = ((h - f32::from(self.cell.1) * 1.4) / 2.).max(1.);
        self.ctx
            .surf
            .fill_rounded_rect([x + 1., y + pad, w - 2., h - 2. * pad], h * 0.2, color);
    }

    fn line(&mut self, r: Rect, active: bool) {
        let [x, y, w, h] = self.px(r);
        let p = self.ctx.palette;
        let (weight, color) = if active {
            (2., p.accent)
        } else {
            (1., p.hairline)
        };
        self.ctx
            .surf
            .fill_rect([x, y + h - weight, w, weight], color);
    }

    fn action(&mut self, r: Rect, id: ActionId, view: &StudioFrameView<'_>) -> Option<Rgba> {
        use ActionId::*;
        let enabled = match id {
            EditUndo => view.undo_label.is_some(),
            EditRedo => view.redo_label.is_some(),
            ViewZoomIn => view.zoom < 200,
            ViewZoomOut => view.zoom > 50,
            _ => true,
        };
        let p = self.ctx.palette;
        if !enabled {
            return None;
        }
        self.hits.push(r, StudioHit::Action(id));
        let checked = match id {
            FormulaToggleShow => view.show_formulas,
            ViewToggleHangul => view.hangul,
            ViewToggleMouseCapture => view.mouse_captured,
            ViewToggleFilesDrawer => view.drawer.is_some_and(|d| d.kind == DrawerKind::Files),
            ViewToggleSheetsDrawer => view.drawer.is_some_and(|d| d.kind == DrawerKind::Sheets),
            _ => false,
        };
        if checked {
            self.pill(r, p.accent_soft);
            Some(p.accent)
        } else {
            Some(p.ink)
        }
    }

    // Small line icons keep rail and quick-access controls independent of symbol fonts.
    fn icon(&mut self, r: Rect, id: ActionId, color: Rgba) {
        use ActionId::*;
        let [x, y, w, h] = self.px(r);
        let unit = (self.size(UiFontRole::Primary).min(w - 3.).min(h - 3.)) / 12.;
        let point = |a: f32, b: f32| [x + w / 2. + (a - 6.) * unit, y + h / 2. + (b - 6.) * unit];
        let mut path = |points: &[(u8, u8)]| {
            for pair in points.windows(2) {
                let at = |(a, b)| point(f32::from(a), f32::from(b));
                self.ctx
                    .surf
                    .draw_line(at(pair[0]), at(pair[1]), 1.25 * unit, color);
            }
        };
        match id {
            FileSave => {
                path(&[(1, 1), (9, 1), (11, 3), (11, 11), (1, 11), (1, 1)]);
                path(&[(3, 11), (3, 7), (9, 7), (9, 11)]);
                path(&[(4, 1), (4, 4), (8, 4), (8, 1)]);
            }
            EditUndo | EditRedo => {
                let (a, b) = if id == EditUndo { (1, 4) } else { (11, 8) };
                path(&[(b, 1), (a, 4), (b, 7)]);
                path(
                    &[(1, 4), (8, 4), (10, 5), (11, 7), (10, 10), (8, 11), (4, 11)]
                        .map(|(x, y)| if id == EditRedo { (12 - x, y) } else { (x, y) }),
                );
            }
            FileOpen | ViewToggleFilesDrawer => {
                path(&[(1, 10), (1, 2), (5, 2), (7, 4), (11, 4), (11, 10), (1, 10)]);
                path(&[(1, 6), (11, 6)]);
            }
            ReviewDrawer => path(&[
                (1, 1),
                (11, 1),
                (11, 8),
                (6, 8),
                (3, 11),
                (3, 8),
                (1, 8),
                (1, 1),
            ]),
            ViewToggleSheetsDrawer => {
                path(&[(1, 1), (11, 1), (11, 11), (1, 11), (1, 1)]);
                path(&[(1, 4), (11, 4)]);
                path(&[(1, 8), (11, 8)]);
                path(&[(5, 4), (5, 11)]);
            }
            _ => unreachable!(),
        }
    }
}

pub fn render_top(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    if area.is_empty() {
        return None;
    }
    let mut bar = Chrome {
        ctx,
        labels,
        area,
        cell,
        hits,
    };
    let mut rest = area;
    let layout = view.layout;
    let title = rows(&mut rest, layout.title_rows);
    // A collapsed ribbon shows its keytips in the title row while a leader is down.
    if layout.ribbon_rows == 0 && view.keytips.and_then(|k| k.leader).is_some() {
        bar.ribbon(title, view);
    } else {
        bar.title(title, view);
    }
    if layout.ribbon_rows > 0 {
        bar.ribbon(rows(&mut rest, layout.ribbon_rows), view);
    }
    if layout.formula_rows > 0 {
        return bar.formula(rows(&mut rest, layout.formula_rows), view, editor);
    }
    None
}

pub fn render_left(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    let mut bar = Chrome {
        ctx,
        labels,
        area,
        cell,
        hits,
    };
    let mut drawer = area;
    bar.rail(columns(&mut drawer, view.layout.rail_cols), view);
    if !drawer.is_empty() {
        bar.drawer(drawer, view, true);
    }
}

/// Paint on the surface supplied by composite_overlay, after registering grid hits.
pub fn render_drawer_overlay(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    Chrome {
        ctx,
        labels,
        area,
        cell,
        hits,
    }
    .drawer(area, view, false);
}

pub fn render_sheet_tabs(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    Chrome {
        ctx,
        labels,
        area,
        cell,
        hits,
    }
    .tabs(view);
}

pub fn render_status(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    Chrome {
        ctx,
        labels,
        area,
        cell,
        hits,
    }
    .status(view);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ops::{SheetTabInfo, WorkbookSession},
        studio::{
            geom::{DrawerState, KeyTipView, StudioUiState},
            layout::StudioLayout,
            StudioFonts,
        },
    };
    use bitefoundry_pixel_ui::{PixelSurface, StudioPalette};
    use bitefoundry_theme::SemanticStyles;
    use bitefoundry_tui_chrome::ToastLevel;
    use ActionId::*;
    use StudioHit::*;

    const CELL: (u16, u16) = (8, 18);

    fn frame(w: u16, h: u16, kind: DrawerKind, test: impl FnOnce(StudioFrameView<'_>)) {
        let session = WorkbookSession::blank().unwrap();
        let mut ui = StudioUiState::from_session(&session);
        ui.drawer = Some(DrawerState::new(kind));
        let layout = StudioLayout::compute(Rect::new(3, 5, w, h), &ui);
        let styles = SemanticStyles::new(bitefoundry_theme::editorial_dark());
        test(StudioFrameView::from_parts(
            &session,
            &ui,
            layout,
            &StudioPalette::DARK,
            &styles,
        ));
    }

    fn paint(
        fonts: &mut StudioFonts,
        area: Rect,
        render: impl FnOnce(&mut DrawCtx<'_>, LabelCache<'_>, &mut HitMap<StudioHit>),
    ) -> (HitMap<StudioHit>, Vec<u8>) {
        let w = u32::from(area.width * CELL.0);
        let h = u32::from(area.height * CELL.1);
        let mut rgba = vec![0; (w * h * 4) as usize];
        let mut surf = PixelSurface::new(&mut rgba, w, h);
        let mut ctx = DrawCtx {
            surf: &mut surf,
            palette: &StudioPalette::DARK,
            fonts: &mut fonts.fonts,
            swash: &mut fonts.swash,
        };
        let mut hits = HitMap::new();
        render(&mut ctx, (&mut fonts.text_cache, fonts.font_gen), &mut hits);
        let pixels = rgba.as_chunks::<4>().0;
        assert!(pixels.iter().any(|px| *px != pixels[0]));
        for (rect, _) in hits.entries() {
            assert!(!rect.is_empty());
            assert_eq!(rect.intersection(area), *rect);
        }
        (hits, rgba)
    }

    fn top(
        fonts: &mut StudioFonts,
        view: &StudioFrameView<'_>,
        editor: &mut Editor,
    ) -> (HitMap<StudioHit>, Option<(u16, u16)>) {
        let area = view.layout.top;
        let mut cursor = None;
        let (hits, _) = paint(fonts, area, |ctx, labels, hits| {
            cursor = render_top(ctx, labels, area, CELL, view, editor, hits);
        });
        for (i, (r, _)) in hits.entries().iter().enumerate() {
            assert!(hits.entries()[..i]
                .iter()
                .all(|(other, _)| !r.intersects(*other)));
        }
        (hits, cursor)
    }

    #[test]
    fn breakpoints_render_only_visible_enabled_targets() {
        let mut fonts = StudioFonts::default();
        for (w, h) in [(80, 24), (100, 30), (120, 36), (160, 45), (200, 60)] {
            frame(w, h, DrawerKind::Files, |mut view| {
                let layout = view.layout;
                let mut editor = Editor::default();
                let (hits, cursor) = top(&mut fonts, &view, &mut editor);
                assert_eq!(cursor, None);
                assert!(hits
                    .find_rect(|t| matches!(
                        t,
                        Action(EditUndo | EditRedo) | CancelEdit | CommitEdit
                    ))
                    .is_none());
                assert!(hits.find_rect(|t| *t == Action(FileSave)).is_some());
                view.title = "국제 회계 보고서 · Annual consolidated financial statements.xlsx";
                view.is_dirty = true;
                view.is_protected = true;
                view.is_signed = true;
                view.external_status = ExternalChangeStatus::Modified;
                view.deferred_recalc = true;
                view.undo_label = Some("Edit");
                view.ribbon_tab = RibbonTabId::View;
                view.keytips = Some(&KeyTipView { leader: Some('W') });
                let (hits, _) = top(&mut fonts, &view, &mut editor);
                assert!(hits.find_rect(|t| *t == Action(EditUndo)).is_some());
                if w == 80 {
                    assert!(hits.find_rect(|t| *t == RibbonOverflow).is_some());
                    assert!(hits.find_rect(|t| *t == Action(ViewHelp)).is_none());
                }
                let (left, _) = paint(&mut fonts, layout.left, |ctx, labels, hits| {
                    render_left(ctx, labels, layout.left, CELL, &view, hits)
                });
                assert!(left
                    .find_rect(|t| *t == Action(ViewToggleFilesDrawer))
                    .is_some());
                if layout.drawer_overlay.is_none() {
                    let edge = left.find_rect(|t| *t == DrawerResize).unwrap();
                    assert_eq!((edge.width, edge.right()), (1, layout.left.right()));
                    assert!(left.find_rect(|t| *t == DrawerItem(0)).is_some());
                }
                let (tabs, _) = paint(&mut fonts, layout.sheet_tabs, |ctx, labels, hits| {
                    render_sheet_tabs(ctx, labels, layout.sheet_tabs, CELL, &view, hits)
                });
                assert_eq!(
                    tabs.entries().iter().map(|e| e.1).collect::<Vec<_>>(),
                    [
                        Action(ViewToggleSheetsDrawer),
                        StudioHit::SheetAdd,
                        SheetTab(view.active_sheet_id)
                    ]
                );
                view.mouse_captured = false;
                view.stats.has_stale_values = true;
                view.hangul = true;
                if w == 100 {
                    view.toast = Some(("Saved", ToastLevel::Success));
                }
                let (status, _) = paint(&mut fonts, layout.status, |ctx, labels, hits| {
                    render_status(ctx, labels, layout.status, CELL, &view, hits)
                });
                assert_eq!(
                    status.find_rect(|t| *t == StatusStatsCopy).is_some(),
                    view.toast.is_none()
                );
                assert!(status.entries().iter().all(|(_, target)| matches!(
                    target,
                    Action(ViewToggleHangul | ViewZoomOut | ViewZoomReset | ViewZoomIn)
                        | StatusStatsCopy
                        | ZoomSlider(_)
                )));
                assert!(status
                    .find_rect(|t| *t == Action(ViewToggleHangul))
                    .is_some());
            });
        }
    }

    #[test]
    fn overlay_blocks_grid_below_items_and_empty_space() {
        frame(80, 24, DrawerKind::Sheets, |view| {
            let area = view.layout.drawer_overlay.unwrap();
            let (hits, _) = paint(&mut StudioFonts::default(), area, |ctx, labels, hits| {
                hits.push(area, Grid);
                render_drawer_overlay(ctx, labels, area, CELL, &view, hits);
            });
            assert_eq!(hits.entries()[1], (area, ModalArea));
            let item = hits.find_rect(|t| *t == DrawerItem(0)).unwrap();
            assert_eq!(hits.hit_ref(item.x, item.y), Some(&DrawerItem(0)));
            assert_eq!(hits.hit_ref(area.x, area.bottom() - 1), Some(&ModalArea));
            assert!(hits.find_rect(|t| *t == DrawerResize).is_none());
        });
    }

    #[test]
    fn tab_window_tracks_active_sheet_and_excludes_fully_folded_tabs() {
        let sheets: Vec<_> = (1..=20)
            .map(|sheet_id| SheetTabInfo {
                sheet_id,
                name: format!("월별 결산 {sheet_id}"),
            })
            .collect();
        frame(80, 24, DrawerKind::Sheets, |view| {
            let view = StudioFrameView {
                visible_sheets: &sheets,
                active_sheet_id: 16,
                ..view
            };
            let area = view.layout.sheet_tabs;
            let (hits, _) = paint(&mut StudioFonts::default(), area, |ctx, labels, hits| {
                render_sheet_tabs(ctx, labels, area, CELL, &view, hits)
            });
            for target in [SheetPrev, SheetNext, SheetTab(16)] {
                assert!(hits.find_rect(|t| *t == target).is_some());
            }
            assert!(hits.find_rect(|t| matches!(t, SheetTab(1 | 20))).is_none());
        });
    }

    #[test]
    fn formula_cursor_follows_visual_rows_clicks_and_focus() {
        let mut fonts = StudioFonts::default();
        let wrapped = "가".repeat(60);
        frame(120, 36, DrawerKind::Sheets, |mut view| {
            let mut editor = Editor::default();
            view.focus = FocusArea::FormulaBar;
            view.draft = "=가\n한글";
            editor.caret = "=가\n".len();
            let (hits, cursor) = top(&mut fonts, &view, &mut editor);
            let r = hits.find_rect(|t| *t == FormulaBar).unwrap();
            assert_eq!(cursor, Some((r.x, r.y + 1)));
            assert_eq!(editor.width(), r.width);
            for text in ["=1\n둘\n셋", wrapped.as_str()] {
                let view = StudioFrameView {
                    draft: text,
                    cf: view.cf.clone(),
                    reviews: view.reviews.clone(),
                    ..view
                };
                editor.caret = text.len();
                let (_, cursor) = top(&mut fonts, &view, &mut editor);
                let (x, y) = cursor.unwrap();
                assert_eq!(y, r.y + 1);
                editor.click(text, r, x, y, true);
                assert_eq!(editor.caret, text.len());
                assert!(editor.vertical(text, false));
            }
            view.draft = "B3";
            editor.caret = 2;
            view.focus = FocusArea::NameBox;
            let (hits, cursor) = top(&mut fonts, &view, &mut editor);
            let name = hits.find_rect(|t| *t == NameBox).unwrap();
            assert_eq!(cursor, Some((name.x + 2, name.y)));
            for focus in [FocusArea::Grid, FocusArea::Modal] {
                view.focus = focus;
                assert_eq!(top(&mut fonts, &view, &mut editor).1, None);
            }
        });
    }

    #[test]
    fn hidden_formula_is_blank_and_single_line_edit_uses_the_draft() {
        use bitefoundry_xlsx::{CellData, CellValue, SheetGridData};
        let mut fonts = StudioFonts::default();
        frame(80, 24, DrawerKind::Sheets, |view| {
            let area = view.layout.top;
            let mut editor = Editor::default();
            let mut render = |frame: &StudioFrameView<'_>| {
                paint(&mut fonts, area, |ctx, labels, hits| {
                    let cursor = render_top(ctx, labels, area, CELL, frame, &mut editor, hits);
                    assert_eq!(cursor, None);
                })
                .1
            };
            let blank = render(&view);
            let data = CellData {
                coord: view.view.selection.active,
                formula: Some("1+1".into()),
                formula_hidden: true,
                value: CellValue::Number(2.),
                display: "2".into(),
                style_index: None,
                num_fmt: None,
            };
            let mut grid = SheetGridData {
                name: "Sheet1".into(),
                cells: [((1, 1), data)].into(),
                max_col: 1,
                max_row: 1,
            };
            let masked = render(&StudioFrameView {
                cf: view.cf.clone(),
                reviews: view.reviews.clone(),
                grid: &grid,
                ..view
            });
            assert!(blank == masked);
            grid.cells.get_mut(&(1, 1)).unwrap().formula_hidden = false;
            let mut view = StudioFrameView {
                grid: &grid,
                ..view
            };
            assert!(render(&view) != blank);
            view.focus = FocusArea::FormulaBar;
            view.draft = "=가";
            editor.caret = view.draft.len();
            let (hits, cursor) = top(&mut fonts, &view, &mut editor);
            let field = hits.find_rect(|t| *t == FormulaBar).unwrap();
            assert_eq!(cursor, Some((field.x + 3, field.y)));
            for target in [CancelEdit, CommitEdit] {
                assert!(hits.find_rect(|t| *t == target).is_some());
            }
        });
    }

    #[test]
    fn slider_pixels_round_trip_at_every_hit_column() {
        let mut fonts = StudioFonts::default();
        frame(160, 45, DrawerKind::Sheets, |mut view| {
            let area = view.layout.status;
            let mut previous = None;
            for zoom in (50..=200).step_by(10) {
                view.zoom = zoom;
                let (hits, rgba) = paint(&mut fonts, area, |ctx, labels, hits| {
                    render_status(ctx, labels, area, CELL, &view, hits)
                });
                let track = hits.find_rect(|t| matches!(t, ZoomSlider(_))).unwrap();
                assert_eq!(*previous.get_or_insert(track), track);
                let offset = (0..track.width)
                    .find(|&i| zoom_from_slider_offset(i, track.width) == zoom)
                    .unwrap();
                let col = track.x + offset;
                assert_eq!(hits.hit(col, track.y), Some(ZoomSlider(track)));
                let x = (col - area.x) * CELL.0 + CELL.0 / 2;
                let y = area.height * CELL.1 / 2;
                let i = 4 * (usize::from(y) * usize::from(area.width * CELL.0) + usize::from(x));
                assert_eq!(rgba[i..i + 4], view.palette.surface_elevated);
                assert_eq!(
                    hits.find_rect(|t| *t == Action(ViewZoomOut)).is_some(),
                    zoom > 50
                );
                assert_eq!(
                    hits.find_rect(|t| *t == Action(ViewZoomIn)).is_some(),
                    zoom < 200
                );
            }
        });
    }
}
