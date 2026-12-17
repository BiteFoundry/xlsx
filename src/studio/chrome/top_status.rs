use super::*;
use UiFontRole::{Primary, ScaleBadge, Secondary};

use crate::studio::actions::TABS;
impl Chrome<'_, '_> {
    fn tip(&mut self, r: &mut Rect, key: char) {
        let badge = columns(r, 2);
        self.pill(badge, self.ctx.palette.ink);
        self.center(
            badge,
            &key.to_string(),
            self.ctx.palette.chrome_bg,
            ScaleBadge,
        );
    }

    fn overflow(&mut self, row: &mut Rect) {
        let r = trailing(row, 4);
        self.label(r, "⋯", self.ctx.palette.ink);
        self.hits.push(r, StudioHit::RibbonOverflow);
    }

    pub(super) fn title(&mut self, mut row: Rect, view: &StudioFrameView<'_>) {
        let p = self.ctx.palette;
        self.fill(row, p.chrome_bar);
        self.line(row, false);
        let tips = view.keytips.is_some_and(|k| k.leader.is_none());
        let extra = if tips { 2 } else { 0 };
        for (i, id) in QUICK_ACCESS.into_iter().enumerate() {
            if row.width < 4 + extra {
                return;
            }
            let mut button = columns(&mut row, 4 + extra);
            let ink = self.action(button, id, view);
            if tips && ink.is_some() {
                self.tip(&mut button, (b'1' + i as u8) as char);
            }
            self.icon(button, id, ink.unwrap_or(p.subtle));
        }

        let tabs =
            TABS.map(|(id, label, key)| (id, label, key, self.width(label, Primary) + 2 + extra));
        let total = tabs.iter().map(|t| t.3).sum::<u16>();
        let compact = tips && row.width < total + 14;
        let fold = !compact && row.width < total + 14;
        if fold {
            self.overflow(&mut row);
        }
        for (id, label, key, width) in tabs.into_iter().rev() {
            let width = if compact { 3 } else { width };
            let active = id == view.ribbon_tab;
            if row.width < width || (fold && !active && id != RibbonTabId::Home) {
                continue;
            }
            let mut r = trailing(&mut row, width);
            self.hits.push(r, StudioHit::RibbonTab(id));
            if active {
                self.pill(r, p.accent_soft);
                self.line(r, true);
            }
            if tips {
                self.tip(&mut r, key);
            }
            if compact {
                continue;
            }
            self.label(r, label, if active { p.accent } else { p.ink_soft });
        }

        let external = match view.external_status {
            ExternalChangeStatus::Clean => "",
            ExternalChangeStatus::Missing => "Missing",
            ExternalChangeStatus::Inaccessible => "Inaccessible",
            ExternalChangeStatus::Modified => "Modified",
        };
        let badges = [
            (view.is_dirty, "*", "*", p.dirty_dot),
            (view.is_protected, "Protected", "P", p.badge_blue),
            (view.is_signed, "Signed", "S", p.badge_blue),
            (!external.is_empty(), external, "!", p.badge_amber),
            (view.deferred_recalc, "Deferred", "~", p.badge_amber),
        ];
        let full = badges
            .iter()
            .filter(|b| b.0)
            .map(|b| self.width(b.1, Secondary) + 2)
            .sum::<u16>()
            + 14
            <= row.width;
        for (visible, label, short, ink) in badges.into_iter().rev() {
            if visible {
                let (s, w) = if full {
                    (label, self.width(label, Secondary) + 2)
                } else {
                    (short, 2)
                };
                let r = trailing(&mut row, w);
                self.pill(r, p.surface_elevated);
                self.center(r, s, ink, Secondary);
            }
        }
        let mut budget = usize::from(row.width.saturating_sub(1));
        let mut title = middle_truncate(view.title, budget);
        while budget > 0 && self.width(&title, Primary) > row.width {
            budget -= 1;
            title = middle_truncate(view.title, budget);
        }
        self.label(row, &title, p.ink);
    }

    pub(super) fn ribbon(&mut self, mut row: Rect, view: &StudioFrameView<'_>) {
        let p = self.ctx.palette;
        self.fill(row, p.chrome_bg);
        self.line(row, false);
        columns(&mut row, 1);
        let Some((_, group, leader)) = TABS.iter().find(|t| t.0 == view.ribbon_tab) else {
            return;
        };
        let tips = view
            .keytips
            .and_then(|k| k.leader)
            .is_some_and(|k| k.eq_ignore_ascii_case(leader));
        let buttons: Vec<_> = view
            .actions
            .all()
            .iter()
            .filter(|a| a.group == *group)
            .map(|a| {
                let mut width = self.width(a.label, Primary);
                if view.ribbon_full {
                    width = width.max(self.width(a.keys[0], Secondary));
                }
                (a, width + if tips { 5 } else { 3 })
            })
            .collect();
        if buttons.iter().map(|b| b.1).sum::<u16>() > row.width {
            self.overflow(&mut row);
        }
        for (a, width) in buttons {
            if width > row.width {
                break;
            }
            let mut r = columns(&mut row, width);
            let ink = self.action(r, a.id, view);
            if let Some(key) = a.chord.filter(|_| tips && ink.is_some()) {
                self.tip(&mut r, key);
            }
            let ink = ink.unwrap_or(p.subtle);
            if view.ribbon_full {
                let label = rows(&mut r, 2);
                self.label(label, a.label, ink);
                self.center(r, a.keys[0], p.muted, Secondary);
            } else {
                self.label(r, a.label, ink);
            }
        }
    }

    pub(super) fn formula(
        &mut self,
        mut row: Rect,
        view: &StudioFrameView<'_>,
        editor: &mut Editor,
    ) -> Option<(u16, u16)> {
        let p = self.ctx.palette;
        self.fill(row, p.surface_elevated);
        self.line(row, false);
        let sel = &view.view.selection;
        let range = sel.range;
        let name = if range.start == range.end {
            sel.active.to_a1()
        } else {
            format!(
                "{}R × {}C",
                range.end.row - range.start.row + 1,
                range.end.col - range.start.col + 1
            )
        };
        let name_width = self.width(&name, Primary).max(9) + 2;
        let mut controls = columns(&mut row, name_width + 10);
        let mut strip = rows(&mut controls, 1);
        let name_box = columns(&mut strip, name_width);
        self.hits.push(name_box, StudioHit::NameBox);
        let mut cursor = None;
        if view.focus == FocusArea::NameBox {
            self.fill(name_box, p.accent_soft);
            editor.set_width(name_box.width);
            cursor = self
                .ctx
                .input_strip(editor, view.draft, name_box, self.area, self.cell, true);
        } else {
            self.pill(name_box, p.chrome_bar);
            self.label(name_box, &name, p.ink);
        }
        let editing = *view.mode != EditMode::Ready || view.focus == FocusArea::FormulaBar;
        for (hit, label, color) in [
            (StudioHit::CancelEdit, "×", p.dirty_dot),
            (StudioHit::CommitEdit, "✓", p.saved_dot),
        ] {
            let r = columns(&mut strip, 3);
            if editing {
                self.hits.push(r, hit);
            }
            self.label(r, label, if editing { color } else { p.subtle });
        }
        self.label(strip, "fx", p.muted);
        if row.is_empty() {
            return cursor;
        }
        self.hits.push(row, StudioHit::FormulaBar);
        if view.focus == FocusArea::FormulaBar {
            self.line(row, true);
            return self.formula_lines(row, view.draft, editor, true);
        }
        let value;
        let text = if editing {
            view.draft
        } else if let Some(data) = view.grid.cells.get(&(sel.active.row, sel.active.col)) {
            value = if data.formula_hidden {
                String::new()
            } else {
                data.formula
                    .as_deref()
                    .map(ops::formula_text)
                    .unwrap_or_else(|| ops::plain(&data.value))
            };
            &value
        } else {
            ""
        };
        self.formula_lines(row, text, editor, false);
        cursor
    }

    fn formula_lines(
        &mut self,
        field: Rect,
        text: &str,
        editor: &mut Editor,
        active: bool,
    ) -> Option<(u16, u16)> {
        let width = field.width;
        if active {
            editor.set_width(width);
            editor.set_clipped_rows(0);
        }
        if field.height == 1 {
            return self
                .ctx
                .input_strip(editor, text, field, self.area, self.cell, active);
        }
        // At a soft wrap the boundary byte belongs to the following visual row,
        // as in Editor::vertical and Editor::click.
        let edge = |row, col| wrapped_click_to_byte_offset(text, width, row, col, 0);
        let caret = text.floor_char_boundary(editor.caret);
        let current = if active {
            let n = visual_row_count(&text[..caret], width).saturating_sub(1);
            n + usize::from(caret < text.len() && edge(n + 1, 0) == caret)
        } else {
            0
        };
        let first = (current + 1).saturating_sub(usize::from(field.height));
        for dy in 0..field.height {
            let n = first + usize::from(dy);
            let (start, end) = (edge(n, 0), edge(n, width));
            let line = Rect::new(field.x, field.y + dy, width, 1);
            // Wrapped rows never scroll horizontally, including a full final row.
            self.ctx
                .input_strip(editor, &text[start..end], line, self.area, self.cell, false);
            if active && n == current {
                let before = &text[start..caret.max(start)];
                let col = (before.width() as u16).min(width - 1);
                editor.cursor = Some((line.x + col, line.y));
                if editor.composing() {
                    let pre = before[..before.floor_char_boundary(before.len().saturating_sub(1))]
                        .width() as u16;
                    self.line(
                        Rect::new(line.x + pre, line.y, col.saturating_sub(pre), 1),
                        true,
                    );
                }
            }
        }
        if active {
            editor.cursor
        } else {
            None
        }
    }
}

impl Chrome<'_, '_> {
    pub(super) fn status(&mut self, view: &StudioFrameView<'_>) {
        use ActionId::*;
        let p = self.ctx.palette;
        let mut row = self.area;
        self.fill(row, p.chrome_bar);
        let [x, y, w, _] = self.px(row);
        self.ctx.surf.fill_rect([x, y, w, 1.], p.hairline);
        let mode = match view.mode {
            EditMode::Ready => "Ready",
            EditMode::Enter { .. } => "Enter",
            EditMode::Edit { .. } => "Edit",
        };
        let pill = columns(&mut row, 8);
        self.pill(pill, p.accent_soft);
        self.label(pill, mode, p.accent);
        let zoom = format!("{}%", view.zoom);
        let plus = trailing(&mut row, 4);
        // Keep the drag track stationary across the two/three-digit boundary.
        let percent = trailing(&mut row, self.width("200%", Primary) + 2);
        if row.width >= 58 {
            self.slider(trailing(&mut row, 16), view.zoom);
        }
        let minus = trailing(&mut row, 4);
        let ime = trailing(&mut row, 5);
        for (r, id, label) in [
            (ime, ViewToggleHangul, if view.hangul { "한" } else { "EN" }),
            (minus, ViewZoomOut, "−"),
            (percent, ViewZoomReset, zoom.as_str()),
            (plus, ViewZoomIn, "+"),
        ] {
            let color = self.action(r, id, view);
            self.label(r, label, color.unwrap_or(p.subtle));
        }
        if !view.mouse_captured {
            let r = trailing(&mut row, self.width("Mouse off · F1 W C", Secondary) + 2);
            self.center(r, "Mouse off · F1 W C", p.badge_amber, Secondary);
        }
        columns(&mut row, 1);
        trailing(&mut row, 1);
        if let Some((message, level)) = view.toast {
            Toast { message, level }.render(self.ctx, self.area, self.cell, row);
        } else {
            self.hits.push(row, StudioHit::StatusStatsCopy);
            let s = view.stats;
            let number = |n: Option<f64>| n.map_or_else(|| "—".into(), |v| v.to_string());
            let stale = if s.has_stale_values { "~" } else { "" };
            let sum = format!("{stale}Sum {}", s.sum);
            let all = format!(
                "{sum}  ·  Avg {}  ·  Count {}  ·  Min {}  ·  Max {}",
                number(s.avg),
                s.count,
                number(s.min),
                number(s.max)
            );
            let text = if self.width(&all, Secondary) <= row.width {
                &all
            } else {
                &sum
            };
            self.center(row, text, p.ink_soft, Secondary);
        }
    }

    fn slider(&mut self, r: Rect, zoom: u16) {
        self.hits.push(r, StudioHit::ZoomSlider(r));
        let p = self.ctx.palette;
        let [x, y, w, h] = self.px(r);
        let cw = f32::from(self.cell.0);
        let offset = (0..r.width)
            .min_by_key(|&col| zoom_from_slider_offset(col, r.width).abs_diff(zoom))
            .unwrap();
        let start = x + cw / 2.;
        let mid = y + h / 2.;
        let filled = f32::from(offset) * cw;
        self.ctx
            .surf
            .fill_rect([start, mid - 1., w - cw, 2.], p.border_strong);
        self.ctx
            .surf
            .fill_rect([start, mid - 1., filled, 2.], p.accent);
        self.ctx
            .surf
            .fill_circle(start + filled, mid, cw / 2., p.accent);
        self.ctx
            .surf
            .fill_circle(start + filled, mid, cw / 4., p.surface_elevated);
    }
}
