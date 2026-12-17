use super::actions::{ActionId::*, QUICK_ACCESS};
use super::geom::{
    DrawerKind, EditMode, FocusArea, GridGeom, ModalView, StudioFrameView,
    StudioHit::{self, *},
};
use crate::ops::{self, ExternalChangeStatus};
use bitefoundry_runtime::{sanitize_terminal_inline, sanitize_terminal_text};
use bitefoundry_theme::ThemePickerState;
use bitefoundry_tui_chrome::{
    centered_modal_rect, clear_box_area, draw_elevated_card, fill_surface, fit_cols_with,
    render_confirm_modal_with_layout, render_context_menu, render_help_modal, render_list_modal,
    render_palette_modal, render_path_input_modal, selection_offset, truncate_width,
    wrap_plain_text, Editor, FrameStyles, ToastLevel,
};
use bitefoundry_tui_mouse::{
    render_horizontal_scrollbar, render_scrollbar, HitMap, HorizontalScrollbarGeom, ScrollbarGeom,
    ScrollbarStyle,
};
use bitefoundry_xlsx::{
    col_to_letters, BorderLineStyle, BorderStyle, CellCoord, CellValue, EditValue,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

pub(super) fn color([r, g, b, _]: [u8; 4]) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(r, g, b)
}
impl StudioFrameView<'_> {
    /// A sheet's name, hidden sheets included.
    pub(super) fn sheet_name(&self, id: u32) -> String {
        let info = self.session.workbook().info();
        let sheet = info.sheets.iter().find(|s| s.sheet_id == id);
        sheet.map_or_else(|| id.to_string(), |s| s.name.clone())
    }
    pub(super) fn tab_label(&self, id: u32, name: &str) -> String {
        if self.ghost == Some(id) {
            format!("↔ {}", self.grid.name)
        } else {
            name.into()
        }
    }
    pub(super) fn drawer_titles(&self, k: DrawerKind) -> Vec<String> {
        let f = self.find_state;
        match k {
            DrawerKind::Find => vec![
                "Find  [Tab] Replace".into(),
                format!("{} {}", if f.replace_tab { "Find" } else { ">" }, f.query),
                format!(
                    "{} {}",
                    if f.replace_tab { ">" } else { "With" },
                    f.replacement
                ),
                if f.replace_tab {
                    "Enter · Replace all"
                } else {
                    "F3 · Next"
                }
                .into(),
            ],
            DrawerKind::Files => vec![
                format!("Files · {}", self.file_query.unwrap_or("Browse")),
                "Tab Browse · F4 Path".into(),
                "F5 Index folder".into(),
                "F7 Clear recent".into(),
                "F9 Clear folder index".into(),
            ],
            DrawerKind::Names => vec!["Names".into(), "+ Add  F2 Edit  Del".into()],
            _ => vec![format!("{k:?}")],
        }
    }
    pub(super) fn drawer_label(&self, k: DrawerKind, i: usize) -> Option<String> {
        Some(match k {
            DrawerKind::Find => {
                let m = self.find_state.matches.get(i)?;
                format!(
                    "{}!{} {}",
                    self.sheet_name(m.sheet_id),
                    m.coord.to_a1(),
                    m.text
                )
            }
            DrawerKind::Names => {
                let n = self.names_state.names.get(i)?;
                format!("{} = {}", n.name, n.formula)
            }
            DrawerKind::Files => {
                let p = self.file_entries.get(i)?;
                if let Some(h) = self.search_hits.iter().find(|h| &h.path == p) {
                    format!("{} {}!{} {}", h.file_name, h.sheet, h.address, h.snippet)
                } else if p.is_absolute() {
                    format!(
                        "{} · {}",
                        p.file_name()?.to_string_lossy(),
                        p.parent()?.display()
                    )
                } else {
                    p.to_string_lossy().into()
                }
            }
            DrawerKind::Sheets => self.visible_sheets.get(i)?.name.clone(),
            DrawerKind::Review => {
                use super::review_drawer::ReviewItem::*;
                let item = self.reviews.get(i)?;
                let desc = match item {
                    Note(n) => format!("Note {}", n.text),
                    Thread { root, replies } => format!("Thread +{} {}", replies.len(), root.text),
                };
                format!("{} {}", item.coord(), desc)
            }
        })
    }
}
pub(super) fn file_action(k: DrawerKind, i: usize) -> Option<super::actions::ActionId> {
    (k == DrawerKind::Files && i >= 2).then(|| [IndexFolder, ClearRecent, ClearFolderIndex][i - 2])
}
pub fn modal_rect(area: Rect, modal: &ModalView) -> Rect {
    // Chrome centers its cards with two columns and one row of breathing room.
    match modal {
        ModalView::ContextMenu(menu) => menu.popup_rect(area),
        ModalView::Help(_) => centered_modal_rect(area, 128, 28),
        ModalView::ThemePicker(t) => {
            centered_modal_rect(area, 60, t.state.filtered.len().clamp(1, 14) as u16 + 4)
        }

        ModalView::List(s) => centered_modal_rect(area, 82, s.items.len().clamp(1, 16) as u16 + 6),
        ModalView::PathInput(s) => {
            centered_modal_rect(area, 82, if s.show_caption { 11 } else { 8 })
        }
        ModalView::Confirm(s) => {
            let lines = wrap_plain_text(&s.summary, 62).len() + s.blast_radius.len();
            centered_modal_rect(area, 76, (lines + 8).min(area.height as usize) as u16)
        }
        _ => centered_modal_rect(area, 76, 22),
    }
}

pub fn render_text(
    buf: &mut Buffer,
    area: Rect,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    geom: &mut GridGeom,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    if area.is_empty() {
        return None;
    }
    editor.cursor = None;
    hits.clear();
    clear_box_area(buf, area);
    let mut frame = TextFrame {
        buf,
        hits,
        fs: FrameStyles::from_semantic(view.styles),
        styles: ops::StyleCache::default(),
    };
    // Paint the theme's body colors so no cell keeps the terminal's default colors.
    fill_surface(frame.buf, area, frame.fs.body);
    frame.top(view, editor);
    frame.grid(view, editor, geom);
    super::grid_pixel::objects(
        view,
        geom,
        frame.hits,
        super::grid_pixel::Canvas::Text(frame.buf),
    );
    super::grid_pixel::overlays(view, geom, frame.hits, |[x, y, w, h], c, t| {
        let r = Rect::new(
            geom.area.x + x as u16,
            geom.area.y + y as u16,
            w as u16,
            h as u16,
        );
        let ink = Style::default().fg(color(c));
        match t {
            "▪" => frame.buf.set_style(r, ink.add_modifier(Modifier::REVERSED)),
            "" | "-" => {
                frame
                    .buf
                    .set_style(r, ink.add_modifier(Modifier::UNDERLINED));
                for y in r.top()..r.bottom() {
                    frame.buf[(r.right() - 1, y)].set_symbol(if t == "-" {
                        if view.phase {
                            "┊"
                        } else {
                            "┋"
                        }
                    } else {
                        "┃"
                    });
                }
            }
            _ => put(frame.buf, r, t, frame.fs.selected),
        }
    });
    frame.left(view);
    frame.tabs(view);
    frame.status(view);
    if let Some(modal) = view.modal {
        let rect = modal_rect(area, modal);
        return render_modal(buf, rect, view, editor, hits);
    }
    editor.cursor
}

/// Consume a horizontal slice without crossing the right edge of a region.
fn take(line: &mut Rect, width: u16) -> Rect {
    let part = Rect {
        width: width.min(line.width),
        ..*line
    };
    line.x += part.width;
    line.width -= part.width;
    part
}

fn put(buf: &mut Buffer, r: Rect, text: &str, style: Style) {
    if !r.is_empty() {
        let width = usize::from(r.width);
        buf.set_stringn(
            r.x,
            r.y,
            fit_cols_with(text, width, sanitize_terminal_inline),
            width,
            style,
        );
    }
}

struct TextFrame<'a> {
    buf: &'a mut Buffer,
    hits: &'a mut HitMap<StudioHit>,
    fs: FrameStyles,
    styles: ops::StyleCache,
}

impl TextFrame<'_> {
    fn button(&mut self, line: &mut Rect, text: &str, style: Style, hit: StudioHit) {
        let r = take(line, text.width() as u16);
        put(self.buf, r, text, style);
        self.hits.push(r, hit);
    }

    fn top(&mut self, v: &StudioFrameView<'_>, editor: &mut Editor) {
        let l = v.layout;
        let fs = self.fs;
        fill_surface(self.buf, l.top, fs.bar);
        let mut lines = l.top.rows();
        let buttons = QUICK_ACCESS.map(|id| v.actions.all().iter().find(|a| a.id == id).unwrap());
        let mut qat = lines.next().unwrap_or_default();
        let title = if l.title_rows == 2 {
            std::mem::replace(&mut qat, lines.next().unwrap_or_default())
        } else {
            let extra = if v.keytips.is_some() { 4 } else { 2 };
            let width = qat
                .width
                .saturating_sub(buttons.iter().map(|a| a.label.width() as u16 + extra).sum());
            take(&mut qat, width)
        };
        let mut badges = String::new();
        for (state, badge) in [
            (v.is_dirty, "* "),
            (v.is_protected, "L Protected "),
            (v.is_signed, "Signed "),
            (v.deferred_recalc, "~ Deferred "),
        ] {
            if state {
                badges.push_str(badge);
            }
        }
        if v.external_status != ExternalChangeStatus::Clean {
            badges.push_str(&format!("External {:?} ", v.external_status));
        }
        if badges.width() + v.title.width() > title.width as usize {
            badges = badges
                .replace("L Protected ", "L ")
                .replace("~ Deferred ", "~ ");
        }
        put(self.buf, title, &format!("{badges}{}", v.title), fs.title);
        for (i, a) in buttons.iter().enumerate() {
            let label = if v.keytips.is_some() {
                format!("[{}:{}]", i + 1, a.label)
            } else {
                format!("[{}]", a.label)
            };
            self.button(&mut qat, &label, fs.pill, Action(a.id));
        }

        let ribbon: Vec<_> = lines.by_ref().take(l.ribbon_rows as usize).collect();
        if !ribbon.is_empty() || v.keytips.is_some() {
            self.ribbon(v, &ribbon, title);
        }
        let Some(mut line) = lines.next() else { return };
        let name = take(&mut line, 12);
        self.hits.push(name, NameBox);
        let active = v.view.selection.active;
        if v.focus == FocusArea::NameBox {
            editor.draw(
                self.buf,
                name,
                &sanitize_terminal_inline(v.draft),
                &fs,
                true,
                false,
            );
        } else {
            put(self.buf, name, &format!(" {active}"), fs.active_pill);
        }
        self.button(&mut line, "[×]", fs.pill, CancelEdit);
        self.button(&mut line, "[✓]", fs.pill, CommitEdit);
        put(self.buf, take(&mut line, 4), " fx ", fs.accent);
        line.height = l.formula_rows;
        self.hits.push(line, FormulaBar);
        let editing = v.focus == FocusArea::FormulaBar;
        let content = if editing || !matches!(v.mode, EditMode::Ready) {
            v.draft.to_owned()
        } else if let Some(cell) = v.grid.cells.get(&(active.row, active.col)) {
            match &cell.formula {
                Some(f) if !cell.formula_hidden => ops::formula_text(f),
                _ => ops::plain(&cell.value),
            }
        } else {
            String::new()
        };
        editor.draw(
            self.buf,
            line,
            &editor_text(&content, line.height),
            &fs,
            editing,
            line.height > 1,
        );
    }

    fn ribbon(&mut self, v: &StudioFrameView<'_>, ribbon: &[Rect], title: Rect) {
        let tabs = super::actions::TABS;
        let mut line = ribbon.first().copied().unwrap_or(title);
        let leader = v
            .keytips
            .and_then(|k| k.leader)
            .map(|c| c.to_ascii_uppercase());
        if leader.is_none() {
            if v.keytips.is_some() {
                fill_surface(self.buf, line, self.fs.bar);
            }
            let compact = line.width < 86;
            let collapsed = line.width < 74;
            for (id, label, key) in tabs {
                let label = if compact && key == 'P' {
                    "Layout"
                } else {
                    label
                };
                let label = if collapsed && v.keytips.is_some() && key != 'W' && key != 'H' {
                    format!("[{key}] ")
                } else if v.keytips.is_some() {
                    format!("[{key}]{label} ")
                } else {
                    format!(" {label} ")
                };
                let style = if id == v.ribbon_tab {
                    self.fs.active_pill.add_modifier(Modifier::UNDERLINED)
                } else {
                    self.fs.body
                };
                self.button(&mut line, &label, style, RibbonTab(id));
            }
            if v.keytips.is_some() {
                self.button(
                    &mut line,
                    "[/] Palette",
                    self.fs.keycap,
                    Action(ViewCommandPalette),
                );
                return;
            }
        }
        let key = leader.unwrap_or_else(|| tabs.iter().find(|t| t.0 == v.ribbon_tab).unwrap().2);
        let commands: Vec<_> = v
            .actions
            .all()
            .iter()
            .filter(|a| a.leader == Some(key))
            .collect();
        let rows = if ribbon.is_empty() {
            std::slice::from_ref(&title)
        } else {
            &ribbon[usize::from(leader.is_none())..]
        };
        let per_row = commands.len().div_ceil(rows.len().max(1)).max(1);
        for (mut line, group) in rows.iter().copied().zip(commands.chunks(per_row)) {
            fill_surface(self.buf, line, self.fs.bar);
            for a in group {
                let label = if leader.is_some() {
                    format!("[{}]{} ", a.chord.unwrap(), a.label)
                } else {
                    format!(" {} ", a.label)
                };
                if label.width() + 3 > line.width as usize {
                    self.button(&mut line, " … ", self.fs.keycap, RibbonOverflow);
                    break;
                }
                self.button(&mut line, &label, self.fs.pill_keycap, Action(a.id));
            }
        }
    }

    fn grid(&mut self, v: &StudioFrameView<'_>, editor: &mut Editor, geom: &mut GridGeom) {
        let area = v.layout.grid;
        let state = v.view;
        let fs = self.fs;
        *geom = GridGeom {
            area,
            cell: (1, 1),
            header_height: 1,
            ..Default::default()
        };
        if area.width < 2 || area.height < 2 {
            return;
        }
        let header = (state
            .top_row
            .saturating_add(area.height.into())
            .to_string()
            .len()
            .max(4) as u16
            + 1)
        .min(area.width - 1);
        geom.header_width = header.into();
        super::grid_pixel::project(v, geom, area.width - 1, area.height - 1, 1.);
        let corner = Rect::new(area.x, area.y, header, 1);
        put(
            self.buf,
            corner,
            &format!("{:>w$}│", "◢", w = header as usize - 1),
            fs.muted,
        );
        self.hits.push(corner, SelectAll);
        for &(col, x, end) in &geom.cols {
            let rect = Rect::new(area.x + x as u16, area.y, (end - x) as u16, 1);
            let label = format!("{:^w$}│", col_to_letters(col), w = rect.width as usize - 1);
            put(self.buf, rect, &label, fs.pill_keycap);
            self.hits.push(rect, ColumnHeader(col));
            self.hits
                .push(Rect::new(rect.right() - 1, rect.y, 1, 1), ColumnResize(col));
        }
        for &(row, y, bottom) in &geom.rows {
            let r = Rect::new(area.x, area.y + y as u16, header, (bottom - y) as u16);
            put(
                self.buf,
                r,
                &format!("{row:>w$}│", w = header as usize - 1),
                fs.pill_label,
            );
            self.hits.push(r, RowHeader(row));
            self.hits
                .push(Rect::new(r.right() - 1, r.y, 1, r.height), RowResize(row));
        }
        for (coord, [x, y, w, h]) in super::grid_pixel::cells(geom) {
            let mut rect = Rect::new(area.x + x as u16, area.y + y as u16, w as u16, h as u16);
            self.hits.push(rect, Cell(coord));
            if rect.width > 1 {
                rect.width -= 1;
                for y in rect.y..rect.bottom() {
                    self.buf[(rect.right(), y)]
                        .set_symbol("│")
                        .set_style(fs.rule);
                }
            }
            if coord == state.selection.active
                && v.point.is_none_or(|p| p.active_ref.is_none())
                && v.focus == FocusArea::Grid
                && !matches!(v.mode, EditMode::Ready)
            {
                let text = editor_text(v.draft, rect.height);
                editor.draw(self.buf, rect, &text, &fs, true, rect.height > 1);
            } else {
                self.cell(v, coord, rect);
            }
        }

        let vertical = ScrollbarGeom::new(
            Rect::new(area.right() - 1, area.y + 1, 1, area.height - 2),
            CellCoord::MAX_ROW as usize,
            geom.rows.len(),
            (state.top_row - 1) as usize,
        );
        let horizontal = HorizontalScrollbarGeom::new(
            Rect::new(
                area.x + header,
                area.bottom() - 1,
                area.width - header - 1,
                1,
            ),
            CellCoord::MAX_COL as usize,
            geom.cols.len(),
            (state.left_col - 1) as usize,
        );
        render_scrollbar(
            self.buf,
            vertical,
            fs.accent,
            fs.rule,
            ScrollbarStyle::TrackAndThumb,
        );
        render_horizontal_scrollbar(
            self.buf,
            horizontal,
            fs.accent,
            fs.rule,
            ScrollbarStyle::TrackAndThumb,
        );
        self.hits.push(vertical.track, VerticalTrack);
        self.hits.push(vertical.thumb_rect(), VerticalThumb);
        self.hits.push(horizontal.track, HorizontalTrack);
        self.hits.push(horizontal.thumb_rect(), HorizontalThumb);
        geom.vertical = Some(vertical);
        geom.horizontal = Some(horizontal);
    }

    fn cell(&mut self, v: &StudioFrameView<'_>, coord: CellCoord, rect: Rect) {
        let CellCoord { row, col } = coord;
        let selection = &v.view.selection;
        let mut text = String::new();
        let mut style = if coord == selection.active {
            self.fs
                .selected
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else if selection.contains(coord) {
            text.push('>');
            self.fs.selected.add_modifier(Modifier::UNDERLINED)
        } else {
            self.fs.body
        };
        if v.array_ranges.iter().any(|(_, range, dynamic)| {
            *dynamic
                && (range.start.row..=range.end.row).contains(&row)
                && (range.start.col..=range.end.col).contains(&col)
        }) {
            text.push('#');
        }
        if let Some(c) = v.grid.cells.get(&(row, col)) {
            if matches!(c.value, CellValue::Error(_)) {
                text.push('!');
            }
            if c.formula_hidden {
                text.push('L');
            }
            if c.formula.is_some() && !v.show_formulas && !c.formula_hidden {
                text.push('ƒ');
            }
            let (s, value, fg, bg, align, bar) =
                super::grid_pixel::styled(v, &mut self.styles, c, rect.width as usize);
            if let Some(fg) = fg {
                style = style.fg(color(fg))
            }
            if let Some(bg) = bg {
                style = style.bg(color(bg))
            }
            for (on, m) in [
                (s.font.bold, Modifier::BOLD),
                (s.font.italic, Modifier::ITALIC),
                (s.font.underline, Modifier::UNDERLINED),
            ] {
                if on {
                    style = style.add_modifier(m)
                }
            }
            text.push_str(&value);
            self.buf.set_style(rect, style);
            let wrapped;
            let lines = if s.alignment.wrap_text {
                wrapped = wrap_plain_text(&text, rect.width as usize);
                &wrapped[..]
            } else {
                std::slice::from_ref(&text)
            };
            let top = (rect.height.saturating_sub(lines.len() as u16) as f32
                * super::grid_pixel::vertical(s.alignment.vertical)) as usize;
            for (mut r, t) in rect.rows().skip(top).zip(lines) {
                if c.style_index.is_some() {
                    let pad = (f32::from(r.width.saturating_sub(t.width() as u16)) * align) as u16;
                    take(&mut r, pad);
                }
                put(self.buf, r, t, style);
            }
            if let Some(bar) = bar {
                let (x, w, axis, fill) = bar.span(rect.width as f32);
                let r = Rect::new(rect.x + x as u16, rect.y, w.round() as u16, rect.height)
                    .intersection(rect);
                self.buf.set_style(r, Style::default().bg(color(fill)));
                if axis > 0. {
                    self.buf[(rect.x + (axis as u16).min(rect.width - 1), rect.y)].set_style(
                        Style::default().bg(color(
                            bar.axis_color
                                .as_ref()
                                .and_then(super::grid_pixel::rgb)
                                .unwrap_or(v.palette.ink),
                        )),
                    );
                }
            }
            self.borders(rect, &s.border, style);
        } else if let Some(s) = super::grid_pixel::blank_style(v, &mut self.styles, coord) {
            // Inherited fills, borders and conditional formats of a blank cell.
            if let Some(bg) = super::grid_pixel::fill_rgba(&s) {
                style = style.bg(color(bg))
            }
            self.buf.set_style(rect, style);
            put(self.buf, rect, &text, style);
            self.borders(rect, &s.border, style);
        } else if !text.is_empty() || selection.contains(coord) {
            self.buf.set_style(rect, style);
            put(self.buf, rect, &text, style);
        }
    }
    /// Border marks on the gridlines beside `rect`; the scrollbars are painted over them later.
    fn borders(&mut self, rect: Rect, b: &BorderStyle, style: Style) {
        for (edge, x, y, ch) in [
            (&b.top, Some(rect.right()), rect.y, "▀"),
            (
                &b.bottom,
                Some(rect.right()),
                rect.bottom().saturating_sub(1),
                "▄",
            ),
            (&b.left, rect.x.checked_sub(1), rect.y, "┃"),
            (&b.right, Some(rect.right()), rect.y, "┃"),
        ] {
            if edge.style == BorderLineStyle::None {
                continue;
            }
            if let Some(cell) = x.and_then(|x| self.buf.cell_mut((x, y))) {
                cell.set_symbol(ch).set_style(style);
            }
        }
    }
    fn left(&mut self, v: &StudioFrameView<'_>) {
        let mut dock = v.layout.left;
        let rail = take(&mut dock, v.layout.rail_cols);
        let fs = self.fs;
        fill_surface(self.buf, rail, fs.sidebar);
        for (line, (label, id, kind)) in rail.rows().zip([
            ("File", ViewToggleFilesDrawer, DrawerKind::Files),
            ("Shts", ViewToggleSheetsDrawer, DrawerKind::Sheets),
            ("Rev", ReviewDrawer, DrawerKind::Review),
        ]) {
            let active = v.drawer.is_some_and(|d| d.kind == kind);
            put(
                self.buf,
                line,
                label,
                if active {
                    fs.active_pill
                } else {
                    fs.pill_label
                },
            );
            self.hits.push(line, Action(id));
        }
        let Some(drawer) = v.drawer else { return };
        let rect = v.layout.drawer_overlay.unwrap_or(dock);
        if rect.is_empty() {
            return;
        }
        if v.layout.drawer_overlay.is_some() {
            self.hits.push(rect, ModalArea);
            clear_box_area(self.buf, rect);
        }
        fill_surface(self.buf, rect, fs.sidebar);
        let mut content = rect;
        let mut lines = take(&mut content, rect.width - 1).rows();
        self.hits.push(content, DrawerResize);
        for r in content.rows() {
            put(self.buf, r, "│", fs.rule);
        }
        for (i, title) in v.drawer_titles(drawer.kind).into_iter().enumerate() {
            let r = lines.next().unwrap_or_default();
            put(self.buf, r, &title, fs.title);
            if let Some(id) = file_action(drawer.kind, i) {
                self.hits.push(r, Action(id));
            }
        }
        for (i, r) in (drawer.offset..).zip(lines) {
            let label = v.drawer_label(drawer.kind, i);
            let Some(label) = label else { break };
            let selected = i == drawer.selected;
            let prefix = if selected { "> " } else { "  " };
            put(
                self.buf,
                r,
                &format!("{prefix}{label}"),
                if selected { fs.selected } else { fs.body },
            );
            self.hits.push(r, DrawerItem(i));
        }
    }

    fn tabs(&mut self, v: &StudioFrameView<'_>) {
        let tabs = v.layout.sheet_tabs;
        fill_surface(self.buf, tabs, self.fs.bar);
        let Some(mut line) = tabs.rows().next() else {
            return;
        };
        for (label, hit) in [
            ("[‹]", SheetPrev),
            ("[›]", SheetNext),
            ("[☰]", Action(ViewToggleSheetsDrawer)),
        ] {
            self.button(&mut line, label, self.fs.keycap, hit);
        }
        let add = Rect::new(
            line.right().saturating_sub(3).max(line.x),
            line.y,
            3.min(line.width),
            1,
        );
        line.width -= add.width;
        put(self.buf, add, "[+]", self.fs.keycap);
        self.hits.push(add, StudioHit::SheetAdd);
        let active = v
            .visible_sheets
            .iter()
            .position(|s| s.sheet_id == v.active_sheet_id)
            .unwrap_or(0);
        let mut start = active;
        let mut used = 0;
        for i in (0..=active).rev() {
            let Some(sheet) = v.visible_sheets.get(i) else {
                return;
            };
            used += sanitize_terminal_inline(&sheet.name).width() + 2;
            if used > line.width as usize {
                break;
            }
            start = i;
        }
        for sheet in &v.visible_sheets[start..] {
            if line.width < 3 {
                break;
            }
            let name = truncate_width(
                &sanitize_terminal_inline(&sheet.name),
                line.width as usize - 2,
            );
            let (label, style) = if sheet.sheet_id == v.active_sheet_id {
                (
                    format!("[{name}]"),
                    self.fs.active_pill.add_modifier(Modifier::UNDERLINED),
                )
            } else {
                (format!(" {name} "), self.fs.pill)
            };
            let style = v
                .tab_colors
                .get(&sheet.sheet_id)
                .and_then(super::grid_pixel::rgb)
                .map_or(style, |c| style.fg(color(c)));
            self.button(
                &mut line,
                &v.tab_label(sheet.sheet_id, &label),
                style,
                SheetTab(sheet.sheet_id),
            );
        }
    }

    fn status(&mut self, v: &StudioFrameView<'_>) {
        let status = v.layout.status;
        let fs = self.fs;
        fill_surface(self.buf, status, fs.bar);
        let mut lines = status.rows();
        let Some(mut line) = lines.next() else { return };
        let mode = match v.mode {
            EditMode::Ready => "Ready",
            EditMode::Edit { .. } => "Edit",
            EditMode::Enter { .. } => "Enter",
        };
        put(self.buf, take(&mut line, 6), mode, fs.active_pill);
        let mouse = if v.mouse_captured { "" } else { "F1 W C " };
        let input = if v.hangul { "[한] " } else { "[EN] " };
        let zoom = format!(" {}% ", v.zoom);
        let space = line
            .width
            .saturating_sub((mouse.width() + input.width() + zoom.width() + 2) as u16);
        let mut center = take(&mut line, space);
        put(
            self.buf,
            take(&mut line, mouse.len() as u16),
            mouse,
            fs.accent,
        );
        self.button(&mut line, input, fs.keycap, Action(ViewToggleHangul));
        self.button(&mut line, "−", fs.accent, Action(ViewZoomOut));
        self.button(&mut line, &zoom, fs.body, Action(ViewZoomReset));
        self.button(&mut line, "+", fs.accent, Action(ViewZoomIn));

        if let Some((message, level)) = v.toast {
            let row = lines.next().unwrap_or_else(|| {
                let width = message.width().min(usize::from(space / 2)) as u16;
                let stats = take(&mut center, space - width);
                std::mem::replace(&mut center, stats)
            });
            let style = match level {
                ToastLevel::Error | ToastLevel::Warning => v.styles.warn_pill_style(),
                ToastLevel::Success => v.styles.ok_pill_style(),
                ToastLevel::Info => fs.accent,
            };
            put(self.buf, row, message, style);
        }
        let s = v.stats;
        let mark = if s.has_stale_values { "~" } else { "" };
        let count = s.count;
        let values = [(s.numeric_count > 0).then_some(s.sum), s.avg, s.min, s.max];
        let [sum, avg, min, max] =
            values.map(|n| n.map_or_else(|| "—".to_owned(), |x| x.to_string()));
        let mut stats =
            format!("{mark}Sum {sum} · Avg {avg} · Count {count} · Min {min} · Max {max}");
        let room = usize::from(center.width.saturating_sub(1));
        if stats.width() > room {
            let [sum, avg, min, max] = values.map(|n| match n {
                Some(x) if x.to_string().len() > 8 => format!("{x:.2e}"),
                Some(x) => x.to_string(),
                None => "—".to_owned(),
            });
            stats = format!("{mark}Σ{sum} A{avg} C{count} ↓{min} ↑{max}");
            if stats.width() > room {
                stats = format!("{mark}Σ{sum} C{count}");
            }
        }
        self.hits.push(center, StatusStatsCopy);
        put(self.buf, center, &stats, fs.body);
    }
}

fn field_value(
    f: &super::format_inspector::FormatInspector,
    field: super::format_inspector::Field,
) -> String {
    use super::format_inspector::Field;
    use bitefoundry_xlsx::PatchField::*;
    macro_rules! values {
        ($($key:ident: $patch:ident => $($path:ident).+),*)=>{
            match field{$(Field::$key=>match &f.patch.$patch{
                Keep if f.mixed.contains(&field)=>"Mixed".into(),
                Keep=>words(&f.active.$($path).+),
                Set(v)=>format!("→ {}", words(v)),
                Clear=>"Clear".into(),
            },)*}
        }
    }
    values!(Number:num_fmt=>num_fmt, Decimals:num_fmt=>num_fmt, Family:font_name=>font.name,
        Size:font_size_pt=>font.size_pt, Bold:bold=>font.bold, Italic:italic=>font.italic,
        Underline:underline=>font.underline, Strike:strike=>font.strike, FontColor:font_color=>font.color,
        Fill:fill_color=>fill.fg_color, Preset:border_outline=>border, Left:border_left=>border.left,
        Right:border_right=>border.right, Top:border_top=>border.top, Bottom:border_bottom=>border.bottom,
        Horizontal:horizontal=>alignment.horizontal, Vertical:vertical=>alignment.vertical,
        Wrap:wrap_text=>alignment.wrap_text, Indent:indent=>alignment.indent, Rotation:text_rotation=>alignment.text_rotation,
        Locked:locked=>protection.locked, Hidden:hidden=>protection.hidden)
}

pub fn render_modal(
    buf: &mut Buffer,
    modal_area: Rect,
    view: &StudioFrameView<'_>,
    editor: &mut Editor,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let modal = view.modal?;
    let area = modal_area.intersection(buf.area);
    hits.push(area, ModalArea);
    clear_box_area(buf, area);
    let styles = view.styles;
    editor.cursor = None;
    match modal {
        ModalView::Confirm(spec) => {
            let buttons = render_confirm_modal_with_layout(buf, area, spec, styles);
            hits.push(buttons.ok_button, ConfirmYes);
            hits.push(buttons.cancel_button, ConfirmNo);
        }
        ModalView::Help(config) => {
            render_help_modal(buf, area, view.actions, config, styles);
        }
        ModalView::ThemePicker(t) => {
            let fs = FrameStyles::from_semantic(styles);
            editor.cursor = theme_card(buf, area, &t.state, &fs, hits);
        }
        ModalView::ContextMenu(menu) => {
            render_context_menu(buf, area, menu, styles);
            // Chrome omits separators but includes disabled items.
            for (row, index) in menu.item_hit_rects(area) {
                if menu.items[index].enabled {
                    hits.push(row, ModalItem(index));
                }
            }
        }
        ModalView::PathInput(state) => {
            let r = render_path_input_modal(buf, area, state, styles);
            let caption = state.show_caption && state.field == 1;
            let row = if caption { 5 } else { 2 };
            let value = if caption { &state.caption } else { &state.path };
            editor.cursor = input_cursor(buf, r, row, value);
        }
        ModalView::Palette(state) => {
            let r = render_palette_modal(buf, area, state, styles);
            editor.cursor = input_cursor(buf, r, 1, &state.query);
            // PaletteState::select consumes the filtered row index.
            modal_rows(hits, r, 3, state.selected, state.filtered_indices().len());
        }
        ModalView::List(state) => {
            let r = render_list_modal(buf, area, state, styles);
            modal_rows(hits, r, 1, state.selected, state.items.len());
        }
        m => {
            use super::format_inspector::{FIELDS, TABS};
            use ModalView::*;
            let fs = FrameStyles::from_semantic(styles);
            let (title, items, selected): (String, Vec<String>, usize) = match m {
                Input(id, s) => {
                    let title = if *id == ImportCsv {
                        "Import CSV · path"
                    } else if *id == SheetRename {
                        "Rename sheet"
                    } else {
                        "Name = Sheet!A1"
                    };
                    (title.into(), vec![format!("{s}▏")], 0)
                }
                QuickPopover(q, id) => (
                    view.actions
                        .all()
                        .iter()
                        .find(|a| a.id == *id)
                        .map_or("", |a| a.label)
                        .into(),
                    q.items.iter().map(|x| words(x)).collect(),
                    q.selected,
                ),
                FormatInspector(f) => {
                    let fields = FIELDS[f.tab];
                    let rows = fields
                        .iter()
                        .map(|field| format!("{}  {}", words(field), field_value(f, *field)))
                        .collect();
                    let title = format!(
                        "Format cells · {} · Sample {}",
                        TABS[f.tab],
                        f.sample().text
                    );
                    (
                        title,
                        rows,
                        fields.iter().position(|x| *x == f.focused()).unwrap(),
                    )
                }
                SortModal(s) => {
                    let e = &s.edit;
                    let start = e.range.start;
                    let title = format!(
                        "Sort {} · H header {} · C case {} · + Del ← →",
                        ops::range_a1(e.range),
                        e.has_header,
                        e.case_sensitive
                    );
                    let keys = e
                        .keys
                        .iter()
                        .map(|k| {
                            let col = col_to_letters(start.col + k.col_offset);
                            let order = if k.descending { "Z–A" } else { "A–Z" };
                            format!("{col}    {order}")
                        })
                        .collect();
                    (title, keys, s.selected)
                }
                AutoFilterPopover(f) => (
                    format!("Filter · Search {}", f.search),
                    std::iter::once("Select all".into())
                        .chain(f.visible_indices().map(|i| {
                            let (t, n, on) = &f.options[i];
                            format!("[{}] {t} ({n})", if *on { "x" } else { " " })
                        }))
                        .collect(),
                    view.filter_index,
                ),
                PasteSpecial(p) => (
                    "Paste special".into(),
                    super::input::PASTES.map(|m| words(&m)).into(),
                    *p as usize,
                ),
                ErrorInspector(e) => {
                    let rows = e
                        .errors
                        .iter()
                        .map(|x| {
                            let formula = x.formula.as_deref().unwrap_or("");
                            format!(
                                "{}!{} {} {} {formula}",
                                view.sheet_name(x.sheet_id),
                                x.coord.to_a1(),
                                x.error,
                                x.message
                            )
                        })
                        .collect();
                    (format!("Error checking · {}", e.message), rows, e.selected)
                }
                CfRulesManager(d) => (
                    "Conditional formatting · + Bar  c Scale  ← → Priority  Space Stop  Del".into(),
                    d.rules
                        .iter()
                        .map(|r| {
                            format!(
                                "{} {} Stop={} {}",
                                r.priority,
                                words(&r.kind),
                                r.stop_if_true,
                                r.ranges
                                    .iter()
                                    .copied()
                                    .map(ops::range_a1)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        })
                        .collect(),
                    d.selected,
                ),
                ValidationEditor(d) => (
                    format!(
                        "Validation {} · Tab {} · Del remove",
                        words(&d.rule.kind),
                        words(&d.rule.error_style)
                    ),
                    vec![
                        format!("{}▏", d.rule.formula1.as_deref().unwrap_or("")),
                        "Enter comma-separated options or a range for lists".into(),
                    ],
                    0,
                ),
                ValidationDropdown(d) => ("Validation list".into(), d.options.clone(), d.selected),
                CommentEditor(d) => (
                    format!(
                        "Comment · {} · {} · F4 Resolve · Del",
                        words(&d.mode),
                        d.author
                    ),
                    vec![format!("{}▏", d.text)],
                    0,
                ),
                HyperlinkEditor(d) => (
                    "Hyperlink · URL or #Sheet!A1 · Del remove".into(),
                    vec![format!("{}▏", d.link.target.as_deref().unwrap_or(""))],
                    0,
                ),
                ChartInspector(d) => {
                    let mut lines = vec![format!(
                        "Title  {}▏",
                        d.chart.title.as_deref().unwrap_or("")
                    )];
                    lines.extend(super::charts_render::chart_text_summary(
                        view.session.workbook(),
                        view.active_sheet_id,
                        &d.chart,
                        70,
                        14,
                    ));
                    (
                        format!(
                            "Chart · Tab {} · F4 By rows {}",
                            words(&d.chart.kind),
                            if d.by_rows { "on" } else { "off" }
                        ),
                        lines,
                        0,
                    )
                }
                ProtectionDialog(d) => (
                    "Protection · Confirm changes with Enter".into(),
                    vec![format!(
                        "s Sheet {} · w Workbook structure {}",
                        d.sheet.protected, d.workbook.lock_structure
                    )]
                    .into_iter()
                    .chain(wrap_plain_text(&d.summary(), 65))
                    .collect(),
                    0,
                ),
                PrintPreview(d) => {
                    let diagram = d
                        .plan(view.session, Some(&super::chart_builder(view.session)))
                        .and_then(|p| d.diagram(&p))
                        .unwrap_or_else(|e| e.to_string());
                    (
                        "Print preview · ← → Page · e Export · p Print page · a Print all".into(),
                        diagram.lines().map(str::to_owned).collect(),
                        0,
                    )
                }
                ExportDialog(d) => {
                    let mut lines = vec![
                        format!("{}▏", d.path),
                        format!(
                            "F2 All pages · F3 Escape formulas {} · F4 Overwrite {}",
                            d.text.escape_formulas, d.overwrite
                        ),
                    ];
                    if matches!(
                        d.format,
                        super::print_preview::ExportFormat::Csv
                            | super::print_preview::ExportFormat::Tsv
                            | super::print_preview::ExportFormat::Gfm
                    ) {
                        let mut r = view.view.selection.range;
                        r.end.row = r.end.row.min(r.start.row + 4);
                        r.end.col = r.end.col.min(r.start.col + 6);
                        lines.extend(
                            d.sample(view.session, r)
                                .unwrap_or_else(|e| e.to_string())
                                .lines()
                                .map(str::to_owned),
                        );
                    }
                    (
                        format!("Export · Tab {} · Destination path", words(&d.format)),
                        lines,
                        0,
                    )
                }
                CsvImportDialog(d) => (
                    "Import CSV · Preview".into(),
                    match d.preview(view.session) {
                        Ok(rows) => rows.iter().map(|r| csv_row(r)).collect(),
                        Err(e) => vec![e.to_string()],
                    },
                    0,
                ),
                _ => unreachable!(),
            };
            fill_surface(buf, area, fs.sidebar);
            let mut lines = area.rows();
            put(buf, lines.next()?, &title, fs.title);
            if let FormatInspector(f) = m {
                let mut row = lines.next()?;
                for (i, t) in TABS.iter().enumerate() {
                    let r = take(&mut row, 11);
                    put(buf, r, t, if i == f.tab { fs.selected } else { fs.body });
                    hits.push(r, FormatTab(i));
                }
            }
            let footer = lines.next_back()?;
            let visible = area.height as usize - 2 - usize::from(matches!(m, FormatInspector(_)));
            let offset = selection_offset(selected, items.len(), visible, 0);
            for (r, (i, item)) in lines.zip(items.iter().enumerate().skip(offset)) {
                put(
                    buf,
                    r,
                    item,
                    if i == selected { fs.selected } else { fs.body },
                );
                hits.push(r, ModalItem(i));
            }
            put(
                buf,
                footer,
                "Enter · Apply     Esc · Cancel     ↑ ↓ · Select    Space · Change",
                fs.keycap,
            );
            let mut line = footer;
            hits.push(take(&mut line, 16), ConfirmYes);
            hits.push(take(&mut line, 17), ConfirmNo);
        }
    }
    editor.cursor
}

/// Editors taller than a row keep the draft's line breaks.
fn editor_text(s: &str, rows: u16) -> std::borrow::Cow<'_, str> {
    if rows > 1 {
        sanitize_terminal_text(s)
    } else {
        sanitize_terminal_inline(s)
    }
}

/// A Debug name in UI words: `FontColor` → "Font color", `Some("Arial")` → "Arial".
pub(super) fn words(v: &dyn std::fmt::Debug) -> String {
    let raw = format!("{v:?}")
        .replace("Some(", "")
        .replace(['(', ')', '"'], " ");
    let mut out = String::new();
    let mut prev = ' ';
    for c in raw.split_whitespace().collect::<Vec<_>>().join(" ").chars() {
        if c.is_uppercase() && prev.is_lowercase() {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
        prev = c;
    }
    if out == "None" {
        "—".into()
    } else {
        out
    }
}

fn csv_row(row: &[EditValue]) -> String {
    let cell = |v: &EditValue| match v {
        EditValue::Number(n) => n.to_string(),
        EditValue::Bool(b) => b.to_string().to_uppercase(),
        EditValue::Empty => String::new(),
        EditValue::Text(s) | EditValue::Formula(s) | EditValue::Error(s) => s.clone(),
    };
    row.iter().map(cell).collect::<Vec<_>>().join(" │ ")
}

/// The theme picker card: filter row, themes with ✓ on the active one, and a footer.
fn theme_card(
    buf: &mut Buffer,
    area: Rect,
    p: &ThemePickerState,
    fs: &FrameStyles,
    hits: &mut HitMap<StudioHit>,
) -> Option<(u16, u16)> {
    let labels = super::THEME_LABELS;
    let mut rows = draw_elevated_card(buf, area, labels.title, None, fs).rows();
    let filter = rows.next()?;
    let footer = rows.next_back()?;
    // Keep the end of a long query, where the caret is, inside the row.
    let room = usize::from(filter.width).saturating_sub(3);
    let mut tail = p.query.as_str();
    while tail.width() > room {
        tail = &tail[tail.chars().next().map_or(0, char::len_utf8)..];
    }
    let query = format!("/ {tail}");
    let typed = p.filter_active || !p.query.is_empty();
    let shown = if typed {
        &query
    } else {
        labels.filter_placeholder
    };
    put(buf, filter, shown, fs.body);
    hits.push(filter, ModalFilter);
    put(buf, footer, labels.footer, fs.muted);
    let rows: Vec<Rect> = rows.collect();
    if let (true, Some(&row)) = (p.filtered.is_empty(), rows.first()) {
        put(buf, row, "No matching themes", fs.muted);
    }
    let top = selection_offset(p.selected, p.filtered.len(), rows.len(), p.scroll);
    for (row, (i, &entry)) in rows
        .into_iter()
        .zip(p.filtered.iter().enumerate().skip(top))
    {
        let e = &p.entries[entry];
        let style = if i == p.selected {
            fs.selected
        } else {
            fs.body
        };
        let tick = if e.id == p.active_id { " ✓" } else { "" };
        let tag = if e.is_light {
            labels.light_tag
        } else {
            labels.dark_tag
        };
        let tag_w = (tag.width() as u16).min(row.width);
        buf.set_style(row, style);
        put(buf, row, &format!("{}{tick}", e.label), style);
        put(
            buf,
            Rect {
                x: row.right() - tag_w,
                width: tag_w,
                ..row
            },
            tag,
            style,
        );
        hits.push(row, ModalItem(i));
    }
    let x = filter.x + query.width() as u16;
    p.filter_active
        .then_some((x.min(filter.right() - 1), filter.y))
}

// The kit draws a caret after the visible tail (or a placeholder for an empty query).
fn input_cursor(buf: &Buffer, r: Rect, row: u16, value: &str) -> Option<(u16, u16)> {
    if r.width < 6 || r.height <= row + 1 {
        return None;
    }
    let y = r.y + row;
    let first = r.x + 4;
    let last = r.right() - 2;
    let x = if value.is_empty() {
        first
    } else {
        (first..=last)
            .rev()
            .find(|&x| buf[(x, y)].symbol() == "▏")
            .unwrap_or(last)
    };
    Some((x, y))
}

fn modal_rows(hits: &mut HitMap<StudioHit>, r: Rect, first: u16, selected: usize, total: usize) {
    // List reserves two rows for its footer; palette reserves two for its query.
    let visible = if first == 1 && r.height < 5 {
        r.height.saturating_sub(2)
    } else {
        r.height.saturating_sub(4)
    } as usize;
    let offset = selection_offset(selected, total, visible, 0);
    for (row, i) in (offset..total).take(visible).enumerate() {
        hits.add_line(r.x + 1, r.y + first + row as u16, r.width - 2, ModalItem(i));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::WorkbookSession;
    use crate::studio::geom::{DrawerState, KeyTipView, StudioUiState, A1};
    use crate::studio::layout::StudioLayout;
    use bitefoundry_pixel_ui::StudioPalette;
    use bitefoundry_theme::{no_color, SemanticStyles};
    use bitefoundry_tui_chrome::{
        ConfirmSpec, ContextMenuItem, ContextMenuState, HelpModalConfig, ListModalItem,
        ListModalState, PaletteEntry, PaletteState, PathInputState,
    };
    use bitefoundry_xlsx::{CellData, CellRange};

    const SMALL: Rect = Rect::new(0, 0, 80, 24);

    struct Fixture {
        session: WorkbookSession,
        ui: StudioUiState,
        styles: SemanticStyles,
    }

    impl Fixture {
        fn new() -> Self {
            let session = WorkbookSession::blank().unwrap();
            let ui = StudioUiState::from_session(&session);
            Self {
                session,
                ui,
                styles: SemanticStyles::new(no_color()),
            }
        }
        fn view(&self, area: Rect) -> StudioFrameView<'_> {
            let layout = StudioLayout::compute(area, &self.ui);
            StudioFrameView::from_parts(
                &self.session,
                &self.ui,
                layout,
                &StudioPalette::DARK,
                &self.styles,
            )
        }
    }

    fn draw(view: &StudioFrameView<'_>) -> (Buffer, GridGeom, HitMap<StudioHit>, Editor) {
        let area = view.layout.top.union(view.layout.status);
        let mut buf = Buffer::empty(area);
        let mut geom = GridGeom::default();
        let mut hits = HitMap::new();
        let mut editor = Editor::default();
        editor.caret = view.draft.len();
        let cursor = render_text(&mut buf, area, view, &mut editor, &mut geom, &mut hits);
        assert_eq!(cursor, editor.cursor);
        (buf, geom, hits, editor)
    }

    fn text(buf: &Buffer, r: Rect) -> String {
        let mut out = String::new();
        for row in r.rows() {
            let mut x = row.x;
            while x < row.right() {
                let glyph = buf[(x, row.y)].symbol();
                out.push_str(glyph);
                x += glyph.width().max(1) as u16;
                assert!(x <= row.right(), "split glyph {glyph}");
            }
        }
        out
    }

    fn target(hits: &HitMap<StudioHit>, hit: StudioHit) -> Rect {
        hits.find_rect(|h| *h == hit).unwrap()
    }

    fn cell(col: u32, value: CellValue, formula: Option<&str>) -> CellData {
        CellData {
            coord: CellCoord { row: 1, col },
            display: ops::plain(&value),
            value,
            formula: formula.map(str::to_owned),
            formula_hidden: false,
            style_index: None,
            num_fmt: None,
        }
    }

    #[test]
    fn body_colors_inherited_fills_and_borders_stay_inside_the_grid() {
        use bitefoundry_xlsx::{BorderEdge, BorderLineStyle, PatchField, StyleColor, StylePatch};
        use bitefoundry_xlsx::{CellRange, EditOptions, XlsxEdit};
        let area = Rect::new(0, 0, 120, 30);
        let mut f = Fixture::new();
        f.styles = SemanticStyles::new(bitefoundry_theme::editorial_dark());
        let body = FrameStyles::from_semantic(&f.styles).body.fg;
        let (plain, _, hits, _) = draw(&f.view(area));
        let d5 = target(&hits, Cell(CellCoord { row: 5, col: 4 }));
        assert_eq!(
            (body.is_some(), plain[(d5.x, d5.y)].fg),
            (true, body.unwrap_or_default())
        );
        let edge = PatchField::Set(BorderEdge {
            style: BorderLineStyle::Thin,
            color: None,
        });
        let patch = StylePatch {
            fill_color: PatchField::Set(StyleColor::Rgb("FF00FF00".into())),
            border_left: edge.clone(),
            border_right: edge.clone(),
            border_top: edge.clone(),
            border_bottom: edge,
            ..Default::default()
        };
        let all = CellCoord::new(CellCoord::MAX_ROW, CellCoord::MAX_COL).unwrap();
        let range = CellRange::new(A1, all);
        let format = XlsxEdit::Format {
            sheet_id: 1,
            range,
            patch,
        };
        let position = f.session.position.clone();
        f.session
            .apply_edits(&[format], EditOptions::default(), position)
            .unwrap();
        assert!(f.session.workbook().has_axis_styles(1));
        let view = f.view(area);
        let (buf, _, _, _) = draw(&view);
        let green = ratatui::style::Color::Rgb(0, 255, 0);
        assert_eq!(buf[(d5.x, d5.y)].bg, green);
        let grid = view.layout.grid;
        let scrollbar = Rect::new(grid.right() - 1, grid.y, 1, grid.height);
        assert_eq!(text(&buf, scrollbar), text(&plain, scrollbar));
    }

    #[test]
    fn five_regions_and_hits_at_each_breakpoint() {
        let fixture = Fixture::new();
        for (w, h) in [(80, 24), (100, 30), (120, 36), (160, 45), (200, 60)] {
            let area = Rect::new(3, 2, w, h);
            let v = fixture.view(area);
            let (buf, g, hits, editor) = draw(&v);
            assert_eq!(editor.cursor, None);
            assert_eq!(g.area, v.layout.grid);
            assert!(g.cols.len() >= 7 && g.rows.len() >= 16);
            if w == 80 {
                assert_eq!(
                    g.cols,
                    (0..7)
                        .map(|i| (i + 1, 5 + i * 10, 15 + i * 10))
                        .collect::<Vec<_>>()
                );
                assert_eq!(g.rows.len(), 16);
                assert_eq!(g.rows[15], (16, 16, 17));
            }
            for hit in [SelectAll, ColumnHeader(1), RowHeader(1), Cell(A1)] {
                let rect = target(&hits, hit);
                assert_eq!(g.hit_test(rect.x, rect.y), Some(hit));
                assert_eq!(hits.hit(rect.x, rect.y), Some(hit));
            }
            let l = v.layout;
            for r in [l.top, l.left, l.grid, l.sheet_tabs, l.status] {
                assert!(!text(&buf, r).trim().is_empty());
            }
            assert!(text(&buf, l.top).contains("[×][✓] fx "));
            assert!(text(&buf, l.sheet_tabs).contains("[‹][›][☰][Sheet1]"));
            assert!(text(&buf, l.sheet_tabs).contains("[+]"));
            for h in [StudioHit::SheetAdd, StatusStatsCopy] {
                let r = target(&hits, h);
                assert_eq!(hits.hit(r.x, r.y), Some(h));
            }
            assert!(text(&buf, l.status).contains("Sum — · Avg — · Count 0 · Min — · Max —"));
            for &(r, hit) in hits.entries() {
                assert_eq!(r.intersection(area), r);
                if r.intersects(l.sheet_tabs) {
                    assert!(matches!(
                        hit,
                        StudioHit::SheetAdd
                            | SheetPrev
                            | SheetNext
                            | SheetTab(_)
                            | Action(ViewToggleSheetsDrawer)
                    ));
                }
                if r.intersects(l.status) {
                    assert!(matches!(
                        hit,
                        StatusStatsCopy
                            | Action(ViewToggleHangul | ViewZoomIn | ViewZoomOut | ViewZoomReset)
                    ));
                }
            }
        }
    }

    #[test]
    fn wheel_anchor_ignores_cursor_and_skips_hidden_bands() {
        let mut f = Fixture::new();
        f.ui.view.top_row = 10;
        f.ui.view.left_col = 3;
        f.ui.view.hidden_rows.extend([11, 12]);
        f.ui.view.hidden_cols.insert(3);
        f.ui.view.col_widths.insert(4, 2.);
        f.ui.view.col_widths.insert(5, 0.);
        let (_, g, hits, _) = draw(&f.view(SMALL));
        assert_eq!(f.ui.view.selection.active, A1);
        assert_eq!(f.ui.view.top_row, 10);
        assert_eq!(&g.rows[..2], &[(10, 1, 2), (13, 2, 3)]);
        assert_eq!(&g.cols[..2], &[(4, 5, 7), (6, 7, 17)]);
        assert!(hits.find_rect(|h| *h == Cell(A1)).is_none());
        f.ui.view.top_row = CellCoord::MAX_ROW;
        let (_, g, _, _) = draw(&f.view(SMALL));
        assert_eq!((g.header_width, g.rows.len()), (8, 1));
    }

    #[test]
    fn cjk_cell_dividers_and_menu_edges() {
        let f = Fixture::new();
        let mut v = f.view(SMALL);
        let mut grid = v.grid.clone();
        grid.cells.insert(
            (1, 1),
            cell(1, CellValue::Text("\x1b[31m한글예산합계".into()), None),
        );
        grid.cells
            .insert((1, 2), cell(2, CellValue::Text("12345678👩‍💻".into()), None));
        v.grid = &grid;
        let (buf, _, hits, _) = draw(&v);
        let a = target(&hits, Cell(A1));
        assert_eq!(text(&buf, a), "한글예산 │");
        assert_eq!(
            text(&buf, target(&hits, Cell(CellCoord { row: 1, col: 2 }))),
            "12345678 │"
        );
        assert!(text(&buf, v.layout.top).contains("한글예산합계"));
        let menu = ModalView::ContextMenu(ContextMenuState::new(
            "메뉴",
            (a.x + 3, a.y),
            vec![ContextMenuItem::new("열기", None)],
        ));
        v.modal = Some(&menu);
        let (buf, _, hits, _) = draw(&v);
        let r = target(&hits, ModalArea);
        assert_eq!(buf[(r.x - 1, r.y)].symbol(), " ");
        assert_eq!(buf[(r.x, r.y)].symbol(), "╭");
        assert_eq!(buf[(r.right() - 1, r.bottom() - 1)].symbol(), "╯");
        assert_eq!(buf[(a.x, a.y)].symbol(), "한");
    }

    #[test]
    fn monochrome_selection_and_workbook_markers() {
        let mut f = Fixture::new();
        f.ui.view.selection.range = CellRange::parse("A1:B1").unwrap();
        f.ui.array_ranges
            .push((A1, CellRange::parse("A1:A2").unwrap(), true));
        let mut v = f.view(SMALL);
        let mut grid = v.grid.clone();
        grid.cells.insert(
            (1, 2),
            cell(2, CellValue::Error("#N/A".into()), Some("NA()")),
        );
        let mut hidden = cell(3, CellValue::Number(9.), None);
        hidden.formula_hidden = true;
        grid.cells.insert((1, 3), hidden);
        v.grid = &grid;
        v.is_protected = true;
        v.is_dirty = true;
        v.deferred_recalc = true;
        v.show_formulas = true;
        let (buf, _, hits, _) = draw(&v);
        let a = target(&hits, Cell(A1));
        assert!(buf[(a.x, a.y)]
            .modifier
            .contains(Modifier::REVERSED | Modifier::BOLD));
        assert!(text(&buf, a).starts_with('#'));
        assert!(
            text(&buf, target(&hits, Cell(CellCoord { row: 1, col: 2 }))).starts_with(">!~=NA()")
        );
        assert!(text(&buf, target(&hits, Cell(CellCoord { row: 1, col: 3 }))).starts_with("L~"));
        let title = text(&buf, v.layout.top);
        assert!(title.contains("* L Protected ~ Deferred"));
    }

    #[test]
    fn standalone_nonzero_menu_swallows_disabled_and_separator_clicks() {
        let f = Fixture::new();
        let mut v = f.view(SMALL);
        let area = Rect::new(23, 9, 24, 6);
        let mut buf = Buffer::empty(area);
        let menu = ContextMenuState::new(
            "Actions",
            (0, 0),
            vec![
                ContextMenuItem::new("Disabled", None).with_enabled(false),
                ContextMenuItem::separator(),
                ContextMenuItem::new("저장", Some("Ctrl+S")),
            ],
        );
        let rect = menu.popup_rect(area);
        let modal = ModalView::ContextMenu(menu);
        v.modal = Some(&modal);
        let mut hits = HitMap::new();
        let mut editor = Editor::default();
        assert_eq!(
            render_modal(&mut buf, area, &v, &mut editor, &mut hits),
            None
        );
        assert_eq!(hits.entries()[0], (area, ModalArea));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits.hit(rect.x + 1, rect.y + 1), Some(ModalArea));
        assert_eq!(hits.hit(rect.x + 1, rect.y + 2), Some(ModalArea));
        assert_eq!(hits.hit(rect.x + 1, rect.y + 3), Some(ModalItem(2)));
        assert!(text(&buf, rect).contains("저장"));
        assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭");
    }

    #[test]
    fn editor_focus_and_modal_cursor_priority() {
        let mut f = Fixture::new();
        f.ui.mode = EditMode::Enter {
            origin: A1,
            sheet_id: 1,
        };
        f.ui.draft = "한글".into();
        for (focus, hit) in [
            (FocusArea::FormulaBar, FormulaBar),
            (FocusArea::NameBox, NameBox),
            (FocusArea::Grid, Cell(A1)),
        ] {
            f.ui.focus = focus;
            let (buf, _, hits, editor) = draw(&f.view(SMALL));
            let input = target(&hits, hit);
            assert_eq!(editor.cursor, Some((input.x + 4, input.y)));
            assert!(text(&buf, input).starts_with("한글"));
        }
        let mut path = PathInputState::new("열기");
        path.path = "보고서.xlsx".into();
        let mut palette = PaletteState::new(
            "Commands",
            vec![
                PaletteEntry::new("Save", "Ctrl+S"),
                PaletteEntry::new("Open", "Ctrl+O"),
            ],
        );
        palette.handle_paste("Op");
        let list = ListModalState::new(
            "Sheets",
            (0..40)
                .map(|i| ListModalItem::new(format!("Sheet{i}"), ""))
                .collect(),
        );
        for modal in [
            ModalView::PathInput(path),
            ModalView::Palette(palette),
            ModalView::List(list),
            ModalView::Confirm(ConfirmSpec::standard("저장", "변경 내용을 저장할까요?")),
            ModalView::Help(HelpModalConfig::default()),
        ] {
            let mut v = f.view(SMALL);
            v.modal = Some(&modal);
            let (buf, _, hits, editor) = draw(&v);
            let r = target(&hits, ModalArea);
            assert!(!text(&buf, r).trim().is_empty());
            if matches!(modal, ModalView::Palette(_) | ModalView::PathInput(_)) {
                let cursor = editor.cursor.unwrap();
                assert!(r.contains(cursor.into()));
                assert_eq!(buf[cursor].symbol(), "▏");
            } else {
                assert_eq!(editor.cursor, None);
            }
            match modal {
                ModalView::Palette(_) => {
                    assert!(text(&buf, target(&hits, ModalItem(0))).contains("Open"))
                }
                ModalView::List(_) => {
                    assert!(text(&buf, target(&hits, ModalItem(0))).contains("Sheet0"))
                }
                ModalView::Confirm(_) => {
                    assert!(target(&hits, ConfirmYes).intersects(r));
                    assert!(target(&hits, ConfirmNo).intersects(r));
                }
                _ => {}
            }
        }
    }

    #[test]
    fn overlay_and_docked_drawers_keytips_and_toast() {
        let mut f = Fixture::new();
        f.ui.drawer = Some(DrawerState::new(DrawerKind::Sheets));
        f.ui.keytips = Some(KeyTipView { leader: Some('W') });
        f.ui.mouse_captured = false;
        f.ui.hangul = true;
        for area in [SMALL, Rect::new(0, 0, 120, 36)] {
            let mut v = f.view(area);
            v.toast = Some(("저장됨", ToastLevel::Success));
            let (buf, _, hits, _) = draw(&v);
            let item = target(&hits, DrawerItem(0));
            assert!(text(&buf, item).contains("Sheet1"));
            assert_eq!(hits.hit(item.x, item.y), Some(DrawerItem(0)));
            if let Some(r) = v.layout.drawer_overlay {
                assert_eq!(target(&hits, ModalArea), r);
                assert_eq!(hits.hit(r.x + 1, r.y + 5), Some(ModalArea));
            } else {
                assert!(item.intersects(v.layout.left));
            }
            assert!(text(&buf, v.layout.top).contains("[C]"));
            let status = text(&buf, v.layout.status);
            assert!(status.contains("F1 W C [한] − 100% +"));
            assert!(status.contains("저장됨"));
        }
    }

    #[test]
    fn narrow_keytips_and_statistics_keep_controls_readable() {
        let mut f = Fixture::new();
        f.styles = SemanticStyles::new(bitefoundry_theme::editorial_dark());
        f.ui.ribbon_collapsed = true;
        f.ui.keytips = Some(KeyTipView::default());
        let mut v = f.view(SMALL);
        v.stats.count = 42;
        v.stats.numeric_count = 42;
        v.stats.sum = 1e25;
        v.stats.avg = Some(v.stats.sum / 42.);
        v.stats.min = Some(1e20);
        v.stats.max = Some(1e24);
        let (buf, _, hits, _) = draw(&v);
        let top = text(&buf, v.layout.top);
        assert!(top.contains("[W]View"));
        assert_eq!(text(&buf, target(&hits, Action(FileOpen))), "[4:Open]");
        let status = text(&buf, v.layout.status);
        assert!(status.contains("C42 ↓1.00e20 ↑1.00e24"));
        v.toast = Some(("The file was modified externally", ToastLevel::Warning));
        let (buf, _, _, _) = draw(&v);
        let status = text(&buf, v.layout.status);
        assert!(status.contains("Σ1.00e25 C42"));
        assert!(status.contains("The file was modified"));
    }
}
