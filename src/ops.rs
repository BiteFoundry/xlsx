//! The single read/write path shared by the CLI, TUI, MCP and HTTP interfaces.

use std::{
    fmt,
    path::{Component, Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use bitefoundry_runtime::{canonicalize_existing_ancestor, strip_verbatim_prefix};
use bitefoundry_xlsx::{
    col_to_letters, CellCoord, CellRange, CellValue, EditValue, SetCellOutcome, SheetInfo,
    SheetTarget, WorkbookInfo, XlsxWorkbook,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
}

#[derive(Debug, Serialize)]
pub struct SetResult {
    pub output: String,
    #[serde(flatten)]
    pub outcome: SetCellOutcome,
}

/// Path as shown to users, without the Windows `\\?\` prefix that `--root` resolution adds.
fn shown(path: &Path) -> String {
    strip_verbatim_prefix(&path.display().to_string()).into_owned()
}

pub fn open(path: &Path) -> Result<XlsxWorkbook> {
    XlsxWorkbook::open(path).with_context(|| format!("cannot open {}", shown(path)))
}

/// Parses `address`, defaulting to the first worksheet when no sheet is named.
pub fn target(wb: &XlsxWorkbook, address: &str) -> Result<SheetTarget> {
    let first = wb.sheet_names().first().copied();
    Ok(SheetTarget::parse(address, first)?)
}

pub fn info(path: &Path) -> Result<WorkbookInfo> {
    Ok(open(path)?.info().clone())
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
    let target = target(&wb, address)?;
    let cells = wb
        .get_range(&target)?
        .into_iter()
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
    })
}

/// Edits one cell, recalculates dependents, and saves to `output` (or in place).
pub fn set(
    path: &Path,
    address: &str,
    value: EditValue,
    output: Option<&Path>,
) -> Result<SetResult> {
    let wb = open(path)?;
    let target = target(&wb, address)?;
    if !target.range.is_single() {
        bail!("set edits a single cell, got range {address:?}");
    }
    let dst = output.unwrap_or(path);
    let outcome = wb.set_cell_save(dst, &target.sheet, target.range.start, value)?;
    Ok(SetResult {
        output: shown(dst),
        outcome,
    })
}

/// Converts a JSON `value` (MCP / HTTP) into an edit; strings parse like CLI input.
pub fn edit_value(raw: &Value) -> Result<EditValue> {
    match raw {
        Value::Number(n) => n
            .as_f64()
            .map(EditValue::Number)
            .ok_or_else(|| anyhow!("value {n} is not representable as a number")),
        Value::Bool(b) => Ok(EditValue::Bool(*b)),
        Value::String(s) => Ok(EditValue::parse_user_input(s)),
        other => bail!("value must be a string, number or boolean, got {other}"),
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

/// A client path that resolves outside `--root`.
#[derive(Debug)]
pub struct OutsideRoot(pub String);

impl fmt::Display for OutsideRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "path {:?} is outside --root", self.0)
    }
}

impl std::error::Error for OutsideRoot {}

/// Optional `--root` containment for paths received over MCP and HTTP.
#[derive(Debug, Clone, Default)]
pub struct PathScope {
    root: Option<PathBuf>,
}

impl PathScope {
    pub fn new(root: Option<&Path>) -> Result<Self> {
        let root = root
            .map(|r| {
                std::fs::canonicalize(r)
                    .with_context(|| format!("--root {} is not accessible", r.display()))
            })
            .transpose()?;
        Ok(Self { root })
    }

    /// Without `--root` the path is used as given. With `--root`, relative paths start at the
    /// root and the resolved path (symlinks followed) must stay inside it.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, OutsideRoot> {
        let Some(root) = &self.root else {
            return Ok(PathBuf::from(raw));
        };
        let resolved = canonicalize_existing_ancestor(&root.join(raw));
        let escapes = resolved
            .components()
            .any(|c| matches!(c, Component::ParentDir));
        if escapes || !resolved.starts_with(root) {
            return Err(OutsideRoot(raw.to_string()));
        }
        Ok(resolved)
    }
}
