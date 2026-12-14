use super::*;
use std::path::PathBuf;

/// DrawerItem indices are relative to this listing, including the parent at zero.
/// The frozen frame carries a display name only, so browse the launch directory.
pub fn file_drawer_entries() -> Result<Vec<PathBuf>, ops::OpsError> {
    let root = ops::PathScope::default().resolve(".")?;
    let mut folders = Vec::new();
    let mut books = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let mut name = PathBuf::from(entry.file_name());
        if kind.is_dir() {
            name.push("");
            folders.push(name);
        } else if kind.is_file()
            && name.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("xlsx") || ext.eq_ignore_ascii_case("xlsm")
            })
        {
            books.push(name);
        }
    }
    folders.sort();
    books.sort();
    let mut entries = vec![PathBuf::from("..")];
    entries.extend(folders);
    entries.extend(books);
    Ok(entries)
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
        self.label(header, if files { "Files" } else { "Sheets" }, p.ink);
        let listing = if files {
            match file_drawer_entries() {
                Ok(items) => items,
                Err(err) => {
                    self.label(rows(&mut area, 1), &err.to_string(), p.badge_amber);
                    return;
                }
            }
        } else {
            Vec::new()
        };
        for index in drawer.offset.. {
            if area.is_empty() {
                break;
            }
            let (label, active) = if files {
                let Some(item) = listing.get(index) else {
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
