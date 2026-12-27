//! Keeps the studio in step with its file on disk, and serves the selection to local agents.

use super::*;
use bitefoundry_runtime::live_watch::{ExternalChangeTracker, LiveWatcher};
use bitefoundry_serve::studio_bridge::{
    GotoRequest, SelectionSnapshot, SharedSelection, StudioBridge,
};
use bitefoundry_xlsx::SheetGridData;
use kit::{ToastLevel, ToastQueue};
use serde_json::json;
use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
    sync::PoisonError,
};

// The keys come first: a narrow status line cuts the end.
const CONFLICT: &str = "[R] Reload / [K] Keep my edits · File changed on disk";

#[derive(Default)]
pub(in crate::studio) struct Live {
    no_bridge: bool,
    /// The file that the watcher, tracker and bridge belong to.
    path: Option<PathBuf>,
    watcher: Option<LiveWatcher>,
    tracker: Option<ExternalChangeTracker>,
    bridge: Option<StudioBridge>,
    selection: SharedSelection,
    /// What `selection` was last built from.
    published: Option<(u64, bool, u32, CellSelection)>,
    /// The file may have changed since it was last compared.
    pub(in crate::studio) check: bool,
    /// The file holds a version that is neither loaded nor dismissed.
    changed: bool,
    /// That version did not load; [R] or another change tries again.
    failed: bool,
    pub(in crate::studio) gotos: VecDeque<GotoRequest>,
    /// A goto that moved the view and waits for a frame that shows its target, and whether the
    /// view was already scrolled a second time for it.
    landing: Option<(GotoRequest, bool)>,
}

impl Live {
    pub(in crate::studio) fn new(no_bridge: bool) -> Self {
        Self {
            no_bridge,
            ..Default::default()
        }
    }
    /// The status line message: a changed file outranks everything but an error.
    pub(in crate::studio) fn message<'a>(
        &self,
        toasts: &'a ToastQueue,
    ) -> Option<(&'a str, ToastLevel)> {
        let toast = toasts.current().map(|t| (t.message.as_str(), t.level));
        match toast {
            Some((_, ToastLevel::Error)) => toast,
            _ if self.changed => Some((CONFLICT, ToastLevel::Warning)),
            _ => toast,
        }
    }
}

/// The displayed values of the selection, as tab-separated lines without the empty ones.
/// Only the masked grid is read, so hidden formulas stay hidden and nothing is recalculated.
fn preview_text(grid: &SheetGridData, view: &SheetViewState) -> String {
    let mut out = String::new();
    for r in view.selection.all_ranges() {
        let mut last = None;
        let cells = (r.start.row, r.start.col)..=(r.end.row, r.end.col);
        for (&(row, col), cell) in grid.cells.range(cells) {
            if !(r.start.col..=r.end.col).contains(&col)
                || view.hidden_rows.contains(&row)
                || view.hidden_cols.contains(&col)
                || cell.display.is_empty()
            {
                continue;
            }
            let from = match last {
                Some((y, x)) if y == row => x,
                _ => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    r.start.col
                }
            };
            out.extend((from..col).map(|_| '\t'));
            out.push_str(&cell.display.replace(['\t', '\r', '\n'], " "));
            last = Some((row, col));
        }
    }
    out
}

impl StudioApp {
    /// Whether the next key or mouse release belongs to something the user has started. The file
    /// is not reloaded and agents cannot navigate until it is finished or cancelled.
    pub fn has_active_interaction(&self) -> bool {
        let (ui, input) = (&self.ui, &self.input);
        let typing_drawer = ui.focus == FocusArea::Drawer
            && ui
                .drawer
                .is_some_and(|d| matches!(d.kind, DrawerKind::Find | DrawerKind::Files));
        ui.modal.is_some()
            || input.drag.is_some()
            || ui.keytips.is_some()
            || input.clip.as_ref().is_some_and(|c| c.has_pending_cut())
            || ui.format_painter.is_some()
            || ui.autofill_option.is_some()
            || self.chart_has_keys()
            || self.is_editing()
            || !ui.draft.is_empty()
            || input.burst_due.is_some()
            || typing_drawer
    }

    /// Whether keys such as Delete go to the selected chart instead of the cells.
    pub(super) fn chart_has_keys(&self) -> bool {
        self.ui.selected_chart.is_some() && self.ui.focus == FocusArea::Grid && !self.is_editing()
    }

    fn live_idle(&self) -> bool {
        !self.session.is_dirty() && !self.has_active_interaction()
    }

    /// Moves the watcher, bridge and token to the session's file; an unsaved workbook has none.
    pub fn attach_live(&mut self) {
        let fresh = Live::new(self.live.no_bridge);
        let old = mem::replace(&mut self.live, fresh);
        let Some(path) = self.session.path().map(Path::to_path_buf) else {
            return;
        };
        self.live.path = Some(path.clone());
        self.live.tracker = Some(ExternalChangeTracker::new(&path, self.session.disk_bytes()));
        // Covers an edit made between loading the file and watching it.
        self.live.check = true;
        let Some(events) = self.events.clone() else {
            return;
        };
        let tx = events.clone();
        match LiveWatcher::spawn(&path, move || {
            let _ = tx.send((Instant::now(), StudioEvent::ExternalChange));
        }) {
            Ok(watcher) => self.live.watcher = Some(watcher),
            Err(e) => self.toasts.warn(format!("Auto-reload is off: {e}")),
        }
        if self.live.no_bridge {
            return;
        }
        let selection = SharedSelection::new(self.selection_snapshot().into());
        self.live.selection = selection.clone();
        let bridge = match old.bridge {
            Some(bridge) => bridge.rotate(&path, selection),
            None => StudioBridge::start("xlsx", &path, selection, move |request| {
                let _ = events.send((Instant::now(), StudioEvent::Goto(request)));
            }),
        };
        match bridge {
            Ok(bridge) => self.live.bridge = Some(bridge),
            Err(e) => self.toasts.warn(format!("Studio bridge is off: {e}")),
        }
    }

    /// After a save: another file gets its own watcher and token, the same one only a new baseline.
    pub(super) fn saved_live(&mut self) {
        if self.live.path.as_deref() == self.session.path() {
            self.rebase_live();
        } else {
            self.attach_live();
        }
    }

    /// Takes the bytes just loaded or saved as what the file is compared with.
    pub(super) fn rebase_live(&mut self) {
        if let Some(tracker) = &mut self.live.tracker {
            tracker.record_loaded_or_saved_bytes(self.session.disk_bytes());
        }
        (self.live.changed, self.live.failed) = (false, false);
    }

    pub(super) fn focus_live(&mut self) {
        self.live.check = true;
        if let Some(bridge) = &self.live.bridge {
            bridge.mark_active();
        }
    }

    /// Whether a changed file or a goto can be handled now. Buffered keys are settled first.
    pub(in crate::studio) fn live_due(&self) -> bool {
        let live = &self.live;
        self.input.burst_due.is_none()
            && (live.check
                || !live.gotos.is_empty()
                || live.changed && !live.failed && self.live_idle())
    }

    /// Handles what [`Self::live_due`] found, once all earlier input is handled. Returns whether
    /// the screen changed.
    pub(in crate::studio) fn run_live(&mut self) -> bool {
        let mut dirty = if self.live.check {
            self.check_live()
        } else {
            self.reload_idle()
        };
        if let Some(request) = self.live.gotos.pop_front() {
            self.answer_goto(request);
            dirty = true;
        }
        dirty
    }

    /// Compares the file with what was last loaded or saved. An idle studio without unsaved edits
    /// loads a new version at once; otherwise the status line offers it.
    pub fn check_live(&mut self) -> bool {
        self.live.check = false;
        let Some(tracker) = &mut self.live.tracker else {
            return false;
        };
        let before = (self.session.external_status(), self.live.changed);
        let changed = tracker.has_external_change();
        if self.session.check_external_change() == ops::ExternalChangeStatus::Modified
            && !tracker.save_conflicts()
        {
            self.session.restamp();
        }
        (self.live.changed, self.live.failed) = (changed, false);
        self.reload_idle() || before != (self.session.external_status(), changed)
    }

    fn reload_idle(&mut self) -> bool {
        if !self.live.changed || self.live.failed || !self.live_idle() {
            return false;
        }
        if let Err(e) = self.reload_live() {
            self.live.failed = true;
            self.error(e);
        }
        true
    }

    /// Swaps in the file's current version once it has opened, keeping the sheet and position.
    fn reload_live(&mut self) -> Result<()> {
        let path = self.session.path().ok_or(SessionError::NeedsPath)?;
        let mut next = WorkbookSession::open(path)?;
        let tabs = next.visible_sheets();
        let old = mem::take(&mut self.ui.visible_sheets);
        let moved = |id: u32| {
            let name = &old.iter().find(|s| s.sheet_id == id)?.name;
            Some(tabs.iter().find(|s| s.name == *name)?.sheet_id)
        };
        let position = self.position();
        if let Some(active_sheet_id) = moved(position.active_sheet_id) {
            next.position = SessionPosition {
                active_sheet_id,
                ..position
            };
        }
        self.session = next;
        self.rebase_live();

        let fresh = StudioUiState::from_session(&self.session);
        self.ui.visible_sheets = fresh.visible_sheets;
        self.ui.tab_colors = fresh.tab_colors;
        self.ui.view = fresh.view;
        self.ui.array_ranges = fresh.array_ranges;
        self.ui.trace = None;
        self.ui.selected_chart = None;
        self.input.fill = None;
        self.input.hover = None;
        self.input.sheets = mem::take(&mut self.input.sheets)
            .into_iter()
            .filter_map(|(id, view)| Some((moved(id)?, view)))
            .collect();
        self.input.clip = self.input.clip.take().and_then(|mut c| {
            c.sheet_id = moved(c.sheet_id)?;
            Some(c)
        });
        self.ui.clipboard_marker = self.ui.clipboard_marker.and_then(|mut m| {
            m.sheet_id = moved(m.sheet_id)?;
            Some(m)
        });
        self.ui.names_state.refresh(&self.session);
        let find = &mut self.ui.find_state;
        let (index, back) = (find.active_idx, find.pre_search_pos);
        let found = find.refresh(&self.session);
        find.active_idx = index.min(find.matches.len().saturating_sub(1));
        find.pre_search_pos = back.and_then(|(id, c)| Some((moved(id)?, c)));
        if let Err(e) = found {
            self.error(e);
        }
        self.drawer_move(0);
        Ok(())
    }

    /// Runs a lone R or K while the conflict message shows. In a burst they are typed text.
    pub(super) fn conflict_key(&mut self, key: KeyEvent) -> bool {
        let offered = matches!(self.live.message(&self.toasts), Some((CONFLICT, _)));
        if !offered || self.has_active_interaction() {
            return false;
        }
        match kit::normalize_ime_key(key).code {
            Char('r' | 'R') => {
                if let Err(e) = self.reload_live() {
                    self.error(e);
                }
            }
            Char('k' | 'K') => {
                if let Some(tracker) = &mut self.live.tracker {
                    tracker.keep_my_edits();
                }
                self.live.changed = false;
            }
            _ => return false,
        }
        true
    }

    /// `range` of the active sheet as `'Sheet'!A1:B2`.
    pub(super) fn sheet_range(&self, range: CellRange) -> String {
        let sheet = self.sheet_name().replace('\'', "''");
        format!("'{sheet}'!{}", ops::range_a1(range))
    }

    /// What `GET /api/selection` returns.
    pub fn selection_snapshot(&self) -> SelectionSnapshot {
        let view = &self.ui.view;
        let ranges: Vec<_> = (view.selection.all_ranges())
            .map(|r| self.sheet_range(r))
            .collect();
        let grid = self
            .session
            .active_grid(self.session.position.active_sheet_id);
        SelectionSnapshot {
            app: "xlsx".into(),
            file: (self.session.path())
                .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.into()))
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            dirty: self.session.is_dirty(),
            selection: json!({
                "kind": "xlsx_range",
                "sheet": self.sheet_name(),
                "active": self.sheet_range(CellRange::single(view.selection.active)),
                "primary_range": ranges[0],
                "ranges": ranges,
                "text_preview": grid.map(|g| preview_text(g, view)).unwrap_or_default(),
            }),
        }
    }

    /// Updates what the bridge serves, if it changed.
    pub(in crate::studio) fn publish_selection(&mut self) {
        if self.live.bridge.is_none() {
            return;
        }
        let key = Some((
            self.session.generation(),
            self.session.is_dirty(),
            self.session.position.active_sheet_id,
            self.ui.view.selection.clone(),
        ));
        if self.live.published != key {
            let snapshot = self.selection_snapshot();
            let mut shared = (self.live.selection.write()).unwrap_or_else(PoisonError::into_inner);
            *shared = snapshot;
            drop(shared);
            self.live.published = key;
        }
    }

    fn answer_goto(&mut self, request: GotoRequest) {
        if !request.is_active() {
            return;
        }
        let address = request.payload["address"].as_str().map(str::to_owned);
        match address
            .ok_or("invalid_target")
            .and_then(|a| self.find_goto(&a))
        {
            // It may have expired while a new version of the file was loading.
            Ok(_) if !request.is_active() => {}
            Ok((sheet_id, range)) => {
                let focus = self.ui.focus;
                self.jump_to(sheet_id, vec![range]);
                if focus == FocusArea::Drawer {
                    self.ui.focus = focus;
                }
                self.drawer_move(0);
                self.live.landing = Some((request, false));
            }
            Err(reason) => request.reject(reason),
        }
    }

    /// Finds `address` in the current version of the file, or tells why the view cannot go there.
    fn find_goto(&mut self, address: &str) -> std::result::Result<(u32, CellRange), &'static str> {
        if self.session.is_dirty() {
            return Err("dirty");
        }
        if self.has_active_interaction() {
            return Err("active_interaction");
        }
        let tracker = self.live.tracker.as_mut();
        if tracker.is_some_and(|t| t.has_external_change()) {
            self.live.changed = true;
            if !self.reload_idle() || self.live.changed {
                return Err("reload_failed");
            }
        }
        let SheetTarget { sheet, range } =
            SheetTarget::parse(address, Some(self.sheet_name())).map_err(|_| "invalid_target")?;
        let meta = self.session.view_meta();
        let target = (self.ui.visible_sheets.iter())
            .find(|s| s.name == sheet)
            .and_then(|tab| meta.sheets.iter().find(|s| s.sheet_id == tab.sheet_id))
            .ok_or("not_found")?;
        let hidden = |set: &BTreeSet<u32>, first: u32, last: u32| {
            set.range(first..=last).count() as u32 == last - first + 1
        };
        if hidden(&target.hidden_rows, range.start.row, range.end.row)
            || hidden(&target.hidden_cols, range.start.col, range.end.col)
        {
            return Err("hidden_target");
        }
        Ok((target.sheet_id, range))
    }

    /// Answers a goto once the last frame shows its target. `true` asks for one more frame: the
    /// view was scrolled by an older frame's rows and columns and missed.
    pub(in crate::studio) fn confirm_goto(&mut self) -> bool {
        let Some((request, scrolled)) = self.live.landing.take() else {
            return false;
        };
        let view = &mut self.ui.view;
        let range = view.selection.range;
        let first = |hidden: &BTreeSet<u32>, first: u32, last: u32| {
            (first..=last)
                .find(|i| !hidden.contains(i))
                .unwrap_or(first)
        };
        let row = first(&view.hidden_rows, range.start.row, range.end.row);
        let col = first(&view.hidden_cols, range.start.col, range.end.col);
        let shows = |bands: &[AxisBand], at: u32| bands.iter().any(|b| b.0 == at);
        let (row_shown, col_shown) = (shows(&self.geom.rows, row), shows(&self.geom.cols, col));
        if row_shown && col_shown {
            self.publish_selection();
            request.accept(json!({ "address": self.sheet_range(range) }));
            return false;
        }
        if scrolled {
            request.reject("not_visible");
            return false;
        }
        if !row_shown {
            view.top_row = row;
        }
        if !col_shown {
            view.left_col = col;
        }
        self.session.position = self.position();
        self.live.landing = Some((request, true));
        true
    }
}
