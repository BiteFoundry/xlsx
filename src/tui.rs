//! Interactive grid: formula bar, virtualized sheet grid, sheet tabs, inline edit with live recalc.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_theme::{builtin_theme, editorial_dark, SemanticStyles};
use bitefoundry_tui_chrome::{
    fill_surface, is_actionable_key, normalize_ime_key, open_resilient_stdout, printable_text_char,
    render_help_modal, render_responsive_keycap_hints, truncate_width, ActionDescriptor,
    ActionRegistry, FrameStyles, HelpModalConfig, TerminalGuard, TerminalOptions, ToastLevel,
    ToastQueue,
};
use bitefoundry_tui_mouse::{HitMap, PaneDividerDrag};
use bitefoundry_xlsx::{
    tui::{GridHit, GridState, SpreadsheetGrid},
    CellData, EditValue, SheetGridData, XlsxWorkbook,
};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{self, Event, KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind},
    layout::{Constraint, Layout, Rect},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::ops;

const fn action(
    keys: &'static [&'static str],
    label: &'static str,
    group: &'static str,
) -> ActionDescriptor<u8, ()> {
    ActionDescriptor {
        id: 0,
        keys,
        leader: None,
        chord: None,
        label,
        group,
        scopes: &[],
        priority: 0,
        hint_label: None,
    }
}

static ACTIONS: [ActionDescriptor<u8, ()>; 10] = [
    action(&["←↑↓→", "h j k l"], "Move cursor", "Navigate"),
    action(&["PgUp", "PgDn"], "Page up / down", "Navigate"),
    action(&["Home", "End"], "First / last cell", "Navigate"),
    action(&["Tab", "Shift+Tab"], "Next / previous sheet", "Navigate"),
    action(
        &["Enter", "F2"],
        "Edit cell (Enter saves and recalculates)",
        "Edit",
    ),
    action(&["Esc"], "Cancel edit", "Edit"),
    action(&["f"], "Show formulas / values", "View"),
    action(&["drag │"], "Resize column", "View"),
    action(&["?"], "Toggle this help", "View"),
    action(&["q", "Esc"], "Quit", "View"),
];
const KEYMAP: ActionRegistry<u8, ()> = ActionRegistry::new(&ACTIONS);

const HINTS_FULL: &[(&str, &str)] = &[
    ("Enter", "edit"),
    ("f", "formulas"),
    ("Tab", "sheet"),
    ("?", "help"),
    ("q", "quit"),
];
const HINTS_SHORT: &[(&str, &str)] = &[("?", "help"), ("q", "quit")];

struct LineEdit {
    text: String,
    /// Byte offset of the caret inside `text`.
    caret: usize,
}

pub struct App {
    path: PathBuf,
    wb: XlsxWorkbook,
    sheet: usize,
    pub grid: SheetGridData,
    pub state: GridState,
    edit: Option<LineEdit>,
    pub help: bool,
    pub toasts: ToastQueue,
    tab_hits: HitMap<usize>,
    col_drag: PaneDividerDrag<u32>,
    styles: SemanticStyles,
    pub quit: bool,
}

impl App {
    pub fn open(path: &Path, styles: SemanticStyles) -> Result<Self> {
        let wb = ops::open(path)?;
        let first = wb
            .sheet_names()
            .first()
            .map(|s| s.to_string())
            .context("workbook has no worksheets")?;
        let grid = wb.read_sheet(&first)?;
        Ok(Self {
            path: path.to_path_buf(),
            wb,
            sheet: 0,
            grid,
            state: GridState::new(),
            edit: None,
            help: false,
            toasts: ToastQueue::new(),
            tab_hits: HitMap::new(),
            col_drag: PaneDividerDrag::new(),
            styles,
            quit: false,
        })
    }

    pub fn sheet_name(&self) -> &str {
        self.wb.sheet_names()[self.sheet]
    }

    pub fn is_editing(&self) -> bool {
        self.edit.is_some()
    }

    fn current_cell(&self) -> Option<&CellData> {
        let c = self.state.cursor;
        self.grid.cells.get(&(c.row, c.col))
    }

    fn select_sheet(&mut self, idx: usize) {
        let name = self.wb.sheet_names()[idx].to_string();
        match self.wb.read_sheet(&name) {
            Ok(grid) => {
                self.grid = grid;
                self.sheet = idx;
                let show_formulas = self.state.show_formulas;
                self.state = GridState::new();
                self.state.show_formulas = show_formulas;
            }
            Err(e) => self.toasts.error(format!("{name}: {e}")),
        }
    }

    fn step_sheet(&mut self, step: isize) {
        let count = self.wb.sheet_names().len() as isize;
        let idx = (self.sheet as isize + step).rem_euclid(count);
        self.select_sheet(idx as usize);
    }

    fn scroll_into_view(&mut self) {
        let (rows, cols) = (self.state.last_viewport_rows, self.state.last_viewport_cols);
        self.state.ensure_visible(rows, cols);
    }

    fn begin_edit(&mut self) {
        let text = self
            .current_cell()
            .map(|c| ops::plain(&c.value))
            .unwrap_or_default();
        self.edit = Some(LineEdit {
            caret: text.len(),
            text,
        });
    }

    fn commit_edit(&mut self) {
        let Some(edit) = &self.edit else { return };
        let value = EditValue::parse_user_input(&edit.text);
        let coord = self.state.cursor;
        let sheet = self.sheet_name().to_string();
        let saved = self
            .wb
            .set_cell_save(&self.path, &sheet, coord, value)
            .map_err(anyhow::Error::from)
            .and_then(|outcome| {
                self.wb = ops::open(&self.path)?;
                self.grid = self.wb.read_sheet(&sheet)?;
                Ok(outcome)
            });
        match saved {
            Ok(outcome) => {
                self.edit = None;
                self.toasts.success(format!(
                    "{sheet}!{coord} saved · {} recalculated",
                    outcome.recalculated.len()
                ));
            }
            Err(e) => self.toasts.error(format!("{e:#}")),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if !is_actionable_key(key) {
            return;
        }
        if self.edit.is_some() {
            self.edit_key(key);
            return;
        }
        let key = normalize_ime_key(key);
        if self.help {
            if matches!(key.code, KeyCode::Char('?' | 'q') | KeyCode::Esc) {
                self.help = false;
            }
            return;
        }
        let (max_row, max_col) = (self.grid.max_row, self.grid.max_col);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('f') => self.state.show_formulas = !self.state.show_formulas,
            KeyCode::Enter | KeyCode::F(2) => self.begin_edit(),
            KeyCode::Tab => self.step_sheet(1),
            KeyCode::BackTab => self.step_sheet(-1),
            KeyCode::Up | KeyCode::Char('k') => self.state.move_cursor(-1, 0, max_row, max_col),
            KeyCode::Down | KeyCode::Char('j') => self.state.move_cursor(1, 0, max_row, max_col),
            KeyCode::Left | KeyCode::Char('h') => self.state.move_cursor(0, -1, max_row, max_col),
            KeyCode::Right | KeyCode::Char('l') => self.state.move_cursor(0, 1, max_row, max_col),
            KeyCode::PageDown => self.state.page_down(max_row),
            KeyCode::PageUp => self.state.page_up(max_row),
            KeyCode::Home => self.state.jump_home(),
            KeyCode::End => self.state.jump_end(max_row, max_col),
            _ => return,
        }
        self.scroll_into_view();
    }

    fn edit_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => return self.commit_edit(),
            KeyCode::Esc => {
                self.edit = None;
                return;
            }
            _ => {}
        }
        let Some(e) = self.edit.as_mut() else { return };
        let prev = e.text[..e.caret].chars().next_back().map(char::len_utf8);
        let next = e.text[e.caret..].chars().next().map(char::len_utf8);
        match key.code {
            KeyCode::Backspace => {
                if let Some(n) = prev {
                    e.caret -= n;
                    e.text.remove(e.caret);
                }
            }
            KeyCode::Delete => {
                if next.is_some() {
                    e.text.remove(e.caret);
                }
            }
            KeyCode::Left => e.caret -= prev.unwrap_or(0),
            KeyCode::Right => e.caret += next.unwrap_or(0),
            KeyCode::Home => e.caret = 0,
            KeyCode::End => e.caret = e.text.len(),
            _ => {
                if let Some(ch) = printable_text_char(key) {
                    e.text.insert(e.caret, ch);
                    e.caret += ch.len_utf8();
                }
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(e) = self.edit.as_mut() {
            let line = text.lines().next().unwrap_or_default();
            e.text.insert_str(e.caret, line);
            e.caret += line.len();
        }
    }

    pub fn handle_mouse(&mut self, m: MouseEvent) {
        if self.edit.is_some() || self.help {
            return;
        }
        let (max_row, max_col) = (self.grid.max_row, self.grid.max_col);
        match m.kind {
            MouseEventKind::ScrollDown => self.state.move_cursor(3, 0, max_row, max_col),
            MouseEventKind::ScrollUp => self.state.move_cursor(-3, 0, max_row, max_col),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(idx) = self.tab_hits.hit(m.column, m.row) {
                    return self.select_sheet(idx);
                }
                match self.state.hit_test(m.column, m.row) {
                    Some(GridHit::Cell(c)) => self.state.cursor = c,
                    Some(GridHit::ColHeader(col)) => self.state.cursor.col = col,
                    Some(GridHit::RowHeader(row)) => self.state.cursor.row = row,
                    Some(GridHit::ColDivider(col)) => {
                        self.col_drag
                            .start(col, m.column, self.state.col_width(col));
                    }
                    None => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(col) = self.col_drag.active_id() {
                    if let Some(width) = self.col_drag.update(m.column, 4, 60) {
                        self.state.set_col_width(col, width);
                    }
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.col_drag.end();
                return;
            }
            _ => return,
        }
        self.scroll_into_view();
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.height < 3 || area.width < 10 {
            return;
        }
        let fs = FrameStyles::from_semantic(&self.styles);
        let [bar, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);
        fill_surface(frame.buffer_mut(), area, self.styles.canvas_style());

        let caret_x = self.draw_formula_bar(frame.buffer_mut(), bar, &fs);
        let editing = self.edit.as_ref().map(|e| e.text.as_str());
        frame.render_stateful_widget(
            SpreadsheetGrid::new(&self.grid, self.styles.tokens()).editing_text(editing),
            body,
            &mut self.state,
        );
        self.draw_footer(frame.buffer_mut(), footer, &fs);
        if let Some(x) = caret_x {
            frame.set_cursor_position((x, bar.y));
        }
        if self.help {
            let cfg = HelpModalConfig {
                title: "xlsx keys",
                ..HelpModalConfig::default()
            };
            render_help_modal(frame.buffer_mut(), area, &KEYMAP, &cfg, &self.styles);
        }
    }

    /// Draws `B2  fx  =SUM(…)`; returns the caret column while editing.
    fn draw_formula_bar(&self, buf: &mut Buffer, bar: Rect, fs: &FrameStyles) -> Option<u16> {
        fill_surface(buf, bar, fs.bar);
        let right = bar.right();
        let addr = format!(" {} ", self.state.cursor.to_a1());
        let (x, _) = buf.set_stringn(bar.x, bar.y, &addr, usize::from(bar.width), fs.active_pill);
        let (x, _) = buf.set_stringn(x, bar.y, " fx ", usize::from(right - x), fs.muted);
        let content = match (&self.edit, self.current_cell()) {
            (Some(e), _) => e.text.clone(),
            (None, Some(cell)) => match &cell.formula {
                Some(f) => ops::formula_text(f),
                None => ops::plain(&cell.value),
            },
            (None, None) => String::new(),
        };
        let content = sanitize_terminal_inline(&content);
        buf.set_stringn(x, bar.y, &content, usize::from(right - x), fs.body);
        let e = self.edit.as_ref()?;
        let before = UnicodeWidthStr::width(&e.text[..e.caret]);
        let caret = usize::from(x) + before;
        Some(u16::try_from(caret).unwrap_or(u16::MAX).min(right - 1))
    }

    /// Sheet tabs on the left; the current toast or key hints on the right.
    fn draw_footer(&mut self, buf: &mut Buffer, footer: Rect, fs: &FrameStyles) {
        fill_surface(buf, footer, fs.bar);
        self.tab_hits.clear();
        let mut x = footer.x + 1;
        for (idx, name) in self.wb.sheet_names().into_iter().enumerate() {
            let label = format!(" {} ", sanitize_terminal_inline(name));
            let width = u16::try_from(UnicodeWidthStr::width(label.as_str())).unwrap_or(u16::MAX);
            if x.saturating_add(width) > footer.right() {
                break;
            }
            let style = if idx == self.sheet {
                fs.active_pill
            } else {
                fs.muted
            };
            buf.set_string(x, footer.y, &label, style);
            self.tab_hits.add_line(x, footer.y, width, idx);
            x += width + 1;
        }
        let room = footer.right().saturating_sub(x + 1);
        if let Some(toast) = self.toasts.current() {
            let style = match toast.level {
                ToastLevel::Success => self.styles.ok_pill_style(),
                ToastLevel::Warning | ToastLevel::Error => self.styles.warn_pill_style(),
                ToastLevel::Info => self.styles.brand_pill_style(false),
            };
            let text = truncate_width(&format!(" {} ", toast.message), usize::from(room));
            let width = u16::try_from(UnicodeWidthStr::width(text.as_str())).unwrap_or(room);
            buf.set_string(footer.right() - width, footer.y, &text, style);
        } else {
            render_responsive_keycap_hints(
                buf,
                footer.right(),
                footer.y,
                room,
                &[HINTS_FULL, HINTS_SHORT],
                fs.keycap,
                fs.muted,
                fs.rule,
            );
        }
    }
}

pub fn run(path: &Path) -> Result<()> {
    let theme = builtin_theme("editorial-auto").unwrap_or_else(editorial_dark);
    let mut app = App::open(path, SemanticStyles::new(theme))?;
    let _guard = TerminalGuard::enter_with_options(TerminalOptions::default())?;
    let mut terminal = open_resilient_stdout()?;
    while !app.quit {
        app.toasts.tick(Instant::now());
        terminal.draw(|frame| app.draw(frame))?;
        if !event::poll(Duration::from_millis(500))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) => app.handle_key(key),
            Event::Mouse(mouse) => app.handle_mouse(mouse),
            Event::Paste(text) => app.paste(&text),
            _ => {}
        }
    }
    Ok(())
}
