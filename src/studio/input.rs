use super::{
    actions::{
        self,
        ActionId::{self, *},
        RibbonTabId, WAVE2_ACTIONS,
    },
    geom::*,
    StudioApp, StudioLayout,
};
use crate::{
    cli::ProtocolArg,
    ops::{self, OverwritePolicy, SessionError, SessionPosition, WorkbookSession},
};
use anyhow::{anyhow, Result};
use bitefoundry_pixel_ui::ScrollbarAxisState;
use bitefoundry_tui_chrome::{self as kit, ConfirmSpec, Editor, PasteBurstDetector};
use bitefoundry_xlsx::{CellCoord, CellRange, ClearKind, EditValue, SheetTarget, XlsxEdit};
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
    Overwrite(PathBuf),
    Deferred(Vec<XlsxEdit>, SessionPosition),
}
type Draft = (String, usize, bool);

#[derive(Default)]
pub(super) struct Input {
    burst: PasteBurstDetector,
    pub(super) burst_due: Option<Instant>,
    pub(super) drag_due: Option<Instant>,
    drag: Option<StudioHit>,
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

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, Mods::NONE)
}
fn shortcut(key: KeyEvent) -> Option<ActionId> {
    let shift = key.modifiers.contains(Mods::SHIFT);
    let ctrl = key.modifiers.contains(Mods::CONTROL);
    if key
        .modifiers
        .intersects(Mods::ALT | Mods::SUPER | Mods::META)
    {
        return None;
    }
    Some(match kit::normalize_ime_key(key).code {
        Char(c) if ctrl => match c.to_ascii_lowercase() {
            'n' => FileNew,
            'o' => FileOpen,
            's' => FileSave,
            'q' => FileQuit,
            'g' => EditFocusNameBox,
            'z' => EditUndo,
            'y' => EditRedo,
            'p' if shift => ViewCommandPalette,
            'u' if shift => ViewToggleFormulaBarExpand,
            '`' | '~' => FormulaToggleShow,
            '=' | '+' => ViewZoomIn,
            '-' => ViewZoomOut,
            '0' => ViewZoomReset,
            _ => return None,
        },
        F(1) if ctrl => ViewToggleRibbonCollapse,
        F(2) => EditStartFormula,
        F(6) => ViewToggleTextUi,
        F(8) => ViewToggleHangul,
        F(9) => FormulaRecalc,
        F(10) => FileReload,
        F(12) => FileSaveAs,
        _ => return None,
    })
}

impl StudioApp {
    pub fn sheet_name(&self) -> &str {
        &self
            .ui
            .visible_sheets
            .iter()
            .find(|s| s.sheet_id == self.session.position.active_sheet_id)
            .unwrap()
            .name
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
        if self.input.burst_due.is_some_and(|d| now >= d) {
            changed |= self.flush_burst();
        }
        if self.input.drag_due.is_some_and(|d| now >= d) {
            let (r, c) = self.input.edge;
            self.navigate(r, c, true);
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
    fn key(&mut self, key: KeyEvent) -> Result<()> {
        self.end_drag();
        if self.ui.modal.is_some() {
            return self.modal_key(key);
        }
        if let Some(tip) = self.ui.keytips.take() {
            if let Char(c) = kit::normalize_ime_key(key).code {
                if let Some(id) = actions::resolve_keytip(tip.leader, c) {
                    return self.action(id);
                }
                if tip.leader.is_none() {
                    self.ui.ribbon_tab = match c.to_ascii_uppercase() {
                        'F' => RibbonTabId::File,
                        'H' => RibbonTabId::Home,
                        'M' => RibbonTabId::Formulas,
                        'W' => RibbonTabId::View,
                        _ => return Ok(()),
                    };
                    self.ui.keytips = Some(KeyTipView {
                        leader: Some(c.to_ascii_uppercase()),
                    });
                }
            }
            return Ok(());
        }
        if let Some(id) = shortcut(key) {
            return self.action(id);
        }
        let shift = key.modifiers.contains(Mods::SHIFT) || key.code == BackTab;
        let ctrl = key.modifiers.contains(Mods::CONTROL);
        let step = if shift { -1 } else { 1 };
        match key.code {
            F(1) => self.ui.keytips = Some(KeyTipView::default()),
            Esc if self.is_editing() => self.cancel(),
            Esc => self.close_drawer(),
            Up | Down | Enter if self.ui.focus == FocusArea::Drawer => {
                if key.code == Enter {
                    self.drawer_item(self.ui.drawer.unwrap().selected)?;
                } else {
                    self.drawer_move(if key.code == Down { 1 } else { -1 });
                }
            }
            Enter if key.modifiers.contains(Mods::ALT) && self.ui.focus != FocusArea::NameBox => {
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
        if let Some(modal) = &mut self.ui.modal {
            match modal {
                ModalView::Palette(p) => p.handle_paste(s),
                ModalView::PathInput(p) => p.handle_paste(s),
                _ => {}
            }
            return;
        }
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
        self.editor
            .paste(&mut self.ui.draft, s, self.ui.focus != FocusArea::NameBox);
    }
    fn cancel(&mut self) {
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
    }

    fn commit(&mut self, row: i32, col: i32) -> Result<bool> {
        let draft = &self.ui.draft;
        if self.ui.focus == FocusArea::NameBox {
            let t = SheetTarget::parse(draft.trim(), Some(self.sheet_name()))?;
            let id = self
                .ui
                .visible_sheets
                .iter()
                .find(|s| s.name == t.sheet)
                .ok_or_else(|| anyhow!("No visible sheet named {}", t.sheet))?
                .sheet_id;
            self.cancel();
            self.switch(id);
            self.ui.view.selection = CellSelection {
                range: t.range,
                ..CellSelection::single(t.range.start)
            };
            self.reveal();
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

    fn apply(
        &mut self,
        edits: Vec<XlsxEdit>,
        after: SessionPosition,
        deferred: bool,
    ) -> Result<bool> {
        self.session.position = self.position();
        if deferred {
            self.session
                .apply_edits_deferred(&edits, Default::default(), after)?;
        } else {
            match self
                .session
                .apply_edits(&edits, Default::default(), after.clone())
            {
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
        self.restore_position(self.session.position.active_sheet_id);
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
    fn restore_position(&mut self, previous: u32) {
        let p = self.session.position.clone();
        self.change_view(previous, p.active_sheet_id);
        self.ui.view.selection = p.selection;
        self.ui.view.top_row = p.anchor.row;
        self.ui.view.left_col = p.anchor.col;
        self.reveal();
    }
    fn switch(&mut self, id: u32) {
        self.change_view(self.session.position.active_sheet_id, id);
        self.session.position = self.position();
    }
    fn change_view(&mut self, old: u32, id: u32) {
        if old != id {
            let view = self.input.sheets.remove(&id).unwrap_or_else(|| {
                self.session
                    .view_meta()
                    .sheets
                    .into_iter()
                    .find(|s| s.sheet_id == id)
                    .unwrap()
                    .into()
            });
            self.input
                .sheets
                .insert(old, mem::replace(&mut self.ui.view, view));
        }
        self.session.position.active_sheet_id = id;
        self.ui.array_ranges = self.session.array_ranges(id);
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
        let origin = |first: u32, at: u32, bands: &[AxisBand]| {
            if at < first || bands.is_empty() {
                at.min(first)
            } else if at > bands.last().unwrap().0 {
                at.saturating_sub(bands.len().saturating_sub(2) as u32)
                    .max(1)
            } else {
                first
            }
        };
        v.top_row = origin(v.top_row, active.row, &self.geom.rows);
        v.left_col = origin(v.left_col, active.col, &self.geom.cols);
        self.session.position = self.position();
    }
    fn destination(&self, rows: i32, cols: i32) -> CellCoord {
        let v = &self.ui.view;
        let c = v.selection.active;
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
        CellCoord {
            row: advance(c.row, rows, CellCoord::MAX_ROW, &v.hidden_rows),
            col: advance(c.col, cols, CellCoord::MAX_COL, &v.hidden_cols),
        }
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
        if self.is_editing()
            && matches!(
                id,
                FileNew
                    | FileOpen
                    | FileSave
                    | FileSaveAs
                    | FileReload
                    | FileQuit
                    | EditFocusNameBox
                    | FormulaRecalc
                    | ViewToggleFilesDrawer
                    | ViewToggleSheetsDrawer
            )
            && !self.commit(0, 0)?
        {
            return Ok(());
        }
        match id {
            FileNew => self.guard(Leave::New)?,
            FileOpen => self.guard(Leave::Open(None))?,
            FileReload => self.guard(Leave::Reload)?,
            FileQuit => self.guard(Leave::Quit)?,
            FileSave => self.save(None, OverwritePolicy::Ask)?,
            FileSaveAs => self.path_input(false),
            EditUndo | EditRedo if self.is_editing() => {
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
                    self.restore_position(previous);
                }
                if id == FormulaRecalc {
                    self.toasts.info("Recalculated");
                }
            }
            EditClearContents => {
                if self.is_editing() {
                    return self.key(plain(Delete));
                }
                let edits = self
                    .ui
                    .view
                    .selection
                    .all_ranges()
                    .map(|range| XlsxEdit::Clear {
                        sheet_id: self.session.position.active_sheet_id,
                        range,
                        kind: ClearKind::Contents,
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
            ViewToggleFilesDrawer | ViewToggleSheetsDrawer => {
                let kind = if id == ViewToggleFilesDrawer {
                    DrawerKind::Files
                } else {
                    DrawerKind::Sheets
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
                let entries = WAVE2_ACTIONS
                    .iter()
                    .map(|a| kit::PaletteEntry::new(a.label, a.keys[0]).with_detail(a.group))
                    .collect();
                self.ui.modal = Some(ModalView::Palette(kit::PaletteState::new(
                    "Commands", entries,
                )));
            }
            ViewHelp => self.ui.modal = Some(ModalView::Help(Default::default())),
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
        match &mut modal {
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
                        Prompt::Dirty => return self.save(None, OverwritePolicy::Ask),
                        Prompt::Overwrite(path) => {
                            return self.save(Some(path), OverwritePolicy::Confirmed)
                        }
                        Prompt::Deferred(edits, after) => {
                            self.apply(edits, after, true)?;
                            return Ok(());
                        }
                    },
                    ConfirmOutcome::Cancelled => {}
                    ConfirmOutcome::Ignored => {
                        self.ui.modal = Some(modal);
                        return Ok(());
                    }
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
                PathInputOutcome::Closed => {}
                _ => {
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            },
            List(s) => match s.handle_key(k) {
                ListModalOutcome::Activated(0) => {
                    self.path_input(false);
                    return Ok(());
                }
                ListModalOutcome::Activated(_) => return self.guard(Leave::Reload),
                ListModalOutcome::Closed => {}
                _ => {
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            },
            Palette(s) => match s.handle_key(k) {
                PaletteOutcome::Selected(i) => return self.action(WAVE2_ACTIONS[i].id),
                PaletteOutcome::Closed => {}
                _ => {
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            },
            ContextMenu(s) => match s.handle_key(k) {
                ContextMenuOutcome::Selected(i) => return self.action(WAVE2_ACTIONS[i].id),
                ContextMenuOutcome::Closed => {}
                _ => {
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            },
            FormatInspector(_) | SortModal(_) | AutoFilterPopover(_) | PasteSpecial(_)
            | ErrorInspector(_) => {
                if k.code != Esc {
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            }
            Help(h) => {
                if !matches!(k.code, Esc | Enter | F(1) | Char('q')) {
                    if k.code == Down {
                        h.scroll += 1;
                    } else if k.code == Up {
                        h.scroll = h.scroll.saturating_sub(1);
                    }
                    self.ui.modal = Some(modal);
                    return Ok(());
                }
            }
        }
        self.input.leave = None;
        self.input.prompt = None;
        Ok(())
    }

    fn close_drawer(&mut self) {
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
        self.input.drag = None;
        self.input.drag_due = None;
    }
    fn hit(&self, x: u16, y: u16) -> Option<StudioHit> {
        use StudioHit::*;
        match self.hits.hit(x, y) {
            Some(Grid) => self.geom.hit_test(x, y),
            Some(ColumnHeader(i))
                if self
                    .geom
                    .cols
                    .iter()
                    .any(|&(j, _, end)| j == i && u32::from(x - self.geom.area.x) + 1 == end) =>
            {
                Some(ColumnResize(i))
            }
            Some(RowHeader(i)) if u32::from(x - self.geom.area.x) + 1 == self.geom.header_width => {
                Some(RowResize(i))
            }
            h => h,
        }
    }
    fn mouse(&mut self, m: MouseEvent) -> Result<()> {
        use StudioHit::*;
        let (x, y) = (m.column, m.row);
        let hit = self.hit(x, y);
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
                Some(ModalItem(i)) => {
                    match modal {
                        ModalView::Palette(p) => p.select(i),
                        ModalView::ContextMenu(p) => p.select(i),
                        ModalView::List(p) => p.select(i),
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
            } else if matches!(m.kind, Mouse::ScrollLeft | Mouse::ScrollRight)
                || m.modifiers.contains(Mods::SHIFT)
            {
                self.ui.view.left_col = self
                    .ui
                    .view
                    .left_col
                    .saturating_add_signed(wheel)
                    .clamp(1, CellCoord::MAX_COL);
            } else {
                self.ui.view.top_row = self
                    .ui
                    .view
                    .top_row
                    .saturating_add_signed(wheel)
                    .clamp(1, CellCoord::MAX_ROW);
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
                self.end_drag();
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
            let items = WAVE2_ACTIONS
                .iter()
                .map(|a| kit::ContextMenuItem::new(a.label, Some(a.keys[0])))
                .collect();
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
                    self.editor.click(&self.ui.draft, r, x, y, r.height > 1);
                }
            }
            CancelEdit => self.cancel(),
            CommitEdit => {
                self.commit(0, 0)?;
            }
            DrawerItem(i) => return self.drawer_item(i),
            SheetTab(id) => self.switch(id),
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
                v.row_heights
                    .insert(i, size(&g.rows, i, y.saturating_sub(g.area.y), g.cell.1));
            }
            Some(ColumnResize(i)) => {
                v.col_widths
                    .insert(i, size(&g.cols, i, x.saturating_sub(g.area.x), g.cell.0));
            }
            Some(VerticalThumb | VerticalTrack) => {
                if let Some(bar) = g.vertical {
                    v.top_row = 1 + bar.row_to_offset(y, grab) as u32;
                }
            }
            Some(HorizontalThumb | HorizontalTrack) => {
                if let Some(bar) = g.horizontal {
                    v.left_col = 1 + bar.col_to_offset(x, grab) as u32;
                }
            }
            Some(Cell(_) | RowHeader(_) | ColumnHeader(_)) => {
                let edge = |p, start, end| {
                    if p <= start {
                        -1
                    } else if p >= end - 1 {
                        1
                    } else {
                        0
                    }
                };
                self.input.edge = (
                    if matches!(self.input.drag, Some(ColumnHeader(_))) {
                        0
                    } else {
                        edge(y, g.area.y, g.area.bottom())
                    },
                    if matches!(self.input.drag, Some(RowHeader(_))) {
                        0
                    } else {
                        edge(x, g.area.x, g.area.right())
                    },
                );
                self.input.drag_due =
                    (self.input.edge != (0, 0)).then(|| Instant::now() + Duration::from_millis(60));
                if let Some(h) = hit {
                    let target = match (self.input.drag, h) {
                        (Some(RowHeader(_)), Cell(c)) => RowHeader(c.row),
                        (Some(ColumnHeader(_)), Cell(c)) => ColumnHeader(c.col),
                        _ => h,
                    };
                    self.point(target, true);
                }
            }
            _ => {}
        }
    }
}
