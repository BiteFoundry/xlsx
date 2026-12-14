use super::geom::{GridGeom, StudioFrameView, StudioHit};
use bitefoundry_pixel_ui::{DrawCtx, ScrollbarAxisState};
use bitefoundry_tui_chrome::Editor;
use bitefoundry_tui_mouse::HitMap;
use ratatui::layout::Rect;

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
    let _ = (
        ctx,
        area,
        cell,
        safe_height,
        view,
        editor,
        geom,
        scroll_state,
        hits,
    );
    None
}
