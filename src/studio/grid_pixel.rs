use super::geom::{
    AxisBand, AxisMetrics, EditMode, FocusArea, GridGeom, StudioFrameView, StudioHit,
};
use bitefoundry_pixel_ui::{DrawCtx, OverlayScrollbars, PxRect, Rgba, ScrollbarAxisState};
use bitefoundry_tui_chrome::Editor;
use bitefoundry_tui_mouse::{HitMap, HorizontalScrollbarGeom, ScrollbarGeom};
use bitefoundry_xlsx::{col_to_letters, CellCoord, CellData, CellRange, CellValue, SheetGridData};
use cosmic_text::{Attrs, Family};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet};
use unicode_width::UnicodeWidthStr;

#[allow(clippy::too_many_arguments)]
pub fn render_grid(
    ctx: &mut DrawCtx<'_>,
    area: Rect,
    cell: (u16, u16),
    safe_height: u32,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    geom: &mut GridGeom,
    scroll_state: (ScrollbarAxisState, ScrollbarAxisState),
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    if area.is_empty() || cell.0 == 0 || cell.1 == 0 || safe_height == 0 {
        *geom = GridGeom::default();
        return None;
    }
    let width = ctx
        .surf
        .width()
        .min(u32::from(area.width) * u32::from(cell.0));
    let height = safe_height
        .min(ctx.surf.height())
        .min(u32::from(area.height) * u32::from(cell.1));
    let density = (f64::from(cell.0) / 10.)
        .min(f64::from(cell.1) / 20.)
        .max(1.);
    let scale = density * f64::from(view.zoom) / 100.;
    let state = view.view;
    geom.area = area;
    geom.cell = cell;
    geom.header_height = height.min((22. * density).round() as u32);
    let rows = Axis {
        base: 20.,
        sizes: &state.row_heights,
        hidden: &state.hidden_rows,
        first: state.top_row,
        last: CellCoord::MAX_ROW,
    };
    let cols = Axis {
        base: 72.,
        sizes: &state.col_widths,
        hidden: &state.hidden_cols,
        first: state.left_col,
        last: CellCoord::MAX_COL,
    };
    let viewport_rows = rows.project(geom.header_height, height, scale, &mut geom.rows);
    let digits = geom.rows.last().map_or(1, |b| b.0.ilog10() + 1);
    geom.header_width = width.min(((18. + 9. * f64::from(digits.max(2))) * density).round() as u32);
    let viewport_cols = cols.project(geom.header_width, width, scale, &mut geom.cols);
    let safe_area = Rect::new(
        area.x,
        area.y,
        area.width,
        height.div_ceil(cell.1.into()) as u16,
    );
    hits.push(safe_area, StudioHit::Grid);

    let active = state.selection.active;
    let canvas = draw_grid(ctx, geom, (width, height), density as f32, active);
    let font = (14. * scale) as f32;
    let editing = view.focus == FocusArea::Grid
        && matches!(view.mode, EditMode::Enter { .. } | EditMode::Edit { .. });
    draw_cells(ctx, geom, view, font, canvas, editing.then_some(active));
    for &(_, range, _) in view.array_ranges {
        if (range.start.row..=range.end.row).contains(&active.row)
            && (range.start.col..=range.end.col).contains(&active.col)
        {
            if let Some(rect) = project_range(geom, range) {
                outline(ctx, rect, 1., ctx.palette.ctx_accent);
            }
        }
    }
    for range in state.selection.all_ranges() {
        if let Some(rect) = project_range(geom, range) {
            ctx.surf.fill_rect(rect, ctx.palette.accent_soft);
        }
    }
    let mut cursor = None;
    if let Some(rect) = project_range(geom, CellRange::single(active)) {
        if editing {
            cursor = edit_cell(ctx, geom, view, editor, rect, font, canvas);
        } else {
            outline(ctx, rect, 3., canvas);
            outline(ctx, rect, 2., ctx.palette.accent);
        }
    }
    scrollbars(
        ctx,
        geom,
        view,
        (viewport_rows, viewport_cols),
        (safe_area, height),
        scroll_state,
        hits,
    );
    cursor
}

struct Axis<'a> {
    base: f64,
    sizes: &'a BTreeMap<u32, f64>,
    hidden: &'a BTreeSet<u32>,
    first: u32,
    last: u32,
}

impl Axis<'_> {
    // Return the viewport span in sheet indices, the units used by scrollbar drags.
    fn project(&self, header: u32, limit: u32, scale: f64, bands: &mut Vec<AxisBand>) -> usize {
        bands.clear();
        // Seek once into each sparse tree. Index a block at a time so even a
        // sheet with every row customized needs only bounded scratch space.
        let mut sizes = self.sizes.range(self.first..).peekable();
        let mut hidden = self.hidden.range(self.first..).peekable();
        let mut first = self.first;
        let mut distance = 0.;
        let mut start = header;
        while first <= self.last && start < limit {
            let last = (first + 63).min(self.last);
            let resized = std::iter::from_fn(|| sizes.next_if(|&(&i, _)| i <= last))
                .map(|(&i, &s)| (i - first + 1, s));
            let skipped = std::iter::from_fn(|| hidden.next_if(|&&i| i <= last))
                .map(|&i| (i - first + 1, 0.));
            let metrics = AxisMetrics::new(self.base, resized.chain(skipped));
            let mut local = metrics.index_at(0.);
            while local <= last - first + 1 {
                let i = first + local - 1;
                let next = metrics.offset_of(local + 1);
                // Round the cumulative distance, never the individual cell size.
                let end = header.saturating_add(((distance + next) * scale).round() as u32);
                if end > start {
                    bands.push((i, start, end.min(limit)));
                    start = end;
                }
                if end >= limit {
                    return (i - self.first + u32::from(end == limit)).max(1) as usize;
                }
                local = metrics.index_at(next).max(local + 1);
            }
            distance += metrics.offset_of(last - first + 2);
            first = last + 1;
        }
        (first - self.first).max(1) as usize
    }
}

fn project_range(geom: &GridGeom, range: CellRange) -> Option<PxRect> {
    fn span(bands: &[AxisBand], first: u32, last: u32) -> Option<(f32, f32)> {
        let start = bands.partition_point(|b| b.0 < first);
        let end = bands.partition_point(|b| b.0 <= last);
        (start < end).then(|| {
            (
                bands[start].1 as f32,
                (bands[end - 1].2 - bands[start].1) as f32,
            )
        })
    }
    let (x, w) = span(&geom.cols, range.start.col, range.end.col)?;
    let (y, h) = span(&geom.rows, range.start.row, range.end.row)?;
    Some([x, y, w, h])
}

fn outline(ctx: &mut DrawCtx<'_>, [x, y, w, h]: PxRect, thickness: f32, color: Rgba) {
    let dx = thickness.min(w);
    let dy = thickness.min(h);
    for rect in [
        [x, y, w, dy],
        [x, y + h - dy, w, dy],
        [x, y, dx, h],
        [x + w - dx, y, dx, h],
    ] {
        ctx.surf.fill_rect(rect, color);
    }
}

fn draw_grid(
    ctx: &mut DrawCtx<'_>,
    geom: &GridGeom,
    size: (u32, u32),
    density: f32,
    active: CellCoord,
) -> Rgba {
    let p = ctx.palette;
    let (canvas, header) = if p.chrome_bg[0] < 128 {
        (0x151A23FF_u32.to_be_bytes(), 0x202938FF_u32.to_be_bytes())
    } else {
        ([255; 4], 0xF1F5F9FF_u32.to_be_bytes())
    };
    let (w, h) = (size.0 as f32, size.1 as f32);
    let (left, top) = (geom.header_width as f32, geom.header_height as f32);
    ctx.surf.fill_rect([0., 0., w, h], canvas);
    ctx.surf.fill_rect([0., 0., w, top], header);
    ctx.surf.fill_rect([0., 0., left, h], header);
    let side = (11. * density).min(left - 4.).min(top - 4.) as u32;
    for i in 1..=side {
        ctx.surf.fill_rect(
            [
                left - 3. - i as f32,
                top - 3. - (side - i) as f32,
                i as f32,
                1.,
            ],
            p.subtle,
        );
    }
    let font = 13. * density;
    for &(col, x0, x1) in &geom.cols {
        let (x, width) = (x0 as f32, (x1 - x0) as f32);
        ctx.surf.fill_rect([x, 0., 1., h], p.border);
        let rect = [x, 0., width, top];
        if col == active.col {
            ctx.surf.fill_rect(rect, p.accent_soft);
            ctx.surf.fill_rect([x, top - 2., width, 2.], p.accent);
        }
        label(ctx, &col_to_letters(col), rect, font, p.ink_soft, 0.5);
    }
    for &(row, y0, y1) in &geom.rows {
        let (y, height) = (y0 as f32, (y1 - y0) as f32);
        ctx.surf.fill_rect([0., y, w, 1.], p.border);
        let rect = [0., y, left, height];
        if row == active.row {
            ctx.surf.fill_rect(rect, p.accent_soft);
            ctx.surf.fill_rect([left - 2., y, 2., height], p.accent);
        }
        label(
            ctx,
            &row.to_string(),
            rect,
            font.min(height * 0.8),
            p.ink_soft,
            0.5,
        );
    }
    canvas
}

fn label(
    ctx: &mut DrawCtx<'_>,
    text: &str,
    [x, y, w, h]: PxRect,
    font: f32,
    color: Rgba,
    align: f32,
) {
    let shift = if align > 0. {
        ((w - ctx.measure_text(text, font, Attrs::new())).max(0.) * align).floor()
    } else {
        0.
    };
    ctx.draw_text(
        text,
        [x + shift, y, w - shift, h],
        font,
        color,
        Attrs::new(),
    );
}

// Empty formatted cells don't block overflow. A masked formula still owns its cell.
fn populated(cell: &CellData) -> bool {
    cell.value != CellValue::Empty || cell.formula.is_some() || cell.formula_hidden
}

fn overflow_end(
    grid: &SheetGridData,
    geom: &GridGeom,
    coord: CellCoord,
    editing: Option<CellCoord>,
) -> f32 {
    let next = geom.cols.partition_point(|b| b.0 <= coord.col);
    let mut end = geom.cols[next - 1].2;
    for &(col, _, right) in &geom.cols[next..] {
        if editing
            == Some(CellCoord {
                row: coord.row,
                col,
            })
            || grid.cells.get(&(coord.row, col)).is_some_and(populated)
        {
            break;
        }
        end = right;
    }
    end as f32
}

fn fit_number<'a>(
    ctx: &mut DrawCtx<'_>,
    cell: &'a CellData,
    n: f64,
    width: f32,
    font: f32,
) -> (std::borrow::Cow<'a, str>, f32) {
    let mut measure = |s: &str| ctx.measure_text(s, font, Attrs::new());
    let full = measure(&cell.display);
    if full <= width {
        return (cell.display.as_str().into(), full);
    }
    if cell
        .num_fmt
        .as_deref()
        .is_none_or(|fmt| fmt.eq_ignore_ascii_case("General"))
    {
        for precision in (0..=2).rev() {
            let short = format!("{n:.precision$E}");
            let size = measure(&short);
            if size <= width {
                return (short.into(), size);
            }
        }
    }
    let count = ((width / measure("#")) as usize).clamp(1, 5);
    let overflow = &"#####"[..count];
    (overflow.into(), measure(overflow))
}

fn draw_cells(
    ctx: &mut DrawCtx<'_>,
    geom: &GridGeom,
    view: &StudioFrameView<'_>,
    font: f32,
    canvas: Rgba,
    editing: Option<CellCoord>,
) {
    let (Some(first), Some(last)) = (geom.cols.first(), geom.cols.last()) else {
        return;
    };
    let p = ctx.palette;
    for &(row, y0, y1) in &geom.rows {
        for (&(_, col), cell) in view.grid.cells.range((row, first.0)..=(row, last.0)) {
            let Ok(i) = geom.cols.binary_search_by_key(&col, |b| b.0) else {
                continue;
            };
            let (_, x0, x1) = geom.cols[i];
            let (x, y, w, h) = (x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32);
            if editing == Some(cell.coord) || !populated(cell) || w <= 2. || h <= 2. {
                continue;
            }
            let formula = cell.formula.is_some() || cell.formula_hidden;
            let stale = formula && view.deferred_recalc;
            let error = matches!(cell.value, CellValue::Error(_));
            let ink = if error {
                if canvas == [255; 4] {
                    [185, 28, 28, 255]
                } else {
                    [252, 129, 129, 255]
                }
            } else if formula {
                p.ctx_accent
            } else {
                p.ink
            };
            if view.is_protected {
                ctx.surf
                    .fill_rect([x + 1., y + 1., w - 1., h - 1.], p.btn_hover);
            }
            if formula {
                ctx.surf.fill_rect(
                    [x + 1., y + 1., (font * 0.35).min(w - 1.), (h - 1.).min(2.)],
                    p.ctx_accent,
                );
            }
            let pad = (font * 0.25).round().max(1.);
            let mut left = x + pad;
            if stale {
                label(
                    ctx,
                    "~",
                    [left, y, font.min(w - pad), h],
                    font,
                    p.badge_amber,
                    0.,
                );
                left += font;
            }
            let width = x + w - pad - left;
            let shown = cell
                .formula
                .as_deref()
                .filter(|_| view.show_formulas && !cell.formula_hidden)
                .map(|f| format!("={f}"));
            let text = shown.as_deref().unwrap_or(&cell.display);
            let rect = [left, y, width, h];
            match (&cell.value, shown.is_some()) {
                (CellValue::Number(n), false) => {
                    let (number, measure) = fit_number(ctx, cell, *n, width, font);
                    let shift = (width - measure).floor().max(0.);
                    ctx.draw_text(
                        &number,
                        [left + shift, y, width - shift, h],
                        font,
                        ink,
                        Attrs::new(),
                    );
                }
                (CellValue::Bool(_) | CellValue::Error(_), false) => {
                    label(ctx, text, rect, font, ink, 0.5)
                }
                _ => {
                    let needed = ctx.measure_text(text, font, Attrs::new());
                    let mut end = x + w;
                    if needed > width {
                        end = overflow_end(view.grid, geom, cell.coord, editing)
                            .min((left + needed + pad).ceil());
                        ctx.surf
                            .fill_rect([x + w, y + 1., end - x - w, h - 1.], canvas);
                    }
                    label(ctx, text, [left, y, end - left - pad, h], font, ink, 0.);
                }
            }
        }
    }
}

// The editor can be shorter than one terminal row and start between terminal
// columns. Keep the text clipped to pixel bounds and project only the caret.
fn edit_cell(
    ctx: &mut DrawCtx<'_>,
    geom: &GridGeom,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    [x, y, w, h]: PxRect,
    font: f32,
    canvas: Rgba,
) -> Option<(u16, u16)> {
    let attrs = Attrs::new().family(Family::Monospace);
    let advance = ctx.measure_text("0", font, attrs.clone()).max(1.);
    let needed = (view.draft.width() + 1) as f32 * advance + 8.;
    let end = if needed > w {
        overflow_end(view.grid, geom, view.view.selection.active, None).min((x + needed).ceil())
    } else {
        x + w
    };
    let rect = [x, y, end - x, h];
    ctx.surf.fill_rect(rect, canvas);
    outline(ctx, rect, 2., ctx.palette.accent);
    let width = (end - x - 8.).max(0.);
    let start = editor.scroll_start(view.draft, ((width / advance) as u16).max(1));
    let prefix = &view.draft[start..view.draft.floor_char_boundary(editor.caret)];
    let offset = ctx.measure_text(prefix, font, attrs.clone()).min(width);
    ctx.draw_text(
        &view.draft[start..],
        [x + 4., y, width, h],
        font,
        ctx.palette.ink,
        attrs,
    );
    if editor.composing() && h > 5. {
        let pre = &prefix[..prefix.floor_char_boundary(prefix.len().saturating_sub(1))];
        let begin = ctx.measure_text(pre, font, Attrs::new().family(Family::Monospace));
        ctx.surf.fill_rect(
            [x + 4. + begin, y + h - 3., offset - begin, 1.],
            ctx.palette.accent,
        );
    }
    let col = (x + 4. + offset).min(end - 1.) as u32 / u32::from(geom.cell.0);
    let row = (y + h * 0.5) as u32 / u32::from(geom.cell.1);
    editor.cursor = Some((geom.area.x + col as u16, geom.area.y + row as u16));
    editor.cursor
}

fn scrollbars(
    ctx: &mut DrawCtx<'_>,
    geom: &mut GridGeom,
    view: &StudioFrameView<'_>,
    viewport: (usize, usize),
    (area, height): (Rect, u32),
    state: (ScrollbarAxisState, ScrollbarAxisState),
    hits: &mut HitMap<StudioHit>,
) {
    let active = view.view.selection.active;
    let top = area.y + geom.header_height.div_ceil(geom.cell.1.into()) as u16;
    let left = area.x + geom.header_width.div_ceil(geom.cell.0.into()) as u16;
    let right = area.right() - 1;
    let bottom = area.bottom() - 1;
    let v = ScrollbarGeom::new(
        Rect::new(right, top, 1, bottom.saturating_sub(top)),
        view.grid.max_row.max(active.row).max(view.view.top_row) as usize,
        viewport.0,
        (view.view.top_row - 1) as usize,
    );
    let h = HorizontalScrollbarGeom::new(
        Rect::new(left, bottom, right.saturating_sub(left), 1),
        view.grid.max_col.max(active.col).max(view.view.left_col) as usize,
        viewport.1,
        (view.view.left_col - 1) as usize,
    );
    geom.vertical = v.is_scrollable().then_some(v);
    geom.horizontal = h.is_scrollable().then_some(h);
    let bars = OverlayScrollbars {
        vertical: geom.vertical.as_ref(),
        horizontal: geom.horizontal.as_ref(),
        vertical_state: state.0,
        horizontal_state: state.1,
    }
    .render(ctx, area, geom.cell, height);
    if let Some(bar) = bars.vertical {
        hits.push(bar.track, StudioHit::VerticalTrack);
        hits.push(bar.thumb, StudioHit::VerticalThumb);
    }
    if let Some(bar) = bars.horizontal {
        hits.push(bar.track, StudioHit::HorizontalTrack);
        hits.push(bar.thumb, StudioHit::HorizontalThumb);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::WorkbookSession;
    use crate::studio::{
        geom::{CellSelection, StudioUiState, A1},
        layout::StudioLayout,
        StudioFonts,
    };
    use bitefoundry_pixel_ui::{PixelSurface, StudioPalette};
    use bitefoundry_theme::SemanticStyles;
    use std::time::Instant;

    struct Frame {
        geom: GridGeom,
        hits: HitMap<StudioHit>,
        pixels: Vec<Rgba>,
        cursor: Option<(u16, u16)>,
    }

    impl Frame {
        fn pixel(&self, x: u32, y: u32) -> Rgba {
            self.pixels[y as usize * self.geom.area.width as usize * self.geom.cell.0 as usize
                + x as usize]
        }
    }

    struct Sheet {
        fonts: StudioFonts,
        session: WorkbookSession,
        ui: StudioUiState,
        grid: SheetGridData,
        cell: (u16, u16),
        area: Rect,
        tail: u32,
    }

    impl Sheet {
        fn new() -> Self {
            let session = WorkbookSession::blank().unwrap();
            let ui = StudioUiState::from_session(&session);
            let grid = session.active_grid(1).unwrap().clone();
            Self {
                fonts: StudioFonts::default(),
                session,
                ui,
                grid,
                cell: (10, 20),
                area: Rect::new(4, 6, 60, 12),
                tail: 0,
            }
        }

        fn put(&mut self, c: CellCoord, s: &str) {
            self.grid.max_row = self.grid.max_row.max(c.row);
            self.grid.max_col = self.grid.max_col.max(c.col);
            self.grid.cells.insert(
                (c.row, c.col),
                CellData {
                    coord: c,
                    value: CellValue::Text(s.into()),
                    display: s.into(),
                    formula: None,
                    formula_hidden: false,
                    num_fmt: None,
                    style_index: None,
                },
            );
        }

        fn render(&mut self) -> Frame {
            let palette = &StudioPalette::LIGHT;
            let styles = SemanticStyles::new(bitefoundry_theme::editorial_light());
            let mut view = StudioFrameView::from_parts(
                &self.session,
                &self.ui,
                StudioLayout::default(),
                palette,
                &styles,
            );
            view.grid = &self.grid;
            let (w, h) = (
                u32::from(self.area.width) * u32::from(self.cell.0),
                u32::from(self.area.height) * u32::from(self.cell.1),
            );
            let mut pixels = vec![[0; 4]; (w * h) as usize];
            let mut hits = HitMap::new();
            let mut geom = GridGeom::default();
            let mut editor = Editor::default();
            editor.caret = view.draft.len();
            let cursor = render_grid(
                &mut DrawCtx {
                    surf: &mut PixelSurface::new(pixels.as_flattened_mut(), w, h),
                    palette,
                    fonts: &mut self.fonts.fonts,
                    swash: &mut self.fonts.swash,
                },
                self.area,
                self.cell,
                h - self.tail,
                &view,
                &mut editor,
                &mut geom,
                Default::default(),
                &mut hits,
            );
            Frame {
                geom,
                hits,
                pixels,
                cursor,
            }
        }
    }

    #[test]
    fn cumulative_edges_match_gridlines_and_selection() {
        let mut sheet = Sheet::new();
        sheet.cell = (13, 27);
        sheet.area = Rect::new(2, 3, 210, 6);
        sheet.ui.zoom = 125;
        sheet
            .ui
            .view
            .col_widths
            .extend((1..=70).map(|i| (i, 23.25)));
        sheet.ui.view.selection = CellSelection::single(CellCoord { row: 1, col: 50 });
        let frame = sheet.render();
        let g = &frame.geom;
        assert_eq!(g.header_height, 29);
        for i in 1..=70 {
            let edge = g.header_width + (f64::from(i) * 23.25 * 1.3 * 1.25).round() as u32;
            assert_eq!(g.cols[i as usize - 1].2, edge);
            assert_eq!(
                frame.pixel(edge, g.rows[1].1 + 3),
                StudioPalette::LIGHT.border
            );
        }
        let (_, left, right) = g.cols[49];
        let y = g.rows[0].1 + 5;
        for x in [left, left + 1, right - 2, right - 1] {
            assert_eq!(frame.pixel(x, y), StudioPalette::LIGHT.accent);
        }
        assert_eq!(frame.pixel(left + 2, y), [255; 4]);
    }

    #[test]
    fn round_trip_at_each_zoom_skips_hidden_and_zero_sized_bands() {
        let mut sheet = Sheet::new();
        sheet.ui.view.hidden_rows.extend(1..=100);
        sheet.ui.view.hidden_cols.insert(2);
        sheet.ui.view.row_heights.extend([(101, 23.7), (102, 0.)]);
        sheet
            .ui
            .view
            .col_widths
            .extend([(2, 131.), (3, 0.), (4, 33.25)]);
        for zoom in [50, 100, 125, 200] {
            sheet.ui.zoom = zoom;
            let g = sheet.render().geom;
            assert_eq!((g.rows[0].0, g.rows[1].0, g.cols[1].0), (101, 103, 4));
            assert_eq!(
                g.cols[0].2 - g.header_width,
                (72. * f64::from(zoom) / 100.).round() as u32
            );
            for &(row, t, b) in &g.rows {
                for &(col, l, r) in &g.cols {
                    let hit = Some(StudioHit::Cell(CellCoord { row, col }));
                    assert_eq!(g.hit_test_pixel((l + r) / 2, (t + b) / 2, 3, 5), hit);
                    assert_eq!(g.hit_test_pixel(l, t, 3, 5), hit);
                }
            }
        }
    }

    #[test]
    fn header_resize_tolerances_stay_in_their_bands() {
        let mut sheet = Sheet::new();
        for h in [16, 19, 20] {
            sheet.cell = (8, h);
            let g = sheet.render().geom;
            let (x, y) = (g.cols[0].2, g.rows[0].2);
            assert_eq!(g.hit_test_pixel(1, 1, 2, 4), Some(StudioHit::SelectAll));
            assert_eq!(
                g.hit_test_pixel(1, y + 3, 2, 4),
                Some(StudioHit::RowResize(1))
            );
            assert_eq!(
                g.hit_test_pixel(x + 3, 1, 2, 4),
                Some(StudioHit::ColumnHeader(2))
            );
            assert_eq!(
                g.hit_test_pixel(x + 2, 1, 2, 4),
                Some(StudioHit::ColumnResize(1))
            );
            let expected = Some(StudioHit::Cell(CellCoord { row: 2, col: 1 }));
            let (cx, cy) = ((x + g.header_width) / 2, (y + g.rows[1].2) / 2);
            assert_eq!(g.hit_test_pixel(cx, cy, 2, 4), expected);
            assert_eq!(
                g.hit_test(
                    g.area.x + (cx / 8) as u16,
                    g.area.y + (cy / u32::from(h)) as u16
                ),
                expected
            );
        }
    }

    #[test]
    fn sparse_extremes_and_scrollbar_hits_are_viewport_bounded() {
        let mut sheet = Sheet::new();
        sheet.put(A1, "small");
        sheet.tail = 4;
        let small = sheet.render();
        assert!(small.geom.vertical.is_none() && small.geom.horizontal.is_none());
        assert_eq!(small.hits.entries(), &[(sheet.area, StudioHit::Grid)]);
        let last = CellCoord::from_a1("XFD1048576").unwrap();
        sheet.put(last, "overflow at the final column");
        let start = Instant::now();
        let frame = sheet.render();
        assert_eq!((frame.geom.rows[0].0, frame.geom.cols[0].0), (1, 1));
        for target in [
            StudioHit::VerticalTrack,
            StudioHit::VerticalThumb,
            StudioHit::HorizontalTrack,
            StudioHit::HorizontalThumb,
        ] {
            let r = frame.hits.find_rect(|hit| *hit == target).unwrap();
            assert!(sheet.area.contains(r.as_position()));
            let hit = frame.hits.hit(r.x, r.y);
            if matches!(
                target,
                StudioHit::VerticalThumb | StudioHit::HorizontalThumb
            ) {
                assert_eq!(hit, Some(target));
            } else {
                assert_eq!(frame.hits.hit(r.right() - 1, r.bottom() - 1), Some(target));
            }
        }
        assert!(frame.pixels[(236 * 600)..].iter().all(|p| *p == [0; 4]));
        sheet.ui.view.top_row = last.row;
        sheet.ui.view.left_col = last.col;
        sheet.ui.view.selection = CellSelection::single(last);
        let end = sheet.render();
        eprintln!("A1 and XFD1048576 frames: {:?}", start.elapsed());
        let g = end.geom;
        assert_eq!((g.rows.len(), g.cols.len()), (1, 1));
        assert!(g.header_width > frame.geom.header_width);
        assert_eq!(
            g.hit_test_pixel(g.header_width + 4, g.header_height + 4, 2, 5),
            Some(StudioHit::Cell(last))
        );
        assert_eq!(g.vertical.unwrap().scroll_offset, (last.row - 1) as usize);
        assert_eq!(g.horizontal.unwrap().scroll_offset, (last.col - 1) as usize);
    }

    #[test]
    fn inline_editor_owns_cursor_only_during_grid_edits_and_stops_at_data() {
        let mut sheet = Sheet::new();
        sheet.put(CellCoord { row: 1, col: 3 }, "occupied");
        sheet.ui.draft = "long draft text that needs space".into();
        assert_eq!(sheet.render().cursor, None);
        for mode in [
            EditMode::Enter {
                origin: A1,
                sheet_id: 1,
            },
            EditMode::Edit {
                origin: A1,
                sheet_id: 1,
                original_text: String::new(),
            },
        ] {
            sheet.ui.mode = mode;
            sheet.ui.focus = FocusArea::Grid;
            let frame = sheet.render();
            let (x, y) = frame.cursor.unwrap();
            assert_eq!(
                frame.geom.hit_test(x, y),
                Some(StudioHit::Cell(CellCoord { row: 1, col: 2 }))
            );
            for focus in [
                FocusArea::FormulaBar,
                FocusArea::NameBox,
                FocusArea::Modal,
                FocusArea::Drawer,
            ] {
                sheet.ui.focus = focus;
                assert!(sheet.render().cursor.is_none());
            }
        }
    }

    #[test]
    fn formulas_spill_only_into_empty_cells_and_hidden_formulas_stay_masked() {
        let mut sheet = Sheet::new();
        let a2 = CellCoord { row: 2, col: 1 };
        sheet.put(a2, "42");
        sheet.put(CellCoord { row: 2, col: 3 }, "stop");
        let cell = sheet.grid.cells.get_mut(&(2, 1)).unwrap();
        cell.value = CellValue::Number(42.);
        cell.formula = Some("SUM(A10000:A90000)+5555555555555555".into());
        let normal = sheet.render();
        sheet.ui.show_formulas = true;
        let shown = sheet.render();
        let (_, left, right) = shown.geom.cols[1];
        let (_, top, bottom) = shown.geom.rows[1];
        assert!((top + 1..bottom)
            .any(|y| (left + 1..right).any(|x| shown.pixel(x, y) != normal.pixel(x, y))));
        assert!((top..bottom).all(
            |y| (right..shown.geom.cols[2].2).all(|x| shown.pixel(x, y) == normal.pixel(x, y))
        ));
        let cell = sheet.grid.cells.get_mut(&(2, 1)).unwrap();
        cell.formula = None;
        cell.formula_hidden = true;
        let masked = sheet.render();
        assert!(masked.pixels == normal.pixels);
    }

    #[test]
    fn number_overflow_respects_user_formats() {
        let mut sheet = Sheet::new();
        sheet.put(A1, "123456789012345");
        let cell = sheet.grid.cells.get_mut(&(1, 1)).unwrap();
        let n = 123456789012345.;
        cell.value = CellValue::Number(n);
        let mut rgba = [255; 4];
        let mut ctx = DrawCtx {
            surf: &mut PixelSurface::new(&mut rgba, 1, 1),
            palette: &StudioPalette::LIGHT,
            fonts: &mut sheet.fonts.fonts,
            swash: &mut sheet.fonts.swash,
        };
        let width = ctx
            .measure_text("1.23E14", 14., Attrs::new())
            .max(ctx.measure_text("#####", 14., Attrs::new()))
            + 1.;
        assert_eq!(fit_number(&mut ctx, cell, n, width, 14.).0, "1.23E14");
        cell.num_fmt = Some("0.00".into());
        assert_eq!(fit_number(&mut ctx, cell, n, width, 14.).0, "#####");
        assert_eq!(fit_number(&mut ctx, cell, n, 500., 14.).0, cell.display);
    }

    #[test]
    fn spill_outline_follows_active_cell_and_additional_ranges_are_tinted() {
        let mut sheet = Sheet::new();
        let c3 = CellCoord { row: 3, col: 3 };
        sheet
            .ui
            .array_ranges
            .push((A1, CellRange::new(A1, c3), true));
        sheet
            .ui
            .view
            .selection
            .additional
            .push(CellRange::single(CellCoord { row: 5, col: 2 }));
        let on = sheet.render();
        let x = on.geom.cols[2].2 - 1;
        let y = on.geom.rows[1].1 + 4;
        assert_eq!(on.pixel(x, y), StudioPalette::LIGHT.ctx_accent);
        let tint = on.pixel(on.geom.cols[1].1 + 4, on.geom.rows[4].1 + 4);
        assert_ne!(tint, [255; 4]);
        sheet.ui.view.selection = CellSelection::single(CellCoord { row: 4, col: 1 });
        let off = sheet.render();
        assert_eq!(off.pixel(x, y), [255; 4]);
        assert_eq!(
            off.pixel(off.geom.cols[1].1 + 4, off.geom.rows[4].1 + 4),
            [255; 4]
        );
    }
}
