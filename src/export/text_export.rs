//! Text interchange uses the masked session grid. Imports only *plan* edits.
use super::{save, PathScope, WorkbookSession};
use crate::ops::{formula_text, plain};
use anyhow::{ensure, Context, Result};
use bitefoundry_xlsx::*;
use std::fmt::Write;

const MAX_CELLS: u64 = 1_000_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Values {
    #[default]
    ValuesDisplay,
    RawValues,
    Formulas,
}

#[derive(Debug, Clone, Copy)]
pub struct TextOptions {
    pub values: Values,
    pub include_hidden: bool,
    pub delimiter: u8,
    pub escape_formulas: bool,
    /// Markdown only. Otherwise use worksheet column letters.
    pub first_row_header: bool,
}
impl Default for TextOptions {
    fn default() -> Self {
        Self {
            values: Values::ValuesDisplay,
            include_hidden: false,
            delimiter: b',',
            escape_formulas: true,
            first_row_header: false,
        }
    }
}

fn dangerous(s: &str) -> bool {
    for c in s.chars() {
        if matches!(c, '\t' | '\r' | '\n') {
            return true;
        }
        if !c.is_whitespace() && !c.is_control() {
            return matches!(c, '=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠');
        }
    }
    false
}

fn field(cell: &CellData, mode: Values) -> (String, bool) {
    if mode == Values::Formulas && !cell.formula_hidden {
        if let Some(f) = &cell.formula {
            return (formula_text(f), false);
        }
    }
    let s = if mode == Values::RawValues {
        plain(&cell.value)
    } else {
        cell.display.clone()
    };
    // A number format can add a literal formula prefix to a genuine number.
    let numeric = matches!(cell.value, CellValue::Number(n) if n.is_finite() && n.to_string() == s);
    (s, numeric)
}

fn delimited(out: &mut String, s: &str, num: bool, opts: TextOptions) {
    let escape = opts.escape_formulas && !num && dangerous(s);
    // csv's Necessary strategy doesn't force quotes around neutralized fields.
    if escape || s.contains([opts.delimiter as char, '"', '\n', '\r']) {
        out.push('"');
        if escape {
            out.push('\'')
        }
        out.push_str(&s.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(s)
    }
}

fn md(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], "<br>")
}

pub fn render_text(
    book: &WorkbookSession,
    id: u32,
    range: CellRange,
    opts: TextOptions,
    markdown: bool,
) -> Result<String> {
    ensure!(
        (1..=MAX_CELLS).contains(&range.cell_count()),
        "select a valid range of at most 1,000,000 cells"
    );
    ensure!(
        markdown || matches!(opts.delimiter, b',' | b'\t'),
        "expected comma or tab"
    );
    let grid = book.active_grid(id).context("sheet is not visible")?;
    let view = book
        .view_meta()
        .sheets
        .into_iter()
        .find(|s| s.sheet_id == id)
        .context("unknown sheet")?;
    let cols: Vec<_> = (range.start.col..=range.end.col)
        .filter(|c| opts.include_hidden || !view.hidden_cols.contains(c))
        .collect();
    ensure!(!cols.is_empty(), "no visible columns");
    let mut numeric = vec![None; cols.len()];
    let mut out = String::new();
    let mut header = String::new();
    let mut first = true;
    for row in range.start.row..=range.end.row {
        if !opts.include_hidden && view.hidden_rows.contains(&row) {
            continue;
        }
        let is_header = markdown && first && opts.first_row_header;
        let line = if is_header { &mut header } else { &mut out };
        if markdown {
            line.push('|')
        }
        for (i, &col) in cols.iter().enumerate() {
            let cell = grid.cells.get(&(row, col)).filter(|_| {
                !view.merges.iter().any(|m| {
                    (m.start.row..=m.end.row).contains(&row)
                        && (m.start.col..=m.end.col).contains(&col)
                        && m.start != CellCoord { row, col }
                })
            });
            let (s, num) = cell.map(|c| field(c, opts.values)).unwrap_or_default();
            if markdown {
                if !is_header && !s.is_empty() {
                    numeric[i] = Some(
                        numeric[i].unwrap_or(true)
                            && cell.is_some_and(|c| matches!(c.value, CellValue::Number(_))),
                    )
                }
                write!(line, " {} |", md(&s))?;
            } else {
                if i > 0 {
                    line.push(opts.delimiter as char)
                }
                if cols.len() == 1 && s.is_empty() {
                    line.push_str("\"\"")
                } else {
                    delimited(line, &s, num, opts)
                }
            }
        }
        first = false;
        line.push('\n');
    }
    ensure!(!first, "no visible rows");
    if !markdown {
        return Ok(out);
    }
    if !opts.first_row_header {
        header.push('|');
        for c in cols {
            write!(header, " {} |", col_to_letters(c))?
        }
        header.push('\n');
    }
    header.push('|');
    for n in numeric {
        header.push_str(if n == Some(true) { " ---: |" } else { " --- |" })
    }
    header.push('\n');
    Ok(header + &out)
}

pub fn export_text(
    scope: &PathScope,
    book: &WorkbookSession,
    path: &str,
    overwrite: bool,
    text: &str,
) -> Result<()> {
    save(scope, book, path, overwrite, text.as_bytes())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    #[default]
    Auto,
    Text,
    Number,
    Date,
}

#[derive(Debug, Default, Clone)]
pub struct ImportOptions {
    pub delimiter: Option<u8>,
    pub columns: Vec<ColumnType>,
}

fn reader(bytes: &[u8], d: u8) -> csv::Reader<&[u8]> {
    // csv-core strips one initial UTF-8 BOM before parsing the opening quote.
    csv::ReaderBuilder::new()
        .delimiter(d)
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes)
}
pub fn detect_delimiter(bytes: &[u8]) -> u8 {
    (*b";\t,")
        .into_iter()
        .max_by_key(|&d| {
            let widths: Vec<_> = reader(bytes, d)
                .byte_records()
                .take(12)
                .flatten()
                .map(|r| r.len())
                .collect();
            let width = widths.first().copied().unwrap_or(0);
            (
                width > 1,
                widths.iter().filter(|&&w| w == width).count(),
                width,
            )
        })
        .unwrap()
}

fn date(s: &str, epoch: bool) -> Result<f64> {
    // Invert the engine formatter, including serial 60 and the 1904 epoch.
    let mut lo = 0;
    let mut hi = 3_000_000;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if format_excel_date(mid as f64, epoch).is_some_and(|d| d.as_str() < s) {
            lo = mid + 1
        } else {
            hi = mid
        }
    }
    ensure!(
        format_excel_date(lo as f64, epoch).as_deref() == Some(s) && s != "1900-01-00",
        "expected YYYY-MM-DD"
    );
    Ok(lo as f64)
}

fn parse_field(raw: &str, kind: ColumnType, epoch: bool) -> Result<EditValue> {
    if raw.is_empty() {
        return Ok(EditValue::Empty);
    }
    let s = raw.trim();
    let digits = s.trim_start_matches(['+', '-']);
    if s.starts_with('=')
        || kind == ColumnType::Text
        || (kind == ColumnType::Auto
            && (digits.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
                && digits.starts_with('0')
                || digits.bytes().filter(u8::is_ascii_digit).count() > 15))
    {
        return Ok(EditValue::Text(raw.to_owned()));
    }
    match kind {
        ColumnType::Date => Ok(EditValue::Number(date(s, epoch)?)),
        ColumnType::Number => {
            let n = s.parse::<f64>()?;
            ensure!(n.is_finite(), "expected finite number");
            Ok(EditValue::Number(n))
        }
        _ => Ok(EditValue::parse_user_input(raw)),
    }
}

pub fn import_preview(
    bytes: &[u8],
    opts: &ImportOptions,
    epoch: bool,
    limit: usize,
) -> Result<Vec<Vec<EditValue>>> {
    let d = opts.delimiter.unwrap_or_else(|| detect_delimiter(bytes));
    ensure!(matches!(d, b',' | b'\t' | b';'), "invalid delimiter");
    let mut count = 0;
    reader(bytes, d)
        .records()
        .take(limit)
        .enumerate()
        .map(|(i, r)| {
            let r = r?;
            count += r.len() as u64;
            ensure!(
                count <= MAX_CELLS && r.len() <= CellCoord::MAX_COL as usize,
                "CSV exceeds import limits"
            );
            r.iter()
                .enumerate()
                .map(|(j, s)| {
                    parse_field(s, opts.columns.get(j).copied().unwrap_or_default(), epoch)
                        .with_context(|| format!("CSV row {}, column {}", i + 1, j + 1))
                })
                .collect()
        })
        .collect()
}

/// A new sheet starts at A1. Pass the returned batch through validation and apply it once.
pub fn import_edits(
    book: &WorkbookSession,
    bytes: &[u8],
    opts: &ImportOptions,
    new_sheet: Option<String>,
) -> Result<Vec<XlsxEdit>> {
    let mut edits = Vec::new();
    let (sheet_id, anchor) = if let Some(name) = new_sheet {
        let id = book.next_sheet_id();
        edits.push(XlsxEdit::Sheet(SheetEdit::Add {
            name,
            after_sheet_id: None,
            sheet_id: Some(id),
        }));
        (id, CellCoord { row: 1, col: 1 })
    } else {
        (
            book.position.active_sheet_id,
            book.position.selection.active,
        )
    };
    let data = import_preview(bytes, opts, book.date1904(), usize::MAX)?;
    ensure!(
        !data.is_empty() && anchor.is_valid(),
        "empty CSV or invalid anchor"
    );
    for (i, row) in data.into_iter().enumerate() {
        for (j, value) in row.into_iter().enumerate() {
            let coord = CellCoord::new(anchor.row + i as u32, anchor.col + j as u32)
                .context("CSV extends beyond sheet")?;
            if opts.columns.get(j) == Some(&ColumnType::Date)
                && matches!(value, EditValue::Number(_))
            {
                edits.push(XlsxEdit::Format {
                    sheet_id,
                    range: CellRange::single(coord),
                    patch: StylePatch {
                        num_fmt: PatchField::Set("yyyy-mm-dd".into()),
                        ..Default::default()
                    },
                });
            }
            edits.push(XlsxEdit::Set {
                sheet_id,
                coord,
                value,
            });
        }
    }
    Ok(edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn range(s: &str) -> CellRange {
        CellRange::parse(s).unwrap()
    }
    #[test]
    fn explicit_quotes_preserve_real_numbers_and_empty_columns() -> Result<()> {
        let mut book = WorkbookSession::blank()?;
        let sheet_id = book.position.active_sheet_id;
        let mut values = vec![EditValue::Number(-12.)];
        for s in [
            "-12",
            "=1+1",
            "\t=1",
            "＝1",
            "  +4",
            " \rtest",
            "@\"a\"",
            "－1",
            "＋1",
            "＠x",
            " \u{85} =cmd",
            "a,b",
        ] {
            values.push(EditValue::Text(s.into()))
        }
        let edits: Vec<_> = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| XlsxEdit::Set {
                sheet_id,
                coord: CellCoord::new(1, i as u32 + 1).unwrap(),
                value,
            })
            .collect();
        book.apply_edits(&edits, EditOptions::default(), book.position.clone())?;
        let opts = TextOptions::default();
        let csv = render_text(&book, sheet_id, range("A1:O1"), opts, false)?;
        assert_eq!(csv,"-12,\"'-12\",\"'=1+1\",\"'\t=1\",\"'＝1\",\"'  +4\",\"' \rtest\",\"'@\"\"a\"\"\",\"'－1\",\"'＋1\",\"'＠x\",\"' \u{85} =cmd\",\"a,b\",,\n");
        let tsv = TextOptions {
            delimiter: b'\t',
            ..opts
        };
        assert_eq!(
            render_text(&book, sheet_id, range("A1:C1"), tsv, false)?,
            "-12\t\"'-12\"\t\"'=1+1\"\n"
        );
        for markdown in [false, true] {
            assert!(render_text(&book, sheet_id, range("A1:B500001"), opts, markdown).is_err())
        }
        Ok(())
    }
    #[test]
    fn masked_and_formatted_fields() {
        let mut cell = CellData {
            coord: range("A1").start,
            value: CellValue::Number(-12.),
            display: "=cmd".into(),
            formula: Some("SECRET".into()),
            formula_hidden: true,
            style_index: None,
            num_fmt: None,
        };
        assert_eq!(field(&cell, Values::Formulas), ("=cmd".into(), false));
        assert_eq!(field(&cell, Values::RawValues), ("-12".into(), true));
        cell.formula_hidden = false;
        assert_eq!(field(&cell, Values::Formulas), ("=SECRET".into(), false));
        assert!(dangerous("\nplain"));
    }
    #[test]
    fn gfm_escape_numeric_header_and_merge() -> Result<()> {
        let mut book = WorkbookSession::blank()?;
        let sheet_id = book.position.active_sheet_id;
        let mut edits = import_edits(
            &book,
            b"City,Amount,Extra\n\"a|b\\c\nd\",12,\nmerged,,",
            &ImportOptions::default(),
            None,
        )?;
        edits.push(XlsxEdit::Merge(MergeEdit::Merge {
            sheet_id,
            range: range("A3:C3"),
            allow_data_loss: false,
        }));
        book.apply_edits(&edits, EditOptions::default(), book.position.clone())?;
        let opts = TextOptions {
            first_row_header: true,
            ..Default::default()
        };
        let s = render_text(&book, sheet_id, range("A1:C3"), opts, true)?;
        assert_eq!(s,"| City | Amount | Extra |\n| --- | ---: | --- |\n| a\\|b\\\\c<br>d | 12 |  |\n| merged |  |  |\n");
        assert!(render_text(
            &book,
            sheet_id,
            range("B2:C3"),
            TextOptions::default(),
            true
        )?
        .starts_with("| B | C |"));
        Ok(())
    }

    #[test]
    fn csv_bom_import_one_undo_and_literal_formula() -> Result<()> {
        use EditValue::*;
        let bytes = "\u{feff}\"0012\";1234567890123456;=SUM(A1);\"a\nb\";2024-02-29;12;".as_bytes();
        let opts = ImportOptions {
            delimiter: None,
            columns: vec![
                ColumnType::Auto,
                ColumnType::Auto,
                ColumnType::Number,
                ColumnType::Auto,
                ColumnType::Date,
                ColumnType::Text,
            ],
        };
        assert_eq!(detect_delimiter(bytes), b';');
        assert_eq!(detect_delimiter(b"1\t\"2,3\"\t4"), b'\t');
        let rows = import_preview(bytes, &opts, false, 10)?;
        assert_eq!(
            rows[0],
            [
                Text("0012".into()),
                Text("1234567890123456".into()),
                Text("=SUM(A1)".into()),
                Text("a\nb".into()),
                Number(45351.),
                Text("12".into()),
                Empty
            ]
        );
        assert_eq!(date("1904-01-01", true)?, 0.);
        assert!(date("2024-02-31", false).is_err());
        let mut book = WorkbookSession::blank()?;
        let id = book.next_sheet_id();
        let edits = import_edits(&book, bytes, &opts, Some("New".into()))?;
        book.apply_edits(&edits, EditOptions::default(), book.position.clone())?;
        let c = &book.active_grid(id).unwrap().cells[&(1, 3)];
        assert_eq!(c.value, CellValue::Text("=SUM(A1)".into()));
        assert!(c.formula.is_none());
        book.undo()?;
        assert!(book.active_grid(id).is_none());
        Ok(())
    }
}
