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
            (DrawerKind::Review, ActionId::ReviewDrawer),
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
        for (i, t) in view.drawer_titles(drawer.kind).iter().enumerate() {
            let r = if i == 0 { header } else { rows(&mut area, 1) };
            self.label(r, t, p.ink);
            if let Some(id) = super::super::text_ui::file_action(drawer.kind, i) {
                self.hits.push(r, StudioHit::Action(id));
            }
        }
        for index in drawer.offset.. {
            if area.is_empty() {
                break;
            }
            let Some(label) = view.drawer_label(drawer.kind, index) else {
                break;
            };
            let active = drawer.kind == DrawerKind::Sheets
                && view.visible_sheets[index].sheet_id == view.active_sheet_id;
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
