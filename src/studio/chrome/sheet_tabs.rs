use super::*;

impl Chrome<'_, '_> {
    pub(super) fn tabs(&mut self, view: &StudioFrameView<'_>) {
        let p = self.ctx.palette;
        let mut row = self.area;
        self.fill(row, p.chrome_bar);
        self.line(row, false);
        let sheets = view.visible_sheets;
        let active = sheets
            .iter()
            .position(|s| s.sheet_id == view.active_sheet_id)
            .unwrap_or_default();
        for (label, hit, enabled) in [
            ("‹", StudioHit::SheetPrev, active > 0),
            ("›", StudioHit::SheetNext, active + 1 < sheets.len()),
        ] {
            let r = columns(&mut row, 3);
            self.label(r, label, if enabled { p.ink } else { p.subtle });
            if enabled {
                self.hits.push(r, hit);
            }
        }
        let list = columns(&mut row, 4);
        let color = self.action(list, ActionId::ViewToggleSheetsDrawer, view);
        self.label(list, "☰", color.unwrap_or(p.subtle));

        // Keep the active tab on screen, scrolling earlier tabs out as needed.
        let mut first = active;
        let mut remaining = row.width;
        for i in (0..=active).rev() {
            let Some(sheet) = sheets.get(i) else { break };
            let width = self.width(&sheet.name, UiFontRole::Primary) + 4;
            if width > remaining {
                break;
            }
            first = i;
            remaining -= width;
        }
        for sheet in &sheets[first..] {
            let selected = sheet.sheet_id == view.active_sheet_id;
            let width = self.width(&sheet.name, UiFontRole::Primary) + 4;
            if width > row.width && !selected {
                break;
            }
            let r = columns(&mut row, width);
            self.hits.push(r, StudioHit::SheetTab(sheet.sheet_id));
            if selected {
                self.fill(r, p.surface_elevated);
                self.line(r, true);
            }
            self.label(r, &sheet.name, if selected { p.accent } else { p.ink_soft });
        }
    }
}
