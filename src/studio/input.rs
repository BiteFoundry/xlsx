use super::{
    actions::{
        self,
        ActionId::{self, *},
        WAVE3_ACTIONS,
    },
    autofill,
    clipboard::{self, InternalClip, PasteSpecial as PasteMode},
    filter_sort,
    find_names::{self, JumpTarget, NamesState},
    format_inspector::{Field, FormatInspector},
    formula_ux as fx,
    geom::*,
    popovers::{self as pop, QuickPopoverKind as Quick},
    StudioApp, StudioLayout,
};
use crate::{
    cli::ProtocolArg,
    ops::{self, OverwritePolicy, SessionError, SessionPosition, WorkbookSession},
};
use anyhow::{anyhow, Result};
use bitefoundry_pixel_ui::ScrollbarAxisState;
use bitefoundry_tui_chrome::{self as kit, ConfirmSpec, Editor, PasteBurstDetector};
use bitefoundry_xlsx::{
    AxisEdit, CellCoord, CellRange, ClearKind, DefinedNameInfo, EditValue, FilterEdit, FilterOwner,
    HorizontalAlign, MergeEdit, PaneEdit, SheetTarget, StyleColor, XlsxEdit,
};
use ratatui::crossterm::event::{
    Event,
    KeyCode::{self, *},
    KeyEvent, KeyModifiers as Mods, MouseButton, MouseEvent, MouseEventKind as Mouse,
};
use std::{
    collections::BTreeMap,
    mem,
    path::PathBuf,
    time::{Duration, Instant},
};

// Kept across Save As and overwrite prompts. Only a successful save or explicit
// discard resumes the requested transition.
enum Leave {
    New,
    Open(Option<PathBuf>),
    Reload,
    Quit,
}
enum Prompt {
    Dirty,
    Apply(Vec<XlsxEdit>),
    Unhide(u32),
    Overwrite(PathBuf),
    Deferred(Vec<XlsxEdit>, SessionPosition),
}
type Draft = (String, usize, bool);

#[derive(Default)]
pub(super) struct Input {
    clip: Option<InternalClip>,
    painter: pop::FormatPainterController,
    clicks: bitefoundry_tui_mouse::ClickTracker,
    tabs: pop::SheetTabDrag,
    pub(super) ants_due: Option<Instant>,
    pub(super) phase: bool,
    pub(super) ghost: Option<u32>,
    pub(super) filter_index: usize,
    recent: Vec<StyleColor>,
    fill: Option<(CellRange, CellRange)>,
    prior: Option<Draft>,
    menu: Vec<ActionId>,
    unhide: Vec<u32>,
    name: Option<DefinedNameInfo>,
    pending: Option<Box<FormatInspector>>,
    burst: PasteBurstDetector,
    pub(super) burst_due: Option<Instant>,
    pub(super) drag_due: Option<Instant>,
    drag: Option<StudioHit>,
    preview: Option<f64>,
    grab: u16,
    edge: (i32, i32),
    pub(super) undo: Vec<Draft>,
    pub(super) redo: Vec<Draft>,
    literal: bool,
    sheets: BTreeMap<u32, SheetViewState>,
    leave: Option<Leave>,
    prompt: Option<Prompt>,
}

impl Input {
    pub(super) fn resize_preview(&self) -> Option<(bool, u32, f64)> {
        match self.drag? {
            StudioHit::RowResize(i) => Some((true, i, self.preview?)),
            StudioHit::ColumnResize(i) => Some((false, i, self.preview?)),
            _ => None,
        }
    }
    pub(super) fn scroll_state(&self) -> (ScrollbarAxisState, ScrollbarAxisState) {
        use StudioHit::*;
        let axis = |dragging| ScrollbarAxisState {
            dragging,
            hovered: false,
        };
        (
            axis(matches!(self.drag, Some(VerticalThumb | VerticalTrack))),
            axis(matches!(self.drag, Some(HorizontalThumb | HorizontalTrack))),
        )
    }
}

fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}
pub(super) const PASTES: [PasteMode; 5] = [
    PasteMode::All,
    PasteMode::Values,
    PasteMode::Formulas,
    PasteMode::Formats,
    PasteMode::Transpose,
];
pub(super) const FILLS: [AutoFillOption; 4] = [
    AutoFillOption::CopyCells,
    AutoFillOption::FillSeries,
    AutoFillOption::FormatsOnly,
    AutoFillOption::WithoutFormats,
];
fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, Mods::NONE)
}
fn shortcut(key: KeyEvent) -> Option<ActionId> {
    let shift = key.modifiers.contains(Mods::SHIFT);
    let ctrl = key.modifiers.contains(Mods::CONTROL);
    match (key.code, key.modifiers) {
        (Char('v' | 'V'), m) if m == Mods::ALT | Mods::CONTROL => return Some(PasteSpecial),
        (Down, Mods::ALT) => return Some(ColumnFilter),
        _ => {}
    }
    if key
        .modifiers
        .intersects(Mods::ALT | Mods::SUPER | Mods::META)
    {
        return None;
    }
    let prefix = match (ctrl, shift) {
        (true, true) => "Ctrl+Shift+",
        (true, false) => "Ctrl+",
        _ => "",
    };
    let name = match kit::normalize_ime_key(key).code {
        Char('+') if ctrl => return Some(ViewZoomIn),
        Char('~') if ctrl => return Some(FormulaToggleShow),
        Char(c) if ctrl => format!("{prefix}{c}"),
        F(i) => format!("{prefix}F{i}"),
        _ => return None,
    };
    WAVE3_ACTIONS
        .iter()
        .find(|a| a.keys.iter().any(|s| s.eq_ignore_ascii_case(&name)))
        .map(|a| a.id)
}

impl StudioApp {
    fn tab(&self) -> &ops::SheetTabInfo {
        let id = self.session.position.active_sheet_id;
        self.ui
            .visible_sheets
            .iter()
            .find(|s| s.sheet_id == id)
            .unwrap()
    }
    pub fn sheet_name(&self) -> &str {
        &self.tab().name
    }

    pub fn is_editing(&self) -> bool {
        self.ui.mode != EditMode::Ready || self.ui.focus == FocusArea::NameBox
    }

    /// Dispatch terminal input. Buffered keys become visible on the next tick or non-candidate.
    pub fn handle_event(&mut self, event: Event) -> bool {
        self.handle_at(event, Instant::now())
    }

    pub(super) fn handle_at(&mut self, event: Event, at: Instant) -> bool {
        if let Event::Key(key) = event {
            if !kit::is_actionable_key(key) {
                return false;
            }
            let tab = key.code == Tab && key.modifiers.is_empty();
            if tab || PasteBurstDetector::is_candidate_key(&key) {
                let expired =
                    self.input.burst_due.is_some_and(|due| due <= at) && self.flush_burst();
                self.input
                    .burst
                    .push(if tab { plain(Char('\t')) } else { key });
                self.input.burst_due = Some(at + Duration::from_millis(16));
                return expired;
            }
        }
        let flushed = self.flush_burst();
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Paste(s) => self.paste(&s),
            Event::Mouse(m) if m.kind == Mouse::Moved => return flushed,
            Event::Mouse(m) => {
                if let Err(e) = self.mouse(m) {
                    self.error(e);
                }
            }
            Event::FocusGained => {
                self.session.check_external_change();
                if self.ui.drawer.is_some_and(|d| d.kind == DrawerKind::Files) {
                    if let Err(e) = self.list_files(self.ui.files_dir.clone()) {
                        self.error(e);
                    }
                }
            }
            Event::FocusLost | Event::Resize(..) => self.end_drag(),
        }
        true
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = self.toasts.tick(now);
        if self.ui.clipboard_marker.is_none() {
            self.input.ants_due = None;
        } else if self.input.ants_due.is_none_or(|t| now >= t) {
            self.input.ants_due = Some(now + Duration::from_millis(250));
            self.input.phase ^= true;
            changed = true;
        }
        if self.input.burst_due.is_some_and(|d| now >= d) {
            changed |= self.flush_burst();
        }
        if self.input.drag_due.is_some_and(|d| now >= d) {
            let (r, c) = self.input.edge;
            self.navigate(r, c, true);
            if self.picking() {
                self.pick(self.ui.view.selection.range)
            }
            match self.input.drag {
                Some(StudioHit::RowHeader(_)) => self.select_axis(true),
                Some(StudioHit::ColumnHeader(_)) => self.select_axis(false),
                _ => {}
            }
            self.input.drag_due = Some(now + Duration::from_millis(60));
            changed = true;
        }
        changed
    }

    fn flush_burst(&mut self) -> bool {
        if self.input.burst_due.take().is_none() {
            return false;
        }
        match mem::take(&mut self.input.burst).into_paste_or_keys() {
            Ok(s) => self.paste(&s),
            Err(keys) => {
                if keys.len() >= 3 && keys.iter().any(|k| k.code == Char('\t')) {
                    self.paste(
                        &keys
                            .iter()
                            .filter_map(|k| if let Char(c) = k.code { Some(c) } else { None })
                            .collect::<String>(),
                    );
                    return true;
                }
                // The detector only classifies multiline bursts. A 3+ char single-line
                // unframed burst starting with '=' (e.g. ConPTY paste `=1+2`) stays literal
                // without misclassifying 2-key human rollover like `=S` when typing `=SUM(...)`.
                if self.ui.modal.is_none()
                    && self.ui.keytips.is_none()
                    && self.editor.caret == 0
                    && keys.len() >= 3
                    && keys[0].code == Char('=')
                    && keys.iter().all(|k| matches!(k.code, Char(c) if c != '\t'))
                {
                    self.input.literal = true;
                }
                for mut k in keys {
                    if k.code == Char('\t') {
                        k.code = Tab;
                    }
                    self.handle_key(k);
                }
            }
        }
        true
    }

    fn error(&mut self, e: anyhow::Error) {
        self.input.leave = None;
        self.toasts.error(e.to_string());
    }
    /// Dispatch one already classified keystroke, without unframed paste detection.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if kit::is_actionable_key(key) {
            if let Err(e) = self.key(key) {
                self.error(e);
            }
        }
    }
    fn formula(&mut self) {
        self.ui.autocomplete = None;
        self.ui.point = None;
        let (origin, sheet_id) = match self.ui.mode {
            EditMode::Enter { origin, sheet_id }
            | EditMode::Edit {
                origin, sheet_id, ..
            } if self.ui.draft.starts_with('=') && !self.input.literal => (origin, sheet_id),
            _ => return,
        };
        let draft = &self.ui.draft;
        let caret = self.editor.caret;
        self.ui.autocomplete =
            fx::compute_autocomplete(&mut self.session, sheet_id, origin, draft, caret);
        let span = fx::point_token(draft, caret).unwrap_or(caret..caret);
        self.ui.point = Some(PointState {
            origin,
            origin_sheet_id: sheet_id,
            token_start: span.start,
            token_end: span.end,
            active_ref: None,
            colored_refs: fx::extract_colored_refs(draft, sheet_id, &self.ui.visible_sheets),
        });
    }
    fn picking(&self) -> bool {
        self.ui.point.as_ref().is_some_and(|p| {
            p.active_ref.is_some() || fx::can_enter_point_mode(&self.ui.draft, self.editor.caret)
        })
    }
    fn pick(&mut self, range: CellRange) {
        self.editor.flush();
        if self.input.prior.is_none() {
            let before = self.snapshot();
            self.input.prior = Some(before.clone());
            self.record(before);
        }
        let sheet = self.tab().clone();
        let p = self.ui.point.as_mut().unwrap();
        (self.ui.draft, self.editor.caret) =
            fx::splice_point_reference(&self.ui.draft, p, &sheet, p.origin_sheet_id, range);
        self.ui.autocomplete = None;
    }
    fn return_to_origin(&mut self) {
        if let Some(p) = self.ui.point.take() {
            self.switch(p.origin_sheet_id);
            self.ui.view.selection = CellSelection::single(p.origin);
        }
        self.input.prior = None;
    }
    fn key(&mut self, mut key: KeyEvent) -> Result<()> {
        self.end_drag();
        if key.code == Char('h')
            && key.modifiers == Mods::CONTROL
            && (self.is_editing() || self.ui.focus == FocusArea::Drawer || self.ui.modal.is_some())
        {
            key = plain(Backspace);
        }
        if shortcut(key) == Some(Paste)
            && (self.ui.modal.is_some() || self.ui.focus == FocusArea::Drawer)
        {
            let s = self.clipboard.read_text()?;
            self.paste(&s);
            return Ok(());
        }
        if self.ui.modal.is_some() {
            return self.modal_key(key);
        }
        if let Some(tip) = self.ui.keytips.take() {
            if let Char(c) = kit::normalize_ime_key(key).code {
                if let Some(id) = actions::resolve_keytip(tip.leader, c) {
                    return self.action(id);
                }
                if tip.leader.is_none() {
                    let Some(&(tab, _, _)) =
                        actions::TABS.iter().find(|t| t.2.eq_ignore_ascii_case(&c))
                    else {
                        return Ok(());
                    };
                    self.ui.ribbon_tab = tab;
                    self.ui.keytips = Some(KeyTipView {
                        leader: Some(c.to_ascii_uppercase()),
                    });
                }
            }
            return Ok(());
        }
        let shift = key.modifiers.contains(Mods::SHIFT) || key.code == BackTab;
        let ctrl = key.modifiers.contains(Mods::CONTROL);
        if self.editor.composing()
            && matches!(
                key.code,
                Esc | F(4) | Left | Right | Up | Down | Enter | Tab
            )
        {
            self.editor.flush();
            if key.code == Esc {
                return Ok(());
            }
        }
        if let Some(a) = self
            .ui
            .autocomplete
            .as_mut()
            .filter(|a| !a.items.is_empty())
        {
            match key.code {
                Up | Down => {
                    a.selected = (a.selected + if key.code == Up { a.items.len() - 1 } else { 1 })
                        % a.items.len();
                    return Ok(());
                }
                Tab | Enter => {
                    let changed = fx::apply_completion(&self.ui.draft, self.editor.caret, a);
                    self.record(self.snapshot());
                    (self.ui.draft, self.editor.caret) = changed;
                    self.formula();
                    return Ok(());
                }
                Esc => {
                    self.ui.autocomplete = None;
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.ui.point.is_some() {
            match key.code {
                Esc if self.input.prior.is_some() => {
                    (self.ui.draft, self.editor.caret, self.input.literal) =
                        self.input.prior.take().unwrap();
                    self.return_to_origin();
                    self.formula();
                    return Ok(());
                }
                F(4) => {
                    let active = self.ui.point.as_ref().unwrap().active_ref;
                    if let Some(changed) = fx::cycle_reference_at_caret(
                        &mut self.session,
                        &self.ui.draft,
                        self.editor.caret,
                    ) {
                        self.record(self.snapshot());
                        (self.ui.draft, self.editor.caret) = changed;
                        self.formula();
                        if let Some(p) = &mut self.ui.point {
                            p.active_ref = active;
                            self.ui.autocomplete = None;
                        }
                    }
                    return Ok(());
                }
                Left | Right | Up | Down
                    if self.picking()
                        && (self.input.prior.is_some()
                            || self.editor.caret == self.ui.draft.len())
                        && key
                            .modifiers
                            .intersection(Mods::ALT | Mods::CONTROL)
                            .is_empty() =>
                {
                    self.navigate(
                        i32::from(key.code == Down) - i32::from(key.code == Up),
                        i32::from(key.code == Right) - i32::from(key.code == Left),
                        shift,
                    );
                    self.pick(self.ui.view.selection.range);
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.ui.focus == FocusArea::Drawer && self.drawer_key(key)? {
            return Ok(());
        }
        if let Some(id) = shortcut(key) {
            return self.action(id);
        }
        let step = if shift { -1 } else { 1 };
        match key.code {
            F(1) => self.ui.keytips = Some(KeyTipView::default()),
            Esc if self.is_editing() => self.cancel(),
            Esc if self.ui.drawer.is_some() => self.close_drawer(),
            Esc if self.ui.format_painter.take().is_some() => self.input.painter.cancel(),
            Esc => {
                self.ui.clipboard_marker = None;
                self.input.clip = None;
                self.ui.autofill_option = None;
            }
            F(3) => self.find_step(shift)?,

            Up | Down | Enter if self.ui.focus == FocusArea::Drawer => {
                if key.code == Enter {
                    self.drawer_item(self.ui.drawer.unwrap().selected)?;
                } else {
                    self.drawer_move(if key.code == Down { 1 } else { -1 });
                }
            }
            Enter if key.modifiers.contains(Mods::ALT) && self.ui.focus != FocusArea::NameBox => {
                if !self.is_editing() {
                    self.start_edit();
                }
                self.paste("\n");
                self.ui.formula_expanded = true;
                self.ui.focus = FocusArea::FormulaBar;
            }
            Enter => {
                self.commit(step, 0)?;
            }
            Tab | BackTab => {
                self.commit(0, step)?;
            }
            PageDown | PageUp if ctrl => {
                if !self.is_editing() || self.commit(0, 0)? {
                    self.adjacent_sheet(key.code == PageDown);
                }
            }
            _ if self.is_editing() => {
                self.return_to_origin();
                let before = self.snapshot();
                if matches!(key.code, Up | Down) {
                    self.editor.vertical(&self.ui.draft, key.code == Down);
                } else if self.editor.edit(
                    &mut self.ui.draft,
                    if self.ui.hangul && self.ui.focus != FocusArea::NameBox {
                        kit::normalize_ime_key(key)
                    } else {
                        key
                    },
                    self.ui.focus != FocusArea::NameBox,
                ) {
                    if self.ui.draft.is_empty() {
                        self.input.literal = false;
                    }
                    self.record(before);
                }
                self.formula();
            }
            Left => self.navigate(0, -1, shift),
            Right => self.navigate(0, 1, shift),
            Up => self.navigate(-1, 0, shift),
            Down => self.navigate(1, 0, shift),
            PageDown | PageUp => {
                let page = self.geom.rows.len().max(1) as i32;
                self.navigate(if key.code == PageUp { -page } else { page }, 0, shift);
            }
            Home => self.navigate(
                if ctrl {
                    -(CellCoord::MAX_ROW as i32)
                } else {
                    0
                },
                -(CellCoord::MAX_COL as i32),
                shift,
            ),
            Char(' ') if ctrl || shift => self.select_axis(!ctrl),
            Char('a' | 'A') if ctrl => self.select_all(),
            Delete => return self.action(EditClearContents),
            _ if kit::printable_text_char(key).is_some() || key.code == Backspace => {
                let origin = self.ui.view.selection.active;
                self.ui.mode = EditMode::Enter {
                    origin,
                    sheet_id: self.session.position.active_sheet_id,
                };
                self.ui.focus = FocusArea::Grid;
                return self.key(key);
            }
            _ => {}
        }
        Ok(())
    }

    fn snapshot(&self) -> Draft {
        (self.ui.draft.clone(), self.editor.caret, self.input.literal)
    }
    fn record(&mut self, before: Draft) {
        self.input.undo.push(before);
        self.input.redo.clear();
    }
    pub fn paste(&mut self, s: &str) {
        self.end_drag();
        let line = s.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if let Some(modal) = &mut self.ui.modal {
            match modal {
                ModalView::Palette(p) => p.handle_paste(s),
                ModalView::PathInput(p) => p.handle_paste(&line),
                ModalView::Input(_, text) => text.push_str(&line),
                ModalView::AutoFilterPopover(p) => p.search.push_str(&line),
                _ => {}
            }
            return;
        }
        if self.ui.focus == FocusArea::Drawer
            && self.ui.drawer.is_some_and(|d| d.kind == DrawerKind::Find)
        {
            if let Err(e) = self.search_text(&line, false) {
                self.error(e);
            }
            return;
        }
        if !self.is_editing() && s.contains(['\r', '\n', '\t']) {
            if let Err(e) = self.paste_table(Some(s), PasteMode::All) {
                self.error(e)
            }
            return;
        }
        self.return_to_origin();
        if !self.is_editing() {
            self.ui.mode = EditMode::Enter {
                origin: self.ui.view.selection.active,
                sheet_id: self.session.position.active_sheet_id,
            };
            self.ui.focus = FocusArea::Grid;
        }
        self.record(self.snapshot());
        if self.editor.caret == 0 && (s.starts_with('=') || s.starts_with('\'')) {
            self.input.literal = true;
        }
        self.editor.paste_single_line_with(
            &mut self.ui.draft,
            s,
            if self.ui.focus == FocusArea::NameBox {
                " "
            } else {
                "\n"
            },
        );
        self.formula();
    }
    fn cancel(&mut self) {
        self.return_to_origin();
        self.ui.autocomplete = None;
        self.ui.draft.clear();
        self.ui.mode = EditMode::Ready;
        self.ui.focus = FocusArea::Grid;
        self.editor = Editor::new(self.ui.hangul);
        self.input.undo.clear();
        self.input.redo.clear();
        self.input.literal = false;
    }
    fn start_edit(&mut self) {
        let origin = self.ui.view.selection.active;
        let sheet_id = self.session.position.active_sheet_id;
        let cell = self
            .session
            .active_grid(sheet_id)
            .unwrap()
            .cells
            .get(&(origin.row, origin.col));
        let text = cell
            .filter(|c| !c.formula_hidden)
            .map(|c| {
                c.formula
                    .as_deref()
                    .map(ops::formula_text)
                    .unwrap_or_else(|| ops::plain(&c.value))
            })
            .unwrap_or_default();
        self.input.literal = cell.is_some_and(|c| c.formula.is_none() && text.starts_with('='));
        self.ui.focus = FocusArea::Grid;
        self.editor.caret = text.len();
        self.ui.draft = text.clone();
        self.ui.mode = EditMode::Edit {
            origin,
            sheet_id,
            original_text: text,
        };
        self.formula();
    }

    fn commit(&mut self, row: i32, col: i32) -> Result<bool> {
        self.return_to_origin();
        let draft = &self.ui.draft;
        if self.ui.focus == FocusArea::NameBox {
            let target = draft.clone();
            self.jump(&target)?;
        } else if self.ui.mode == EditMode::Ready
            || matches!(&self.ui.mode, EditMode::Edit { original_text, .. } if original_text == draft)
        {
            self.cancel();
            if row != 0 || col != 0 {
                self.navigate(row, col, false);
            }
        } else {
            let value = if draft.is_empty() {
                EditValue::Empty
            } else if self.input.literal {
                EditValue::Text(draft.clone())
            } else if let Some(s) = draft.strip_prefix('\'') {
                EditValue::Text(s.into())
            } else if let Some(s) = draft.strip_prefix('=') {
                EditValue::Formula(s.into())
            } else {
                EditValue::parse_user_input(draft)
            };
            let (coord, sheet_id) = match self.ui.mode {
                EditMode::Enter { origin, sheet_id }
                | EditMode::Edit {
                    origin, sheet_id, ..
                } => (origin, sheet_id),
                EditMode::Ready => unreachable!(),
            };
            let edit = XlsxEdit::Set {
                sheet_id,
                coord,
                value,
            };
            let mut after = self.position();
            after.selection = CellSelection::single(self.destination(row, col));
            return self.apply(vec![edit], after, false);
        }
        Ok(true)
    }

    fn jump(&mut self, text: &str) -> Result<()> {
        let (id, mut ranges) = if let Some(n) = find_names::resolve_name_target(
            &self.session,
            self.session.position.active_sheet_id,
            text,
        ) {
            n
        } else {
            let t = SheetTarget::parse(text.trim(), Some(self.sheet_name()))?;
            let tab = self
                .ui
                .visible_sheets
                .iter()
                .find(|s| s.name == t.sheet)
                .ok_or_else(|| anyhow!("No visible sheet named {}", t.sheet))?;
            (tab.sheet_id, vec![t.range])
        };
        anyhow::ensure!(self.session.active_grid(id).is_some(), "Hidden sheet");
        self.cancel();
        self.switch(id);
        let range = ranges.remove(0);
        let range = if range.is_single() {
            merged(&self.ui.view.merges, range.start)
        } else {
            range
        };
        self.ui.view.selection = CellSelection {
            range,
            additional: ranges,
            ..CellSelection::single(range.start)
        };
        self.reveal();
        Ok(())
    }
    fn apply(
        &mut self,
        edits: Vec<XlsxEdit>,
        after: SessionPosition,
        deferred: bool,
    ) -> Result<bool> {
        self.session.position = self.position();
        let previous = self.session.position.active_sheet_id;
        if deferred {
            self.session
                .apply_edits_deferred(&edits, Default::default(), after)?;
        } else {
            match self
                .session
                .apply_edits(&edits, Default::default(), after.clone())
            {
                Err(SessionError::MergeDataLoss { losing_coords, .. }) => {
                    let mut retry = edits;
                    if let XlsxEdit::Merge(MergeEdit::Merge {
                        allow_data_loss, ..
                    }) = &mut retry[0]
                    {
                        *allow_data_loss = true;
                    }
                    let cells = losing_coords
                        .iter()
                        .map(|c| c.to_a1())
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.confirm(
                        Prompt::Apply(retry),
                        "Merge cells?",
                        format!("Discard values in {cells}?"),
                    );
                    return Ok(false);
                }
                Err(e @ SessionError::NeedsDeferredConfirm { .. }) => {
                    self.confirm(
                        Prompt::Deferred(edits, after),
                        "Defer calculation?",
                        e.to_string(),
                    );
                    return Ok(false);
                }
                r => r?,
            }
        }
        self.cancel();
        self.restore_position(previous, &edits);
        Ok(true)
    }

    fn position(&self) -> SessionPosition {
        let v = &self.ui.view;
        SessionPosition {
            active_sheet_id: self.session.position.active_sheet_id,
            selection: v.selection.clone(),
            anchor: CellCoord {
                row: v.top_row,
                col: v.left_col,
            },
        }
    }
    fn restore_position(&mut self, previous: u32, edits: &[XlsxEdit]) {
        let fresh = StudioUiState::from_session(&self.session);
        if previous != self.session.position.active_sheet_id {
            self.input.sheets.insert(previous, self.ui.view.clone());
        }
        self.ui.visible_sheets = fresh.visible_sheets;
        self.ui.tab_colors = fresh.tab_colors;
        self.ui.view = fresh.view;
        self.ui.array_ranges = fresh.array_ranges;
        self.ui.trace = None;
        self.ui.autofill_option = None;
        self.input.fill = None;
        if let Some(c) = self.input.clip.as_mut().filter(|c| c.is_cut) {
            if edits.is_empty() {
                c.cancel();
            }
            for edit in edits {
                match edit {
                    XlsxEdit::Set {
                        sheet_id, coord, ..
                    } => c.source_changed(*sheet_id, CellRange::single(*coord)),
                    XlsxEdit::Clear {
                        sheet_id, range, ..
                    }
                    | XlsxEdit::Format {
                        sheet_id, range, ..
                    } => c.source_changed(*sheet_id, *range),
                    _ => c.cancel(),
                }
            }
            if !c.is_cut {
                self.ui.clipboard_marker = None;
            }
        }
        self.ui.names_state.refresh(&self.session);
        self.reveal();
    }
    fn switch(&mut self, id: u32) {
        let old = self.session.position.active_sheet_id;
        if old == id {
            return;
        }
        self.ui.autofill_option = None;
        self.input.fill = None;
        self.input.sheets.insert(old, self.ui.view.clone());
        let sheets = self.session.view_meta().sheets;
        let mut view: SheetViewState = sheets
            .into_iter()
            .find(|s| s.sheet_id == id)
            .unwrap()
            .into();
        if let Some(prev) = self.input.sheets.remove(&id) {
            view.selection = prev.selection;
            view.left_col = prev.left_col;
            view.top_row = prev.top_row;
        }
        self.ui.view = view;
        self.session.position.active_sheet_id = id;
        self.ui.array_ranges = self.session.array_ranges(id);
        self.session.position = self.position();
    }
    fn adjacent_sheet(&mut self, next: bool) {
        let tabs = &self.ui.visible_sheets;
        let i = tabs
            .iter()
            .position(|s| s.sheet_id == self.session.position.active_sheet_id)
            .unwrap();
        if let Some(tab) = tabs.get(if next { i + 1 } else { i.saturating_sub(1) }) {
            self.switch(tab.sheet_id);
        }
    }
    fn reveal(&mut self) {
        let v = &mut self.ui.view;
        let active = v.selection.active;
        let freeze = v.freeze.unwrap_or_default();
        let origin = |first: u32, at: u32, bands: &[AxisBand], frozen: u32| {
            let first = first.max(frozen + 1);
            if at <= frozen {
                return first;
            }
            let bands = &bands[bands.partition_point(|b| b.0 <= frozen)..];
            if at < first || bands.is_empty() {
                at.min(first)
            } else if at > bands.last().unwrap().0 {
                at.saturating_sub(bands.len().saturating_sub(2) as u32)
                    .max(frozen + 1)
            } else {
                first
            }
        };
        v.top_row = origin(v.top_row, active.row, &self.geom.rows, freeze.rows);
        v.left_col = origin(v.left_col, active.col, &self.geom.cols, freeze.cols);
        self.session.position = self.position();
    }
    fn destination(&self, rows: i32, cols: i32) -> CellCoord {
        let v = &self.ui.view;
        let anchor = |c| merged(&v.merges, c);
        let r = anchor(v.selection.active);
        let c = CellCoord {
            row: if rows > 0 { r.end.row } else { r.start.row },
            col: if cols > 0 { r.end.col } else { r.start.col },
        };
        let advance =
            |start: u32, delta: i32, max: u32, hidden: &std::collections::BTreeSet<u32>| {
                let mut at = start.saturating_add_signed(delta).clamp(1, max);
                while hidden.contains(&at) {
                    let next = at.saturating_add_signed(delta.signum());
                    if next == at || next == 0 || next > max {
                        return start;
                    }
                    at = next;
                }
                at
            };
        anchor(CellCoord {
            row: advance(c.row, rows, CellCoord::MAX_ROW, &v.hidden_rows),
            col: advance(c.col, cols, CellCoord::MAX_COL, &v.hidden_cols),
        })
        .start
    }
    fn navigate(&mut self, rows: i32, cols: i32, extend: bool) {
        let at = self.destination(rows, cols);
        let s = &mut self.ui.view.selection;
        if extend {
            s.active = at;
            s.range = CellRange::new(s.anchor, at);
        } else {
            *s = CellSelection::single(at);
        }
        self.reveal();
    }
    fn select_axis(&mut self, row: bool) {
        let range = &mut self.ui.view.selection.range;
        if row {
            range.start.col = 1;
            range.end.col = CellCoord::MAX_COL;
        } else {
            range.start.row = 1;
            range.end.row = CellCoord::MAX_ROW;
        }
    }
    fn select_all(&mut self) {
        self.select_axis(true);
        self.select_axis(false);
        self.ui.view.selection.additional.clear();
    }

    pub fn execute(&mut self, id: ActionId) {
        if self.ui.modal.is_some() {
            return;
        }
        if let Err(e) = self.action(id) {
            self.error(e);
        }
    }
    fn action(&mut self, id: ActionId) -> Result<()> {
        self.ui.keytips = None;
        if self.is_editing() && id == Paste {
            let s = self.clipboard.read_text()?;
            self.paste(&s);
            return Ok(());
        }
        let draft = matches!(
            id,
            EditUndo | EditRedo | EditClearContents | EditStartFormula | FormulaToggleShow
        );
        let display = matches!(
            id,
            ViewZoomIn
                | ViewZoomOut
                | ViewZoomReset
                | ViewToggleTextUi
                | ViewToggleHangul
                | ViewHelp
                | ViewCommandPalette
                | ViewToggleMouseCapture
                | ViewToggleRibbonCollapse
                | ViewToggleRibbonDensity
                | ViewToggleFormulaBarExpand
        );
        if self.is_editing() && !draft && !display && !self.commit(0, 0)? {
            return Ok(());
        }
        let sheet_id = self.session.position.active_sheet_id;
        let selection = &self.ui.view.selection;
        let (range, active) = (selection.range, selection.active);
        match id {
            FileNew => self.guard(Leave::New)?,
            FileOpen => self.guard(Leave::Open(None))?,
            FileReload => self.guard(Leave::Reload)?,
            FileQuit => self.guard(Leave::Quit)?,
            FileSave => self.save(None, OverwritePolicy::Ask)?,
            FileSaveAs => self.path_input(false),
            EditUndo | EditRedo if self.is_editing() => {
                self.return_to_origin();
                let current = self.snapshot();
                let (from, to) = if id == EditUndo {
                    (&mut self.input.undo, &mut self.input.redo)
                } else {
                    (&mut self.input.redo, &mut self.input.undo)
                };
                if let Some((s, caret, literal)) = from.pop() {
                    to.push(current);
                    self.editor.flush();
                    self.ui.draft = s;
                    self.editor.caret = caret;
                    self.input.literal = literal;
                    self.input.prior = None;
                    self.formula();
                }
            }
            EditUndo | EditRedo | FormulaRecalc => {
                self.session.position = self.position();
                let previous = self.session.position.active_sheet_id;
                let changed = match id {
                    EditUndo => self.session.undo()?,
                    EditRedo => self.session.redo()?,
                    _ => self.session.recalculate_all(Default::default())?,
                };
                if changed {
                    self.restore_position(previous, &[]);
                }
                if id == FormulaRecalc {
                    self.toasts.info("Recalculated");
                }
            }
            EditClearContents | ClearFormats | ClearAll => {
                if self.is_editing() {
                    return self.key(plain(Delete));
                }
                let edits = selection
                    .all_ranges()
                    .map(|range| XlsxEdit::Clear {
                        sheet_id: self.session.position.active_sheet_id,
                        range,
                        kind: match id {
                            ClearFormats => ClearKind::Formats,
                            ClearAll => ClearKind::All,
                            _ => ClearKind::Contents,
                        },
                    })
                    .collect();
                self.apply(edits, self.position(), false)?;
            }
            EditStartFormula => {
                if !self.is_editing() {
                    self.start_edit();
                }
            }
            EditFocusNameBox => self.ui.focus = FocusArea::NameBox,
            FormulaToggleShow => self.ui.show_formulas ^= true,
            ViewZoomIn => self.ui.zoom = (self.ui.zoom + 10).min(200),
            ViewZoomOut => self.ui.zoom = (self.ui.zoom - 10).max(50),
            ViewZoomReset => self.ui.zoom = 100,
            ViewToggleRibbonDensity => {
                self.ui.ribbon_full =
                    Some(StudioLayout::compute(self.area, &self.ui).ribbon_rows != 3)
            }
            ViewToggleRibbonCollapse => self.ui.ribbon_collapsed ^= true,
            ViewToggleFormulaBarExpand => self.ui.formula_expanded ^= true,
            ViewToggleTextUi => {
                if self.protocol == ProtocolArg::Halfblock {
                    self.toasts.info("Halfblock uses text view");
                } else {
                    self.text_ui ^= true;
                }
            }
            ViewToggleFilesDrawer | ViewToggleSheetsDrawer | FindReplace | NameManager => {
                let kind = match id {
                    ViewToggleFilesDrawer => DrawerKind::Files,
                    ViewToggleSheetsDrawer => DrawerKind::Sheets,
                    NameManager => {
                        self.ui.names_state.refresh(&self.session);
                        DrawerKind::Names
                    }
                    _ => {
                        self.ui.find_state.replace_tab = false;
                        self.session.position = self.position();
                        self.ui.find_state.refresh(&self.session)?;
                        DrawerKind::Find
                    }
                };
                if self.ui.drawer.is_some_and(|d| d.kind == kind) {
                    self.close_drawer();
                } else {
                    if kind == DrawerKind::Files {
                        self.list_files(self.ui.files_dir.clone())?;
                    }
                    self.ui.drawer = Some(DrawerState::new(kind));
                    self.ui.focus = FocusArea::Drawer;
                }
            }
            ViewToggleHangul => {
                self.editor.flush();
                self.ui.hangul ^= true;
                self.editor.hangul = self.ui.hangul;
            }
            ViewToggleMouseCapture => {
                self.ui.mouse_captured ^= true;
                self.end_drag();
            }
            ViewCommandPalette => {
                let entries = WAVE3_ACTIONS
                    .iter()
                    .map(|a| kit::PaletteEntry::new(a.label, a.keys[0]).with_detail(a.group))
                    .collect();
                self.ui.modal = Some(ModalView::Palette(kit::PaletteState::new(
                    "Commands", entries,
                )));
            }
            Copy | Cut => {
                let c = InternalClip::capture(&self.session, sheet_id, selection, id == Cut)?;
                if let Some(s) = c.publish(&mut *self.clipboard, in_tmux()) {
                    self.osc52.write_all(s.as_bytes())?;
                }
                self.ui.clipboard_marker = Some(ClipboardMarker {
                    sheet_id,
                    range,
                    is_cut: c.is_cut,
                });
                self.input.clip = Some(c);
            }
            Paste => self.paste_table(None, PasteMode::All)?,
            PasteSpecial => self.ui.modal = Some(ModalView::PasteSpecial(PasteMode::All)),
            FormatPainter => {
                self.input.painter.click((0, 0).into(), sheet_id, range);
                self.ui.format_painter = self.input.painter.state;
            }
            FormatCells => {
                self.ui.modal = Some(ModalView::FormatInspector(Box::new(self.inspector())))
            }
            FontFamily | FontSize | FontColor | FillColor | SheetTabColor | Borders
            | NumberFormat => {
                let kind = match id {
                    FontFamily => Quick::FontFamily,
                    FontSize => Quick::FontSize,
                    FillColor => Quick::FillColor,
                    Borders => Quick::Borders,
                    NumberFormat => Quick::NumberFormat,
                    _ => Quick::FontColor,
                };
                self.ui.modal = Some(ModalView::QuickPopover(self.quick(kind), id));
            }
            Bold | Italic | Underline | WrapText | AlignLeft | AlignCenter | AlignRight
            | MergeCenter => {
                let mut f = self.inspector();
                match id {
                    Bold => f.toggle(Field::Bold),
                    Italic => f.toggle(Field::Italic),
                    Underline => f.toggle(Field::Underline),
                    WrapText => f.toggle(Field::Wrap),
                    AlignLeft => f.horizontal(HorizontalAlign::Left),
                    AlignRight => f.horizontal(HorizontalAlign::Right),
                    _ => f.horizontal(HorizontalAlign::Center),
                }
                let mut edits = f.build_edits(sheet_id, selection);
                if id == MergeCenter {
                    edits.insert(
                        0,
                        XlsxEdit::Merge(MergeEdit::Merge {
                            sheet_id,
                            range,
                            allow_data_loss: false,
                        }),
                    );
                }
                self.batch(edits)?;
            }
            Unmerge => {
                let range = if range.is_single() {
                    merged(&self.ui.view.merges, active)
                } else {
                    range
                };
                self.batch(vec![XlsxEdit::Merge(MergeEdit::Unmerge {
                    sheet_id,
                    range,
                })])?;
            }
            InsertRow | InsertColumn | DeleteRow | DeleteColumn => {
                let row = matches!(id, InsertRow | DeleteRow);
                let at = if row { active.row } else { active.col };
                let op = if matches!(id, InsertRow | InsertColumn) {
                    AxisEdit::Insert {
                        sheet_id,
                        at,
                        count: 1,
                    }
                } else {
                    AxisEdit::Delete {
                        sheet_id,
                        at,
                        count: 1,
                    }
                };
                self.batch(vec![if row {
                    XlsxEdit::Rows(op)
                } else {
                    XlsxEdit::Columns(op)
                }])?;
            }
            AutoFitColumn => self.resize(false, active.col, None)?,
            AutoFitRow => self.resize(true, active.row, None)?,
            FreezeTopRow | FreezeFirstColumn | FreezePanes | UnfreezePanes => {
                let (rows, cols) = match id {
                    FreezeTopRow => (1, 0),
                    FreezeFirstColumn => (0, 1),
                    FreezePanes => (active.row - 1, active.col - 1),
                    _ => (0, 0),
                };
                self.batch(vec![XlsxEdit::Freeze(PaneEdit::Freeze {
                    sheet_id,
                    rows,
                    cols,
                })])?;
            }
            SheetAdd | SheetDuplicate => {
                let meta = self.session.view_meta();
                let name = (1..)
                    .map(|n| format!("Sheet{n}"))
                    .find(|n| !meta.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(n)))
                    .unwrap();
                let mut after = self.position();
                after.active_sheet_id = self.session.next_sheet_id();
                after.selection = CellSelection::default();
                after.anchor = A1;
                let edit = if id == SheetAdd {
                    pop::add_sheet(name, Some(sheet_id))
                } else {
                    pop::duplicate_sheet(sheet_id, name)
                };
                self.apply(vec![edit], after, false)?;
            }
            SheetRename => self.ui.modal = Some(ModalView::Input(id, String::new())),
            SheetDelete => self.confirm(
                Prompt::Apply(vec![pop::delete_sheet(sheet_id)]),
                "Delete sheet?",
                self.sheet_name().into(),
            ),
            SheetHide => self.batch(vec![pop::hide_sheet(sheet_id)])?,
            SheetUnhide => {
                let meta = self.session.view_meta();
                let (ids, items) = pop::unhide_candidates(&meta)
                    .map(|s| (s.sheet_id, kit::ListModalItem::new(&s.name, "")))
                    .unzip();
                self.input.unhide = ids;
                anyhow::ensure!(!self.input.unhide.is_empty(), "No hidden sheets");
                self.ui.modal = Some(ModalView::List(kit::ListModalState::new(
                    "Unhide sheet",
                    items,
                )));
            }
            TracePrecedents => {
                self.ui.trace = Some(fx::trace_precedents(&self.session, sheet_id, active))
            }
            TraceDependents => {
                self.ui.trace = Some(fx::trace_dependents(&self.session, sheet_id, active))
            }
            RemoveArrows => self.ui.trace = None,
            ErrorChecking => {
                self.ui.modal = Some(ModalView::ErrorInspector(
                    fx::ErrorInspector::scan_workbook(&self.session),
                ))
            }
            FillDown | FillRight => {
                let plan = if id == FillDown {
                    autofill::fill_down
                } else {
                    autofill::fill_right
                }(&mut self.session, sheet_id, range)?;
                self.fill(plan, false)?;
            }
            Sort | SortAsc | SortDesc => {
                let mut sort = filter_sort::SortModal::open(&self.session, sheet_id, selection);
                if id == Sort {
                    self.ui.modal = Some(ModalView::SortModal(sort));
                } else {
                    sort.edit.keys[0].descending = id == SortDesc;
                    self.batch(vec![sort.build_edit()])?;
                }
            }
            AutoFilter | ColumnFilter | ClearFilters => {
                let f = self
                    .ui
                    .view
                    .auto_filters
                    .iter()
                    .find(|f| pop::contains(f.range, active));
                let owner = f.map_or(FilterOwner::Worksheet, |f| f.owner.clone());
                if id == ColumnFilter {
                    let f = f.ok_or_else(|| anyhow!("Enable AutoFilter first"))?;
                    self.filter(owner, active.col - f.range.start.col)?;
                } else {
                    let range = f.map_or(range, |f| f.range);
                    self.batch(vec![XlsxEdit::Filter(if id == AutoFilter {
                        FilterEdit::Toggle {
                            sheet_id,
                            owner,
                            range,
                        }
                    } else {
                        FilterEdit::ClearAllColumns { sheet_id, owner }
                    })])?;
                }
            }
            ViewHelp => self.ui.modal = Some(ModalView::Help(Default::default())),
        }
        Ok(())
    }

    fn batch(&mut self, edits: Vec<XlsxEdit>) -> Result<()> {
        if !edits.is_empty() {
            self.apply(edits, self.position(), false)?;
        }
        if self.ui.drawer.is_some() {
            self.ui.focus = FocusArea::Drawer;
        }
        Ok(())
    }
    fn filter(&mut self, owner: FilterOwner, col: u32) -> Result<()> {
        self.input.filter_index = 0;
        let id = self.session.position.active_sheet_id;
        let f = filter_sort::AutoFilterPopover::open(&self.session, id, owner, col)?;
        self.ui.modal = Some(ModalView::AutoFilterPopover(f));
        Ok(())
    }
    fn inspector(&self) -> FormatInspector {
        let id = self.session.position.active_sheet_id;
        let mut f = FormatInspector::from_selection(&self.session, id, &self.ui.view.selection);
        f.recent = self.input.recent.clone();
        f
    }
    fn quick(&mut self, kind: Quick) -> pop::QuickPopover {
        pop::QuickPopover::new(
            kind,
            &self.fonts.get_or_insert_with(Default::default).fonts,
            &self.input.recent,
        )
    }
    fn resize(&mut self, row: bool, start: u32, px: Option<f64>) -> Result<()> {
        let sheet_id = self.session.position.active_sheet_id;
        let fonts = &mut self.fonts.get_or_insert_with(Default::default).fonts;
        let size = match (row, px) {
            (true, None) => {
                pop::autofit_row_height(&self.session, fonts, sheet_id, start, &Default::default())
            }
            (false, None) => pop::autofit_column_width(&self.session, fonts, sheet_id, start),
            (true, Some(h)) => pop::px_delta_to_row_pt(h, 1.),
            (false, Some(w)) => pop::px_delta_to_col_width(
                w,
                1.,
                pop::measure_mdw(fonts, &self.session.normal_font_spec()),
            ),
        };
        let edit = AxisEdit::Resize {
            sheet_id,
            start,
            end: start,
            size,
        };
        self.batch(vec![if row {
            XlsxEdit::Rows(edit)
        } else {
            XlsxEdit::Columns(edit)
        }])
    }
    fn paste_table(&mut self, text: Option<&str>, mode: PasteMode) -> Result<()> {
        self.session.position = self.position();
        let clip = self.input.clip.as_mut();
        let result = match text {
            Some(s) => clipboard::paste_tsv(&mut self.session, s, clip, mode, Default::default()),
            None => clipboard::paste(
                &mut self.session,
                &mut *self.clipboard,
                clip,
                mode,
                Default::default(),
            ),
        };
        if self
            .input
            .clip
            .as_ref()
            .is_some_and(|c| c.marker.is_empty())
        {
            self.ui.clipboard_marker = None
        }
        result?;
        self.restore_position(self.session.position.active_sheet_id, &[]);
        Ok(())
    }
    fn fill(&mut self, plan: autofill::AutoFillPlan, swap: bool) -> Result<()> {
        self.session.position = self.position();
        if autofill::apply_or_swap_autofill(&mut self.session, &plan, swap, Default::default())? {
            self.restore_position(plan.sheet_id, &[]);
            self.input.fill = Some((plan.source, plan.target));
            self.ui.autofill_option = Some(plan.option);
        }
        Ok(())
    }
    fn guard(&mut self, next: Leave) -> Result<()> {
        self.input.leave = Some(next);
        if self.session.is_dirty() {
            self.confirm(
                Prompt::Dirty,
                "Unsaved changes",
                "Press S to save, D to discard or Esc to cancel.".into(),
            );
            Ok(())
        } else {
            self.proceed()
        }
    }
    fn proceed(&mut self) -> Result<()> {
        let session = match self.input.leave.take() {
            Some(Leave::New) => WorkbookSession::blank()?,
            Some(Leave::Open(Some(path))) => WorkbookSession::open(&path)?,
            Some(Leave::Open(None)) => {
                self.path_input(true);
                return Ok(());
            }
            Some(Leave::Reload) => {
                self.session.reload()?;
                self.reset_view();
                return Ok(());
            }
            Some(Leave::Quit) => {
                self.quit = true;
                return Ok(());
            }
            None => return Ok(()),
        };
        self.session = session;
        self.reset_view();
        Ok(())
    }
    fn reset_view(&mut self) {
        let mut ui = StudioUiState::from_session(&self.session);
        ui.hangul = self.ui.hangul;
        ui.mouse_captured = self.ui.mouse_captured;
        self.ui = ui;
        self.input = Input::default();
        self.toasts.clear();
    }
    fn path_input(&mut self, open: bool) {
        self.ui.modal = Some(ModalView::PathInput(
            kit::PathInputState::new(if open { "Open" } else { "Save As" })
                .with_caption_field(false)
                .with_require_existing_file(open),
        ));
    }
    fn confirm(&mut self, prompt: Prompt, title: &str, message: String) {
        self.input.prompt = Some(prompt);
        self.ui.modal = Some(ModalView::Confirm(ConfirmSpec::standard(title, message)));
    }
    fn save(&mut self, path: Option<PathBuf>, policy: OverwritePolicy) -> Result<()> {
        let result = match &path {
            Some(p) => self.session.save_as(p, policy),
            None => self.session.save(),
        };
        match result {
            Ok(_) => {
                self.toasts.success("Saved");
                self.proceed()?;
            }
            Err(SessionError::NeedsPath) => self.path_input(false),
            Err(SessionError::NeedsOverwriteConfirm(name)) => self.confirm(
                Prompt::Overwrite(path.unwrap()),
                "Overwrite?",
                format!("Replace {name}?"),
            ),
            Err(SessionError::ExternalConflict) => {
                self.ui.modal = Some(ModalView::List(kit::ListModalState::new(
                    "File changed on disk",
                    vec![
                        kit::ListModalItem::new("Save As", "save"),
                        kit::ListModalItem::new("Reload", "reload"),
                    ],
                )));
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    fn modal_key(&mut self, k: KeyEvent) -> Result<()> {
        use kit::{
            ConfirmOutcome, ContextMenuOutcome, ListModalOutcome, PaletteOutcome, PathInputOutcome,
        };
        use ModalView::*;
        let mut modal = self.ui.modal.take().unwrap();
        let sheet_id = self.session.position.active_sheet_id;
        let step = if matches!(k.code, Up | Left) { -1 } else { 1 };
        let advance = |index: usize, len: usize| {
            (index as isize + step).rem_euclid(len.max(1) as isize) as usize
        };
        let close = match &mut modal {
            Confirm(c) => {
                if matches!(self.input.prompt, Some(Prompt::Dirty))
                    && (k.modifiers - Mods::SHIFT).is_empty()
                    && matches!(k.code, Char('s' | 'S' | 'd' | 'D'))
                {
                    self.input.prompt = None;
                    return if matches!(k.code, Char('d' | 'D')) {
                        self.proceed()
                    } else {
                        self.save(None, OverwritePolicy::Ask)
                    };
                }
                match c.handle_key(k) {
                    ConfirmOutcome::Confirmed => match self.input.prompt.take().unwrap() {
                        Prompt::Apply(edits) => {
                            self.batch(edits)?;
                            if self.ui.drawer.is_some_and(|d| d.kind == DrawerKind::Find) {
                                self.ui.find_state.refresh(&self.session)?;
                            }
                            return Ok(());
                        }
                        Prompt::Unhide(id) => {
                            self.batch(vec![
                                pop::unhide_sheet(&self.session.view_meta(), id).unwrap()
                            ])?;
                            return self.find_jump();
                        }
                        Prompt::Dirty => return self.save(None, OverwritePolicy::Ask),
                        Prompt::Overwrite(path) => {
                            return self.save(Some(path), OverwritePolicy::Confirmed)
                        }
                        Prompt::Deferred(edits, after) => {
                            self.apply(edits, after, true)?;
                            return Ok(());
                        }
                    },
                    ConfirmOutcome::Cancelled => true,
                    ConfirmOutcome::Ignored => false,
                }
            }
            PathInput(s) => match s.handle_key(k) {
                PathInputOutcome::Submitted { path, .. } if s.require_existing_file => {
                    self.input.leave = Some(Leave::Open(Some(path)));
                    return self.proceed();
                }
                PathInputOutcome::Submitted { path, .. } => {
                    return self.save(Some(path), OverwritePolicy::Ask)
                }
                PathInputOutcome::Closed => true,
                _ => false,
            },
            List(s) => match s.handle_key(k) {
                ListModalOutcome::Activated(i) if !self.input.unhide.is_empty() => {
                    let id = mem::take(&mut self.input.unhide)[i];
                    return self.batch(vec![
                        pop::unhide_sheet(&self.session.view_meta(), id).unwrap()
                    ]);
                }
                ListModalOutcome::Activated(0) => {
                    self.path_input(false);
                    return Ok(());
                }
                ListModalOutcome::Activated(_) => return self.guard(Leave::Reload),
                ListModalOutcome::Closed => true,
                _ => false,
            },
            Palette(s) => match s.handle_key(k) {
                PaletteOutcome::Selected(i) => return self.action(WAVE3_ACTIONS[i].id),
                PaletteOutcome::Closed => true,
                _ => false,
            },
            ContextMenu(s) => match s.handle_key(k) {
                ContextMenuOutcome::Selected(i) => return self.action(self.input.menu[i]),
                ContextMenuOutcome::Closed => true,
                _ => false,
            },
            QuickPopover(_, _) if k.code == Esc => {
                self.ui.modal = self.input.pending.take().map(FormatInspector);
                return Ok(());
            }
            _ if k.code == Esc => true,
            _ => {
                match &mut modal {
                    Input(action, text) => {
                        if k.code == Enter {
                            if *action == SheetRename {
                                return self.batch(vec![pop::rename_sheet(sheet_id, text.clone())]);
                            }
                            let (name, formula) = text
                                .split_once('=')
                                .ok_or_else(|| anyhow!("Use name=Sheet!A1"))?;
                            let mut entry = self.input.name.take().unwrap_or(DefinedNameInfo {
                                name: String::new(),
                                formula: String::new(),
                                hidden: false,
                                local_sheet_id: None,
                            });
                            let mut edits = Vec::new();
                            if !entry.name.is_empty() && entry.name != name {
                                edits.push(NamesState::delete(&entry));
                            }
                            entry.name = name.into();
                            entry.formula = formula.into();
                            edits.push(NamesState::set(entry));
                            return self.batch(edits);
                        } else {
                            kit::edit_line(text, k, None);
                        }
                    }
                    QuickPopover(q, id) => match k.code {
                        Up | Down | Left | Right => q.navigate(step),
                        Enter => {
                            let mut f = self
                                .input
                                .pending
                                .take()
                                .unwrap_or_else(|| Box::new(self.inspector()));
                            q.choose(&mut f, sheet_id, self.ui.view.selection.active);
                            if *id == FormatCells {
                                self.ui.modal = Some(FormatInspector(f));
                                return Ok(());
                            }
                            self.input.recent = f.recent.clone();
                            if *id == SheetTabColor {
                                if let Some(pop::QuickItem::Color(c)) = q.items.get(q.selected) {
                                    return self
                                        .batch(vec![pop::set_tab_color(sheet_id, c.clone())]);
                                }
                            }
                            return self.batch(f.build_edits(sheet_id, &self.ui.view.selection));
                        }
                        _ => {}
                    },
                    FormatInspector(f) => match k.code {
                        Tab => f.next_tab(),
                        BackTab => f.prev_tab(),
                        Down => f.next_field(),
                        Up => f.prev_field(),
                        Enter => {
                            self.input.recent = f.recent.clone();
                            return self.batch(f.build_edits(sheet_id, &self.ui.view.selection));
                        }
                        Left | Right | Char(' ') => {
                            let field = f.focused();
                            match field {
                                Field::Decimals => f.step_decimals(step as i32),
                                Field::Size => f.step_size(step as f64),
                                Field::Indent => f.indent(step as i32),
                                Field::Rotation => f.rotate(step as i32 * 45),
                                Field::Left | Field::Right | Field::Top | Field::Bottom => f
                                    .toggle_edge(
                                        field,
                                        bitefoundry_xlsx::BorderEdge {
                                            style: bitefoundry_xlsx::BorderLineStyle::Thin,
                                            color: None,
                                        },
                                    ),
                                _ => {
                                    let kind = match field {
                                        Field::Number => Quick::NumberFormat,
                                        Field::Family => Quick::FontFamily,
                                        Field::FontColor => Quick::FontColor,
                                        Field::Fill => Quick::FillColor,
                                        Field::Preset => Quick::Borders,
                                        Field::Horizontal | Field::Vertical => Quick::Alignment,
                                        _ => {
                                            f.toggle(field);
                                            self.ui.modal = Some(modal);
                                            return Ok(());
                                        }
                                    };
                                    if let FormatInspector(f) = modal {
                                        self.input.pending = Some(f);
                                    }
                                    self.ui.modal =
                                        Some(QuickPopover(self.quick(kind), FormatCells));
                                    return Ok(());
                                }
                            }
                        }
                        _ => {}
                    },
                    SortModal(s) => match k.code {
                        Up | Down => s.selected = advance(s.selected, s.edit.keys.len()),
                        Left => s.move_up(),
                        Right => s.move_down(),
                        Char(' ') => s.toggle_descending(),
                        Char('h') => s.toggle_header(),
                        Char('c') => s.toggle_case_sensitive(),
                        Char('+') => {
                            if let Some(i) = (0..=s.edit.range.end.col - s.edit.range.start.col)
                                .find(|i| !s.edit.keys.iter().any(|k| k.col_offset == *i))
                            {
                                s.add_key(i)
                            }
                        }
                        Delete => s.remove_key(),
                        Enter => return self.batch(vec![s.build_edit()]),
                        _ => {}
                    },
                    AutoFilterPopover(f) => {
                        let idx = &mut self.input.filter_index;
                        match k.code {
                            Up | Down => *idx = advance(*idx, f.visible_indices().count() + 1),
                            Char('a' | 'A') if k.modifiers.contains(Mods::CONTROL) => {
                                f.toggle_select_all()
                            }
                            Char(' ') if *idx == 0 => f.toggle_select_all(),
                            Char(' ') => {
                                let i = f.visible_indices().nth(*idx - 1);
                                if let Some(i) = i {
                                    f.toggle(i)
                                }
                            }
                            Delete => f.clear_column(),
                            Enter => return self.batch(vec![f.build_edit(sheet_id)]),
                            _ => {
                                kit::edit_line(&mut f.search, k, None);
                                *idx = 0;
                            }
                        }
                    }
                    PasteSpecial(mode) => match k.code {
                        Up | Down => *mode = PASTES[advance(*mode as usize, PASTES.len())],
                        Enter => return self.paste_table(None, *mode),
                        _ => {}
                    },
                    ErrorInspector(e) => match k.code {
                        Up | Down => e.selected = advance(e.selected, e.errors.len()),
                        Enter => {
                            if let Some(hit) = e.errors.get(e.selected) {
                                self.goto(hit.sheet_id, hit.coord)
                            }
                            return Ok(());
                        }
                        _ => {}
                    },
                    Help(h) => match k.code {
                        Enter | F(1) | Char('q') => return Ok(()),
                        Down => h.scroll += 1,
                        Up => h.scroll = h.scroll.saturating_sub(1),
                        _ => {}
                    },
                    CfRulesManager(_)
                    | ValidationEditor(_)
                    | ValidationDropdown(_)
                    | CommentEditor(_)
                    | HyperlinkEditor(_)
                    | ChartInspector(_)
                    | ProtectionDialog(_)
                    | PrintPreview(_)
                    | ExportDialog(_)
                    | CsvImportDialog(_) => {}
                    _ => unreachable!(),
                }
                false
            }
        };
        if !close {
            self.ui.modal = Some(modal);
            return Ok(());
        }
        self.input.unhide.clear();
        self.input.leave = None;
        self.input.prompt = None;
        Ok(())
    }

    fn goto(&mut self, id: u32, c: CellCoord) {
        self.switch(id);
        self.ui.view.selection = CellSelection::single(c);
        self.reveal();
    }
    fn find_jump(&mut self) -> Result<()> {
        match self.ui.find_state.jump_target(&self.session) {
            Some(JumpTarget::Visible(id, c)) => self.goto(id, c),
            Some(JumpTarget::Hidden(id, name)) => {
                self.confirm(Prompt::Unhide(id), "Unhide sheet?", name)
            }
            None => {}
        }
        Ok(())
    }
    fn find_step(&mut self, reverse: bool) -> Result<()> {
        let f = &mut self.ui.find_state;
        if reverse {
            f.prev_match();
        } else {
            f.next_match();
        }
        if let Some(d) = &mut self.ui.drawer {
            d.selected = f.active_idx;
            self.drawer_move(0);
        }
        self.find_jump()
    }
    fn search_text(&mut self, s: &str, back: bool) -> Result<()> {
        let f = &mut self.ui.find_state;
        let text = if f.replace_tab {
            &mut f.replacement
        } else {
            &mut f.query
        };
        if back {
            text.pop();
        } else {
            text.push_str(s);
        }
        if !f.replace_tab {
            f.refresh(&self.session)?;
            self.ui.drawer.as_mut().unwrap().selected = 0;
            self.drawer_move(0);
        }
        Ok(())
    }
    fn drawer_key(&mut self, k: KeyEvent) -> Result<bool> {
        let d = self.ui.drawer.unwrap();
        match (d.kind, k.code) {
            (DrawerKind::Find, Tab | BackTab) => self.ui.find_state.replace_tab ^= true,
            (DrawerKind::Find, Enter) if self.ui.find_state.replace_tab => {
                let p = self.ui.find_state.plan_replace_all(&self.session)?;
                let mut msg = format!(
                    "Replace {} cells? {} formulas skipped.",
                    p.edits.len(),
                    p.skipped_formulas
                );
                for (sheet, c, a, b) in self.session.replace_preview(&p).into_iter().take(5) {
                    msg.push_str(&format!("\n{sheet}!{} {a} → {b}", c.to_a1()));
                }
                self.confirm(Prompt::Apply(p.edits), "Replace all", msg);
            }
            (DrawerKind::Find, Backspace) => self.search_text("", true)?,
            (DrawerKind::Find, Char(c)) if kit::printable_text_char(k).is_some() => {
                self.search_text(&c.to_string(), false)?
            }
            (DrawerKind::Names, Insert | F(2) | Char('+' | 'e')) => {
                self.input.name = self
                    .ui
                    .names_state
                    .names
                    .get(d.selected)
                    .filter(|_| matches!(k.code, F(2) | Char('e')))
                    .cloned();
                let text = self
                    .input
                    .name
                    .as_ref()
                    .map(|n| format!("{}={}", n.name, n.formula))
                    .unwrap_or_default();
                self.ui.modal = Some(ModalView::Input(NameManager, text))
            }
            (DrawerKind::Names, Delete) => {
                if let Some(n) = self.ui.names_state.names.get(d.selected) {
                    self.confirm(
                        Prompt::Apply(vec![NamesState::delete(n)]),
                        "Delete name?",
                        n.name.clone(),
                    );
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn close_drawer(&mut self) {
        if self.ui.drawer.is_some_and(|d| d.kind == DrawerKind::Find) {
            if let Some((id, c)) = self.ui.find_state.restore_pre_search() {
                if self.session.active_grid(id).is_some() {
                    self.goto(id, c);
                }
            }
        }
        self.ui.drawer = None;
        if self.ui.focus == FocusArea::Drawer {
            self.ui.focus = FocusArea::Grid;
        }
    }
    fn list_files(&mut self, dir: PathBuf) -> Result<()> {
        self.ui.file_entries = ops::list_workbook_dir(&dir)?;
        self.ui.files_dir = dir;
        self.drawer_move(0);
        Ok(())
    }
    fn drawer_move(&mut self, delta: isize) {
        if let Some(d) = &mut self.ui.drawer {
            let count = match d.kind {
                DrawerKind::Files => self.ui.file_entries.len(),
                DrawerKind::Sheets => self.ui.visible_sheets.len(),
                DrawerKind::Find => self.ui.find_state.matches.len(),
                DrawerKind::Names => self.ui.names_state.names.len(),
                DrawerKind::Review => 0,
            };
            d.selected = d
                .selected
                .saturating_add_signed(delta)
                .min(count.saturating_sub(1));
            let visible = self.geom.area.height.saturating_sub(2).max(1) as usize;
            d.offset = d
                .offset
                .min(d.selected)
                .max((d.selected + 1).saturating_sub(visible));
        }
    }
    fn drawer_item(&mut self, i: usize) -> Result<()> {
        let Some(d) = &mut self.ui.drawer else {
            return Ok(());
        };
        d.selected = i;
        if d.kind == DrawerKind::Find {
            self.ui.find_state.active_idx = i;
            return self.find_jump();
        }
        if d.kind == DrawerKind::Names {
            if let Some(n) = self.ui.names_state.names.get(i) {
                self.jump(&n.name.clone())?;
                self.close_drawer();
            }
            return Ok(());
        }
        if d.kind == DrawerKind::Files {
            if let Some(entry) = self.ui.file_entries.get(i) {
                let path =
                    ops::PathScope::default().resolve_path(&self.ui.files_dir.join(entry))?;
                if path.is_dir() {
                    d.selected = 0;
                    return self.list_files(path.canonicalize()?);
                }
                self.guard(Leave::Open(Some(path)))?;
            }
        } else if let Some(sheet) = self
            .ui
            .visible_sheets
            .get(i)
            .filter(|_| d.kind == DrawerKind::Sheets)
        {
            self.switch(sheet.sheet_id);
            self.close_drawer();
        }
        Ok(())
    }
    fn end_drag(&mut self) {
        self.input.preview = None;
        self.input.ghost = None;
        self.ui.autofill_preview = None;
        self.input.drag = None;
        self.input.drag_due = None;
    }
    fn mouse(&mut self, m: MouseEvent) -> Result<()> {
        use StudioHit::*;
        let (x, y) = (m.column, m.row);
        let hit = match self.hits.hit(x, y) {
            Some(Grid) => self.geom.hit_test(x, y),
            other => other,
        };
        let wheel = match m.kind {
            Mouse::ScrollDown | Mouse::ScrollRight => 3,
            Mouse::ScrollUp | Mouse::ScrollLeft => -3,
            _ => 0,
        };
        if let Some(modal) = &mut self.ui.modal {
            if wheel != 0 {
                return self.modal_key(plain(if wheel > 0 { Down } else { Up }));
            }
            if m.kind != Mouse::Down(MouseButton::Left) {
                return Ok(());
            }
            let code = match hit {
                Some(ModalArea) => return Ok(()),
                Some(FormatTab(i)) => {
                    if let ModalView::FormatInspector(f) = modal {
                        while f.tab != i {
                            f.next_tab()
                        }
                    }
                    return Ok(());
                }
                Some(ModalItem(i)) => {
                    match modal {
                        ModalView::Palette(p) => p.select(i),
                        ModalView::ContextMenu(p) => p.select(i),
                        ModalView::List(p) => p.select(i),
                        ModalView::QuickPopover(q, _) => q.selected = i,
                        ModalView::PasteSpecial(p) => *p = PASTES[i],
                        ModalView::ErrorInspector(p) => p.selected = i,
                        ModalView::AutoFilterPopover(_) => {
                            self.input.filter_index = i;
                            return self.modal_key(plain(Char(' ')));
                        }
                        ModalView::SortModal(s) => {
                            s.selected = i;
                            return self.modal_key(plain(Char(' ')));
                        }
                        ModalView::FormatInspector(f) => {
                            let field = super::format_inspector::FIELDS[f.tab][i];
                            while f.focused() != field {
                                f.next_field()
                            }
                            return self.modal_key(plain(Char(' ')));
                        }
                        _ => return Ok(()),
                    }
                    Enter
                }
                Some(ConfirmYes) => Enter,
                _ => Esc,
            };
            return self.modal_key(plain(code));
        }
        if wheel != 0 {
            if matches!(hit, Some(DrawerItem(_) | ModalArea)) {
                self.drawer_move(wheel as isize);
            } else if m.modifiers.contains(Mods::CONTROL) {
                return self.action(if wheel > 0 { ViewZoomOut } else { ViewZoomIn });
            } else {
                let v = &mut self.ui.view;
                let f = v.freeze.unwrap_or_default();
                let (at, n, max) = if matches!(m.kind, Mouse::ScrollLeft | Mouse::ScrollRight)
                    || m.modifiers.contains(Mods::SHIFT)
                {
                    (&mut v.left_col, f.cols, CellCoord::MAX_COL)
                } else {
                    (&mut v.top_row, f.rows, CellCoord::MAX_ROW)
                };
                *at = (*at)
                    .max(n + 1)
                    .saturating_add_signed(wheel)
                    .clamp((n + 1).min(max), max);
            }
            return Ok(());
        }
        match m.kind {
            Mouse::Drag(MouseButton::Left) => {
                self.drag(x, y, hit);
                return Ok(());
            }
            Mouse::Down(MouseButton::Left | MouseButton::Right) => self.end_drag(),
            Mouse::Up(_) => {
                let drag = self.input.drag;
                let preview = self.input.resize_preview();
                let fill = self.ui.autofill_preview.take();
                self.end_drag();
                if let Some((row, i, px)) = preview {
                    return self.resize(row, i, Some(px));
                }
                match (drag, fill) {
                    (_, Some(p)) => {
                        return self.autofill(p.source, p.target, AutoFillOption::FillSeries, false)
                    }
                    (Some(SheetTab(_)), _) => {
                        if let Some(e) = self.input.tabs.release((x, y).into()) {
                            return self.batch(vec![e]);
                        }
                    }
                    (Some(Cell(_)), _) if !self.is_editing() => {
                        if let Some(src) = self.input.painter.target() {
                            self.ui.format_painter = self.input.painter.state;
                            self.batch(pop::plan_format_paint(
                                &self.session,
                                &src,
                                self.session.position.active_sheet_id,
                                self.ui.view.selection.range,
                            )?)?;
                        }
                    }
                    _ => {}
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
        let layout = StudioLayout::compute(self.area, &self.ui);
        if layout
            .drawer_overlay
            .is_some_and(|r| !r.contains((x, y).into()))
            && !matches!(
                hit,
                Some(Action(ViewToggleFilesDrawer | ViewToggleSheetsDrawer))
            )
        {
            self.close_drawer();
            return Ok(());
        }
        let Some(hit) = hit else { return Ok(()) };
        if self.picking()
            && m.kind == Mouse::Down(MouseButton::Left)
            && matches!(hit, Cell(_) | SheetTab(_))
        {
            if let SheetTab(id) = hit {
                self.switch(id)
            } else {
                self.input.drag = Some(hit);
                self.point(hit, m.modifiers.contains(Mods::SHIFT));
            }
            self.pick(self.ui.view.selection.range);
            return Ok(());
        }
        if self.is_editing()
            && matches!(
                hit,
                Cell(_)
                    | RowHeader(_)
                    | ColumnHeader(_)
                    | SelectAll
                    | SheetPrev
                    | SheetNext
                    | SheetTab(_)
                    | DrawerItem(_)
            )
            && !self.commit(0, 0)?
        {
            return Ok(());
        }
        if m.kind == Mouse::Down(MouseButton::Right) {
            if let Cell(c) = hit {
                if !self.ui.view.selection.contains(c) {
                    self.ui.view.selection = CellSelection::single(c);
                }
            }
            if let SheetTab(id) = hit {
                self.switch(id);
            }
            let grid = [
                Cut,
                Copy,
                Paste,
                PasteSpecial,
                FormatCells,
                EditClearContents,
                Sort,
                ColumnFilter,
                FindReplace,
            ];
            let sheet = matches!(hit, SheetTab(_));
            let selected = WAVE3_ACTIONS.iter().filter(|a| {
                if sheet {
                    a.group == "Sheets"
                } else {
                    grid.contains(&a.id)
                }
            });
            let (menu, items) = selected
                .map(|a| (a.id, kit::ContextMenuItem::new(a.label, Some(a.keys[0]))))
                .unzip();
            self.input.menu = menu;
            self.ui.modal = Some(ModalView::ContextMenu(kit::ContextMenuState::new(
                "Commands",
                (x, y),
                items,
            )));
            return Ok(());
        }
        match hit {
            Action(id) => return self.action(id),
            RibbonTab(t) => {
                self.ui.ribbon_tab = t;
                self.ui.ribbon_collapsed = false;
            }
            RibbonOverflow => return self.action(ViewCommandPalette),
            NameBox => return self.action(EditFocusNameBox),
            FormulaBar => {
                if self.ui.focus == FocusArea::NameBox {
                    self.cancel();
                }
                if !self.is_editing() {
                    self.start_edit();
                }
                self.ui.focus = FocusArea::FormulaBar;
                if let Some(r) = self.hits.find_rect(|h| *h == FormulaBar) {
                    self.return_to_origin();
                    self.editor.click(&self.ui.draft, r, x, y, r.height > 1);
                    self.formula();
                }
            }
            CancelEdit => self.cancel(),
            CommitEdit => {
                self.commit(0, 0)?;
            }
            DrawerItem(i) => return self.drawer_item(i),
            SheetTab(id) => {
                self.switch(id);
                let meta = self.session.view_meta();
                self.input.tabs.begin(
                    meta.sheets.iter().find(|s| s.sheet_id == id).unwrap(),
                    (x, y).into(),
                );
                self.input.drag = Some(hit);
            }
            SheetAdd => return self.action(ActionId::SheetAdd),
            StatusStatsCopy => {
                let id = self.session.position.active_sheet_id;
                let s = compute_selection_stats(
                    self.session.active_grid(id).unwrap(),
                    &self.ui.view,
                    self.session.deferred_recalc(),
                );
                let text = [Some(s.sum), s.avg, Some(s.count as f64), s.min, s.max]
                    .map(|v| v.map(|n| n.to_string()).unwrap_or_default())
                    .join("\t");
                self.input.clip = None;
                self.ui.clipboard_marker = None;
                if self.clipboard.write_html_and_text("", &text).is_err() {
                    self.osc52.write_all(
                        bitefoundry_tui_mouse::encode_osc52_with_tmux(&text, in_tmux()).as_bytes(),
                    )?;
                }
            }
            FilterArrow { owner_idx, col_id } => {
                return self.filter(self.ui.view.auto_filters[owner_idx].owner.clone(), col_id)
            }
            AutoFillHandle => self.input.drag = Some(hit),
            PopoverItem(i) => {
                if let Some(a) = self.ui.autocomplete.as_mut().filter(|a| i < a.items.len()) {
                    a.selected = i;
                    return self.key(plain(Tab));
                }
                if let Some((source, target)) = self.input.fill {
                    return self.autofill(source, target, FILLS[i], true);
                }
            }
            SheetPrev | SheetNext => self.adjacent_sheet(hit == SheetNext),
            SelectAll => self.select_all(),
            Cell(_) | RowHeader(_) | ColumnHeader(_) => {
                self.ui.focus = FocusArea::Grid;
                let s = &mut self.ui.view.selection;
                if m.modifiers.contains(Mods::CONTROL) {
                    s.additional.push(s.range);
                } else if !m.modifiers.contains(Mods::SHIFT) {
                    s.additional.clear();
                }
                self.input.drag = Some(hit);
                self.point(hit, m.modifiers.contains(Mods::SHIFT));
            }
            RowResize(_) | ColumnResize(_) | DrawerResize | ZoomSlider(_) | VerticalThumb
            | VerticalTrack | HorizontalThumb | HorizontalTrack => {
                self.input.drag = Some(hit);
                if let ColumnResize(i) | RowResize(i) = hit {
                    if self.input.clicks.record((x, y).into()).is_double() {
                        self.end_drag();
                        return self.resize(hit == RowResize(i), i, None);
                    }
                }
                self.input.grab = match hit {
                    VerticalThumb => self
                        .geom
                        .vertical
                        .map_or(0, |s| y.saturating_sub(s.thumb_top)),
                    HorizontalThumb => self
                        .geom
                        .horizontal
                        .map_or(0, |s| x.saturating_sub(s.thumb_left)),
                    _ => 0,
                };
                if matches!(hit, ZoomSlider(_) | VerticalTrack | HorizontalTrack) {
                    self.drag(x, y, Some(hit));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn autofill(
        &mut self,
        source: CellRange,
        target: CellRange,
        option: AutoFillOption,
        swap: bool,
    ) -> Result<()> {
        let id = self.session.position.active_sheet_id;
        let plan = autofill::plan_autofill(&mut self.session, id, source, target, option)?;
        self.fill(plan, swap)
    }
    fn point(&mut self, hit: StudioHit, extend: bool) {
        use StudioHit::*;
        let s = &mut self.ui.view.selection;
        s.active = match hit {
            Cell(c) => c,
            RowHeader(row) => CellCoord {
                row,
                col: self.ui.view.left_col,
            },
            ColumnHeader(col) => CellCoord {
                col,
                row: self.ui.view.top_row,
            },
            _ => return,
        };
        if !extend {
            s.anchor = s.active;
        }
        s.range = CellRange::new(s.anchor, s.active);
        if !matches!(hit, Cell(_)) {
            self.select_axis(matches!(hit, RowHeader(_)));
        }
        self.session.position = self.position();
    }
    fn drag(&mut self, x: u16, y: u16, hit: Option<StudioHit>) {
        use StudioHit::*;
        let g = &self.geom;
        let v = &mut self.ui.view;
        let grab = self.input.grab;
        let size = |bands: &[AxisBand], i, at: u16, cell: u16| {
            let start = bands.iter().find(|b| b.0 == i).map_or(0, |b| b.1);
            let density = (f64::from(g.cell.0) / 10.)
                .min(f64::from(g.cell.1) / 20.)
                .max(1.);
            let scale = if g.cell == (1, 1) {
                1.
            } else {
                density * f64::from(self.ui.zoom) / 100.
            };
            ((f64::from(at.saturating_add(1)) * f64::from(cell) - f64::from(start)) / scale).max(1.)
        };
        match self.input.drag {
            Some(ZoomSlider(r)) => {
                self.ui.zoom = zoom_from_slider_offset(x.saturating_sub(r.x), r.width)
            }
            Some(DrawerResize) => {
                let rail = StudioLayout::compute(self.area, &self.ui).rail_cols;
                if let Some(d) = &mut self.ui.drawer {
                    d.width = Some(x.saturating_sub(rail.saturating_sub(1)).max(1));
                }
            }
            Some(RowResize(i)) => {
                self.input.preview = Some(
                    size(&g.rows, i, y.saturating_sub(g.area.y), g.cell.1)
                        * if g.cell == (1, 1) { 20. } else { 1. },
                )
            }
            Some(ColumnResize(i)) => {
                self.input.preview = Some(
                    size(&g.cols, i, x.saturating_sub(g.area.x), g.cell.0)
                        * if g.cell == (1, 1) { 7. } else { 1. },
                )
            }
            Some(SheetTab(_)) => {
                let meta = self.session.view_meta();
                let tab = meta
                    .sheets
                    .iter()
                    .find(|s| Some(SheetTab(s.sheet_id)) == hit);
                self.input.tabs.drag(
                    (x, y).into(),
                    tab.zip(self.hits.find_rect(|h| Some(*h) == hit)),
                );
                self.input.ghost = tab.map(|s| s.sheet_id);
            }
            Some(AutoFillHandle) => {
                let source = v.selection.range;
                self.ui.autofill_preview = if let Some(Cell(c)) = hit {
                    autofill::compute_fill_target(source, c).map(|(target, _)| AutoFillPreview {
                        source,
                        target,
                        end_label: c.to_a1(),
                    })
                } else {
                    None
                };
            }
            Some(VerticalThumb | VerticalTrack) => {
                if let Some(bar) = g.vertical {
                    v.top_row = 1
                        + (bar.row_to_offset(y, grab) as u32)
                            .max(v.freeze.unwrap_or_default().rows);
                }
            }
            Some(HorizontalThumb | HorizontalTrack) => {
                if let Some(bar) = g.horizontal {
                    v.left_col = 1
                        + (bar.col_to_offset(x, grab) as u32)
                            .max(v.freeze.unwrap_or_default().cols);
                }
            }
            Some(Cell(_) | RowHeader(_) | ColumnHeader(_)) => {
                let edge = |p, start, end| i32::from(p >= end - 1) - i32::from(p <= start);
                let row = edge(y, g.area.y, g.area.bottom());
                let col = edge(x, g.area.x, g.area.right());
                self.input.edge = match self.input.drag {
                    Some(ColumnHeader(_)) => (0, col),
                    Some(RowHeader(_)) => (row, 0),
                    _ => (row, col),
                };
                self.input.drag_due =
                    (self.input.edge != (0, 0)).then(|| Instant::now() + Duration::from_millis(60));
                if let Some(h) = hit {
                    let target = match (self.input.drag, h) {
                        (Some(RowHeader(_)), Cell(c)) => RowHeader(c.row),
                        (Some(ColumnHeader(_)), Cell(c)) => ColumnHeader(c.col),
                        _ => h,
                    };
                    self.point(target, true);
                    if self.picking() {
                        self.pick(self.ui.view.selection.range);
                    }
                }
            }
            _ => {}
        }
    }
}
