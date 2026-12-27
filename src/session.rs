//! In-memory working copy. Only masked sheet snapshots cross the renderer boundary.
use super::*;
use crate::studio::geom::{CellSelection, SheetViewState};
use bitefoundry_xlsx::{
    calc::{CalcSession, CompletionContext},
    charts::{ChartDisplay, SparklineAxes},
    rules::EvaluatedCf,
    sort_filter::{infer_hidden_reasons, HiddenRowReasons},
    AxisEdit, BatchReplay, CalcDiff, ChartInfo, ConditionalFormatRule, DataValidationRule,
    DefinedNameInfo, EditOutcome, EditTrace, FindMatch, FindQuery, HyperlinkInfo, LegacyComment,
    NormalFontSpec, PageSetupInfo, PersonEntry, ProtectionEdit, RawAction, RawSet, RefreshScope,
    ReplacePlan, ResolvedStyle, SheetEdit, SheetGridData, SheetProtection, SheetVisibility,
    SparklineGroupInfo, ThreadedComment, ValidationAlert, ValidationResult, WorkbookProtection,
    WorkbookViewMeta,
};
use same_file::Handle;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

pub const MAX_UNDO_STEPS: usize = 200;
/// Unique across sessions, so a cache keyed by it also notices open, reload and blank.
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
type Result<T> = std::result::Result<T, SessionError>;

#[derive(Debug)]
pub enum SessionError {
    Engine(XlsxError),
    File(OpsError),
    NeedsDeferredConfirm {
        reason: String,
    },
    NeedsOverwriteConfirm(String),
    ValidationFailed {
        index: usize,
        sheet: String,
        coord: String,
        style: ValidationAlert,
        title: Option<String>,
        message: String,
    },
    MergeDataLoss {
        index: usize,
        sheet: String,
        range: String,
        losing_coords: Vec<CellCoord>,
    },
    ExternalConflict,
    NeedsPath,
}
impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(e) => e.fmt(f),
            Self::File(e) => e.fmt(f),
            Self::NeedsDeferredConfirm { reason } => {
                write!(f, "{reason}. Recalculate on next open?")
            }
            Self::NeedsOverwriteConfirm(path) => write!(f, "Replace {path}?"),
            Self::ValidationFailed {
                sheet,
                coord,
                message,
                ..
            } => {
                write!(f, "{sheet}!{coord}: {message}")
            }
            Self::MergeDataLoss {
                sheet,
                range,
                losing_coords,
                ..
            } => write!(
                f,
                "{sheet}!{range}: merge would discard {} cells",
                losing_coords.len()
            ),
            Self::ExternalConflict => changed().fmt(f),
            Self::NeedsPath => f.write_str("Choose a path for this workbook"),
        }
    }
}
impl std::error::Error for SessionError {}
impl From<OpsError> for SessionError {
    fn from(e: OpsError) -> Self {
        Self::File(e)
    }
}
impl From<io::Error> for SessionError {
    fn from(e: io::Error) -> Self {
        Self::File(e.into())
    }
}
impl From<XlsxError> for SessionError {
    fn from(mut e: XlsxError) -> Self {
        if let XlsxError::ValidationFailed {
            index,
            sheet,
            coord,
            style,
            title,
            message,
        } = e
        {
            return Self::ValidationFailed {
                index,
                sheet,
                coord,
                style,
                title,
                message,
            };
        }
        if let XlsxError::MergeDataLoss {
            index,
            sheet,
            range,
            losing_coords,
        } = e
        {
            return Self::MergeDataLoss {
                index,
                sheet,
                range,
                losing_coords,
            };
        }
        // Calculation diagnostics can contain tokens from a protected formula.
        if let XlsxError::UncomputableFormula { detail, .. } = &mut e {
            *detail = "evaluation failed".into();
        }
        Self::Engine(e)
    }
}

fn evaluation_error(e: XlsxError) -> SessionError {
    let reason = match e {
        XlsxError::Date1904RecalcUnsupported => e.to_string(),
        XlsxError::UncomputableFormula { sheet, coord, .. } => {
            format!("Cannot calculate {sheet}!{coord}")
        }
        _ => return e.into(),
    };
    SessionError::NeedsDeferredConfirm { reason }
}

/// Whether `Set` and `Clear` edits can change a formula result.
fn needs_calc(wb: &XlsxWorkbook, edits: &[XlsxEdit]) -> bool {
    let formula = |e: &XlsxEdit| {
        matches!(
            e,
            XlsxEdit::Set {
                value: EditValue::Formula(_),
                ..
            } | XlsxEdit::SetRange {
                parse_formulas: true,
                ..
            }
        )
    };
    !edits.iter().all(format_only)
        && (wb.info().sheets.iter().any(|s| s.formula_count != 0) || edits.iter().any(formula))
}

/// Edits that take the validation rules out of `wb`. That needs `force_unprotect`, which also
/// drops protection, so they protect the sheets again to keep hidden formulas hidden.
fn without_rules(wb: &XlsxWorkbook) -> Result<Vec<XlsxEdit>> {
    let (mut edits, mut protect) = (vec![], vec![]);
    for s in &wb.info().sheets {
        let rules = wb.data_validations(s.sheet_id)?;
        for (id, xpath) in [
            ("dv:", "/x:worksheet/x:dataValidations"),
            ("dvx:", "//x14:dataValidations"),
        ] {
            if rules.iter().any(|r| r.id.starts_with(id)) {
                let remove = RawSet::new(&s.part_path, xpath, RawAction::Remove);
                edits.push(XlsxEdit::RawSet(remove));
            }
        }
        let protection = wb.sheet_protection(&s.name)?;
        if protection.protected {
            protect.push(XlsxEdit::Protection(ProtectionEdit::SetSheet {
                sheet_id: s.sheet_id,
                protection,
            }));
        }
    }
    edits.append(&mut protect);
    Ok(edits)
}

/// `wb` without sheet protection, which hides formulas. Only for planning.
pub(super) fn unprotected(wb: &XlsxWorkbook) -> Result<XlsxWorkbook> {
    let mut edits = vec![];
    for s in &wb.info().sheets {
        if wb.sheet_protection(&s.name)?.protected {
            let sheet_id = s.sheet_id;
            edits.push(XlsxEdit::Protection(ProtectionEdit::ClearSheet {
                sheet_id,
            }));
        }
    }
    let opts = EditOptions {
        strip_signatures: true,
        force_unprotect: true,
    };
    Ok(wb.staged_view(&edits, false, opts)?)
}

/// Edits that enter each cell of `new` whose formula or value is not the one in `old`.
fn differences(old: &XlsxWorkbook, new: &XlsxWorkbook) -> Result<Vec<XlsxEdit>> {
    let mut edits = vec![];
    for s in &new.info().sheets {
        let mut before = old.read_sheet(&s.name)?.cells;
        let mut set = |coord, value| {
            edits.push(XlsxEdit::Set {
                sheet_id: s.sheet_id,
                coord,
                value,
            })
        };
        for (at, c) in new.read_sheet(&s.name)?.cells {
            let old = before.remove(&at);
            if old.is_some_and(|o| (&o.formula, &o.value) == (&c.formula, &c.value)) {
                continue;
            }
            let value = match (c.formula, c.value) {
                (Some(f), _) => EditValue::Formula(f),
                (_, CellValue::Number(n)) => EditValue::Number(n),
                (_, CellValue::Text(s)) => EditValue::Text(s),
                (_, CellValue::Bool(b)) => EditValue::Bool(b),
                (_, CellValue::Error(e)) => EditValue::Error(e),
                (_, CellValue::Empty) => EditValue::Empty,
            };
            set(c.coord, value);
        }
        (before.into_values()).for_each(|c| set(c.coord, EditValue::Empty));
    }
    Ok(edits)
}

/// Whether the engine stages the batch and evaluates it itself, once on the final grid. A batch it
/// refuses here fails the same way when applied, where the error can be traced.
fn sequential(wb: &XlsxWorkbook, edits: &[XlsxEdit], opts: EditOptions) -> bool {
    wb.requires_sequential_stage(edits, opts).unwrap_or(true)
}

/// Applies a whole batch to `wb` as [`WorkbookSession::apply_edits`] would, without history.
pub(super) fn apply_traced(
    wb: &mut XlsxWorkbook,
    edits: &[XlsxEdit],
    opts: EditOptions,
    defer: bool,
    trace: &mut EditTrace,
) -> Result<EditOutcome> {
    if defer {
        let applied = wb.apply_in_memory_deferred_traced(edits, opts, trace);
        return Ok(applied.map_err(evaluation_error)?.0.outcome);
    }
    let diff = if !sequential(wb, edits, opts) && needs_calc(wb, edits) {
        CalcSession::open(wb)
            .and_then(|mut c| c.apply_edits_and_evaluate_traced(wb, edits, opts, trace))
            .map_err(evaluation_error)?
    } else {
        CalcDiff::default()
    };
    let applied = wb.apply_in_memory_traced(edits, &diff, opts, trace);
    Ok(applied.map_err(evaluation_error)?.outcome)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalChangeStatus {
    Clean,
    Missing,
    Inaccessible,
    Modified,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwritePolicy {
    Ask,
    Confirmed,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveOutcome {
    pub path: PathBuf,
    pub created: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetTabInfo {
    pub sheet_id: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPosition {
    pub active_sheet_id: u32,
    pub selection: CellSelection,
    pub anchor: CellCoord,
}

type HiddenRows = Arc<BTreeMap<u32, HiddenRowReasons>>;
type Grids = BTreeMap<u32, SheetGridData>;

struct State {
    hidden: HiddenRows,
    id: u64,
    deferred: bool,
    position: SessionPosition,
}

struct HistoryEntry {
    paste_format: Option<Box<HistoryEntry>>,
    label: &'static str,
    before: State,
    after: State,
    forward: (Vec<XlsxEdit>, CalcDiff),
    replay: BatchReplay,
    opts: EditOptions,
    /// Neither replay direction changes a value the warm evaluator holds.
    preserves_calc: bool,
}

impl HistoryEntry {
    /// Apply the step and report which sheets it can have changed.
    fn apply(&self, wb: &mut XlsxWorkbook, redo: bool) -> Result<RefreshScope> {
        if let Some(style) = &self.paste_format {
            let (first, last) = if redo {
                (self, style.as_ref())
            } else {
                (style.as_ref(), self)
            };
            let a = first.apply_one(wb, redo)?;
            return match last.apply_one(wb, redo) {
                Ok(b) => Ok(union(a, b)),
                Err(e) => {
                    first.apply_one(wb, !redo)?;
                    Err(e)
                }
            };
        }
        self.apply_one(wb, redo)
    }
    fn apply_one(&self, wb: &mut XlsxWorkbook, redo: bool) -> Result<RefreshScope> {
        match &self.replay {
            BatchReplay::PartDelta {
                before,
                after,
                stripped_signatures,
            } => {
                let parts = if redo { after } else { before };
                wb.apply_part_delta(parts, redo && *stripped_signatures)?;
                Ok(wb.refresh_scope_for_parts(parts))
            }
            BatchReplay::CompressedPartDelta {
                before,
                after,
                stripped_signatures,
            } => {
                let parts = if redo { after } else { before };
                wb.apply_compressed_part_delta(parts, redo && *stripped_signatures)?;
                Ok(wb.refresh_scope_for_parts(parts))
            }
            BatchReplay::Edits {
                inverse_edits,
                inverse_calc_diff,
            } => {
                let (edits, diff) = if redo {
                    (&self.forward.0, &self.forward.1)
                } else {
                    (inverse_edits, inverse_calc_diff)
                };
                wb.apply_in_memory(edits, diff, self.opts)?;
                Ok(RefreshScope::Sheets(touched_sheets(edits, diff)))
            }
        }
    }
}

fn union(a: RefreshScope, b: RefreshScope) -> RefreshScope {
    match (a, b) {
        (RefreshScope::Sheets(mut a), RefreshScope::Sheets(b)) => {
            a.extend(b);
            RefreshScope::Sheets(a)
        }
        _ => RefreshScope::Full,
    }
}

pub struct WorkbookSession {
    #[cfg(test)]
    pub(crate) calc_calls: (usize, usize),
    // Clipboard selects the trusted HTML/internal/TSV plan before calling apply_edits.
    pub(crate) paste_plan: Option<Vec<XlsxEdit>>,
    wb: XlsxWorkbook,
    calc: Option<CalcSession>,
    path: Option<PathBuf>,
    disk_stamp: Option<FileStamp>,
    disk_source_bytes: Vec<u8>,
    current_state_id: u64,
    next_state_id: u64,
    saved_state_id: u64,
    deferred_recalc: bool,
    undo_stack: VecDeque<HistoryEntry>,
    redo_stack: Vec<HistoryEntry>,
    cached_sheets: Grids,
    hidden: HiddenRows,
    external_status: ExternalChangeStatus,
    overwrite_target: Option<(PathBuf, Handle, Option<FileStamp>)>,
    generation: u64,
    pub position: SessionPosition,
}

impl WorkbookSession {
    pub fn blank() -> Result<Self> {
        Self::load(XlsxWorkbook::create_blank()?, None, None)
    }
    pub fn open(path: &Path) -> Result<Self> {
        let path = PathScope::default().resolve_path(path)?;
        let stamp = FileStamp::capture(&path);
        Self::load(super::open(&path)?, Some(path), stamp)
    }
    /// Applies `edits`, which lead to `view`, for planning edits that read results. Values are not
    /// validated where they are now. When a formula cannot be calculated yet, it and every result
    /// the edits reach are left empty, and the others stay known.
    pub(super) fn apply_for_results(
        &mut self,
        view: XlsxWorkbook,
        edits: &[XlsxEdit],
        defer: bool,
        opts: EditOptions,
    ) -> Result<()> {
        // The rules go in the same batch, which is only validated as a whole.
        let edits = [edits, &without_rules(&view)?].concat();
        let opts = EditOptions {
            force_unprotect: true,
            ..opts
        };
        let at = self.position.clone();
        let known = !defer && !self.deferred_recalc;
        if !defer && self.apply_edits(&edits, opts, at.clone()).is_ok() {
            return Ok(());
        }
        if self.apply_edits_deferred(&edits, opts, at).is_ok() {
            self.deferred_recalc = !known;
        } else {
            // A sort by a formula needs its result, which only the view has. The view can also have
            // results the sort put out of date, so what it moved is entered after the other edits,
            // which empties those. Entering the formulas without a result again marks those that
            // can spill.
            let mut open = unprotected(&view)?;
            let rest = edits.iter().filter(|e| !matches!(e, XlsxEdit::Sort(_)));
            let rest: Vec<_> = rest.cloned().collect();
            let at = self.position.clone();
            let known = known && self.apply_edits_deferred(&rest, opts, at.clone()).is_ok() && {
                let moved = differences(&unprotected(&self.wb)?, &open)?;
                self.apply_edits_deferred(&moved, opts, at).is_ok()
            };
            if known {
                open = unprotected(&self.wb)?;
            }
            let mut again = vec![];
            for s in &open.info().sheets {
                let cells = open.read_sheet(&s.name)?.cells.into_values();
                let cells = cells.filter(|c| c.value == CellValue::Empty);
                again.extend(cells.filter_map(|c| {
                    Some(XlsxEdit::Set {
                        sheet_id: s.sheet_id,
                        coord: c.coord,
                        value: EditValue::Formula(c.formula?),
                    })
                }));
            }
            again.extend(without_rules(&view)?);
            *self = Self::load(view, None, None)?;
            self.apply_edits_deferred(&again, opts, self.position.clone())?;
            self.deferred_recalc = !known;
        }
        Ok(())
    }

    pub(super) fn load(
        wb: XlsxWorkbook,
        path: Option<PathBuf>,
        disk_stamp: Option<FileStamp>,
    ) -> Result<Self> {
        let meta = wb.view_meta();
        let cached_sheets = visible_grids(&wb, &meta)?;
        let hidden = hidden_rows(&wb)?;
        let sheet = meta
            .sheets
            .into_iter()
            .filter(|s| cached_sheets.contains_key(&s.sheet_id))
            .min_by_key(|s| s.workbook_tab_index.abs_diff(meta.active_tab))
            .ok_or_else(|| OpsError::BadRequest("No visible worksheet".into()))?;
        let active_sheet_id = sheet.sheet_id;
        let view = SheetViewState::from(sheet);
        // The public grid identifies formulas whose cached result is absent.
        let deferred_recalc = wb.full_calc_on_load()
            || cached_sheets.values().any(|grid| {
                grid.cells
                    .values()
                    .any(|c| c.value == CellValue::Empty && c.formula.is_some())
            });
        let position = SessionPosition {
            active_sheet_id,
            selection: view.selection,
            anchor: CellCoord {
                row: view.top_row,
                col: view.left_col,
            },
        };
        Ok(Self {
            #[cfg(test)]
            calc_calls: (0, 0),
            paste_plan: None,
            disk_source_bytes: wb.source_bytes().to_owned(),
            wb,
            calc: None,
            path,
            disk_stamp,
            current_state_id: 0,
            next_state_id: 1,
            saved_state_id: 0,
            deferred_recalc,
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            cached_sheets,
            hidden,
            external_status: ExternalChangeStatus::Clean,
            overwrite_target: None,
            generation: next_generation(),
            position,
        })
    }

    /// Changes whenever the workbook content does: edits, recalculation, undo and redo.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn active_grid(&self, sheet_id: u32) -> Option<&SheetGridData> {
        self.cached_sheets.get(&sheet_id)
    }

    /// Read-only engine access for operations. Renderers should use masked grids.
    pub fn workbook(&self) -> &XlsxWorkbook {
        &self.wb
    }
    pub fn conditional_formats(&self, sheet_id: u32) -> Result<Vec<ConditionalFormatRule>> {
        Ok(self.wb.conditional_formats(sheet_id)?)
    }
    pub fn data_validations(&self, sheet_id: u32) -> Result<Vec<DataValidationRule>> {
        Ok(self.wb.data_validations(sheet_id)?)
    }
    pub fn evaluate_conditional_formats(
        &self,
        sheet_id: u32,
    ) -> Result<BTreeMap<CellCoord, EvaluatedCf>> {
        Ok(self.wb.evaluate_conditional_formats(sheet_id)?)
    }
    pub fn resolve_list_options(
        &self,
        sheet_id: u32,
        rule: &DataValidationRule,
    ) -> Result<Vec<String>> {
        Ok(self.wb.resolve_list_options(sheet_id, rule)?)
    }
    pub fn validate_cell_value(
        &self,
        sheet_id: u32,
        coord: CellCoord,
        val: &CellValue,
        overrides: &[(u32, CellCoord, EditValue)],
    ) -> Result<ValidationResult> {
        Ok(self
            .wb
            .validate_cell_value(sheet_id, coord, val, overrides)?)
    }
    pub fn comments(&self, sheet_id: u32) -> Result<Vec<LegacyComment>> {
        Ok(self.wb.comments(sheet_id)?)
    }
    pub fn threaded_comments(&self, sheet_id: u32) -> Result<Vec<ThreadedComment>> {
        Ok(self.wb.threaded_comments(sheet_id)?)
    }
    pub fn persons(&self) -> Result<Vec<PersonEntry>> {
        Ok(self.wb.persons()?)
    }
    pub fn hyperlinks(&self, sheet_id: u32) -> Result<Vec<HyperlinkInfo>> {
        Ok(self.wb.hyperlinks(sheet_id)?)
    }
    pub fn charts(&self, sheet_id: u32) -> Result<Vec<ChartInfo>> {
        Ok(self.wb.charts(sheet_id)?)
    }
    pub fn chart_display(&self, sheet_id: u32, id: &str) -> Result<ChartDisplay> {
        Ok(self.wb.chart_display(sheet_id, id)?)
    }
    pub fn sparklines(&self, sheet_id: u32) -> Result<Vec<SparklineGroupInfo>> {
        Ok(self.wb.sparklines(sheet_id)?)
    }
    pub fn sparkline_axes(&self, sheet_id: u32, id: &str) -> Result<SparklineAxes> {
        Ok(self.wb.sparkline_axes(sheet_id, id)?)
    }
    pub fn page_setup(&self, sheet_id: u32) -> Result<PageSetupInfo> {
        Ok(self.wb.page_setup(sheet_id)?)
    }
    pub fn sheet_protection(&self, sheet_id: u32) -> Result<SheetProtection> {
        Ok(self.wb.sheet_protection(self.sheet_name(sheet_id)?)?)
    }
    pub fn workbook_protection(&self) -> WorkbookProtection {
        self.wb.workbook_protection()
    }
    pub fn view_meta(&self) -> WorkbookViewMeta {
        self.wb.view_meta()
    }
    pub fn visible_sheets(&self) -> Vec<SheetTabInfo> {
        self.wb
            .info()
            .sheets
            .iter()
            .filter(|s| self.cached_sheets.contains_key(&s.sheet_id))
            .map(|s| SheetTabInfo {
                sheet_id: s.sheet_id,
                name: s.name.clone(),
            })
            .collect()
    }
    pub fn next_sheet_id(&self) -> u32 {
        self.wb.next_sheet_id()
    }
    fn sheet_name(&self, sheet_id: u32) -> Result<&str> {
        self.wb
            .info()
            .sheets
            .iter()
            .find(|s| s.sheet_id == sheet_id)
            .map(|s| s.name.as_str())
            .ok_or_else(|| XlsxError::SheetNotFound(sheet_id.to_string()).into())
    }
    pub fn cell_style(&self, sheet_id: u32, coord: CellCoord) -> Result<ResolvedStyle> {
        Ok(self.wb.cell_style(self.sheet_name(sheet_id)?, coord)?)
    }
    pub fn normal_font_spec(&self) -> NormalFontSpec {
        self.wb.normal_font_spec()
    }
    pub fn defined_names(&self) -> Vec<DefinedNameInfo> {
        self.view_meta().defined_names
    }
    pub fn hidden_row_reasons(&self, sheet_id: u32) -> HiddenRowReasons {
        self.hidden.get(&sheet_id).cloned().unwrap_or_default()
    }
    pub fn find_cells(&self, query: &FindQuery) -> Result<Vec<FindMatch>> {
        Ok(self.wb.find_cells(query)?)
    }
    pub fn plan_replace(&self, query: &FindQuery, replacement: &str) -> Result<ReplacePlan> {
        Ok(self.wb.plan_replace(query, replacement)?)
    }
    pub fn replace_preview(&self, plan: &ReplacePlan) -> Vec<(String, CellCoord, String, String)> {
        plan.preview(&self.wb).unwrap_or_default()
    }
    fn warm_calc(&mut self) -> Result<&mut CalcSession> {
        if self.calc.is_none() {
            self.calc = Some(CalcSession::open(&self.wb)?);
        }
        Ok(self.calc.as_mut().unwrap())
    }
    pub fn formula_completion(
        &mut self,
        sheet_id: u32,
        coord: CellCoord,
        draft: &str,
        cursor_chars: usize,
    ) -> Result<CompletionContext> {
        Ok(self.warm_calc()?.formula_completion(
            sheet_id,
            coord.row,
            coord.col,
            draft,
            cursor_chars,
        )?)
    }
    pub fn cycle_reference(
        &mut self,
        draft: &str,
        start_chars: usize,
        end_chars: usize,
    ) -> Result<(String, usize, usize)> {
        Ok(self
            .warm_calc()?
            .cycle_reference(draft, start_chars, end_chars)?)
    }
    pub fn extend_to(&mut self, sheet_id: u32, from: CellCoord, to: CellCoord) -> Result<String> {
        let name = self.sheet_name(sheet_id)?;
        if self.wb.get_cell(name, from)?.formula_hidden {
            return Err(XlsxError::ProtectedSheet {
                sheet: name.into(),
                coord: Some(from.to_a1()),
            }
            .into());
        }
        Ok(self.warm_calc()?.extend_to(sheet_id, from, to)?)
    }
    pub fn array_ranges(&self, sheet_id: u32) -> Vec<(CellCoord, CellRange, bool)> {
        self.wb.array_ranges(sheet_id)
    }
    pub fn spill_owners(&self) -> BTreeMap<(u32, CellCoord), CellRange> {
        if let Some(calc) = &self.calc {
            return calc.spill_owners().clone();
        }
        let mut owners = BTreeMap::new();
        for s in &self.wb.info().sheets {
            for (anchor, range, dynamic) in self.array_ranges(s.sheet_id) {
                if dynamic {
                    owners.insert((s.sheet_id, anchor), range);
                }
            }
        }
        owners
    }
    pub fn is_dirty(&self) -> bool {
        self.current_state_id != self.saved_state_id
    }
    pub fn is_untitled(&self) -> bool {
        self.path.is_none()
    }
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
    pub fn display_title(&self) -> &str {
        self.path()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("Untitled")
    }
    pub fn external_status(&self) -> ExternalChangeStatus {
        self.external_status
    }
    pub fn is_protected(&self, sheet_id: u32) -> bool {
        self.active_grid(sheet_id)
            .is_some_and(|s| self.wb.sheet_protection(&s.name).is_ok_and(|p| p.protected))
    }
    pub fn is_signed(&self) -> bool {
        self.wb.info().digitally_signed
    }
    pub fn deferred_recalc(&self) -> bool {
        self.deferred_recalc
    }
    pub fn undo_label(&self) -> Option<&str> {
        self.undo_stack.back().map(|e| e.label)
    }
    pub fn redo_label(&self) -> Option<&str> {
        self.redo_stack.last().map(|e| e.label)
    }
    pub fn date1904(&self) -> bool {
        self.wb.info().date1904
    }

    /// The caller supplies the post-commit cursor (Enter, Tab, or a click).
    pub fn apply_edits(
        &mut self,
        edits: &[XlsxEdit],
        opts: EditOptions,
        after: SessionPosition,
    ) -> Result<()> {
        if let Some(plan) = &mut self.paste_plan {
            plan.extend_from_slice(edits);
            return Ok(());
        }
        let mut calc = self.calc.take();
        if sequential(&self.wb, edits, opts) {
            self.commit(edits, Calc::Diff(CalcDiff::default()), opts, after)?;
            if edits.iter().all(preserves_calc) {
                self.calc = calc;
            }
            return Ok(());
        }
        let diff = if !needs_calc(&self.wb, edits) {
            if !edits.iter().all(format_only) {
                // A warm evaluator opened for completion would keep the old values.
                calc = None;
            }
            CalcDiff::default()
        } else {
            #[cfg(test)]
            {
                self.calc_calls.0 += usize::from(calc.is_none());
                self.calc_calls.1 += 1;
            }
            if calc.is_none() {
                calc = Some(CalcSession::open(&self.wb).map_err(evaluation_error)?);
            }
            let calc = calc.as_mut().unwrap();
            calc.apply_edits_and_evaluate_with_options(&self.wb, edits, opts)
                .map_err(evaluation_error)?
        };
        self.commit(edits, Calc::Diff(diff), opts, after)?;
        self.calc = calc;
        Ok(())
    }

    /// Keep the warm cell evaluator for a uniformly styled paste. The engine stages
    /// mixed edits one by one, so apply the rectangle once and replay both as one step.
    pub(crate) fn paste_rectangle(
        &mut self,
        values: &[XlsxEdit],
        format: XlsxEdit,
        after: SessionPosition,
    ) -> Result<()> {
        let mut staged = Self::load(self.wb.duplicate()?, None, None)?;
        staged.hidden = self.hidden.clone();
        staged.position = self.position.clone();
        staged.current_state_id = self.current_state_id;
        staged.next_state_id = self.next_state_id;
        staged.deferred_recalc = self.deferred_recalc;
        staged.calc = self.calc.take();
        staged.apply_edits(values, Default::default(), after.clone())?;
        staged.commit(
            &[format],
            Calc::Diff(CalcDiff::default()),
            Default::default(),
            after,
        )?;
        let mut entry = staged.undo_stack.pop_front().unwrap();
        entry.paste_format = staged.undo_stack.pop_back().map(Box::new);
        entry.preserves_calc &= entry
            .paste_format
            .as_ref()
            .is_some_and(|f| f.preserves_calc);
        self.wb = staged.wb;
        self.cached_sheets = staged.cached_sheets;
        self.calc = staged.calc;
        #[cfg(test)]
        {
            self.calc_calls.0 += staged.calc_calls.0;
            self.calc_calls.1 += staged.calc_calls.1;
        }
        self.next_state_id = staged.next_state_id;
        self.generation = next_generation();
        self.restore(&entry.after);
        if self.undo_stack.len() == MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(entry);
        self.redo_stack.clear();
        Ok(())
    }

    pub fn move_range(
        &mut self,
        src_sheet_id: u32,
        src_range: CellRange,
        dst_sheet_id: u32,
        dst_origin: CellCoord,
        opts: EditOptions,
        after: SessionPosition,
    ) -> Result<()> {
        self.apply_edits(
            &[XlsxEdit::MoveRange {
                src_sheet_id,
                src_range,
                dst_sheet_id,
                dst_origin,
            }],
            opts,
            after,
        )
    }

    pub fn apply_edits_deferred(
        &mut self,
        edits: &[XlsxEdit],
        opts: EditOptions,
        after: SessionPosition,
    ) -> Result<()> {
        self.calc = None;
        self.commit(edits, Calc::Deferred, opts, after)
    }

    pub fn recalculate_all(&mut self, opts: EditOptions) -> Result<bool> {
        let mut calc = match self.calc.take() {
            Some(c) => c,
            None => CalcSession::open(&self.wb)?,
        };
        let diff = calc.recalculate_all(&self.wb)?;
        // Clearing fullCalcOnLoad alone is still a saved, undoable change.
        let changed = !self.wb.is_calc_noop(&diff);
        if changed {
            self.commit(&[], Calc::Recalc(diff), opts, self.position.clone())?;
        } else {
            self.deferred_recalc = diff.deferred;
        }
        self.calc = Some(calc);
        Ok(changed)
    }

    fn rebuild(
        &mut self,
        position: &mut SessionPosition,
        old_index: usize,
        edits: &[XlsxEdit],
        scope: RefreshScope,
    ) -> Result<()> {
        // XML stores only the union. Keep the original causes on unrelated edits.
        let hidden = edits
            .iter()
            .any(|e| {
                matches!(
                    e,
                    XlsxEdit::Rows(_)
                        | XlsxEdit::RawSet(_)
                        | XlsxEdit::Table(_)
                        | XlsxEdit::Filter(_)
                        | XlsxEdit::Sort(_)
                        | XlsxEdit::Sheet(
                            SheetEdit::Add { .. }
                                | SheetEdit::Delete { .. }
                                | SheetEdit::Duplicate { .. }
                        )
                )
            })
            .then(|| hidden_rows(&self.wb))
            .transpose()?;
        if let RefreshScope::Sheets(_) = scope {
            self.reread(&scope)?;
            if let Some(hidden) = hidden {
                self.hidden = hidden;
            }
            return Ok(());
        }
        let meta = self.view_meta();
        let grids = visible_grids(&self.wb, &meta)?;
        if !grids.contains_key(&position.active_sheet_id) {
            let i = meta
                .sheets
                .iter()
                .position(|s| s.sheet_id == position.active_sheet_id)
                .unwrap_or(old_index);
            let (_, nearest) = meta
                .sheets
                .iter()
                .enumerate()
                .filter(|(_, s)| grids.contains_key(&s.sheet_id))
                .min_by_key(|(index, _)| index.abs_diff(i))
                .ok_or_else(|| OpsError::BadRequest("No visible worksheet".into()))?;
            position.active_sheet_id = nearest.sheet_id;
        }
        if let Some(hidden) = hidden {
            self.hidden = hidden;
        }
        self.cached_sheets = grids;
        Ok(())
    }

    /// Re-read the cached sheets `scope` can have changed, all or none.
    fn reread(&mut self, scope: &RefreshScope) -> Result<()> {
        let RefreshScope::Sheets(ids) = scope else {
            self.cached_sheets = visible_grids(&self.wb, &self.view_meta())?;
            return Ok(());
        };
        let fresh = ids
            .iter()
            .filter_map(|id| self.cached_sheets.get(id).map(|g| (*id, &g.name)))
            .map(|(id, name)| Ok((id, self.wb.read_sheet(name)?)))
            .collect::<Result<Vec<_>>>()?;
        self.cached_sheets.extend(fresh);
        Ok(())
    }

    fn commit(
        &mut self,
        edits: &[XlsxEdit],
        calc: Calc,
        opts: EditOptions,
        mut position: SessionPosition,
    ) -> Result<()> {
        if let Calc::Diff(d) = &calc {
            if edits.is_empty() && d.updates.is_empty() && d.cleared_spills.is_empty() {
                return Ok(());
            }
        }
        let old_index = self
            .wb
            .info()
            .sheets
            .iter()
            .position(|s| s.sheet_id == position.active_sheet_id)
            .unwrap_or_default();
        // Refresh and replay use the diff the engine applied, including cleared caches.
        let (batch, diff) = match calc {
            Calc::Diff(d) => self.wb.apply_in_memory(edits, &d, opts).map(|b| (b, d)),
            Calc::Deferred => self.wb.apply_in_memory_deferred(edits, opts),
            Calc::Recalc(d) => self.wb.apply_in_memory_recalc(&d, opts).map(|b| (b, d)),
        }
        .map_err(evaluation_error)?;
        let hidden = self.hidden.clone();
        match &batch.replay {
            BatchReplay::PartDelta { before, after, .. }
            | BatchReplay::CompressedPartDelta { before, after, .. } => {
                let scope = self.wb.refresh_scope_for_parts(after);
                if let Err(err) = self.rebuild(&mut position, old_index, edits, scope) {
                    if let BatchReplay::PartDelta { .. } = &batch.replay {
                        self.wb.apply_part_delta(before, false)?;
                    } else {
                        self.wb.apply_compressed_part_delta(before, false)?;
                    }
                    return Err(err);
                }
            }
            BatchReplay::Edits { .. } => refresh(&self.wb, &mut self.cached_sheets, edits, &diff),
        }
        let before = State {
            hidden,
            id: self.current_state_id,
            deferred: self.deferred_recalc,
            position: std::mem::replace(&mut self.position, position),
        };
        self.current_state_id = self.next_state_id;
        self.next_state_id += 1;
        self.generation = next_generation();
        self.deferred_recalc = diff.deferred
            || batch.outcome.deferred_recalc
            || (self.deferred_recalc && !edits.is_empty() && edits.iter().all(format_only));
        let after = State {
            hidden: self.hidden.clone(),
            id: self.current_state_id,
            deferred: self.deferred_recalc,
            position: self.position.clone(),
        };
        let label = match edits.first() {
            None => "Recalculate",
            Some(XlsxEdit::Clear { .. }) => "Clear",
            _ => "Edit",
        };
        if self.undo_stack.len() == MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(HistoryEntry {
            paste_format: None,
            label,
            before,
            after,
            forward: match batch.replay {
                BatchReplay::Edits { .. } => (edits.to_vec(), diff),
                BatchReplay::PartDelta { .. } | BatchReplay::CompressedPartDelta { .. } => {
                    Default::default()
                }
            },
            replay: batch.replay,
            opts,
            preserves_calc: !edits.is_empty() && edits.iter().all(preserves_calc),
        });
        self.redo_stack.clear();
        Ok(())
    }

    /// Stage the swap separately so even a failed evaluation leaves the live fill intact.
    pub fn replace_last_history(
        &mut self,
        edits: &[XlsxEdit],
        opts: EditOptions,
        after: SessionPosition,
    ) -> Result<bool> {
        let Some(last) = self
            .undo_stack
            .back()
            .filter(|entry| entry.after.id == self.current_state_id)
        else {
            return Ok(false);
        };
        if edits.is_empty() {
            return Ok(false);
        }
        let mut wb = self.wb.duplicate()?;
        last.apply(&mut wb, false)?;
        let mut staged = Self::load(wb, None, None)?;
        staged.restore(&last.before);
        staged.next_state_id = self.next_state_id;
        staged.apply_edits(edits, opts, after)?;
        self.wb = staged.wb;
        self.calc = staged.calc;
        self.cached_sheets = staged.cached_sheets;
        self.next_state_id = staged.next_state_id;
        self.generation = next_generation();
        let entry = staged.undo_stack.pop_back().unwrap();
        self.restore(&entry.after);
        *self.undo_stack.back_mut().unwrap() = entry;
        self.redo_stack.clear();
        Ok(true)
    }
    fn restore(&mut self, state: &State) {
        self.current_state_id = state.id;
        self.deferred_recalc = state.deferred;
        self.position = state.position.clone();
        self.hidden = state.hidden.clone();
    }

    pub fn undo(&mut self) -> Result<bool> {
        self.replay(false)
    }
    pub fn redo(&mut self) -> Result<bool> {
        self.replay(true)
    }
    fn replay(&mut self, redo: bool) -> Result<bool> {
        let entry = if redo {
            self.redo_stack.last()
        } else {
            self.undo_stack.back()
        };
        let Some(entry) = entry else { return Ok(false) };
        let preserves_calc = entry.preserves_calc;
        let scope = entry.apply(&mut self.wb, redo)?;
        if let Err(err) = self.reread(&scope) {
            let entry = if redo {
                self.redo_stack.last()
            } else {
                self.undo_stack.back()
            };
            entry.unwrap().apply(&mut self.wb, !redo)?;
            return Err(err);
        }
        if !preserves_calc {
            self.calc = None;
        }
        self.generation = next_generation();
        if redo {
            let entry = self.redo_stack.pop().unwrap();
            self.restore(&entry.after);
            self.undo_stack.push_back(entry);
        } else {
            let entry = self.undo_stack.pop_back().unwrap();
            self.restore(&entry.before);
            self.redo_stack.push(entry);
        }
        Ok(true)
    }

    pub fn check_external_change(&mut self) -> ExternalChangeStatus {
        use ExternalChangeStatus::*;
        let Some(path) = self.path() else {
            return Clean;
        };
        self.external_status = match fs::metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Missing,
            Err(_) => Inaccessible,
            Ok(m)
                if Some(FileStamp {
                    modified: m.modified().ok(),
                    len: m.len(),
                }) == self.disk_stamp =>
            {
                Clean
            }
            Ok(_) => Modified,
        };
        self.external_status
    }
    /// The bytes last read from or written to the file.
    pub(crate) fn disk_bytes(&self) -> &[u8] {
        &self.disk_source_bytes
    }
    /// Accepts the file's new stamp after its content was found unchanged.
    pub(crate) fn restamp(&mut self) {
        self.disk_stamp = self.path().and_then(FileStamp::capture);
        self.external_status = ExternalChangeStatus::Clean;
    }
    pub fn reload(&mut self) -> Result<()> {
        *self = Self::open(self.path().ok_or(SessionError::NeedsPath)?)?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn compare_original(&self) -> Result<bool> {
        Ok(matches_source(
            self.path().unwrap(),
            &self.disk_source_bytes,
        )?)
    }
    pub fn save(&mut self) -> Result<SaveOutcome> {
        let path = self.path.clone().ok_or(SessionError::NeedsPath)?;
        self.save_as(&path, OverwritePolicy::Ask)
    }

    pub fn save_as(&mut self, path: &Path, policy: OverwritePolicy) -> Result<SaveOutcome> {
        let scope = PathScope::default();
        let dst = scope.write_target(path)?;
        let lock = dst.write_lock();
        let _guard = lock
            .try_lock()
            .map_err(|_| OpsError::Conflict("another write is in progress".into()))?;
        let pending = self.overwrite_target.take();
        let in_place = self
            .path()
            .is_some_and(|src| src == path || canonicalize_existing_ancestor(src) == dst.canonical);
        // Refuse before serializing: a conflict or an overwrite question costs no package copy.
        dst.recheck()?;
        let created = if in_place {
            scope.write_target(self.path().unwrap())?;
            if self.check_external_change() != ExternalChangeStatus::Clean
                || self.disk_stamp.is_none()
            {
                return Err(SessionError::ExternalConflict);
            }
            if !matches_source(&dst.raw_path, &self.disk_source_bytes).map_err(|e| match e {
                OpsError::Conflict(_) => SessionError::ExternalConflict,
                other => other.into(),
            })? {
                self.external_status = ExternalChangeStatus::Modified;
                return Err(SessionError::ExternalConflict);
            }
            false
        } else if dst.raw_path.try_exists()? {
            let target = Handle::from_path(&dst.raw_path)?;
            if self
                .path()
                .and_then(|p| Handle::from_path(p).ok())
                .is_some_and(|src| src == target)
            {
                return Err(OpsError::Forbidden("output aliases the input workbook".into()).into());
            }
            let current = (dst.canonical.clone(), target, FileStamp::capture(path));
            if policy == OverwritePolicy::Ask || pending.as_ref().is_some_and(|p| p != &current) {
                self.overwrite_target = Some(current);
                return Err(SessionError::NeedsOverwriteConfirm(shown(path)));
            }
            false
        } else {
            true
        };
        // Prepare the reopened workbook before writing so the swap after a successful write
        // cannot fail. A clean session keeps the bytes it was read from.
        let saved = if self.is_dirty() {
            Some(self.wb.prepare_saved()?)
        } else {
            None
        };
        let rebased = if saved.is_none() && self.wb.has_overlay() {
            Some(self.wb.reopen_saved(self.disk_source_bytes.clone())?)
        } else {
            None
        };
        let bytes: &[u8] = saved.as_ref().map_or(&self.disk_source_bytes, |(_, b)| b);
        dst.recheck()?;
        if created {
            create_exclusive(&dst, bytes)?;
        } else {
            write_atomic_no_follow(&dst.raw_path, bytes)?;
        }
        if let Some((wb, bytes)) = saved {
            self.wb = wb;
            self.disk_source_bytes = bytes.to_vec();
        } else if let Some(wb) = rebased {
            self.wb = wb;
        }
        self.path = Some(path.to_owned());
        self.disk_stamp = FileStamp::capture(path);
        self.saved_state_id = self.current_state_id;
        self.external_status = ExternalChangeStatus::Clean;
        Ok(SaveOutcome {
            path: path.to_owned(),
            created,
        })
    }
}

fn visible_grids(wb: &XlsxWorkbook, meta: &WorkbookViewMeta) -> Result<Grids> {
    meta.sheets
        .iter()
        .filter(|s| s.visibility == SheetVisibility::Visible)
        .map(|s| Ok((s.sheet_id, wb.read_sheet(&s.name)?)))
        .collect()
}

fn hidden_rows(wb: &XlsxWorkbook) -> Result<HiddenRows> {
    let rows = wb
        .info()
        .sheets
        .iter()
        .map(|s| Ok((s.sheet_id, infer_hidden_reasons(wb, s.sheet_id)?)))
        .collect::<Result<_>>()?;
    Ok(Arc::new(rows))
}

fn format_only(edit: &XlsxEdit) -> bool {
    matches!(
        edit,
        XlsxEdit::Format { .. }
            | XlsxEdit::ConditionalFormat(_)
            | XlsxEdit::Validation(_)
            | XlsxEdit::Comment(_)
            | XlsxEdit::Hyperlink(_)
            | XlsxEdit::Chart(_)
            | XlsxEdit::Sparkline(_)
            | XlsxEdit::PageSetup(_)
            | XlsxEdit::Protection(_)
            | XlsxEdit::Freeze(_)
            | XlsxEdit::Sheet(SheetEdit::SetTabColor { .. } | SheetEdit::SetVisibility { .. })
            | XlsxEdit::Rows(AxisEdit::Resize { .. } | AxisEdit::SetOutline { .. })
            | XlsxEdit::Columns(AxisEdit::Resize { .. } | AxisEdit::SetOutline { .. })
            | XlsxEdit::Clear {
                kind: ClearKind::Formats,
                ..
            }
    )
}

/// Edits that change neither values nor defined names leave a warm evaluator current.
/// Resolved styles by effective style index, kept for one render or export pass.
#[derive(Default)]
pub struct StyleCache(HashMap<Option<u32>, Arc<ResolvedStyle>>);

impl StyleCache {
    /// The style of a stored cell, from its effective style index.
    pub fn at(&mut self, wb: &XlsxWorkbook, index: Option<u32>) -> Arc<ResolvedStyle> {
        let entry = self.0.entry(index);
        entry
            .or_insert_with(|| Arc::new(wb.style_at(index)))
            .clone()
    }

    /// The style a blank cell shows: inherited from its row or column, else the default.
    pub fn blank(
        &mut self,
        book: &WorkbookSession,
        sheet_id: u32,
        coord: CellCoord,
    ) -> Arc<ResolvedStyle> {
        if book.wb.has_axis_styles(sheet_id) {
            return Arc::new(book.cell_style(sheet_id, coord).unwrap_or_default());
        }
        self.at(&book.wb, None)
    }
}

/// How [`WorkbookSession::commit`] calculates its batch.
enum Calc {
    /// Evaluated by the caller; an empty diff evaluates on the final grid.
    Diff(CalcDiff),
    /// Not evaluated: dependent caches are cleared and the workbook recalculates on open.
    Deferred,
    /// An explicit full recalculation, which also clears `fullCalcOnLoad`.
    Recalc(CalcDiff),
}

/// The one color a fill paints: an explicit `patternType="none"` paints nothing,
/// any other pattern its foreground, else its background.
pub fn fill_color(s: &ResolvedStyle) -> Option<&bitefoundry_xlsx::StyleColor> {
    let f = &s.fill;
    if f.pattern.as_deref() == Some("none") {
        return None;
    }
    f.fg_color.as_ref().or(f.bg_color.as_ref())
}

/// Whether a blank cell with this style paints a fill or a border.
pub fn paints(s: &ResolvedStyle) -> bool {
    let b = &s.border;
    fill_color(s).is_some()
        || [&b.top, &b.bottom, &b.left, &b.right]
            .iter()
            .any(|e| e.style != bitefoundry_xlsx::BorderLineStyle::None)
}

fn preserves_calc(edit: &XlsxEdit) -> bool {
    // Page setup can rewrite _xlnm.Print_Area and _xlnm.Print_Titles.
    format_only(edit) && !matches!(edit, XlsxEdit::PageSetup(_))
}

fn touched_sheets(edits: &[XlsxEdit], diff: &CalcDiff) -> BTreeSet<u32> {
    let mut ids: BTreeSet<_> = edits
        .iter()
        .filter_map(|e| match e {
            XlsxEdit::Set { sheet_id, .. }
            | XlsxEdit::SetRange { sheet_id, .. }
            | XlsxEdit::Clear { sheet_id, .. } => Some(*sheet_id),
            _ => None,
        })
        .collect();
    ids.extend(diff.updates.iter().map(|u| u.sheet_id));
    ids.extend(diff.cleared_spills.iter().map(|&(id, _)| id));
    ids
}

fn refresh(wb: &XlsxWorkbook, cache: &mut Grids, edits: &[XlsxEdit], diff: &CalcDiff) {
    for id in touched_sheets(edits, diff) {
        if let Some(grid) = cache.get_mut(&id) {
            // A committed patch must never be reported as a failed edit.
            if let Ok(fresh) = wb.read_sheet(&grid.name) {
                *grid = fresh;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::geom::A1;
    use OverwritePolicy::*;

    const OPT: EditOptions = EditOptions {
        strip_signatures: false,
        force_unprotect: false,
    };
    fn set(col: u32, value: EditValue) -> XlsxEdit {
        XlsxEdit::Set {
            sheet_id: 1,
            coord: CellCoord { row: 1, col },
            value,
        }
    }
    fn number(s: &mut WorkbookSession, col: u32, n: f64) -> Result<()> {
        s.apply_edits(&[set(col, EditValue::Number(n))], OPT, s.position.clone())
    }
    fn value(s: &WorkbookSession, col: u32) -> CellValue {
        s.active_grid(1).unwrap().cells[&(1, col)].value.clone()
    }
    fn fixture(hex: &str) -> WorkbookSession {
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let wb = XlsxWorkbook::from_bytes(bytes, Default::default()).unwrap();
        WorkbookSession::load(wb, None, None).unwrap()
    }

    fn edit(s: &mut WorkbookSession, edit: XlsxEdit) -> Result<()> {
        s.apply_edits(&[edit], OPT, s.position.clone())
    }

    #[test]
    fn sheet_delta_rebuilds_visible_grids_and_recovers_active_tab() -> Result<()> {
        use SheetEdit::*;
        let mut s = WorkbookSession::blank()?;
        for name in ["Second", "Third"] {
            let id = s.next_sheet_id();
            edit(
                &mut s,
                XlsxEdit::Sheet(Add {
                    name: name.into(),
                    after_sheet_id: None,
                    sheet_id: Some(id),
                }),
            )?;
            assert_eq!(s.active_grid(id).unwrap().name, name);
        }
        edit(
            &mut s,
            XlsxEdit::Sheet(Rename {
                sheet_id: 2,
                new_name: "Renamed".into(),
            }),
        )?;
        s.position.active_sheet_id = 3;
        let visibility = |visibility| {
            XlsxEdit::Sheet(SetVisibility {
                sheet_id: 3,
                visibility,
            })
        };
        edit(&mut s, visibility(SheetVisibility::Hidden))?;
        assert!(s.active_grid(3).is_none());
        assert_eq!(s.position.active_sheet_id, 2);
        edit(&mut s, visibility(SheetVisibility::Visible))?;
        assert_eq!(s.visible_sheets().len(), 3);
        s.position.active_sheet_id = 3;
        edit(&mut s, XlsxEdit::Sheet(Delete { sheet_id: 3 }))?;
        assert!(s.active_grid(3).is_none());
        assert_eq!(
            s.active_grid(s.position.active_sheet_id).unwrap().name,
            "Renamed"
        );
        assert!(s.undo()?);
        assert_eq!(
            s.active_grid(s.position.active_sheet_id).unwrap().name,
            "Third"
        );
        assert!(s.redo()?);
        assert_eq!(s.position.active_sheet_id, 2);
        assert_eq!(s.visible_sheets().len(), 2);
        Ok(())
    }

    #[test]
    fn merge_confirmation_preserves_losing_addresses_and_values() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let b1 = CellCoord { row: 1, col: 2 };
        number(&mut s, 2, 42.)?;
        let range = CellRange { start: A1, end: b1 };
        let merge = |allow_data_loss| {
            XlsxEdit::Merge(bitefoundry_xlsx::MergeEdit::Merge {
                sheet_id: 1,
                range,
                allow_data_loss,
            })
        };
        assert!(
            matches!(edit(&mut s,merge(false)), Err(SessionError::MergeDataLoss { index: 1, sheet, range, losing_coords }) if sheet == "Sheet1" && range == "A1:B1" && losing_coords == [b1])
        );
        edit(&mut s, merge(true))?;
        assert_eq!(s.view_meta().sheets[0].merges, [range]);
        assert!(s.undo()?);
        assert_eq!(value(&s, 2), CellValue::Number(42.));
        assert!(s.view_meta().sheets[0].merges.is_empty());
        assert!(s.redo()?);
        assert_eq!(s.view_meta().sheets[0].merges, [range]);
        Ok(())
    }

    #[test]
    fn comment_and_page_deltas_keep_pending_recalc_through_replay() -> Result<()> {
        use bitefoundry_xlsx::{CommentEdit, PageEdit};
        let mut s = WorkbookSession::blank()?;
        s.apply_edits_deferred(
            &[set(1, EditValue::Formula("1+1".into()))],
            OPT,
            s.position.clone(),
        )?;
        let note = LegacyComment {
            coord: A1,
            author: "Reviewer".into(),
            text: "Recheck total".into(),
            visible: false,
        };
        edit(
            &mut s,
            XlsxEdit::Comment(CommentEdit::SetNote {
                sheet_id: 1,
                note: note.clone(),
            }),
        )?;
        assert!(s.deferred_recalc());
        let original = s.page_setup(1)?;
        let mut setup = original.clone();
        setup.grid_lines = !original.grid_lines;
        edit(
            &mut s,
            XlsxEdit::PageSetup(PageEdit::Set {
                sheet_id: 1,
                setup: Box::new(setup.clone()),
            }),
        )?;
        assert!(s.deferred_recalc());
        assert!(s
            .undo_stack
            .iter()
            .rev()
            .take(2)
            .all(|e| matches!(e.replay, BatchReplay::PartDelta { .. })));
        assert_eq!(s.page_setup(1)?.grid_lines, setup.grid_lines);
        assert!(s.undo()? && s.deferred_recalc());
        assert_eq!(s.page_setup(1)?, original);
        assert_eq!(s.comments(1)?, std::slice::from_ref(&note));
        assert!(s.undo()? && s.deferred_recalc());
        assert!(s.comments(1)?.is_empty());
        assert!(s.redo()? && s.deferred_recalc());
        assert!(s.redo()? && s.deferred_recalc());
        assert_eq!(s.comments(1)?, [note]);
        assert_eq!(s.page_setup(1)?.grid_lines, setup.grid_lines);
        Ok(())
    }

    #[test]
    fn validation_failure_preserves_details_and_rolls_back_the_batch() -> Result<()> {
        use bitefoundry_xlsx::{ValidationEdit, ValidationKind, ValidationOp};
        let mut s = WorkbookSession::blank()?;
        let rule = DataValidationRule {
            id: String::new(),
            ranges: vec![CellRange::single(A1)],
            kind: ValidationKind::Whole,
            operator: Some(ValidationOp::GreaterThan),
            formula1: Some("0".into()),
            formula2: None,
            allow_blank: false,
            show_dropdown: true,
            show_input_message: false,
            prompt_title: None,
            prompt: None,
            show_error_message: true,
            error_style: ValidationAlert::Stop,
            error_title: Some("Count".into()),
            error: Some("Enter a positive count".into()),
        };
        edit(
            &mut s,
            XlsxEdit::Validation(ValidationEdit::Upsert { sheet_id: 1, rule }),
        )?;
        let before = s.workbook().serialize_working_copy(OPT)?;
        let state = s.current_state_id;
        let batch = [
            set(2, EditValue::Number(5.)),
            set(1, EditValue::Number(-1.)),
        ];
        let err = s.apply_edits(&batch, OPT, s.position.clone()).unwrap_err();
        assert!(
            matches!(&err, SessionError::ValidationFailed {
            index: 2, sheet, coord, style: ValidationAlert::Stop, title: Some(title), message
        } if sheet == "Sheet1" && coord == "A1" && title == "Count" && message == "Enter a positive count"),
            "{err:?}"
        );
        assert_eq!(s.current_state_id, state);
        assert_eq!(s.undo_stack.len(), 1);
        assert!(s.active_grid(1).unwrap().cells.is_empty());
        assert_eq!(s.workbook().serialize_working_copy(OPT)?, before);
        assert!(s.undo()? && s.data_validations(1)?.is_empty());
        assert!(s.redo()? && s.data_validations(1)?.len() == 1);
        Ok(())
    }

    #[test]
    fn style_delta_restores_style_and_deferred_state() -> Result<()> {
        use bitefoundry_xlsx::{PatchField, StylePatch};
        let mut s = fixture(DATE1904);
        s.apply_edits_deferred(
            &[set(1, EditValue::Formula("1+1".into()))],
            OPT,
            s.position.clone(),
        )?;
        let original = s.cell_style(1, A1)?;
        edit(
            &mut s,
            XlsxEdit::Format {
                sheet_id: 1,
                range: CellRange::single(A1),
                patch: StylePatch {
                    bold: PatchField::Set(true),
                    ..Default::default()
                },
            },
        )?;
        assert!(s.cell_style(1, A1)?.font.bold && s.deferred_recalc());
        assert!(s.undo()?);
        assert_eq!(s.cell_style(1, A1)?, original);
        assert!(s.redo()?);
        assert!(s.cell_style(1, A1)?.font.bold && s.deferred_recalc());
        Ok(())
    }

    #[test]
    fn overlapping_manual_and_filter_reasons_survive_replay() -> Result<()> {
        use bitefoundry_xlsx::{FilterColumnRule, FilterEdit, FilterOwner::Worksheet};
        let mut s = WorkbookSession::blank()?;
        let range = CellRange {
            start: A1,
            end: CellCoord { row: 3, col: 1 },
        };
        edit(
            &mut s,
            XlsxEdit::Rows(AxisEdit::SetHidden {
                sheet_id: 1,
                start: 2,
                end: 2,
                hidden: true,
            }),
        )?;
        edit(
            &mut s,
            XlsxEdit::Filter(FilterEdit::Toggle {
                sheet_id: 1,
                owner: Worksheet,
                range,
            }),
        )?;
        let before = s.hidden_row_reasons(1);
        assert_eq!(before.manual, BTreeSet::from([2]));
        edit(
            &mut s,
            XlsxEdit::Filter(FilterEdit::SetColumn {
                sheet_id: 1,
                owner: Worksheet,
                col_offset: 0,
                rule: FilterColumnRule::Values {
                    values: vec!["keep".into()],
                    include_blank: false,
                },
            }),
        )?;
        let after = s.hidden_row_reasons(1);
        assert_eq!(after.manual, before.manual);
        assert_eq!(after.filter, BTreeSet::from([2, 3]));
        assert!(s.undo()?);
        assert_eq!(s.hidden_row_reasons(1), before);
        assert!(s.redo()?);
        assert_eq!(s.hidden_row_reasons(1), after);
        Ok(())
    }

    #[test]
    fn outline_reasons_and_sheet_deletion_restore_together() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        s.apply_edits(
            &[
                XlsxEdit::Rows(AxisEdit::SetOutline {
                    sheet_id: 1,
                    start: 2,
                    end: 3,
                    level: 1,
                }),
                XlsxEdit::Rows(AxisEdit::SetHidden {
                    sheet_id: 1,
                    start: 2,
                    end: 3,
                    hidden: true,
                }),
                XlsxEdit::Rows(AxisEdit::SetCollapsed {
                    sheet_id: 1,
                    index: 4,
                    collapsed: true,
                }),
                XlsxEdit::Sheet(SheetEdit::Add {
                    name: "Backup".into(),
                    after_sheet_id: None,
                    sheet_id: None,
                }),
            ],
            OPT,
            s.position.clone(),
        )?;
        let grouped = s.hidden_row_reasons(1);
        assert_eq!(grouped.outline, BTreeSet::from([2, 3]));
        assert!(grouped.manual.is_empty());
        edit(&mut s, XlsxEdit::Sheet(SheetEdit::Delete { sheet_id: 1 }))?;
        assert!(s.hidden_row_reasons(1).union().is_empty());
        assert!(s.undo()?);
        assert_eq!(s.hidden_row_reasons(1), grouped);
        assert!(s.redo()?);
        assert!(s.hidden_row_reasons(1).union().is_empty());
        Ok(())
    }

    #[test]
    fn swapping_a_saved_fill_is_atomic_and_mints_a_new_save_point() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fill.xlsx");
        let mut s = WorkbookSession::blank()?;
        let pos = s.position.clone();
        let replacement = [set(1, EditValue::Number(7.))];
        assert!(!s.replace_last_history(&replacement, OPT, pos.clone())?);
        number(&mut s, 1, 3.)?;
        s.save_as(&path, Ask)?;
        let saved = std::fs::read(&path)?;
        assert!(!s.wb.has_overlay() && s.wb.source_bytes() == saved);
        assert!(s
            .replace_last_history(&[set(1, EditValue::Number(f64::NAN))], OPT, pos.clone())
            .is_err());
        assert!(!s.is_dirty() && !s.wb.has_overlay());
        assert_eq!(s.wb.to_zip_bytes()?, saved);
        assert!(s.replace_last_history(&replacement, OPT, pos)?);
        assert!(s.is_dirty() && s.current_state_id > s.saved_state_id);
        s.save()?;
        assert_eq!(
            value(&WorkbookSession::open(&path)?, 1),
            CellValue::Number(7.)
        );
        assert!(s.undo()? && !s.undo()?);
        assert!(s.redo()? && !s.is_dirty());
        Ok(())
    }

    #[test]
    fn warm_helpers_respect_formula_protection_and_date_system() -> Result<()> {
        let mut s = fixture(PROTECTED);
        s.formula_completion(1, A1, "=SU", 3)?;
        assert!(matches!(
            s.extend_to(1, CellCoord { row: 1, col: 3 }, A1),
            Err(SessionError::Engine(XlsxError::ProtectedSheet { .. }))
        ));
        assert!(matches!(
            fixture(DATE1904).cycle_reference("=A1", 1, 3),
            Err(SessionError::Engine(XlsxError::Date1904RecalcUnsupported))
        ));
        Ok(())
    }

    #[test]
    fn locked_cell_rollback_discards_the_evaluated_model() {
        let mut s = fixture(PROTECTED);
        assert!(s.is_protected(1));
        number(&mut s, 2, 5.).unwrap();
        assert!(s.calc.is_some());
        let bytes = s.wb.to_zip_bytes().unwrap();
        let mut moved = s.position.clone();
        moved.anchor = CellCoord { row: 3, col: 2 };
        moved.selection = CellSelection::single(moved.anchor);
        let err = s
            .apply_edits(&[set(1, EditValue::Number(900.))], OPT, moved.clone())
            .unwrap_err();
        assert!(err.to_string().contains("protected"), "{err}");
        assert!(s.calc.is_none());
        assert_eq!(bytes, s.wb.to_zip_bytes().unwrap());
        assert_eq!(s.position.anchor, A1);
        assert_eq!((s.current_state_id, s.undo_stack.len()), (1, 1));
        s.apply_edits(&[set(2, EditValue::Number(8.))], OPT, moved.clone())
            .unwrap();
        assert_eq!(value(&s, 3), CellValue::Number(10.));
        let c = &s.active_grid(1).unwrap().cells[&(1, 3)];
        assert!(c.formula_hidden && c.formula.is_none());
        s.undo().unwrap();
        assert_eq!(value(&s, 3), CellValue::Number(7.));
        assert_eq!(s.position.anchor, A1);
        s.redo().unwrap();
        assert_eq!(s.position, moved);
        assert_eq!(value(&s, 3), CellValue::Number(10.));
    }

    #[test]
    fn u2_history_bound() {
        let mut s = WorkbookSession::blank().unwrap();
        for i in 1..=201 {
            number(&mut s, 1, i as f64).unwrap();
        }
        for _ in 0..200 {
            assert!(s.undo().unwrap());
        }
        assert_eq!(s.current_state_id, 1);
        assert_eq!(value(&s, 1), CellValue::Number(1.));
        assert!(s.is_dirty() && !s.undo().unwrap());
    }

    #[test]
    fn u2_branch_never_reuses_save_point() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edited.xlsx");
        let mut s = WorkbookSession::blank().unwrap();
        assert!(s.is_untitled() && !s.is_dirty());
        assert!(matches!(s.save(), Err(SessionError::NeedsPath)));
        for n in [1., 2.] {
            number(&mut s, 1, n).unwrap();
        }
        assert!(s.save_as(&path, Ask).unwrap().created);
        assert_eq!(
            value(&WorkbookSession::open(&path).unwrap(), 1),
            CellValue::Number(2.)
        );
        let original = fs::read(&path).unwrap();
        number(&mut s, 1, 3.).unwrap();
        assert!(s.undo().unwrap() && !s.is_dirty());
        s.save().unwrap();
        assert_eq!(original, fs::read(&path).unwrap());
        assert!(s.undo().unwrap() && s.is_dirty());
        assert!(s.redo().unwrap() && !s.is_dirty());
        assert!(s.undo().unwrap() && s.is_dirty());
        number(&mut s, 1, 4.).unwrap();
        assert_eq!(s.current_state_id, 4);
        assert!(s.is_dirty() && !s.redo().unwrap());
    }

    #[test]
    fn save_conflicts_overwrite_and_rescue() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.xlsx");
        let dst = dir.path().join("dst.xlsx");
        let alias = dir.path().join("alias.xlsx");
        let mut s = WorkbookSession::blank().unwrap();
        s.save_as(&src, Ask).unwrap();
        number(&mut s, 1, 7.).unwrap();
        fs::hard_link(&src, &alias).unwrap();
        for policy in [Ask, Confirmed] {
            assert!(matches!(
                s.save_as(&alias, policy),
                Err(SessionError::File(OpsError::Forbidden(_)))
            ));
            assert!(s.save_as(dir.path(), policy).is_err());
        }
        let lock = PathScope::default()
            .write_target(&src)
            .unwrap()
            .write_lock();
        let guard = lock.lock().unwrap();
        assert!(s.save().is_err());
        drop(guard);
        let mut bytes = fs::read(&src).unwrap();
        bytes[0] ^= 1;
        fs::write(&src, &bytes).unwrap();
        s.disk_stamp = FileStamp::capture(&src);
        assert_eq!(s.check_external_change(), ExternalChangeStatus::Clean);
        assert!(matches!(
            s.save_as(&src, Confirmed),
            Err(SessionError::ExternalConflict)
        ));
        assert_eq!(s.external_status(), ExternalChangeStatus::Modified);
        assert_eq!(fs::read(&src).unwrap(), bytes);
        assert!(s.reload().is_err() && s.is_dirty());
        fs::write(&src, b"modified").unwrap();
        assert_eq!(s.check_external_change(), ExternalChangeStatus::Modified);
        assert!(matches!(s.save(), Err(SessionError::ExternalConflict)));
        fs::remove_file(&src).unwrap();
        assert_eq!(s.check_external_change(), ExternalChangeStatus::Missing);
        assert!(matches!(s.save(), Err(SessionError::ExternalConflict)));
        assert!(!src.exists());
        let rescued = dir.path().join("rescued.xlsx");
        assert!(s.save_as(&rescued, Ask).unwrap().created);
        assert_eq!(s.external_status(), ExternalChangeStatus::Clean);
        assert_eq!(
            value(&WorkbookSession::open(&rescued).unwrap(), 1),
            CellValue::Number(7.)
        );
        fs::write(&dst, b"keep").unwrap();
        assert!(
            matches!(s.save_as(&dst,Ask),Err(SessionError::NeedsOverwriteConfirm(p)) if p==shown(&dst))
        );
        assert_eq!(fs::read(&dst).unwrap(), b"keep");
        fs::write(&dst, b"other changes").unwrap();
        assert!(matches!(
            s.save_as(&dst, Confirmed),
            Err(SessionError::NeedsOverwriteConfirm(_))
        ));
        assert_eq!(fs::read(&dst).unwrap(), b"other changes");
        assert!(!s.save_as(&dst, Confirmed).unwrap().created);
        assert_eq!(s.path(), Some(dst.as_path()));
        number(&mut s, 1, 9.).unwrap();
        s.reload().unwrap();
        assert_eq!(value(&s, 1), CellValue::Number(7.));
        assert_eq!((s.current_state_id, s.saved_state_id), (0, 0));
        assert!(s.calc.is_none() && !s.undo().unwrap() && !s.redo().unwrap());
    }

    #[test]
    fn rescue_to_existing_copy_and_recheck_identity() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("original.xlsx");
        let dst = dir.path().join("old.xlsx");
        let moved = dir.path().join("moved.xlsx");
        let mut s = WorkbookSession::blank().unwrap();
        s.save_as(&src, Ask).unwrap();
        number(&mut s, 1, 42.).unwrap();
        fs::remove_file(&src).unwrap();
        fs::write(&dst, b"old").unwrap();
        assert!(matches!(
            s.save_as(&dst, Ask),
            Err(SessionError::NeedsOverwriteConfirm(_))
        ));
        fs::rename(&dst, &moved).unwrap();
        fs::write(&dst, b"new").unwrap();
        assert!(matches!(
            s.save_as(&dst, Confirmed),
            Err(SessionError::NeedsOverwriteConfirm(_))
        ));
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        s.save_as(&dst, Confirmed).unwrap();
        assert!(!src.exists() && !s.is_dirty());
        s.reload().unwrap();
        assert_eq!(value(&s, 1), CellValue::Number(42.));
    }

    #[test]
    fn caches_track_cross_sheet_edits_and_replay() {
        let mut s = WorkbookSession::open(Path::new("tests/fixtures/budget_kr.xlsx")).unwrap();
        let sheets = s.visible_sheets();
        let (a, b) = (sheets[0].sheet_id, sheets[1].sheet_id);
        let check = |s: &WorkbookSession, n: f64| {
            assert_eq!(
                s.active_grid(a).unwrap().cells[&(11, 2)].value,
                CellValue::Number(n)
            );
            let CellValue::Number(v) = s.active_grid(b).unwrap().cells[&(2, 2)].value else {
                panic!()
            };
            assert!((v - n * 1.1).abs() < 1e-6);
        };
        let edit = XlsxEdit::Set {
            sheet_id: a,
            coord: CellCoord { row: 2, col: 2 },
            value: EditValue::Number(1500.),
        };
        s.apply_edits(&[edit], OPT, s.position.clone()).unwrap();
        check(&s, 4500.);
        s.undo().unwrap();
        check(&s, 4000.);
        s.redo().unwrap();
        check(&s, 4500.);
    }

    #[test]
    fn f9_noop_stale_cache_and_replay() {
        let mut s = WorkbookSession::blank().unwrap();
        assert!(!s.recalculate_all(OPT).unwrap());
        assert!(!s.is_dirty() && s.undo_label().is_none());
        s.apply_edits(
            &[set(1, EditValue::Formula("100+1".into()))],
            OPT,
            s.position.clone(),
        )
        .unwrap();
        assert_eq!(value(&s, 1), CellValue::Number(101.));
        let edits = [set(1, EditValue::Formula("1+2".into()))];
        s.apply_edits_deferred(&edits, OPT, s.position.clone())
            .unwrap();
        assert!(s.deferred_recalc());
        assert_eq!(value(&s, 1), CellValue::Empty);
        assert!(s.recalculate_all(OPT).unwrap());
        assert_eq!(value(&s, 1), CellValue::Number(3.));
        assert!(!s.deferred_recalc());
        assert!(!s.recalculate_all(OPT).unwrap());
        assert_eq!(s.undo_stack.len(), 3);
        assert!(s.undo().unwrap() && s.deferred_recalc());
        assert!(s.redo().unwrap() && !s.deferred_recalc());
        assert_eq!(value(&s, 1), CellValue::Number(3.));
    }

    fn formula_book() -> WorkbookSession {
        let mut s = WorkbookSession::blank().unwrap();
        s.apply_edits(
            &[
                set(1, EditValue::Number(2.)),
                set(2, EditValue::Formula("A1*4".into())),
            ],
            OPT,
            s.position.clone(),
        )
        .unwrap();
        s
    }

    #[test]
    fn deferred_edit_clears_the_dependent_cache_until_f9() {
        let mut s = formula_book();
        s.apply_edits_deferred(&[set(1, EditValue::Number(3.))], OPT, s.position.clone())
            .unwrap();
        assert!(s.deferred_recalc() && s.wb.full_calc_on_load());
        assert_eq!(value(&s, 2), CellValue::Empty);
        assert!(s.recalculate_all(OPT).unwrap());
        assert_eq!(value(&s, 2), CellValue::Number(12.));
        assert!(!s.recalculate_all(OPT).unwrap());
        assert!(s.undo().unwrap() && s.deferred_recalc());
        assert_eq!(value(&s, 2), CellValue::Empty);
        assert!(s.redo().unwrap() && !s.deferred_recalc());
        assert_eq!(value(&s, 2), CellValue::Number(12.));
    }

    #[test]
    fn f9_updates_stale_numeric_cache_without_resubmitting_the_formula() {
        let s = formula_book();
        // A trusted empty diff leaves B1's cached 8 behind A1 = 3.
        let (bytes, _) = (s.wb)
            .apply_edits_with_diff(&[set(1, EditValue::Number(3.))], &CalcDiff::default(), OPT)
            .unwrap();
        let mut s = WorkbookSession::load(
            XlsxWorkbook::from_bytes(bytes, Default::default()).unwrap(),
            None,
            None,
        )
        .unwrap();
        assert!(!s.deferred_recalc());
        assert_eq!(value(&s, 2), CellValue::Number(8.));
        assert!(s.recalculate_all(OPT).unwrap());
        assert_eq!(value(&s, 2), CellValue::Number(12.));
        assert!(!s.recalculate_all(OPT).unwrap());
        assert!(s.undo().unwrap() && !s.deferred_recalc());
        assert_eq!(value(&s, 2), CellValue::Number(8.));
        assert!(s.redo().unwrap());
        assert_eq!(value(&s, 2), CellValue::Number(12.));
    }

    #[test]
    fn edit_save_reopen_f9_undo_redo_keeps_file_and_session_in_step() {
        let saved = |s: &WorkbookSession| {
            let bytes = s.wb.serialize_working_copy(OPT).unwrap();
            let wb = XlsxWorkbook::from_bytes(bytes, Default::default()).unwrap();
            let b1 = wb.read_sheet("Sheet1").unwrap().cells[&(1, 2)]
                .value
                .clone();
            (wb.full_calc_on_load(), b1)
        };
        let mut s = formula_book();
        s.apply_edits_deferred(&[set(1, EditValue::Number(3.))], OPT, s.position.clone())
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deferred.xlsx");
        s.save_as(&path, Ask).unwrap();
        let mut s = WorkbookSession::open(&path).unwrap();
        assert!(s.deferred_recalc() && !s.is_dirty());
        assert_eq!(saved(&s), (true, CellValue::Empty));
        assert!(s.recalculate_all(OPT).unwrap());
        assert_eq!(s.undo_label(), Some("Recalculate"));
        assert!(!s.deferred_recalc() && s.is_dirty());
        assert_eq!(saved(&s), (false, CellValue::Number(12.)));
        assert!(s.undo().unwrap() && s.deferred_recalc() && !s.is_dirty());
        assert_eq!(value(&s, 2), CellValue::Empty);
        assert_eq!(saved(&s), (true, CellValue::Empty));
        assert!(s.redo().unwrap() && !s.deferred_recalc());
        assert_eq!(value(&s, 2), CellValue::Number(12.));
        assert_eq!(saved(&s), (false, CellValue::Number(12.)));
        s.save().unwrap();
        let s = WorkbookSession::open(&path).unwrap();
        assert!(!s.deferred_recalc() && !s.wb.full_calc_on_load());
    }

    #[test]
    fn f9_with_fresh_caches_still_clears_full_calc_on_load() {
        let mut s = WorkbookSession::blank().unwrap();
        s.apply_edits_deferred(&[set(1, EditValue::Number(5.))], OPT, s.position.clone())
            .unwrap();
        assert!(s.wb.full_calc_on_load());
        let undo = s.undo_stack.len();
        assert!(s.recalculate_all(OPT).unwrap());
        assert!(!s.wb.full_calc_on_load() && !s.deferred_recalc());
        assert_eq!(s.undo_stack.len(), undo + 1);
        assert!(!s.recalculate_all(OPT).unwrap());
        assert!(s.undo().unwrap() && s.wb.full_calc_on_load());
        assert!(s.redo().unwrap() && !s.wb.full_calc_on_load());
    }

    #[test]
    fn deferred_1904_survives_undo_redo_and_save() {
        let mut s = fixture(DATE1904);
        assert!(s.date1904());
        assert!(matches!(
            s.recalculate_all(OPT),
            Err(SessionError::Engine(XlsxError::Date1904RecalcUnsupported))
        ));
        number(&mut s, 1, 12.).unwrap();
        let edits = [set(2, EditValue::Formula("A1+3".into()))];
        assert!(matches!(
            s.apply_edits(&edits, OPT, s.position.clone()),
            Err(SessionError::NeedsDeferredConfirm { .. })
        ));
        assert!(!s.deferred_recalc() && s.calc.is_none());
        s.apply_edits_deferred(&edits, OPT, s.position.clone())
            .unwrap();
        assert!(matches!(
            number(&mut s, 1, 20.),
            Err(SessionError::NeedsDeferredConfirm { .. })
        ));
        assert!(s.undo().unwrap() && !s.deferred_recalc());
        assert!(s.redo().unwrap() && s.deferred_recalc());
        let dir = tempfile::tempdir().unwrap();
        s.save_as(&dir.path().join("deferred.xlsx"), Ask).unwrap();
        s.reload().unwrap();
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(1, 2)].formula.as_deref(),
            Some("A1+3")
        );
        assert_eq!(value(&s, 2), CellValue::Empty);
        assert!(s.date1904() && s.deferred_recalc());
        let clear = XlsxEdit::Clear {
            sheet_id: 1,
            range: CellRange::single(A1),
            kind: ClearKind::Formats,
        };
        s.apply_edits(&[clear], OPT, s.position.clone()).unwrap();
        assert!(s.deferred_recalc() && s.calc.is_none());
    }

    #[test]
    fn uncomputable_requires_consent_but_divide_by_zero_is_a_value() {
        let mut s = WorkbookSession::blank().unwrap();
        let edit = set(1, EditValue::Formula("UNKNOWN_CUSTOM_FUNC(B2)".into()));
        assert!(matches!(
            s.apply_edits(&[edit], OPT, s.position.clone()),
            Err(SessionError::NeedsDeferredConfirm { .. })
        ));
        assert!(!s.is_dirty() && s.calc.is_none());
        s.apply_edits(
            &[set(1, EditValue::Formula("1/0".into()))],
            OPT,
            s.position.clone(),
        )
        .unwrap();
        assert_eq!(value(&s, 1), CellValue::Error("#DIV/0!".into()));
    }

    // Opaque workbooks generated with XlsxWriter 3.3.6. PROTECTED has locked A1=2,
    // unlocked B1=3 and hidden unlocked C1=A1+B1. DATE1904 has no formulas.
    const PROTECTED: &str = "\
        504b030414000000080000002100389d86d83e01000007040000130000005b436f6e74656e745f54797065735d\
        2e786d6cad934f4f023110c5ef7e8a4daf665bf0608c61e1e09fa372c00f50db59b6a1ed349d01976f6f761748\
        34081abc740e7df37eef35e964d6065f6c2093c35889b11c8902a241ebe2b2126f8be7f24e14c43a5aed314225\
        b6406236bd9a2cb609a868838f54898639dd2b45a681a0496282d8065f630e9a49625eaaa4cd4a2f41dd8c46b7\
        ca6064885c72e721a69347a8f5da73f1d432c42148064fa27818841dab123a25ef8c6687516da2fd4629770499\
        c1f71a6a5ca2eb3678a18e12ba9b9f01bbbdd70de4ec2c14739df94507a884b268e61913299d923ced722426d6\
        b53360d1ac034496d005b260cb943141660787cc27d90633fc1dbe7fa36efb97c4d62be2ad07bab82aa50cda52\
        03c0c1cbc1f40c991b08309ce38bf9bdcd19e007e6d53be2eabfcb765306ede22ff8bd98543f2e6ffd35c8c17f\
        9f43f5ff78fa09504b030414000000080000002100f29f49dae90000004b0200000b0000005f72656c732f2e72\
        656c73add2c14a03311006e0bb4f11e6decdb6828874b717117a13591f604c6677c3269990899abebd2088566a\
        e9c1fbcf3fdf0cb3ddd5e0d51b65711c3b58372d288a86ad8b5307cfc3c3ea1694148c163d47eae04002bbfe6a\
        fb441e8be328b34ba26af0513a984b49775a8b9929a0349c28d6e047ce018b349c279dd02c3891deb4ed8dce3f\
        3ba03fea547bdb41dedb35a8e190e8926e1e4767e89ecd6ba0584e8cf8950035609ea87450bd7ee7bcbc302f4d\
        0d1ef469cbe6724bfa734f1da8a0c582da70a655ca9c281747f2cdb16c1e3327f94c9c035dffe771a8168a96ec\
        7912a6f425d2473fd07f00504b030414000000080000002100e5441ba3d70000002c0200001a000000786c2f5f\
        72656c732f776f726b626f6f6b2e786d6c2e72656c73ad91416ac3301045f73d85987d2d3b85524ae46c4221db\
        e21e40c863cb44d208cd24b56f5f4868d340285d6435fcbf78ffc1ac37730cea8885274a069aaa0685c9513fa5\
        d1c047f7f6f8028ac5a6de064a686041864dfbb07ec76065a2c47ecaace618121bf022f9556b761ea3e58a32a6\
        3986814ab4c215955167ebf67644bdaaeb675d7e33a0bd62aa5d6fa0ecfa0654b764fc0f9b866172b825778898\
        e4c684fea4b2678f28a03a5b4614033f15ebd369aa3906d0b76556f794118f112f22a7782eff7478baa703cb12\
        902f12e7fc3dafaf9edc7e01504b030414000000080000002100e98885e5750100008102000018000000786c2f\
        776f726b7368656574732f7368656574312e786d6c8d52c16edb300cbdef2b045e8b4576826c4320ab485b14db\
        a140b175bb2b326dabb5444362e3f4ef07c94bb06297ddded3231f1f09a9eb931fc5116372141aa85715080c96\
        5a17fa067e3edd7ffc0222b109ad192960036f98e05a7f5033c5973420b238f931a40606e6692765b2037a9356\
        346138f9b1a3e80da715c55ea629a2694b931fe5baaa3e496f5c80c56117ffc783bace59bc23fbea31f0621271\
        34ec28a4c14d09b46a9dc790f71111bb06f6f5eeb606a95599fccbe19cfec282cde1078e6819db066a1079b103\
        d14b16bfb50d54b955fed37b5f423d46d162675e47fe4ef35774fdc00dd4dbcbb43bc346ab48b388c53c4d26df\
        aade6d402b9b1ff7356875d46b258f5a49fbe7f526d7e68eac6dde6bb78bb606ad3abdafaf6e6a25bb5cb7bdd4\
        c948f339f412a1c0c7488c369f4a145e22d1e1192d976122590c263a2a4c6a35991e1f4cec5d4862c48e1ba856\
        9f41c465cf8299a682b6200ec44cfecc06342dc6cc36203a223e937ccecbefd1bf01504b030414000000080000\
        00210083186a2549010000260200000f000000786c2f776f726b626f6f6b2e786d6c8d904b6bc3301084effd15\
        62ef8d2de39826440ef44503a52d344dceaab58e45f430925c3bffbec8c1697beb697787990f6657eb412bf285\
        ce4b6b18d0590a044d65853407061fdbc7eb1b203e7023b8b206199cd0c3babc5af5d61d3fad3d92412be31934\
        21b4cb24f155839afb996dd10c5ad5d6691efcccba43e25b875cf80631689564695a249a4b0367c2d2fd8761eb\
        5a56786fab4ea309678843c583b4c637b2f550ae6aa970772e4478dbbe708d0c060544711f1e840c2818e44094\
        edf18fe0baf6b6932a1ef3740e497929f9e688c09a772a6c1bd4139d01cdf22c2ba233ba76127bff138a2719f6\
        d208db33c8f214c869bae81c483fee7b2942c38016e9e2a23da13c3481c1a228d2084f7ed1c7ff4d9398b1dc7b\
        dc299051db080614885b4ac1c06d041d0953ace2aa7a73248ed198e573ba0052774add7155bd9a67cb47400c4d\
        4dca6f504b030414000000080000002100785a0506bd0100004a0400000d000000786c2f7374796c65732e786d\
        6cbd544d8bdb3010bdf75708dd1bd959bab445d61e160285b62c6c0abd2ad6d8161d49461a07bbbfbec8769c04\
        0a85167ad2e8cd9b375fb2e5d3e8909d21261b7cc5cb5dc119f83a18ebdb8a7f3b1edebee72c91f64663f050f1\
        09127f526f64a209e1b50320363af4a9e21d51ff51885477e074da851efce8b009d1694abb105b91fa08daa41c\
        e450ec8be251386d3d57b2099e12abc3e0a9e2e50a28997eb2b3c68a9725174ad6014364d481834c124a7aed60\
        613c6bb4a76833d86867715ae07d06e68a569eb33ec40c8a25c37c24251b8bb815b0cf055844257b4d04d11f2c\
        225bede3d443c57df0b0c8ccbc3fb0dba8a772ffee26603e9292a7100dc4bbd617484984868492d1b65d3e29f4\
        223b8982134a1aabdbe03566c94bc46a24256b407ccd1bfadedc698f0df3833b38fa642a5e7096bbbf98167135\
        1799e592f56fd516ed1bd987bf926563b3e9ff4334d37d8fd34b0c04352d2f982bd96f7786a1fe015b2363f3bf\
        b2b1ce1a0333e392781ee336c1799e77bbd950969f75c5bfe62f076fb29f068b64fd6ff6929434e37525b397f4\
        09e13e4bc19981460f48c7cd59f1abfd058c1ddc878df562cf8156d6d5fe9c1f64f9385770fd0ba85f504b0304\
        1400000008000000210018fa4654b6050000521b000013000000786c2f7468656d652f7468656d65312e786d6c\
        ed594f6fdb3614bfef5310bcb792fc274d822a45edd8edd6a40d12b7438fcf122db2a14881a493f836b4c70103\
        8675c32e0376db61d856a00576e93e4db70e5b07f42b0c94645b8ae9d669336c43eb434252bff77eef0fdf3329\
        5fbe72927274449466528438b8e86344442463269210df1ef42fac63a40d8818b81424c413a2f195ad0f2ec3a6\
        a12425e824e5426f4288a931d9a6e7e9889214f44599117192f2915429187d51aac48b151c3391a4dc6bf8fe9a\
        97021318094849886f8d462c22686055e2ada9f21e27291146db8588ab03ab9ad424726c7c18d87f7aa2bb5ca1\
        23e0213e662296c703726230e2a04d97ab10fbf9077b5b97bd9910374b642b72fdfc53ca9502f161239753c970\
        2618f45b1b97b667fa7300378bb85eafd7ed05337d3900a28888d2962ab6d55f0f3a539d1550315cd4ddf5db7e\
        ab8eafe86f2ee0373a9d4e7ba386cf41c5b0b5805ff7d75a571b357c0e2a86ed45fb3b57bbddb51a3e0715c3b5\
        057cffd2c65aab8ecf41943371b880b6f99c65660619497edd095ff77d7f7dba01e628afb2bb0a796196edb514\
        ee49d597c2e4c905c30432938c8c202221ee423a540c2c016c12a83c299622bdb064b9908e14cb4c883fca40e0\
        0ae4e5d31f5e3e7d8c5e3e7df4ecfe9367f77f7ef6e0c1b3fb3f3904af8348aa822fbefbfcaf6f3e417f3efef6\
        c5c32fdd785dc5fff6e3a7bffef2851b68aac0e75f3dfafdc9a3e75f7ff6c7f70f1df0ab0a8655f880a544a39b\
        e418edcb14848b800cd5d9240614584d02a84cc101ec195a03de9c0077e13aa41ebc3b8a89d805bc36be57b3f5\
        80aab1610ee00d9ad680bb52f28e544e776e58aeaa3b6391b8c9d5b88adb07387271774fa5b637ce2849a79bb2\
        0ea5a466e61e076120218218649fc943421c627719abc57597454a6a3932e82e431d60ce900cd8d0b885aeb314\
        384c5c060e28d462b37b07752477a9df264775248804b84b25e1b5305e83b181d46931a4bc8adc01435d461e4c\
        54540bb8360a4442b844bd9868ed92b9a52635736f0067eeb4eff2495a472ac30e5dc81d90b28adc96875d0a69\
        e6b499095ac57ea80fa5e480f6a4711a21eb1562e79233104bd37d871173b6b2becd12eade20f6c958955dbbd6\
        7f53265ed58c391baad2b8f7cdd8ce99b3244eb7e065b8ff61e3dd86b1d82382beefbbeffbee3bd97797d5f2aa\
        dd76de60bdeab938d7972e3d248f18e70766c2c98ece5bb3969cc57dc6793ec9856667f28c76f994ae864b14e4\
        63a4a4f998197a402123210e72864497aa138d32a943ece3a5baf3eb2413a6586b4fef80b0a9c1eccab8586e56\
        ef863335f92cd155a2a655b02a59f3d2db9105057045b6a0ed666bbf92cdab44933381c05efc83b546418d7404\
        9cc436ee8582695ace3d459a424cca1c054e4782e68a61b3f7bcd5d9369a6fc7b64a92aa74ad2574ed73c892bf\
        90256fb11cb9a8cfd0718837da8d36461164211e7130184569168758db06043c11218e4ce9ca6b8bf9b4c3ee6d\
        19f84b1dae51644a9b6dd0b490ca1f4d5f9d88b9fd8d76cbc6e17c1cf0ded48ae67af02f5ae19d4e2d198d4864\
        96accca7e5333936441dd0f8180df958ed431c62bb557d8c62a64d881bd3890ab18d763eab577e5905a75fd194\
        d5013ca350f6245ba2530f0b783e9ed990cf2ae6794b6c7f43579ae7e84afbdd75c5ee5c224833ce2f54901205\
        c8eed1104b65a84c146494457d2585c9b994348883b126216edf375b5bc9d1bc6f153a8a269750b3cf12a45812\
        624315217ba6f4f335ca82b22b9695512a2afbcccc5c9d15ff87e488f081adde35eb3f4674da4dca40e4b8d349\
        abcfcb600c93fe7ff8e4536c9bb31e0fe64485fcaa6495a65ff92ad8783b13cef8555b74ac05ba467be5afda0c\
        0c45f64f8823a6223e3fdf0ee43e890c9a9d289109f185e2e0816c2916a361888362b160b3aafed963d43c0533\
        de7ff0f05909767349b0fd954f9f670b7639aac5baba8f1ca1f6164bd41e8fa617997cb6f0c3931cde2391d926\
        231873a38bb74927464177fa93c18e3605632ebaf537504b03041400000008000000210099ac3b842301000050\
        02000011000000646f6350726f70732f636f72652e786d6c9d925d6bc2301486eff72b4aeedba4156484b6c236\
        bc9a30986363772139d6b07c9193adf5df0fab5605af84dc24effb3ee783d48bc19aec0f226aef1a52168c64e0\
        a457da750df9582ff3479261124e09e31d3464074816ed432d03973ec25bf40162d280d9608d432e4343b62905\
        4e29ca2d5881850fe0066b363e5a91b0f0b1a341c81fd101ad189b530b49289104dd03f33011c911a9e4840cbf\
        d18c00252918b0e012d2b228e9d99b205abc1918950ba7d56917e0a6f5244eee01f564ecfbbee867a3b562aca4\
        5fabd7f771d45cbbfdaa2490b65692cb0822f9d8d6f4f222033702d3ca2bbdd1a09e766d4d6fbc1d0739e44065\
        036a7e68f7a47cce9e5fd64bd256ac9ae7accc59b9668c8fe77b5ff22a7f06da6391bb8927c0a1efeb4fd0fe03\
        504b0304140000000800000021005ebaa7d37c0100001003000010000000646f6350726f70732f6170702e786d\
        6c9d92c16edb300c86ef7d0a43f7464e50144320ab1892163d745880a4dd5993e958a82c0a226bd87bfac236e2\
        badd4ebb913f7f901f48aabbaef1590b891c8642ac57b9c820582c5d3817e2f9f470fd4d64c42694c6638042f4\
        40e24e5fa943c208891d50d6353e50216ae6b895926c0d8da11546085de32b4c8d615a613a4bac2a67618ff6ad\
        81c07293e7b7123a865042791de78662eab86df97f9b9668073e7a39f5114868f53d46efac618741ff70362161\
        c5d97d67c12bb92caa3dda23d8b7e4b8d7b992cb541dadf1b04b1875653c81921f827a0433ecec605c22ad5ade\
        b660195346ee0f146223b2df8660c029446b923381c5649b9231f69138e95f985ea90660527216c770e95dc6ee\
        46af4783bbf96294338856f233e2c9b107fa591d4ce27f10af97c423c3c43be11c07be69e692ef32e94bef1d36\
        d1845e2b39474f2ebcd2733ce1de305cd6f95954c7da2428f768e775cf827aec23243ff877b50967282f9ebf0b\
        c3f15fa607d7ebcd2acff37cbcf94553f2e397f53b504b0102140014000000080000002100389d86d83e010000\
        070400001300000000000000000000008001000000005b436f6e74656e745f54797065735d2e786d6c504b0102\
        140014000000080000002100f29f49dae90000004b0200000b000000000000000000000080016f0100005f7265\
        6c732f2e72656c73504b0102140014000000080000002100e5441ba3d70000002c0200001a0000000000000000\
        000000800181020000786c2f5f72656c732f776f726b626f6f6b2e786d6c2e72656c73504b0102140014000000\
        080000002100e98885e57501000081020000180000000000000000000000800190030000786c2f776f726b7368\
        656574732f7368656574312e786d6c504b010214001400000008000000210083186a2549010000260200000f00\
        0000000000000000000080013b050000786c2f776f726b626f6f6b2e786d6c504b010214001400000008000000\
        2100785a0506bd0100004a0400000d00000000000000000000008001b1060000786c2f7374796c65732e786d6c\
        504b010214001400000008000000210018fa4654b6050000521b00001300000000000000000000008001990800\
        00786c2f7468656d652f7468656d65312e786d6c504b010214001400000008000000210099ac3b842301000050\
        0200001100000000000000000000008001800e0000646f6350726f70732f636f72652e786d6c504b0102140014\
        0000000800000021005ebaa7d37c010000100300001000000000000000000000008001d20f0000646f6350726f\
        70732f6170702e786d6c504b050600000000090009003e0200007c1100000000";
    const DATE1904: &str = "\
        504b030414000000080000002100389d86d83e01000007040000130000005b436f6e74656e745f54797065735d\
        2e786d6cad934f4f023110c5ef7e8a4daf665bf0608c61e1e09fa372c00f50db59b6a1ed349d01976f6f761748\
        34081abc740e7df37eef35e964d6065f6c2093c35889b11c8902a241ebe2b2126f8be7f24e14c43a5aed314225\
        b6406236bd9a2cb609a868838f54898639dd2b45a681a0496282d8065f630e9a49625eaaa4cd4a2f41dd8c46b7\
        ca6064885c72e721a69347a8f5da73f1d432c42148064fa27818841dab123a25ef8c6687516da2fd4629770499\
        c1f71a6a5ca2eb3678a18e12ba9b9f01bbbdd70de4ec2c14739df94507a884b268e61913299d923ced722426d6\
        b53360d1ac034496d005b260cb943141660787cc27d90633fc1dbe7fa36efb97c4d62be2ad07bab82aa50cda52\
        03c0c1cbc1f40c991b08309ce38bf9bdcd19e007e6d53be2eabfcb765306ede22ff8bd98543f2e6ffd35c8c17f\
        9f43f5ff78fa09504b030414000000080000002100f29f49dae90000004b0200000b0000005f72656c732f2e72\
        656c73add2c14a03311006e0bb4f11e6decdb6828874b717117a13591f604c6677c3269990899abebd2088566a\
        e9c1fbcf3fdf0cb3ddd5e0d51b65711c3b58372d288a86ad8b5307cfc3c3ea1694148c163d47eae04002bbfe6a\
        fb441e8be328b34ba26af0513a984b49775a8b9929a0349c28d6e047ce018b349c279dd02c3891deb4ed8dce3f\
        3ba03fea547bdb41dedb35a8e190e8926e1e4767e89ecd6ba0584e8cf8950035609ea87450bd7ee7bcbc302f4d\
        0d1ef469cbe6724bfa734f1da8a0c582da70a655ca9c281747f2cdb16c1e3327f94c9c035dffe771a8168a96ec\
        7912a6f425d2473fd07f00504b030414000000080000002100e5441ba3d70000002c0200001a000000786c2f5f\
        72656c732f776f726b626f6f6b2e786d6c2e72656c73ad91416ac3301045f73d85987d2d3b85524ae46c4221db\
        e21e40c863cb44d208cd24b56f5f4868d340285d6435fcbf78ffc1ac37730cea8885274a069aaa0685c9513fa5\
        d1c047f7f6f8028ac5a6de064a686041864dfbb07ec76065a2c47ecaace618121bf022f9556b761ea3e58a32a6\
        3986814ab4c215955167ebf67644bdaaeb675d7e33a0bd62aa5d6fa0ecfa0654b764fc0f9b866172b825778898\
        e4c684fea4b2678f28a03a5b4614033f15ebd369aa3906d0b76556f794118f112f22a7782eff7478baa703cb12\
        902f12e7fc3dafaf9edc7e01504b0304140000000800000021002c29bd5315010000c601000018000000786c2f\
        776f726b7368656574732f7368656574312e786d6c8d514d4bc34010bdfb2b96b99b4d94aa48364528450f82f8\
        759f6627c9d2dd9db03bb5f5df4b525a042fdede63e6bd798fa99787e0d517a5ec381aa88a1214c596ad8bbd81\
        8ff7f5e51da82c182d7a8e64e09b322c9b8b7acf699b07225187e0633630888cf75ae776a080b9e091e221f88e\
        5340c905a75ee73111da5914bcbe2acb1b1dd045383adca7ff7870d7b99656dcee0245399a24f2288e631edc98\
        a1a9ad0b14a73e2a5167e0a102ddd4f3d94f47fbfc0b2bc1cd1b796a85ac810ad4d46ac3bc9d864fd6403949f5\
        1fed7a4ef49294a50e775e5e79ff48ae1fc440b5385f5ba1a06eea117b7ac6d4bb9895a74e0c94c52da874dc9f\
        b1f038a305a80d8b7038b181d0529ad835a88e594e648a757e41f303504b030414000000080000002100b63435\
        9f51010000330200000f000000786c2f776f726b626f6f6b2e786d6c8d904b4fc3301084effc0a6bef34719444\
        a4aa538997a8840089d29e4dbc69acfa11d90e49ff3d4aaa14b871da9d91e7b3c7abf5a015f942e7a5350ce822\
        0682a6b2429a03838fede3f50d101fb8115c59830c4ee8615d5ead7aeb8e9fd61ec9a095f10c9a10da6514f9aa\
        41cdfdc2b66806ad6aeb340f7e61dd21f2ad432e7c8318b48a9238ce23cda5813361e9fec3b0752d2bbcb755a7\
        d18433c4a1e2415ae31bd97a2857b554b83b1722bc6d5fb846068302a2b80f0f4206140c5220caf6f8c7705d7b\
        db49358a2cce202a2f25df1c113c202de294010522b0e69d0adb06f57c15039aa449928fb131b293d8fb1fc228\
        c9b09746d89e4192c6404eb3a219907edaf752848601cde3e2e23da13c34814191e7f1088f7ed1a7cf9c273153\
        d3f771a740266f23a6f7baa5140cdc46d08930c72aaeaa3747c6311d4cd28c1640ea4ea93baeaa57f36cf90418\
        437393f21b504b0304140000000800000021001abc1ac991010000630300000d000000786c2f7374796c65732e\
        786d6ca553c16adc3010bdf72b84ee5dd90b096d9194436121d09642b6d0abd61edb829164a4f162f7eb8b6cc7\
        8ea1d0434ef3fce6cd9b2724cba7d121bb434c3678c5cb53c119f82ad4d6b78affba5e3e7ee22c91f1b5c1e041\
        f109127fd21f64a209e1a50320363af449f18ea8ff2244aa3a70269d420f7e74d884e80ca55388ad487d0453a7\
        3ce4509c8be25138633dd7b2099e12abc2e049f17225b44c7fd8dda0e265c9859655c0101975e0208b8496de38\
        58145f0dda5bb4996c8cb3382df4391373a255e7ac0f319362d93097a4656311b700e71cc0226ad91b2288fe62\
        11d98aaf530f8afbe061b19975ff51b7d14ce5f9e1cdc05c9296b7106b8887a32f9496080d092da36dbb5c29f4\
        22378982135ad6d6b4c11bcc96af132b485a5680f8926fe87773f01e1be6077771f45c2b5e70964fff0a2de20a\
        179be523fbbf755bbcdf6dcbc6e6e8bf59cf8b0eee1bcbf27d2bfe233f29dc2dd86db048d6ff2370d2b21ef7ac\
        7397cc0de1b8a5e0ac86c60c48d7ada9f88ebf436d07f77953fdb4f740ab6ac7dff24d958f7382fdf7d07f0150\
        4b03041400000008000000210018fa4654b6050000521b000013000000786c2f7468656d652f7468656d65312e\
        786d6ced594f6fdb3614bfef5310bcb792fc274d822a45edd8edd6a40d12b7438fcf122db2a14881a493f836b4\
        c701038675c32e0376db61d856a00576e93e4db70e5b07f42b0c94645b8ae9d669336c43eb434252bff77eef0f\
        df33295fbe72927274449466528438b8e86344442463269210df1ef42fac63a40d8818b81424c413a2f195ad0f\
        2ec3a6a12425e824e5426f4288a931d9a6e7e9889214f44599117192f2915429187d51aac48b151c3391a4dc6b\
        f8fe9a97021318094849886f8d462c22686055e2ada9f21e27291146db8588ab03ab9ad424726c7c18d87f7aa2\
        bb5ca123e0213e662296c703726230e2a04d97ab10fbf9077b5b97bd9910374b642b72fdfc53ca9502f1612397\
        53c9702618f45b1b97b667fa7300378bb85eafd7ed05337d3900a28888d2962ab6d55f0f3a539d1550315cd4dd\
        f5db7eab8eafe86f2ee0373a9d4e7ba386cf41c5b0b5805ff7d75a571b357c0e2a86ed45fb3b57bbddb51a3e07\
        15c3b5057cffd2c65aab8ecf41943371b880b6f99c65660619497edd095ff77d7f7dba01e628afb2bb0a796196\
        edb514ee49d597c2e4c905c30432938c8c202221ee423a540c2c016c12a83c299622bdb064b9908e14cb4c883f\
        ca40e00ae4e5d31f5e3e7d8c5e3e7df4ecfe9367f77f7ef6e0c1b3fb3f3904af8348aa822fbefbfcaf6f3e417f\
        3efef6c5c32fdd785dc5fff6e3a7bffef2851b68aac0e75f3dfafdc9a3e75f7ff6c7f70f1df0ab0a8655f880a5\
        44a39be418edcb14848b800cd5d9240614584d02a84cc101ec195a03de9c0077e13aa41ebc3b8a89d805bc36be\
        57b3f580aab1610ee00d9ad680bb52f28e544e776e58aeaa3b6391b8c9d5b88adb07387271774fa5b637ce2849\
        a79bb20ea5a466e61e076120218218649fc943421c627719abc57597454a6a3932e82e431d60ce900cd8d0b885\
        aeb314384c5c060e28d462b37b07752477a9df264775248804b84b25e1b5305e83b181d46931a4bc8adc01435d\
        461e4c54540bb8360a4442b844bd9868ed92b9a52635736f0067eeb4eff2495a472ac30e5dc81d90b28adc9687\
        5d0a69e6b499095ac57ea80fa5e480f6a4711a21eb1562e79233104bd37d871173b6b2becd12eade20f6c95895\
        5dbbd67f53265ed58c391baad2b8f7cdd8ce99b3244eb7e065b8ff61e3dd86b1d82382beefbbeffbee3bd97797\
        d5f2aadd76de60bdeab938d7972e3d248f18e70766c2c98ece5bb3969cc57dc6793ec9856667f28c76f994ae86\
        4b14e463a4a4f998197a402123210e72864497aa138d32a943ece3a5baf3eb2413a6586b4fef80b0a9c1eccab8\
        586e56ef863335f92cd155a2a655b02a59f3d2db9105057045b6a0ed666bbf92cdab44933381c05efc83b54641\
        8d74049cc436ee8582695ace3d459a424cca1c054e4782e68a61b3f7bcd5d9369a6fc7b64a92aa74ad2574ed73\
        c892bf90256fb11cb9a8cfd0718837da8d36461164211e7130184569168758db06043c11218e4ce9ca6b8bf9b4\
        c3ee6d19f84b1dae51644a9b6dd0b490ca1f4d5f9d88b9fd8d76cbc6e17c1cf0ded48ae67af02f5ae19d4e2d19\
        8d486496accca7e5333936441dd0f8180df958ed431c62bb557d8c62a64d881bd3890ab18d763eab577e5905a7\
        5fd194d5013ca350f6245ba2530f0b783e9ed990cf2ae6794b6c7f43579ae7e84afbdd75c5ee5c224833ce2f54\
        901205c8eed1104b65a84c146494457d2585c9b994348883b126216edf375b5bc9d1bc6f153a8a269750b3cf12\
        a45812624315217ba6f4f335ca82b22b9695512a2afbcccc5c9d15ff87e488f081adde35eb3f4674da4dca40e4\
        b8d349abcfcb600c93fe7ff8e4536c9bb31e0fe64485fcaa6495a65ff92ad8783b13cef8555b74ac05ba467be5\
        afda0c0c45f64f8823a6223e3fdf0ee43e890c9a9d289109f185e2e0816c2916a361888362b160b3aafed963d4\
        3c0533de7ff0f05909767349b0fd954f9f670b7639aac5baba8f1ca1f6164bd41e8fa617997cb6f0c3931cde23\
        91d926231873a38bb74927464177fa93c18e3605632ebaf537504b03041400000008000000210099ac3b842301\
        00005002000011000000646f6350726f70732f636f72652e786d6c9d925d6bc2301486eff72b4aeedba4156484\
        b6c236bc9a30986363772139d6b07c9193adf5df0fab5605af84dc24effb3ee783d48bc19aec0f226aef1a5216\
        8c64e0a457da750df9582ff3479261124e09e31d3464074816ed432d03973ec25bf40162d280d9608d432e4343\
        b629054e29ca2d5881850fe0066b363e5a91b0f0b1a341c81fd101ad189b530b49289104dd03f33011c911a9e4\
        840cbfd18c00252918b0e012d2b228e9d99b205abc1918950ba7d56917e0a6f5244eee01f564ecfbbee867a3b5\
        62aca45fabd7f771d45cbbfdaa2490b65692cb0822f9d8d6f4f222033702d3ca2bbdd1a09e766d4d6fbc1d0739\
        e44065036a7e68f7a47cce9e5fd64bd256ac9ae7accc59b9668c8fe77b5ff22a7f06da6391bb8927c0a1efeb4f\
        d0fe03504b0304140000000800000021005ebaa7d37c0100001003000010000000646f6350726f70732f617070\
        2e786d6c9d92c16edb300c86ef7d0a43f7464e50144320ab1892163d745880a4dd5993e958a82c0a226bd87bfa\
        c236e2badd4ebb913f7f901f48aabbaef1590b891c8642ac57b9c820582c5d3817e2f9f470fd4d64c42694c663\
        8042f440e24e5fa943c208891d50d6353e50216ae6b895926c0d8da11546085de32b4c8d615a613a4bac2a6761\
        8ff6ad81c07293e7b7123a865042791de78662eab86df97f9b9668073e7a39f5114868f53d46efac618741ff70\
        362161c5d97d67c12bb92caa3dda23d8b7e4b8d7b992cb541dadf1b04b1875653c81921f827a0433ecec605c22\
        ad5adeb660195346ee0f146223b2df8660c029446b923381c5649b9231f69138e95f985ea90660527216c770e9\
        5dc6ee46af4783bbf96294338856f233e2c9b107fa591d4ce27f10af97c423c3c43be11c07be69e692ef32e94b\
        ef1d36d1845e2b39474f2ebcd2733ce1de305cd6f95954c7da2428f768e775cf827aec23243ff877b50967282f\
        9ebf0bc3f15fa607d7ebcd2acff37cbcf94553f2e397f53b504b0102140014000000080000002100389d86d83e\
        010000070400001300000000000000000000008001000000005b436f6e74656e745f54797065735d2e786d6c50\
        4b0102140014000000080000002100f29f49dae90000004b0200000b000000000000000000000080016f010000\
        5f72656c732f2e72656c73504b0102140014000000080000002100e5441ba3d70000002c0200001a0000000000\
        000000000000800181020000786c2f5f72656c732f776f726b626f6f6b2e786d6c2e72656c73504b0102140014\
        0000000800000021002c29bd5315010000c6010000180000000000000000000000800190030000786c2f776f72\
        6b7368656574732f7368656574312e786d6c504b0102140014000000080000002100b634359f51010000330200\
        000f00000000000000000000008001db040000786c2f776f726b626f6f6b2e786d6c504b010214001400000008\
        00000021001abc1ac991010000630300000d0000000000000000000000800159060000786c2f7374796c65732e\
        786d6c504b010214001400000008000000210018fa4654b6050000521b00001300000000000000000000008001\
        15080000786c2f7468656d652f7468656d65312e786d6c504b010214001400000008000000210099ac3b842301\
        0000500200001100000000000000000000008001fc0d0000646f6350726f70732f636f72652e786d6c504b0102\
        1400140000000800000021005ebaa7d37c0100001003000010000000000000000000000080014e0f0000646f63\
        50726f70732f6170702e786d6c504b050600000000090009003e020000f81000000000";

    #[test]
    fn wave1_calc_options_plain_edits_and_deferred_recalc() -> Result<()> {
        use bitefoundry_xlsx::{PageEdit, ProtectionEdit};
        let mut plain = WorkbookSession::blank()?;
        number(&mut plain, 1, 1.)?;
        assert!(
            plain.calc.is_none(),
            "a formula-free 1900 workbook needs no calc"
        );
        let mut s = WorkbookSession::blank()?;
        edit(&mut s, set(1, EditValue::Formula("B1*2".into())))?;
        assert!(s.calc.is_some());
        // Print setup can rename print names, so it drops the warm calc.
        let setup = Box::default();
        edit(
            &mut s,
            XlsxEdit::PageSetup(PageEdit::Set { sheet_id: 1, setup }),
        )?;
        assert!(s.calc.is_none());
        let protection = SheetProtection {
            protected: true,
            ..Default::default()
        };
        edit(
            &mut s,
            XlsxEdit::Protection(ProtectionEdit::SetSheet {
                sheet_id: 1,
                protection,
            }),
        )?;
        assert!(number(&mut s, 2, 4.).is_err());
        let force = EditOptions {
            force_unprotect: true,
            ..OPT
        };
        s.apply_edits(&[set(2, EditValue::Number(4.))], force, s.position.clone())?;
        assert_eq!(value(&s, 1), CellValue::Number(8.));
        s.apply_edits_deferred(&[set(2, EditValue::Number(5.))], force, s.position.clone())?;
        assert!(s.deferred_recalc());
        s.recalculate_all(force)?;
        assert!(!s.deferred_recalc());
        assert_eq!(value(&s, 1), CellValue::Number(10.));
        Ok(())
    }

    #[test]
    fn edits_and_compressed_replays_reread_only_touched_sheets() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let id = s.next_sheet_id();
        let add = SheetEdit::Add {
            name: "Two".into(),
            after_sheet_id: None,
            sheet_id: Some(id),
        };
        edit(&mut s, XlsxEdit::Sheet(add))?;
        // A stale bound in the cached grid shows whether the first sheet was read again.
        s.cached_sheets.get_mut(&1).unwrap().max_col = 999;
        let edits: Vec<_> = (1..=4000)
            .map(|row| XlsxEdit::Set {
                sheet_id: id,
                coord: CellCoord { row, col: 1 },
                value: EditValue::Number(row.into()),
            })
            .collect();
        s.apply_edits(&edits, OPT, s.position.clone())?;
        let insert = AxisEdit::Insert {
            sheet_id: id,
            at: 1,
            count: 1,
        };
        edit(&mut s, XlsxEdit::Rows(insert))?;
        let replay = &s.undo_stack.back().unwrap().replay;
        assert!(matches!(replay, BatchReplay::CompressedPartDelta { .. }));
        let first = |s: &WorkbookSession| s.active_grid(id).unwrap().cells.keys().next().copied();
        assert!(s.undo()? && first(&s) == Some((1, 1)));
        assert!(s.redo()? && first(&s) == Some((2, 1)));
        assert_eq!(s.active_grid(1).unwrap().max_col, 999);
        let insert = AxisEdit::Insert {
            sheet_id: 1,
            at: 1,
            count: 1,
        };
        edit(&mut s, XlsxEdit::Rows(insert))?;
        assert_ne!(s.active_grid(1).unwrap().max_col, 999);
        Ok(())
    }

    #[test]
    fn clean_save_as_keeps_source_bytes_and_dirty_save_as_adopts_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = |name: &str| dir.path().join(name);
        let mut s = WorkbookSession::blank()?;
        number(&mut s, 1, 1.)?;
        s.save_as(&path("a.xlsx"), Confirmed)?;
        let mut s = WorkbookSession::open(&path("a.xlsx"))?;
        s.save_as(&path("b.xlsx"), Confirmed)?;
        assert_eq!(fs::read(path("a.xlsx"))?, fs::read(path("b.xlsx"))?);
        number(&mut s, 1, 2.)?;
        s.save_as(&path("c.xlsx"), Confirmed)?;
        assert!(!s.is_dirty() && s.disk_source_bytes == fs::read(path("c.xlsx"))?);
        assert_eq!(
            value(&WorkbookSession::open(&path("c.xlsx"))?, 1),
            CellValue::Number(2.)
        );
        Ok(())
    }

    #[test]
    fn explicit_none_pattern_paints_nothing() {
        let mut s = ResolvedStyle::default();
        s.fill.bg_color = Some(bitefoundry_xlsx::StyleColor::Rgb("FFFF0000".into()));
        assert!(paints(&s));
        s.fill.pattern = Some("none".into());
        assert!(!paints(&s) && fill_color(&s).is_none());
    }
}
