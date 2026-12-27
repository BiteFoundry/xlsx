//! The single read/write path shared by the CLI, TUI, MCP and HTTP interfaces.

use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use anyhow::Context;
use bitefoundry_runtime::{
    canonicalize_existing_ancestor, ends_with_separator, is_link_metadata,
    strip_trailing_separators, strip_verbatim_prefix, write_atomic_no_follow, FileStamp,
    ScopeError,
};
use bitefoundry_xlsx::{
    col_to_letters, CellCoord, CellRange, CellValue, ClearKind, EditOptions, EditValue,
    SetCellOutcome, SheetInfo, SheetTarget, WorkbookInfo, XlsxEdit, XlsxError, XlsxWorkbook,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[path = "session.rs"]
pub mod session;
// Workbook access remains under ops, including the transport-independent planners.
#[path = "api/blame.rs"]
mod blame;
#[path = "api/read.rs"]
pub(crate) mod read;
#[path = "api/write.rs"]
pub(crate) mod write;

pub use session::{
    ExternalChangeStatus, OverwritePolicy, SaveOutcome, SessionError, SessionPosition,
    SheetTabInfo, StyleCache, WorkbookSession, MAX_UNDO_STEPS,
};

type Result<T> = std::result::Result<T, OpsError>;

#[derive(Debug)]
pub enum OpsError {
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    BadRequest(String),
}

impl fmt::Display for OpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden(s) | Self::NotFound(s) | Self::Conflict(s) | Self::BadRequest(s) => {
                f.write_str(s)
            }
        }
    }
}

impl std::error::Error for OpsError {}

impl From<XlsxError> for OpsError {
    fn from(e: XlsxError) -> Self {
        if let XlsxError::MergeDataLoss {
            ref losing_coords, ..
        } = e
        {
            return Self::BadRequest(format!("{e}: {losing_coords:?}. Retry with confirm: true"));
        }
        Self::BadRequest(e.to_string())
    }
}

impl From<SessionError> for OpsError {
    fn from(err: SessionError) -> Self {
        match err {
            SessionError::File(e) => e,
            SessionError::Engine(e) => e.into(),
            SessionError::MergeDataLoss { losing_coords, .. } => Self::BadRequest(format!(
                "merge would discard {losing_coords:?}. Retry with confirm: true"
            )),
            other => Self::BadRequest(other.to_string()),
        }
    }
}

impl From<io::Error> for OpsError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => Self::NotFound("workbook not found".into()),
            io::ErrorKind::AlreadyExists => Self::Conflict("output already exists".into()),
            io::ErrorKind::PermissionDenied => Self::Forbidden("access denied".into()),
            _ => Self::BadRequest(e.to_string()),
        }
    }
}

/// What `get` reports for each cell: cached values only, or values plus formulas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Values,
    Formulas,
}

#[derive(Debug, Serialize)]
pub struct CellView {
    #[serde(skip)]
    pub coord: CellCoord,
    pub address: String,
    pub value: CellValue,
    pub display: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GetResult {
    pub sheet: String,
    pub range: String,
    #[serde(skip)]
    pub bounds: CellRange,
    pub cells: Vec<CellView>,
    pub total: usize,
}

#[derive(Debug, Serialize)]
pub struct SetResult {
    pub output: String,
    #[serde(flatten)]
    pub outcome: SetCellOutcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Path as shown to users, without the Windows `\\?\` prefix that `--root` resolution adds.
fn shown(path: &Path) -> String {
    strip_verbatim_prefix(&path.display().to_string()).into_owned()
}

pub fn open(path: &Path) -> Result<XlsxWorkbook> {
    XlsxWorkbook::open(path).map_err(|e| match fs::metadata(path) {
        Err(io_err) => io_err.into(),
        Ok(_) => OpsError::BadRequest(format!("cannot open {}: {e}", shown(path))),
    })
}

/// Parses `address`, defaulting to the first worksheet when no sheet is named.
pub fn target(wb: &XlsxWorkbook, address: &str) -> Result<SheetTarget> {
    let first = wb.sheet_names().first().copied();
    Ok(SheetTarget::parse(address, first)?)
}

pub fn info(path: &Path) -> Result<WorkbookInfo> {
    Ok(open(path)?.info().clone())
}

/// Whether a Save As destination would lose the macro-enabled extension.
pub fn is_macro_format_mismatch(src: Option<&Path>, dst: &Path) -> bool {
    src.and_then(Path::extension)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsm"))
        && dst
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx"))
}

/// DrawerItem indices are relative to this listing, including the parent at zero.
pub fn list_workbook_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let root = PathScope::default().resolve_path(dir)?;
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

pub fn list_sheets(path: &Path) -> Result<Vec<String>> {
    Ok(open(path)?
        .sheet_names()
        .into_iter()
        .map(str::to_owned)
        .collect())
}

pub fn get(path: &Path, address: &str, mode: Mode) -> Result<GetResult> {
    let wb = open(path)?;
    let (address, start) = address
        .rsplit_once('@')
        .and_then(|(address, coord)| Some((address, Some(CellCoord::from_a1(coord)?))))
        .unwrap_or((address, None));
    let target = target(&wb, address)?;
    let range = target.range;
    if let Some(c) = start {
        if !(range.start.row..=range.end.row).contains(&c.row)
            || !(range.start.col..=range.end.col).contains(&c.col)
        {
            return Err(OpsError::BadRequest(
                "cursor outside requested range".into(),
            ));
        }
    }
    let mut data = wb.get_range(&target)?;
    data.sort_unstable_by_key(|cell| cell.coord);
    let total = data.len();
    let cells = data
        .into_iter()
        .filter(|c| start.is_none_or(|s| c.coord >= s))
        .map(|cell| CellView {
            coord: cell.coord,
            address: cell.coord.to_a1(),
            value: cell.value,
            display: cell.display,
            formula: cell.formula.filter(|_| mode == Mode::Formulas),
        })
        .collect();
    Ok(GetResult {
        range: range_a1(target.range),
        bounds: target.range,
        sheet: target.sheet,
        cells,
        total,
    })
}

/// Edits one cell, recalculates dependents, and saves to `output` (or in place).
pub fn set(
    path: &Path,
    address: &str,
    value: EditValue,
    output: Option<&Path>,
) -> Result<SetResult> {
    set_with_defer(path, address, value, output, false)
}

/// [`set`]; `defer` skips evaluation, clears dependent caches and recalculates on open.
pub fn set_with_defer(
    path: &Path,
    address: &str,
    value: EditValue,
    output: Option<&Path>,
    defer: bool,
) -> Result<SetResult> {
    PathScope::default().set_with_defer(path, address, value, output, defer)
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum BatchEditItem {
    Set {
        address: String,
        #[serde(with = "StrictValue")]
        value: EditValue,
    },
    Clear {
        address: String,
        kind: ClearKind,
    },
}

#[derive(Deserialize)]
#[serde(
    remote = "EditValue",
    tag = "type",
    content = "value",
    deny_unknown_fields
)]
enum StrictValue {
    Text(String),
    Number(f64),
    Bool(bool),
    Formula(String),
    Empty,
}

impl BatchEditItem {
    fn resolve(self, wb: &XlsxWorkbook) -> Result<XlsxEdit> {
        let (Self::Set { address, .. } | Self::Clear { address, .. }) = &self;
        let SheetTarget { sheet, range } = target(wb, address)?;
        let sheet_id = wb
            .info()
            .sheets
            .iter()
            .find(|s| s.name == sheet)
            .ok_or(XlsxError::SheetNotFound(sheet))?
            .sheet_id;
        match self {
            Self::Set { value, .. } if range.is_single() => Ok(XlsxEdit::Set {
                sheet_id,
                coord: range.start,
                value,
            }),
            Self::Set { .. } => Err(OpsError::BadRequest("set requires a single cell".into())),
            Self::Clear { kind, .. } => Ok(XlsxEdit::Clear {
                sheet_id,
                range,
                kind,
            }),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BatchEditResult {
    pub output: String,
    #[serde(flatten)]
    pub outcome: bitefoundry_xlsx::EditOutcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Typed set/clear fast path. Mixed batches additionally stage structural edits
/// in write::plan_edits before using the same atomic update.
pub fn edit(
    scope: &PathScope,
    path: &Path,
    items: Vec<BatchEditItem>,
    output: Option<&Path>,
    options: EditOptions,
) -> Result<BatchEditResult> {
    edit_with_defer(scope, path, items, output, options, false)
}

/// [`edit`]; `defer` skips evaluation, clears dependent caches and recalculates on open.
pub fn edit_with_defer(
    scope: &PathScope,
    path: &Path,
    items: Vec<BatchEditItem>,
    output: Option<&Path>,
    options: EditOptions,
    defer: bool,
) -> Result<BatchEditResult> {
    let (output, outcome, warnings) = scope.update(path, output, |wb| {
        let edits = items
            .into_iter()
            .enumerate()
            .map(|(i, item)| {
                item.resolve(wb)
                    .map_err(|e| OpsError::BadRequest(format!("edit {}: {e}", i + 1)))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(if defer {
            wb.apply_edits_deferred_bytes(&edits, options)?
        } else {
            wb.apply_edits_bytes(&edits, options)?
        })
    })?;
    Ok(BatchEditResult {
        output,
        outcome,
        warnings,
    })
}

/// Converts a JSON `value` (MCP / HTTP) into an edit; strings parse like CLI input.
pub fn edit_value(raw: &Value) -> Result<EditValue> {
    match raw {
        Value::Number(n) => n.as_f64().map(EditValue::Number).ok_or_else(|| {
            OpsError::BadRequest(format!("value {n} is not representable as a number"))
        }),
        Value::Bool(b) => Ok(EditValue::Bool(*b)),
        Value::String(s) => Ok(EditValue::parse_user_input(s)),
        other => Err(OpsError::BadRequest(format!(
            "value must be a string, number or boolean, got {other}"
        ))),
    }
}

/// Raw cell value as the user would type it back (no number formatting).
pub fn plain(value: &CellValue) -> String {
    match value {
        CellValue::Empty => String::new(),
        CellValue::Number(n) => n.to_string(),
        CellValue::Text(s) | CellValue::Error(s) => s.clone(),
        CellValue::Bool(true) => "TRUE".to_string(),
        CellValue::Bool(false) => "FALSE".to_string(),
    }
}

/// Formula text with the leading `=` shown in spreadsheet formula bars.
pub fn formula_text(formula: &str) -> String {
    if formula.starts_with('=') {
        formula.to_string()
    } else {
        format!("={formula}")
    }
}

pub fn range_a1(range: CellRange) -> String {
    if range.is_single() {
        range.start.to_a1()
    } else {
        format!("{}:{}", range.start, range.end)
    }
}

pub fn dimension(sheet: &SheetInfo) -> String {
    if sheet.max_row == 0 || sheet.max_col == 0 {
        "-".to_string()
    } else {
        format!("A1:{}{}", col_to_letters(sheet.max_col), sheet.max_row)
    }
}

/// Clones of a scope share the same process-local locks, including HTTP and MCP.
#[derive(Debug, Default)]
pub struct FileWriteLocks(Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>);

static LOCKS: LazyLock<Arc<FileWriteLocks>> = LazyLock::new(Arc::default);

/// The kit's `--root` boundary plus this app's write locks and output rules.
#[derive(Debug, Clone)]
pub struct PathScope {
    inner: bitefoundry_runtime::PathScope,
    locks: Arc<FileWriteLocks>,
}

impl Default for PathScope {
    fn default() -> Self {
        Self {
            inner: bitefoundry_runtime::PathScope::unrestricted(),
            locks: Arc::clone(&LOCKS),
        }
    }
}

fn outside_root() -> OpsError {
    OpsError::Forbidden("path is outside --root".into())
}

impl PathScope {
    pub fn new(root: Option<&Path>) -> anyhow::Result<Self> {
        let inner = root
            .map(|r| {
                bitefoundry_runtime::PathScope::new(r, false)
                    .with_context(|| format!("--root {} is not accessible", r.display()))
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            inner,
            ..Self::default()
        })
    }

    pub fn resolve(&self, raw: &str) -> Result<PathBuf> {
        self.resolve_path(Path::new(raw))
    }

    pub(crate) fn resolve_path(&self, raw: &Path) -> Result<PathBuf> {
        // Without --root the request passes unchanged; a dangling link fails as outside.
        self.inner.resolve(raw, false).map_err(|_| outside_root())
    }

    pub fn resolve_write(&self, raw: &str) -> Result<WriteTarget> {
        self.write_target(Path::new(raw))
    }

    pub fn resolve_dir(&self, raw: &str) -> Result<PathBuf> {
        // A trailing slash can make symlink_metadata follow a directory link.
        let components = strip_trailing_separators(Path::new(raw));
        let path = fs::canonicalize(self.checked_path(&components, true)?)?;
        self.resolve_path(&path)
    }

    pub(crate) fn write_target(&self, raw: &Path) -> Result<WriteTarget> {
        let raw_path = self.checked_path(raw, false)?;
        let canonical = canonicalize_existing_ancestor(&raw_path);
        Ok(WriteTarget {
            raw_path,
            canonical,
            scope: self.clone(),
        })
    }

    // Inspect the original components before canonicalization can hide links.
    fn checked_path(&self, raw: &Path, directory: bool) -> Result<PathBuf> {
        let forbidden = || {
            OpsError::Forbidden(
                if directory {
                    "expected an existing directory without links"
                } else {
                    "output requires a regular file and unlinked parent directories"
                }
                .into(),
            )
        };
        // The root check comes first, so `../out.xlsx` reports the root. Raw ".." stays
        // refused because joining a verbatim Windows root can erase a link followed by "..".
        self.inner.resolve(raw, true).map_err(|e| match e {
            ScopeError::OutsideRoot => outside_root(),
            ScopeError::ParentTraversal => {
                OpsError::Forbidden("parent traversal in scoped path".into())
            }
            _ => forbidden(),
        })?;
        let raw_path = self
            .inner
            .root()
            .map_or_else(|| raw.to_owned(), |r| r.join(raw));
        if raw.as_os_str().is_empty() {
            return Err(forbidden());
        }
        let ancestors: Vec<_> = raw_path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        for part in ancestors.into_iter().rev() {
            let meta = match fs::symlink_metadata(part) {
                Ok(meta) => meta,
                Err(e) if !directory && e.kind() == io::ErrorKind::NotFound && part == raw_path => {
                    break
                }
                Err(_) => return Err(forbidden()),
            };
            if is_link_metadata(&meta)
                || (if !directory && part == raw_path {
                    !meta.is_file()
                } else {
                    !meta.is_dir()
                })
            {
                return Err(forbidden());
            }
        }
        // `out.xlsx/` names no file to write.
        if !directory && (raw_path.file_name().is_none() || ends_with_separator(raw)) {
            return Err(forbidden());
        }
        Ok(raw_path)
    }

    pub fn set(
        &self,
        path: &Path,
        address: &str,
        value: EditValue,
        output: Option<&Path>,
    ) -> Result<SetResult> {
        self.set_with_defer(path, address, value, output, false)
    }

    /// [`Self::set`]; `defer` skips evaluation, clears dependent caches and recalculates on open.
    pub fn set_with_defer(
        &self,
        path: &Path,
        address: &str,
        value: EditValue,
        output: Option<&Path>,
        defer: bool,
    ) -> Result<SetResult> {
        let (output, outcome, warnings) = self.update(path, output, |wb| {
            let target = target(wb, address)?;
            if !target.range.is_single() {
                return Err(OpsError::BadRequest(format!(
                    "set edits a single cell, got range {address:?}"
                )));
            }
            if !defer && !matches!(value, EditValue::Formula(_)) {
                return Ok(wb.set_cell_bytes(&target.sheet, target.range.start, value)?);
            }
            let edit = BatchEditItem::Set {
                address: address.into(),
                value,
            }
            .resolve(wb)?;
            let (bytes, out) = if defer {
                wb.apply_edits_deferred_bytes(&[edit], EditOptions::default())?
            } else {
                wb.apply_edits_bytes(&[edit], EditOptions::default())?
            };
            let outcome = SetCellOutcome {
                edited: out
                    .edited
                    .into_iter()
                    .next()
                    .ok_or_else(|| OpsError::BadRequest(format!("{address} was not edited")))?,
                recalculated: out.recalculated,
                calc_chain_removed: out.calc_chain_removed,
                validation_alerts: out.validation_alerts,
            };
            Ok((bytes, outcome))
        })?;
        Ok(SetResult {
            output,
            outcome,
            warnings,
        })
    }

    fn update<T>(
        &self,
        raw: &Path,
        output: Option<&Path>,
        apply: impl FnOnce(&XlsxWorkbook) -> Result<(Vec<u8>, T)>,
    ) -> Result<(String, T, Vec<String>)> {
        let src = self.resolve_path(raw)?;
        let dst = self.write_target(output.unwrap_or(raw))?;
        let in_place = output.is_none() || canonicalize_existing_ancestor(&src) == dst.canonical;
        if in_place && output.is_some() {
            self.write_target(raw)?;
        }
        let stamp = FileStamp::capture(&src);
        let wb = open(&src)?;
        let lock = dst.write_lock();
        let _guard = lock
            .try_lock()
            .map_err(|_| OpsError::Conflict("another write is in progress".into()))?;
        let (bytes, outcome) = apply(&wb)?;
        // Rewriting the same bytes in place would change only the file's stamp.
        if in_place && bytes == wb.source_bytes() {
            return Ok((shown(&dst.raw_path), outcome, vec![]));
        }
        dst.recheck()?;
        if in_place {
            if stamp.is_none()
                || stamp != FileStamp::capture(&dst.raw_path)
                || !matches_source(&dst.raw_path, wb.source_bytes())?
            {
                return Err(changed());
            }
        } else {
            dst.check_not_same_file(&src)?;
        }
        write_atomic_no_follow(&dst.raw_path, &bytes)?;
        let mut warnings = dst.refresh();
        if is_macro_format_mismatch(Some(&src), &dst.raw_path) {
            warnings.push("Saving .xlsm as .xlsx can lose macros".into())
        }
        Ok((shown(&dst.raw_path), outcome, warnings))
    }
}

fn changed() -> OpsError {
    OpsError::Conflict("workbook changed on disk, reload or save to another path".into())
}

fn matches_source(path: &Path, source: &[u8]) -> Result<bool> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            changed()
        } else {
            e.into()
        }
    })?;
    let mut buf = [0u8; 16384];
    for chunk in source.chunks(buf.len()) {
        let data = &mut buf[..chunk.len()];
        if let Err(e) = file.read_exact(data) {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                return Ok(false);
            }
            return Err(e.into());
        }
        if data != chunk {
            return Ok(false);
        }
    }
    Ok(file.read(&mut buf)? == 0)
}

#[derive(Debug)]
pub struct WriteTarget {
    pub raw_path: PathBuf,
    pub canonical: PathBuf,
    scope: PathScope,
}

impl WriteTarget {
    /// Pass a resolved input path. Identity checks also catch hard links.
    pub fn check_not_same_file(&self, src: &Path) -> Result<()> {
        if self.raw_path.try_exists()? && same_file::is_same_file(src, &self.raw_path)? {
            return Err(OpsError::Forbidden(
                "output aliases the input workbook".into(),
            ));
        }
        Ok(())
    }

    pub fn write_lock(&self) -> Arc<Mutex<()>> {
        let mut map = self.scope.locks.0.lock().unwrap();
        map.retain(|_, lock| lock.strong_count() > 0);
        let entry = map.entry(self.canonical.clone()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lock = Arc::default();
            *entry = Arc::downgrade(&lock);
            lock
        })
    }

    fn refresh(&self) -> Vec<String> {
        use crate::index::{default_db_path, XlsxIndex};
        if default_db_path().is_file()
            && XlsxIndex::open_default()
                .and_then(|db| db.reindex_if_tracked(&self.scope, &self.raw_path))
                .is_err()
        {
            return vec!["Workbook saved, but the search index could not be refreshed".into()];
        }
        vec![]
    }
    fn recheck(&self) -> Result<()> {
        if self.scope.write_target(&self.raw_path)?.canonical != self.canonical {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct NewResult {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub output: String,
}

pub fn new_workbook(dst: &WriteTarget) -> Result<NewResult> {
    let lock = dst.write_lock();
    let _guard = lock
        .try_lock()
        .map_err(|_| OpsError::Conflict("another write is in progress".into()))?;
    let wb = XlsxWorkbook::create_blank()?;
    dst.recheck()?;
    create_exclusive(dst, wb.source_bytes())?;
    Ok(NewResult {
        warnings: dst.refresh(),
        output: shown(&dst.raw_path),
    })
}

fn create_exclusive(dst: &WriteTarget, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst.raw_path)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        use same_file::Handle;
        if let (Ok(created), Ok(current)) =
            (Handle::from_file(file), Handle::from_path(&dst.raw_path))
        {
            if created == current {
                let _ = fs::remove_file(&dst.raw_path);
            }
        }
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_scope_and_export_identity() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let scope = PathScope::new(Some(root.path()))?;
        let sub = root.path().join("sub");
        fs::create_dir(&sub)?;
        let src = root.path().join("input.xlsx");
        fs::write(&src, [])?;
        assert_eq!(scope.resolve_dir(".")?, root.path().canonicalize()?);
        assert_eq!(scope.resolve_dir("sub/")?, sub.canonicalize()?);
        for path in ["..", "missing", "input.xlsx", ""] {
            assert!(scope.resolve_dir(path).is_err(), "{path}");
        }
        fs::hard_link(&src, sub.join("alias.xlsx"))?;
        for path in ["input.xlsx", "sub/alias.xlsx"] {
            assert!(matches!(
                scope.resolve_write(path)?.check_not_same_file(&src),
                Err(OpsError::Forbidden(_))
            ));
        }
        scope
            .resolve_write("sub/out.csv")?
            .check_not_same_file(&src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sub, root.path().join("link"))?;
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd.exe")
            .current_dir(root.path())
            .args(["/D", "/C", "mklink", "/J", "link", "sub"])
            .output()?
            .status
            .success());
        for path in ["link", "link/"] {
            assert!(scope.resolve_dir(path).is_err());
        }
        Ok(())
    }

    #[test]
    fn scoped_write_errors_keep_their_order() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let scope = PathScope::new(Some(root.path()))?;
        fs::create_dir(root.path().join("sub"))?;
        let refused = |raw: &str| match scope.resolve_write(raw) {
            Err(OpsError::Forbidden(m)) => m,
            other => panic!("{raw}: {:?}", other.map(|t| t.raw_path)),
        };
        let file_rule = "output requires a regular file and unlinked parent directories";
        assert_eq!(refused("../out.xlsx"), "path is outside --root");
        assert_eq!(
            refused("sub/../out.xlsx"),
            "parent traversal in scoped path"
        );
        assert_eq!(refused("missing/out.xlsx"), file_rule);
        assert_eq!(refused("sub/out.xlsx/"), file_rule);
        assert!(scope.resolve_write("sub/out.xlsx").is_ok());
        let unscoped = PathScope::default();
        assert_eq!(unscoped.resolve("../x.xlsx")?, Path::new("../x.xlsx"));
        Ok(())
    }

    #[test]
    fn macro_extension_warning_is_directional() {
        let macros = Path::new("budget.XlsM");
        let plain = Path::new("budget.XLSX");
        assert!(is_macro_format_mismatch(Some(macros), plain));
        assert!(!is_macro_format_mismatch(Some(plain), macros));
        assert!(!is_macro_format_mismatch(Some(macros), macros));
        assert!(!is_macro_format_mismatch(None, plain));
    }
}
