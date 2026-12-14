use super::geom::{GridGeom, StudioFrameView, StudioHit};
use bitefoundry_tui_chrome::Editor;
use bitefoundry_tui_mouse::HitMap;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

pub fn render_text(
    buf: &mut Buffer,
    area: Rect,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    geom: &mut GridGeom,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let _ = (buf, area, view, editor, geom, hits);
    None
}

pub fn render_modal(
    buf: &mut Buffer,
    modal_area: Rect,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let _ = (buf, modal_area, view, editor, hits);
    None
}
