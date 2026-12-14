use super::geom::{StudioFrameView, StudioHit};
use bitefoundry_pixel_ui::DrawCtx;
use bitefoundry_tui_chrome::Editor;
use bitefoundry_tui_mouse::HitMap;
use ratatui::layout::Rect;

pub fn render_top(
    ctx: &mut DrawCtx<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let _ = (ctx, area, cell, view, editor, hits);
    None
}

pub fn render_left(
    ctx: &mut DrawCtx<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    let _ = (ctx, area, cell, view, hits);
}

pub fn render_sheet_tabs(
    ctx: &mut DrawCtx<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    let _ = (ctx, area, cell, view, hits);
}

pub fn render_status(
    ctx: &mut DrawCtx<'_>,
    area: Rect,
    cell: (u16, u16),
    view: &StudioFrameView<'_>,
    hits: &mut HitMap<StudioHit>,
) {
    let _ = (ctx, area, cell, view, hits);
}
