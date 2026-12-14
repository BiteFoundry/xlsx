use super::*;
use std::path::PathBuf;

pub fn file_drawer_entries() -> Result<Vec<PathBuf>, ops::OpsError> {
    ops::list_workbook_dir(std::path::Path::new("."))
}

impl Chrome<'_, '_> {
    pub(super) fn rail(&mut self, mut area: Rect, view: &StudioFrameView<'_>) {
        let p = self.ctx.palette;
        self.fill(area, p.chrome_rail);
        for (kind, id) in [
            (DrawerKind::Files, ActionId::ViewToggleFilesDrawer),
            (DrawerKind::Sheets, ActionId::ViewToggleSheetsDrawer),
        ] {
            if area.height < 2 {
                break;
            }
            let button = rows(&mut area, 2);
            let ink = self.action(button, id, view);
            self.icon(button, id, ink.unwrap_or(p.subtle));
            if view.drawer.is_some_and(|d| d.kind == kind) {
                let [x, y, _, h] = self.px(button);
                self.ctx.surf.fill_rect([x, y + 2., 2., h - 4.], p.accent);
            }
        }
    }

    pub(super) fn drawer(&mut self, mut area: Rect, view: &StudioFrameView<'_>, docked: bool) {
        let Some(drawer) = view.drawer else { return };
        let p = self.ctx.palette;
        self.fill(area, p.chrome_drawer);
        let [x, y, w, h] = self.px(area);
        self.ctx
            .surf
            .fill_rect([x + w - 1., y, 1., h], p.border_strong);
        if docked {
            self.hits
                .push(trailing(&mut area, 1), StudioHit::DrawerResize);
        } else {
            self.hits.push(area, StudioHit::ModalArea);
        }
        let header = rows(&mut area, 2);
        self.line(header, false);
        let files = drawer.kind == DrawerKind::Files;
        let heading = match drawer.kind {
            DrawerKind::Files => "Files",
            DrawerKind::Sheets => "Sheets",
            DrawerKind::Find => "Find",
            DrawerKind::Names => "Names",
        };
        self.label(header, heading, p.ink);
        if matches!(drawer.kind, DrawerKind::Find | DrawerKind::Names) {
            return;
        }
        for index in drawer.offset.. {
            if area.is_empty() {
                break;
            }
            let (label, active) = if files {
                let Some(item) = view.file_entries.get(index) else {
                    break;
                };
                (item.to_string_lossy(), false)
            } else {
                let Some(tab) = view.visible_sheets.get(index) else {
                    break;
                };
                (
                    tab.name.as_str().into(),
                    tab.sheet_id == view.active_sheet_id,
                )
            };
            let mut r = rows(&mut area, 1);
            self.hits.push(r, StudioHit::DrawerItem(index));
            if drawer.selected == index {
                self.pill(
                    r,
                    if view.focus == FocusArea::Drawer {
                        p.accent_soft_hover
                    } else {
                        p.btn_hover
                    },
                );
            }
            let [x, y, w, h] = self.px(columns(&mut r, 2));
            if active {
                self.ctx
                    .surf
                    .fill_circle(x + w / 2., y + h / 2., w / 5., p.accent);
            }
            self.ctx.draw_text(
                &label,
                self.px(r),
                self.size(UiFontRole::Primary),
                if active { p.accent } else { p.ink },
                Attrs::new(),
            );
        }
    }
}
