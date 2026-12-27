use super::geom::{
    merged, AxisBand, AxisMetrics, EditMode, FocusArea, GridGeom, StudioFrameView, StudioHit,
};
use super::LabelCache;
use crate::export::scene::{paint_chart_scene_pixmap, ChartDrawOp, ChartScene};
use crate::fonts::FrameGlyphs;
use crate::ops::{
    session::{fill_color, paints},
    StyleCache,
};
use bitefoundry_pixel_ui::{
    DrawCtx, OverlayScrollbars, PxRect, Rgba, ScrollbarAxisState, TextShapeCache,
};
use bitefoundry_tui_chrome::Editor;
use bitefoundry_tui_mouse::{HitMap, HorizontalScrollbarGeom, ScrollbarGeom};
use bitefoundry_xlsx::{col_to_letters, CellCoord, CellData, CellRange, CellValue, SheetGridData};
use bitefoundry_xlsx::{BorderLineStyle, BorderStyle, HorizontalAlign, ResolvedStyle, StyleColor};
use cosmic_text::{Attrs, Family};
use ratatui::layout::Rect;
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

/// Text size of an 11 pt cell at 100% zoom.
const FONT_PX: f32 = 14.;

#[allow(clippy::too_many_arguments)]
pub fn render_grid(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    safe_height: u32,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    geom: &mut GridGeom,
    scroll_state: (ScrollbarAxisState, ScrollbarAxisState),
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let mut texts = TextShapeCache::new();
    let font_gen = labels.1;
    #[rustfmt::skip]
    let cursor = render_grid_cached(
        ctx, labels, (&mut texts, font_gen), area, cell, safe_height, view, editor, geom,
        scroll_state, &mut FrameGlyphs::default(), hits,
    );
    cursor
}

/// [`render_grid`] keeping shaped cell text in `texts`, apart from the chrome labels, and
/// adding what the cells are missing to `glyphs`.
#[allow(clippy::too_many_arguments)]
pub fn render_grid_cached(
    ctx: &mut DrawCtx<'_>,
    labels: LabelCache<'_>,
    texts: LabelCache<'_>,
    area: Rect,
    cell: (u16, u16),
    safe_height: u32,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    geom: &mut GridGeom,
    scroll_state: (ScrollbarAxisState, ScrollbarAxisState),
    glyphs: &mut FrameGlyphs,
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
    let digits = state.top_row.saturating_add(height).ilog10() + 1;
    geom.header_width = width.min(((18. + 9. * f64::from(digits.max(2))) * density).round() as u32);
    project(view, geom, width as u16, height as u16, scale);
    let safe_area = Rect::new(
        area.x,
        area.y,
        area.width,
        height.div_ceil(cell.1.into()) as u16,
    );
    hits.push(safe_area, StudioHit::Grid);

    let active = state.selection.active;
    let size = (width, height, state.show_grid_lines);
    let canvas = draw_grid(ctx, labels, geom, size, density as f32, active);
    let font = (f64::from(FONT_PX) * scale) as f32;
    let editing = view.point.is_none_or(|p| p.active_ref.is_none())
        && view.focus == FocusArea::Grid
        && matches!(view.mode, EditMode::Enter { .. } | EditMode::Edit { .. });
    draw_cells(
        ctx,
        texts,
        glyphs,
        geom,
        view,
        font,
        canvas,
        editing.then_some(active),
    );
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
    if let Some(rect) = project_range(geom, merged(&geom.merges, active)) {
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
        (geom.rows.len(), geom.cols.len()),
        (safe_area, height),
        scroll_state,
        hits,
    );
    cursor
}

pub(super) fn project(v: &StudioFrameView<'_>, g: &mut GridGeom, w: u16, h: u16, scale: f64) {
    let state = v.view;
    let axis = |row, base, text: bool, scale: f64| {
        use bitefoundry_xlsx::styles::px_from_mdw_width;
        let (sizes, hidden, unit, default) = if row {
            let pt = v.mdw.and(state.default_row_height);
            (
                &state.row_heights,
                &state.hidden_rows,
                20.,
                pt.map(|pt| pt * 96. / 72.),
            )
        } else {
            let chars = state.default_col_width.zip(v.mdw);
            let px = chars.map(|(w, mdw)| f64::from(px_from_mdw_width(w, mdw)));
            (&state.col_widths, &state.hidden_cols, 7., px)
        };

        let convert = |px: f64| if text { px / unit } else { px * scale };
        let overrides = sizes.iter().map(|(&i, &s)| {
            let size = match v.mdw {
                None => s * scale,
                Some(_) if row => convert(s * 96. / 72.),
                Some(mdw) => convert(f64::from(px_from_mdw_width(s, mdw))),
            };
            (i, size)
        });
        let preview = v
            .resize
            .filter(|x| x.0 == row)
            .map(|(_, i, px)| (i, convert(px)));
        AxisMetrics::new(
            match default.filter(|px| px.is_finite() && *px > 0.) {
                Some(px) => convert(px),
                None if text => {
                    if row {
                        1.
                    } else {
                        10.
                    }
                }
                None => base * scale,
            },
            overrides
                .chain(preview)
                .chain(hidden.iter().map(|&i| (i, 0.))),
        )
    };
    let (x, y) = (g.header_width as u16, g.header_height as u16);
    let text = g.cell == (1, 1);
    let (rows, cols) = (axis(true, 20., text, scale), axis(false, 72., text, scale));
    let f = super::geom::FreezeGeom::new(Rect::new(x, y, w - x, h - y), state, &rows, &cols);
    g.axes = Some((
        axis(false, if text { 70. } else { 72. }, false, 1.),
        axis(true, 20., false, 1.),
        scale as f32,
    ));
    g.rows = f.rows;
    g.cols = f.cols;
    g.merges.clone_from(&state.merges);
}

pub(super) fn cells(g: &GridGeom) -> impl Iterator<Item = (CellCoord, PxRect)> + '_ {
    g.rows.iter().flat_map(move |&(row, y, b)| {
        g.cols.iter().filter_map(move |&(col, x, r)| {
            let c = CellCoord { row, col };
            let m = merged(&g.merges, c);
            if m.is_single() {
                return Some((c, [x as f32, y as f32, (r - x) as f32, (b - y) as f32]));
            }
            let rect = project_range(g, m)?;
            (rect[0] == x as f32 && rect[1] == y as f32).then_some((m.start, rect))
        })
    })
}
pub(super) fn rgb(c: &StyleColor) -> Option<Rgba> {
    let n = match c {
        StyleColor::Rgb(hex) => u32::from_str_radix(hex, 16).ok()?,
        StyleColor::Theme { theme, .. } => *[
            0xffffff, 0, 0xe7e6e6, 0x44546a, 0x4472c4, 0xed7d31, 0xa5a5a5, 0xffc000, 0x5b9bd5,
            0x70ad47, 0x0563c1, 0x954f72,
        ]
        .get(*theme as usize)?,
        StyleColor::Indexed(i) => *[
            0, 0xffffff, 0xff0000, 0xff00, 0xff, 0xffff00, 0xff00ff, 0xffff, 0, 0xffffff, 0xff0000,
            0xff00, 0xff, 0xffff00, 0xff00ff, 0xffff, 0x800000, 0x008000, 0x000080, 0x808000,
            0x800080, 0x008080, 0xc0c0c0, 0x808080, 0x9999ff, 0x993366, 0xffffcc, 0xccffff,
            0x660066, 0xff8080, 0x0066cc, 0xccccff, 0x000080, 0xff00ff, 0xffff00, 0x00ffff,
            0x800080, 0x800000, 0x008080, 0x0000ff, 0x00ccff, 0xccffff, 0xccffcc, 0xffff99,
            0x99ccff, 0xff99cc, 0xcc99ff, 0xffcc99, 0x3366ff, 0x33cccc, 0x99cc00, 0xffcc00,
            0xff9900, 0xff6600, 0x666699, 0x969696, 0x003366, 0x339966, 0x003300, 0x333300,
            0x993300, 0x993366, 0x333399, 0x333333,
        ]
        .get(*i as usize)?,
        StyleColor::Auto => return None,
    };
    let mut rgba = (n << 8 | 255).to_be_bytes();
    if let StyleColor::Theme { tint: Some(t), .. } = c {
        let [r, g, b, _] = rgba;
        let l = (f64::from(r.min(g).min(b)) + f64::from(r.max(g).max(b))) / 2.;
        let next = l * (1. - t.abs()) + 255. * t.max(0.);
        let scale = next.min(255. - next) / l.min(255. - l).max(0.5);
        for v in &mut rgba[..3] {
            *v = (next + (f64::from(*v) - l) * scale).round() as u8;
        }
    }
    Some(rgba)
}
pub(super) fn overlays(
    v: &StudioFrameView<'_>,
    g: &GridGeom,
    hits: &mut HitMap<StudioHit>,
    mut paint: impl FnMut(PxRect, Rgba, &str),
) {
    use StudioHit::*;
    let area = g.area;
    if area.height < 3 || area.width < 3 {
        return;
    }
    let (cw, ch) = (f32::from(g.cell.0), f32::from(g.cell.1));
    let id = v.active_sheet_id;
    let accent = v.palette.accent;
    let range = v.view.selection.range;
    let range = if range.is_single() {
        merged(&g.merges, range.start)
    } else {
        range
    };
    let mut mark = |sheet, r, c, dash| {
        if sheet == id {
            if let Some(rect) = project_range(g, r) {
                paint(rect, c, if dash { "-" } else { "" })
            }
        }
    };
    if let Some(p) = v.point {
        let colors = [
            0x278affffu32,
            0xe3496fff,
            0x14af81ff,
            0xbe75ffff,
            0xe99813ff,
        ]
        .map(u32::to_be_bytes);
        for r in &p.colored_refs {
            let ink = colors[r.color_index as usize % colors.len()];
            mark(r.sheet_id, r.range, ink, false)
        }
    }
    if let Some(c) = v.clipboard_marker {
        mark(c.sheet_id, c.range, accent, true)
    }
    if let Some(a) = v.autofill_preview {
        mark(id, a.target, accent, true)
    }
    if let Some(t) = v.trace {
        for &(sheet, r) in t.precedents.iter().chain(&t.dependents) {
            mark(sheet, r, v.palette.ctx_accent, false)
        }
    }
    let mut button = |x: u16, y: u16, w: u16, label: &str, hit| {
        let r = Rect::new(x, y, w, 1).intersection(Rect::new(0, 0, area.width, area.height));
        if !r.is_empty() {
            hits.push(Rect::new(area.x + x, area.y + y, r.width, 1), hit);
            paint(
                [x as f32 * cw, y as f32 * ch, r.width as f32 * cw, ch],
                accent,
                label,
            );
        }
    };
    let corner = |r| {
        project_range(g, r)
            .map(|[x, y, w, h]| (((x + w - 1.) / cw) as u16, ((y + h - 1.) / ch) as u16))
    };
    if *v.mode == EditMode::Ready {
        if let Some((x, y)) = corner(CellRange::single(range.end)) {
            button(x, y, 1, "▪", AutoFillHandle);
        }
    }
    for (owner_idx, f) in v.view.auto_filters.iter().enumerate() {
        for &(col, _, _) in &g.cols {
            let c = CellCoord {
                row: f.range.start.row,
                col,
            };
            if f.header_row_count > 0 && super::popovers::contains(f.range, c) {
                if let Some((x, y)) = corner(CellRange::single(c)) {
                    let col_id = col - f.range.start.col;
                    button(x, y, 1, "▼", FilterArrow { owner_idx, col_id })
                }
            }
        }
    }
    let bottom = area.height - 2;
    if let Some(a) = v.autofill_preview {
        button(
            1,
            bottom,
            16,
            &format!("Fill to {}", a.end_label),
            PopoverArea,
        )
    } else if let Some(a) = v.autocomplete {
        if let Some((mut sig, r)) = a.active_signature() {
            sig.insert(r.end, ']');
            sig.insert(r.start, '[');
            button(1, bottom, area.width - 2, &sig, PopoverArea)
        }
        let start = a.selected.saturating_sub(3);
        for (i, item) in a.items.iter().enumerate().skip(start).take(5) {
            let Some(y) = bottom.checked_sub(5 - (i - start) as u16) else {
                continue;
            };
            let prefix = if i == a.selected { "▶" } else { " " };
            let title = format!("{prefix} {}", item.signature);
            button(1, y, 48, &title, PopoverItem(i))
        }
    } else if let Some(opt) = v.autofill_option {
        let w = (area.width - 1) / 4;
        for (i, o) in super::input::FILLS.iter().enumerate() {
            let prefix = if o == opt { "✓" } else { " " };
            let title = format!("{prefix}{}", super::text_ui::words(o));
            button(i as u16 * w, bottom, w, &title, PopoverItem(i))
        }
    } else if let Some(p) = v.format_painter {
        button(
            1,
            bottom,
            28,
            &format!("Format painter · {}", super::text_ui::words(&p.mode)),
            PopoverArea,
        )
    } else if let Some(t) = v.trace {
        let mut msg = format!("{} {}", t.notes.join(" "), t.origin.1.to_a1());
        let arrow = if t.precedents.is_empty() {
            "→"
        } else {
            "←"
        };
        for (sheet, r) in t.precedents.iter().chain(&t.dependents) {
            msg.push_str(&format!(
                " {arrow} {}!{}",
                v.sheet_name(*sheet),
                r.start.to_a1()
            ));
        }
        button(1, bottom, area.width - 2, &msg, PopoverArea)
    }
}
pub(super) enum Canvas<'a, 'b> {
    /// The surface, and what the chart labels on it are missing.
    Pixel(&'a mut DrawCtx<'b>, &'a mut FrameGlyphs),
    Text(&'a mut ratatui::buffer::Buffer),
}
fn blit(ctx: &mut DrawCtx<'_>, glyphs: &mut FrameGlyphs, scene: &ChartScene, x: f32, y: f32) {
    if let Ok(pix) = paint_chart_scene_pixmap(scene, 1.) {
        for op in &scene.ops {
            if let ChartDrawOp::TextLabel {
                text, font_size_pt, ..
            } = op
            {
                glyphs.add(ctx.fonts, text, *font_size_pt, &Attrs::new(), None);
            }
        }
        for (j, row) in pix.pixels().chunks(pix.width() as usize).enumerate() {
            for (i, px) in row.iter().enumerate().filter(|(_, p)| p.alpha() != 0) {
                let c = px.demultiply();
                ctx.surf.blend_mask(
                    x as u32 + i as u32,
                    y as u32 + j as u32,
                    [c.red(), c.green(), c.blue(), c.alpha()],
                    255,
                )
            }
        }
    }
}
pub(super) fn objects(
    v: &StudioFrameView<'_>,
    g: &GridGeom,
    hits: &mut HitMap<StudioHit>,
    mut canvas: Canvas<'_, '_>,
) {
    use super::{
        charts_render as charts,
        review_drawer::{cell_comment_badge, CommentBadgeKind::*},
    };
    use ratatui::style::{Modifier, Style};
    use StudioHit::*;
    let Some((cols, rows, z)) = &g.axes else {
        return;
    };
    let area = g.area;
    let (cw, ch) = (g.cell.0 as f32, g.cell.1 as f32);
    let rect = |[x, y, w, h]: PxRect| {
        let a = (x / cw) as u16;
        let b = (y / ch) as u16;
        Rect::new(
            area.x.saturating_add(a),
            area.y.saturating_add(b),
            ((x + w) / cw).ceil() as u16 - a,
            ((y + h) / ch).ceil() as u16 - b,
        )
        .intersection(area)
    };
    let accent = v.palette.accent;
    let style = Style::default().fg(super::text_ui::color(accent));
    let id = v.active_sheet_id;
    let book = v.session;
    let page_break = v.view_mode == super::geom::ViewMode::PageBreak;
    let owned;
    let overlay = match v.overlay {
        Some(o) => o,
        None => {
            owned = super::geom::SheetOverlay::load(book, id, page_break).0;
            &owned
        }
    };
    let links = &overlay.links;
    let mut tip = None;
    let page = overlay.page.as_ref().filter(|_| page_break);
    for (c, r @ [x, y, w, h]) in cells(g) {
        let t = rect(r);
        if page.as_ref().is_some_and(|p| {
            if p.print_area.is_empty() {
                c.row > v.grid.max_row || c.col > v.grid.max_col
            } else {
                !p.print_area
                    .iter()
                    .any(|a| super::popovers::contains(*a, c))
            }
        }) {
            match &mut canvas {
                Canvas::Pixel(ctx, _) => ctx.surf.fill_rect(r, [85, 90, 105, 128]),
                Canvas::Text(buf) => buf.set_style(
                    t,
                    Style::default()
                        .bg(super::text_ui::color(v.palette.chrome_rail))
                        .add_modifier(Modifier::DIM),
                ),
            }
        }
        if links.iter().any(|l| super::popovers::contains(l.range, c)) {
            hits.push(t, LinkCell(c));
            match &mut canvas {
                Canvas::Pixel(ctx, _) => ctx.surf.fill_rect([x, y + h - 2., w, 1.], accent),
                Canvas::Text(buf) => buf.set_style(t, style.add_modifier(Modifier::UNDERLINED)),
            }
        }
        if let Some(b) = cell_comment_badge(&v.reviews, c) {
            let (tag, preview) = match b {
                Note { preview } => ("N".into(), preview),
                Thread {
                    replies, preview, ..
                } => (format!("T{replies}"), preview),
            };
            let width = (tag.len() as u16).min(t.width);
            let badge = Rect::new(t.right() - width, t.y, width, 1);
            hits.push(badge, CommentBadge(c));
            if v.hover
                .map_or(v.view.selection.active == c, |pt| badge.contains(pt.into()))
            {
                tip = Some(format!("{tag} {preview}"))
            }
            match &mut canvas {
                Canvas::Pixel(ctx, _) => label(
                    ctx,
                    &tag,
                    [x + w - width as f32 * cw, y, width as f32 * cw, ch],
                    ch * 0.7,
                    v.palette.ctx_accent,
                    0.,
                ),
                Canvas::Text(buf) => {
                    buf.set_stringn(badge.x, badge.y, tag, width as usize, style);
                }
            }
        }
    }
    for (group, axes) in &overlay.sparklines {
        for (i, item) in group.items.iter().enumerate() {
            let Some([x, y, w, h]) = project_range(g, CellRange::single(item.coord)) else {
                continue;
            };
            match &mut canvas {
                Canvas::Pixel(ctx, glyphs) => blit(
                    ctx,
                    glyphs,
                    &charts::build_sparkline_scene(book.workbook(), id, group, axes, i, w, h),
                    x,
                    y,
                ),
                Canvas::Text(buf) => {
                    let s = charts::sparkline_text_bars(book.workbook(), id, group, i, w as usize);
                    buf.set_stringn(area.x + x as u16, area.y + y as u16, s, w as usize, style);
                }
            }
        }
    }
    if let Some(p) = page {
        let mut ends = std::collections::BTreeSet::new();
        use crate::export::page_plan::{PagePlan, PrintScope};
        // Locate visible edges along each axis without rendering the cartesian
        // product of row and column pages on a sparse sheet.
        let mut scopes = p
            .print_area
            .iter()
            .copied()
            .map(PrintScope::Selection)
            .collect::<Vec<_>>();
        if scopes.is_empty() {
            scopes.push(PrintScope::CurrentSheet)
        }
        for scope in scopes {
            let Ok(plan) = PagePlan::new(book, scope, Some(p), None) else {
                continue;
            };
            let edge = |i, row| {
                plan.page(i)
                    .ok()
                    .and_then(|pg| if row { pg.rows } else { pg.cols }.last().map(|b| b.index))
                    .unwrap_or_default()
            };
            let (down, across) = plan.area_pages();
            for (row, bands, n) in [(true, &g.rows, down), (false, &g.cols, across)] {
                let at = |k| {
                    if row {
                        plan.page_at(k, 0)
                    } else {
                        plan.page_at(0, k)
                    }
                };
                let (Some(start), Some(end)) = (bands.first(), bands.last()) else {
                    continue;
                };
                let (mut lo, mut hi) = (0, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if edge(at(mid), row) < start.0 {
                        lo = mid + 1
                    } else {
                        hi = mid
                    }
                }
                for i in lo..n {
                    let index = edge(at(i), row);
                    if index > end.0 {
                        break;
                    }
                    ends.insert((row, index));
                }
            }
        }
        for (is_row, bands, manual) in [
            (true, &g.rows, &p.row_breaks),
            (false, &g.cols, &p.col_breaks),
        ] {
            for &(index, _, end) in bands {
                let solid = manual.iter().any(|b| b.id == index);
                if !solid && !ends.contains(&(is_row, index)) {
                    continue;
                }
                let len = if is_row { area.width } else { area.height };
                let at = end as f32 - 1.;
                let r = if is_row {
                    [0., at, len as f32 * cw, 1.]
                } else {
                    [at, 0., 1., len as f32 * ch]
                };
                let t = rect(r);
                if solid {
                    hits.push(t, PageBreakLine { is_row, index })
                }
                match &mut canvas {
                    Canvas::Pixel(ctx, _) => {
                        if solid {
                            ctx.surf.fill_rect(r, accent)
                        } else {
                            for i in (0..r[2].max(r[3]) as usize).step_by(10) {
                                let x = i as f32;
                                ctx.surf.fill_rect(
                                    if is_row {
                                        [x, at, 5., 1.]
                                    } else {
                                        [at, x, 1., 5.]
                                    },
                                    accent,
                                )
                            }
                        }
                    }
                    Canvas::Text(buf) => {
                        for line in t.rows() {
                            for x in line.x..line.right() {
                                let b = &mut buf[(x, line.y)];
                                if is_row {
                                    b.set_style(style.add_modifier(if solid {
                                        Modifier::UNDERLINED
                                    } else {
                                        Modifier::DIM
                                    }));
                                    if b.symbol() == " " {
                                        b.set_symbol(if solid { "━" } else { "┄" });
                                    }
                                } else {
                                    b.set_symbol(if solid { "┃" } else { "┆" }).set_style(style);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for (chart, (c, display)) in overlay.charts.iter().enumerate() {
        let selected = v.selected_chart == Some(&c.id);
        // Keep cells accessible in text mode even when an imported anchor covers the whole grid.
        if let Canvas::Text(buf) = &mut canvas {
            if area.width < 3 || chart >= area.height.saturating_sub(2) as usize {
                break;
            }
            let list = Rect::new(
                area.x + 1,
                area.bottom() - 2 - chart as u16,
                area.width.saturating_sub(2),
                1,
            );
            let title = charts::chart_text_summary(book.workbook(), id, c, list.width as usize, 1);
            buf.set_stringn(
                list.x,
                list.y,
                format!("{} · {}", chart + 1, title[0]),
                list.width as usize,
                style,
            );
            hits.push(list, ChartObject(chart));
            if !selected {
                continue;
            }
        }
        let a = c.anchor;
        let at = |bands: &[AxisBand], i, off: i64, unit: f32| {
            bands
                .iter()
                .find(|b| b.0 == i)
                .map(|b| b.1 as f32 + off as f32 / 9525. * z / unit)
        };
        let text = g.cell == (1, 1);
        let (ux, uy) = if text { (7., 20.) } else { (1., 1.) };
        let (Some(x), Some(y)) = (
            at(&g.cols, a.from_col + 1, a.from_col_off, ux),
            at(&g.rows, a.from_row + 1, a.from_row_off, uy),
        ) else {
            continue;
        };
        let [_, _, w, h] = charts::anchor_px_rect(a, cols, rows, *z);
        let w = (w / ux).min(area.width as f32 * cw - x);
        let h = (h / uy).min(area.height as f32 * ch - y);
        if w < 1. || h < 1. {
            continue;
        }
        let r = [x, y, w, h];
        let t = rect(r);
        hits.push(t, ChartObject(chart));
        match &mut canvas {
            Canvas::Pixel(ctx, glyphs) => {
                let scene = charts::build_chart_scene(book.workbook(), id, c, display, w, h);
                blit(ctx, glyphs, &scene, x, y);
                if let Some((mx, my)) = v.hover.filter(|pt| t.contains((*pt).into())) {
                    let hit = charts::hover_hit(
                        &scene,
                        (f32::from(mx - area.x) + 0.5) * cw - x,
                        (f32::from(my - area.y) + 0.5) * ch - y,
                    );
                    tip = Some(hit.map_or_else(
                        || format!("{} {}", super::text_ui::words(&c.kind), c.id),
                        |d| {
                            format!(
                                "{} {} {} {}",
                                d.series,
                                d.category,
                                d.value,
                                d.address.as_deref().unwrap_or("")
                            )
                        },
                    ))
                }
                if selected {
                    outline(ctx, r, 2., accent)
                }
            }
            Canvas::Text(buf) => {
                let s = if selected {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style
                };
                for (line, msg) in t.rows().zip(charts::chart_text_summary(
                    book.workbook(),
                    id,
                    c,
                    t.width as usize,
                    t.height as usize,
                )) {
                    buf.set_stringn(line.x, line.y, msg, line.width as usize, s);
                }
            }
        }
        if selected && !c.is_3d_unsupported && c.unsupported_plot.is_none() {
            for (i, [a, b, _, _]) in charts::chart_handles(r).into_iter().enumerate() {
                let handle = rect([
                    (a + 3.).clamp(x, x + w - 1.),
                    (b + 3.).clamp(y, y + h - 1.),
                    1.,
                    1.,
                ]);
                hits.push(
                    handle,
                    ChartHandle {
                        chart,
                        handle: i as u8,
                    },
                );
                match &mut canvas {
                    Canvas::Pixel(ctx, _) => ctx.surf.fill_rect([a, b, 6., 6.], accent),
                    Canvas::Text(buf) => {
                        buf[(handle.x, handle.y)].set_symbol("■").set_style(style);
                    }
                }
            }
        }
    }
    if let Some(msg) = tip {
        let y = area.height.saturating_sub(2);
        match canvas {
            Canvas::Pixel(ctx, _) => {
                let r = [
                    cw,
                    y as f32 * ch,
                    area.width.saturating_sub(2) as f32 * cw,
                    ch,
                ];
                ctx.surf.fill_rect(r, v.palette.surface_elevated);
                label(ctx, &msg, r, ch * 0.7, accent, 0.)
            }
            Canvas::Text(buf) => {
                buf.set_stringn(
                    area.x + 1,
                    area.y + y,
                    msg,
                    area.width.saturating_sub(2) as usize,
                    style,
                );
            }
        }
    }
}

pub(super) fn pixel_overlays(
    ctx: &mut DrawCtx<'_>,
    v: &StudioFrameView<'_>,
    g: &GridGeom,
    glyphs: &mut FrameGlyphs,
    hits: &mut HitMap<StudioHit>,
) {
    objects(v, g, hits, Canvas::Pixel(ctx, glyphs));
    overlays(v, g, hits, |r @ [x, y, w, h], c, t| match t {
        "" => outline(ctx, r, 2., c),
        "-" => {
            for (l, dx, dy) in [(w, 1., 0.), (h, 0., 1.)] {
                for i in (usize::from(v.phase) * 4..l as usize).step_by(8) {
                    let (a, b) = (i as f32 * dx, i as f32 * dy);
                    for (u, v) in [(x + a, y + b), (x + w - a - 2., y + h - b - 2.)] {
                        ctx.surf.fill_rect([u, v, 2., 2.], c)
                    }
                }
            }
        }
        "▪" => ctx
            .surf
            .fill_rect([x + w * 0.2, y + h * 0.55, w * 0.8, h * 0.45], c),
        _ => {
            ctx.surf.fill_rect(r, v.palette.surface_elevated);
            label(ctx, t, r, h * 0.73, c, 0.)
        }
    })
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
    (cache, font_gen): LabelCache<'_>,
    geom: &GridGeom,
    size: (u32, u32, bool),
    density: f32,
    active: CellCoord,
) -> Rgba {
    let p = ctx.palette;
    let (canvas, header) = (p.chrome_bg, p.chrome_bar);
    let (w, h) = (size.0 as f32, size.1 as f32);
    let (left, top) = (geom.header_width as f32, geom.header_height as f32);
    // Without sheet gridlines the separators stay in the headers only.
    let (line_w, line_h) = if size.2 { (w, h) } else { (left, top) };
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
    // Headers repeat every frame, so only their shaping is cached.
    let mut header = |ctx: &mut DrawCtx<'_>, text: &str, [x, y, w, h]: PxRect, font: f32| {
        let advance = ctx.measure_text_cached(cache, font_gen, text, font, Attrs::new());
        let shift = ((w - advance).max(0.) / 2.).floor();
        let rect = [x + shift, y, w - shift, h];
        ctx.draw_text_cached(cache, font_gen, text, rect, font, p.ink_soft, Attrs::new());
    };
    for &(col, x0, x1) in &geom.cols {
        let (x, width) = (x0 as f32, (x1 - x0) as f32);
        ctx.surf.fill_rect([x, 0., 1., line_h], p.border);
        let rect = [x, 0., width, top];
        if col == active.col {
            ctx.surf.fill_rect(rect, p.accent_soft);
            ctx.surf.fill_rect([x, top - 2., width, 2.], p.accent);
        }
        header(ctx, &col_to_letters(col), rect, font);
    }
    for &(row, y0, y1) in &geom.rows {
        let (y, height) = (y0 as f32, (y1 - y0) as f32);
        ctx.surf.fill_rect([0., y, line_w, 1.], p.border);
        let rect = [0., y, left, height];
        if row == active.row {
            ctx.surf.fill_rect(rect, p.accent_soft);
            ctx.surf.fill_rect([left - 2., y, 2., height], p.accent);
        }
        header(ctx, &row.to_string(), rect, font.min(height * 0.8));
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
    let mut end = geom.cols[next.saturating_sub(1)].2;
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

/// Font size and attributes of a cell, from the size the grid draws 11 pt at.
fn cell_font(font: f32, f: &bitefoundry_xlsx::FontStyle) -> (f32, Attrs<'_>) {
    use cosmic_text::{Style, Weight};
    let size = if f.size_pt > 0. {
        font * f.size_pt as f32 / 11.
    } else {
        font
    };
    let attrs = Attrs::new()
        .family(Family::Name(&f.name))
        .weight(if f.bold { Weight::BOLD } else { Weight::NORMAL })
        .style(if f.italic {
            Style::Italic
        } else {
            Style::Normal
        });
    (size, attrs)
}

fn number_width(cell_width: f32) -> f32 {
    (cell_width - 6.).max(1.)
}

/// What the grid shows for a number at 100% zoom in a cell `width` pixels wide.
pub(crate) fn shown_number(
    ctx: &mut DrawCtx<'_>,
    s: &ResolvedStyle,
    c: &CellData,
    n: f64,
    width: f32,
) -> String {
    let (font, attrs) = cell_font(FONT_PX, &s.font);
    fit_number(c, n, number_width(width), |t| {
        ctx.measure_text(t, font, attrs.clone())
    })
    .0
    .into_owned()
}

/// The number's text that fits `width`, and its measured width.
fn fit_number<'a>(
    cell: &'a CellData,
    n: f64,
    width: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> (std::borrow::Cow<'a, str>, f32) {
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

/// Fill and border edges of one cell, inside its gridlines.
fn paint_box(
    ctx: &mut DrawCtx<'_>,
    [x, y, w, h]: PxRect,
    fill: Option<Rgba>,
    b: &BorderStyle,
    ink: Rgba,
) {
    if let Some(fill) = fill {
        ctx.surf.fill_rect([x + 1., y + 1., w - 1., h - 1.], fill)
    }
    for (edge, r) in [
        (&b.top, [x, y, w, 1.]),
        (&b.bottom, [x, y + h - 1., w, 1.]),
        (&b.left, [x, y, 1., h]),
        (&b.right, [x + w - 1., y, 1., h]),
    ] {
        if edge.style != BorderLineStyle::None {
            ctx.surf
                .fill_rect(r, edge.color.as_ref().and_then(rgb).unwrap_or(ink))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cells(
    ctx: &mut DrawCtx<'_>,
    (texts, font_gen): LabelCache<'_>,
    glyphs: &mut FrameGlyphs,
    geom: &GridGeom,
    view: &StudioFrameView<'_>,
    font: f32,
    canvas: Rgba,
    editing: Option<CellCoord>,
) {
    let p = ctx.palette;
    let mut styles = StyleCache::default();
    let protected = view.is_protected.then_some(p.btn_hover);
    for (coord, r @ [x, y, w, h]) in cells(geom) {
        let merged = !merged(&geom.merges, coord).is_single();
        if merged {
            ctx.surf.fill_rect([x + 1., y + 1., w - 1., h - 1.], canvas);
        }
        if editing == Some(coord) || w <= 2. || h <= 2. {
            continue;
        }
        let Some(c) = view.grid.cells.get(&(coord.row, coord.col)) else {
            // Blank cells still show inherited fills, borders and conditional formats.
            let s = blank_style(view, &mut styles, coord);
            let fill = s.as_deref().and_then(fill_rgba).or(protected);
            let border = s.as_ref().map(|s| &s.border);
            paint_box(
                ctx,
                r,
                fill,
                border.unwrap_or(&BorderStyle::default()),
                p.ink,
            );
            continue;
        };
        let (s, text, fg, bg, align, bar) =
            styled(view, &mut styles, c, (w / (font * 0.55)) as usize);
        let f = &s.font;
        let (font, attrs) = cell_font(font, f);
        let formula = c.formula_hidden || c.formula.is_some();
        let ink = fg.unwrap_or(if matches!(c.value, CellValue::Error(_)) {
            [220, 60, 60, 255]
        } else if formula {
            p.ctx_accent
        } else {
            p.ink
        });
        paint_box(ctx, r, bg.or(protected), &BorderStyle::default(), ink);
        if let Some(bar) = bar {
            let (start, len, axis, fill) = bar.span(w);
            ctx.surf.fill_rect([x + start, y + 2., len, h - 4.], fill);
            if axis > 0. {
                ctx.surf.fill_rect(
                    [x + axis, y, 1., h],
                    bar.axis_color.as_ref().and_then(rgb).unwrap_or(p.ink),
                )
            }
        }
        paint_box(ctx, r, None, &s.border, ink);
        if formula {
            ctx.surf.fill_rect([x + 1., y + 1., 4., 2.], p.ctx_accent);
        }
        let mut width = number_width(w);
        let mut text = text;
        let wrap = s.alignment.wrap_text;
        let measure = |ctx: &mut DrawCtx<'_>, texts: &mut TextShapeCache, t: &str| {
            ctx.measure_text_cached(texts, font_gen, t, font, attrs.clone())
        };
        // The width of the one unwrapped line, once measured.
        let mut size = None;
        if let CellValue::Number(n) = c.value {
            if text == c.display {
                let (fit, fit_size) = fit_number(c, n, width, |t| measure(ctx, texts, t));
                (text, size) = (fit.into_owned(), Some(fit_size));
            }
        }
        if !merged
            && !wrap
            && align == 0.
            && *size.get_or_insert_with(|| measure(ctx, texts, &text)) > width
        {
            width = overflow_end(view.grid, geom, coord, editing) - x - 6.;
        }
        let wrapped;
        let lines = if wrap {
            wrapped =
                bitefoundry_tui_chrome::wrap_plain_text(&text, (width / (font * 0.55)) as usize);
            &wrapped[..]
        } else {
            std::slice::from_ref(&text)
        };
        let line = (font * 1.2).min(h);
        let mut top = y + (h - line * lines.len() as f32).max(0.) * vertical(s.alignment.vertical);
        for t in lines {
            if top >= y + h {
                break;
            }
            // Only alignment, underlines and strikes need the drawn width.
            let lined = f.underline || f.strike;
            let size = match (align != 0. || lined, size.filter(|_| !wrap)) {
                (false, _) => 0.,
                (true, Some(size)) => size.min(width),
                (true, None) => measure(ctx, texts, t).min(width),
            };
            let left = x + 3. + (width - size) * align;
            let height = line.min(y + h - top);
            let rect = [left, top, width, height];
            ctx.draw_text_cached(texts, font_gen, t, rect, font, ink, attrs.clone());
            glyphs.add(ctx.fonts, t, font, &attrs, Some(width));
            if f.underline {
                ctx.surf.fill_rect([left, top + height - 2., size, 1.], ink);
            }
            if f.strike {
                ctx.surf.fill_rect([left, top + height / 2., size, 1.], ink);
            }
            top += line;
        }
    }
}

pub(super) fn vertical(v: bitefoundry_xlsx::VerticalAlign) -> f32 {
    use bitefoundry_xlsx::VerticalAlign::*;
    match v {
        Top => 0.,
        Center => 0.5,
        _ => 1.,
    }
}
impl super::rules_ui::DataBarRender {
    pub(super) fn span(&self, w: f32) -> (f32, f32, f32, Rgba) {
        let a = self.axis as f32 * w;
        let d = self.fraction as f32 * w;
        (
            a + d.min(0.),
            d.abs(),
            a,
            self.color
                .as_ref()
                .and_then(rgb)
                .unwrap_or([74, 145, 220, 255]),
        )
    }
}
/// The fill color a style paints.
pub(super) fn fill_rgba(s: &ResolvedStyle) -> Option<Rgba> {
    fill_color(s).and_then(rgb)
}

/// What a blank cell shows: its inherited style when that paints, with its conditional format.
pub(super) fn blank_style(
    v: &StudioFrameView<'_>,
    styles: &mut StyleCache,
    coord: CellCoord,
) -> Option<Arc<ResolvedStyle>> {
    let s = styles.blank(v.session, v.active_sheet_id, coord);
    match v.cf.get(&coord) {
        Some(cf) => Some(Arc::new(super::rules_ui::merge_cf_style(&s, cf).0)),
        None => paints(&s).then_some(s),
    }
}

pub(super) fn styled(
    v: &StudioFrameView<'_>,
    styles: &mut StyleCache,
    c: &CellData,
    width: usize,
) -> (
    Arc<ResolvedStyle>,
    String,
    Option<Rgba>,
    Option<Rgba>,
    f32,
    Option<super::rules_ui::DataBarRender>,
) {
    let s = styles.at(v.session.workbook(), c.style_index);
    let (s, bar) = match v.cf.get(&c.coord) {
        Some(cf) => {
            let (s, bar) = super::rules_ui::merge_cf_style(&s, cf);
            (Arc::new(s), bar)
        }
        None => (s, None),
    };
    let data = bitefoundry_xlsx::format::format_cell_styled(
        &c.value,
        s.num_fmt.as_deref().or(c.num_fmt.as_deref()),
        v.session.date1904(),
    );
    let fg = data.color.as_ref().or(s.font.color.as_ref()).and_then(rgb);
    let bg = fill_rgba(&s);
    let shown = c
        .formula
        .as_deref()
        .filter(|_| v.show_formulas && !c.formula_hidden);
    let mut text = if let Some(f) = shown {
        format!("={f}")
    } else if let Some((a, b)) = data.accounting_split {
        format!("{a}{b:>n$}", n = width.saturating_sub(a.width()))
    } else {
        data.text
    };
    if v.deferred_recalc && (c.formula.is_some() || c.formula_hidden) {
        text.insert(0, '~');
    }
    let align = match s.alignment.horizontal {
        HorizontalAlign::Center => 0.5,
        HorizontalAlign::Right => 1.,
        HorizontalAlign::General if shown.is_none() && matches!(c.value, CellValue::Number(_)) => {
            1.
        }
        HorizontalAlign::General
            if shown.is_none() && matches!(c.value, CellValue::Error(_) | CellValue::Bool(_)) =>
        {
            0.5
        }
        _ => 0.,
    };
    if bar.as_ref().is_some_and(|b| !b.show_value) {
        text.clear()
    }
    (s, text, fg, bg, align, bar)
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
                (&mut self.fonts.text_cache, self.fonts.font_gen),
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
        assert_eq!(frame.pixel(left + 2, y), StudioPalette::LIGHT.chrome_bg);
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
        let measure = |ctx: &mut DrawCtx<'_>, s: &str| ctx.measure_text(s, 14., Attrs::new());
        assert_eq!(
            fit_number(cell, n, width, |s| measure(&mut ctx, s)).0,
            "1.23E14"
        );
        cell.num_fmt = Some("0.00".into());
        assert_eq!(
            fit_number(cell, n, width, |s| measure(&mut ctx, s)).0,
            "#####"
        );
        let full = fit_number(cell, n, 500., |s| measure(&mut ctx, s));
        assert_eq!(
            full,
            (
                cell.display.as_str().into(),
                measure(&mut ctx, &cell.display)
            )
        );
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
        assert_ne!(tint, StudioPalette::LIGHT.chrome_bg);
        sheet.ui.view.selection = CellSelection::single(CellCoord { row: 4, col: 1 });
        let off = sheet.render();
        assert_eq!(off.pixel(x, y), StudioPalette::LIGHT.chrome_bg);
        assert_eq!(
            off.pixel(off.geom.cols[1].1 + 4, off.geom.rows[4].1 + 4),
            StudioPalette::LIGHT.chrome_bg
        );
    }
}
