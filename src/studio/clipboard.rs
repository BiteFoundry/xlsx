//! Static clipboard interchange and one-batch paste planning.
use super::geom::CellSelection;
use crate::ops::WorkbookSession;
use anyhow::{bail, ensure, Context, Result};
use bitefoundry_html::dom::DomDocument;
use bitefoundry_xlsx::{
    coords::{transform_formula, TransformKind},
    xml_util::xml_escape_attr as escape,
    BorderEdge, BorderLineStyle, CellCoord, CellRange, CellValue, EditOptions, EditValue,
    HorizontalAlign, MergeEdit, PatchField, ResolvedStyle, StyleColor, StylePatch, VerticalAlign,
    XlsxEdit,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    hash::{BuildHasher, RandomState},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PasteSpecial {
    #[default]
    All,
    Values,
    Formulas,
    Formats,
    Transpose,
}

pub trait ClipboardIo {
    fn write_html_and_text(&mut self, html: &str, tsv: &str) -> Result<()>;
    fn read_html(&mut self) -> Result<String>;
    fn read_text(&mut self) -> Result<String>;
}

#[derive(Default)]
pub struct OsClipboard(Option<arboard::Clipboard>);

impl OsClipboard {
    fn handle(&mut self) -> Result<&mut arboard::Clipboard> {
        if self.0.is_none() && std::env::var_os("SSH_CONNECTION").is_none() {
            self.0 = arboard::Clipboard::new().ok();
        }
        self.0.as_mut().context("System clipboard unavailable")
    }
}

impl ClipboardIo for OsClipboard {
    fn write_html_and_text(&mut self, html: &str, tsv: &str) -> Result<()> {
        Ok(self.handle()?.set().html(html, Some(tsv))?)
    }
    fn read_html(&mut self) -> Result<String> {
        Ok(self.handle()?.get().html()?)
    }
    fn read_text(&mut self) -> Result<String> {
        Ok(self.handle()?.get_text()?)
    }
}

#[derive(Default)]
pub struct MemoryClipboard {
    pub html: Option<String>,
    pub text: Option<String>,
    pub headless: bool,
    pub read_failure: bool,
}
impl ClipboardIo for MemoryClipboard {
    fn write_html_and_text(&mut self, html: &str, tsv: &str) -> Result<()> {
        ensure!(!self.headless, "No clipboard");
        self.html = Some(html.into());
        self.text = Some(tsv.into());
        Ok(())
    }
    fn read_html(&mut self) -> Result<String> {
        ensure!(!self.read_failure && !self.headless, "Read failed");
        self.html.clone().context("No HTML")
    }
    fn read_text(&mut self) -> Result<String> {
        ensure!(!self.read_failure && !self.headless, "Read failed");
        self.text.clone().context("No text")
    }
}

const MAX_CELLS: u64 = 1_000_000;
const MAX_HTML: usize = 8 * 1024 * 1024;

fn check_size(rows: u64, cols: u64) -> Result<()> {
    ensure!(
        rows <= u64::from(CellCoord::MAX_ROW)
            && cols <= u64::from(CellCoord::MAX_COL)
            && rows
                .checked_mul(cols)
                .is_some_and(|n| (1..=MAX_CELLS).contains(&n)),
        "Select a smaller rectangle within the sheet (up to 1,000,000 cells)"
    );
    Ok(())
}

pub fn encode_tsv(rows: &[Vec<impl AsRef<str>>]) -> String {
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        for (j, cell) in row.iter().enumerate() {
            if j > 0 {
                out.push('\t');
            }
            let text = cell.as_ref();
            // A final one-cell empty record would otherwise look like a terminator.
            if text.contains(['\t', '\r', '\n', '"'])
                || (i + 1 == rows.len() && row.len() == 1 && text.is_empty())
            {
                out.push('"');
                out.push_str(&text.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(text);
            }
        }
    }
    out
}

// Visit borrowed fields twice so no row or cell storage is allocated before shape validation.
fn scan_tsv(text: &str, mut visit: impl FnMut(usize, &str, bool)) -> Result<(usize, usize)> {
    let mut row = 0;
    let mut col = 0;
    let mut width = 0;
    let mut bytes = text.bytes().enumerate().peekable();
    loop {
        let start = bytes.peek().map_or(text.len(), |v| v.0);
        let quoted = bytes.next_if(|v| v.1 == b'"').is_some();
        let mut inside = quoted;
        while let Some(&(_, b)) = bytes.peek() {
            if !inside && matches!(b, b'\t' | b'\n' | b'\r') {
                break;
            }
            bytes.next();
            if inside && b == b'"' && bytes.next_if(|v| v.1 == b'"').is_none() {
                inside = false;
            }
        }
        let end = bytes.peek().map_or(text.len(), |v| v.0);
        visit(row, &text[start..end], quoted && !inside);
        col += 1;
        width = width.max(col);
        match bytes.next() {
            None => break,
            Some((_, b'\t')) => continue,
            Some((_, b'\r')) => {
                bytes.next_if(|v| v.1 == b'\n');
            }
            _ => {}
        }
        if bytes.peek().is_none() {
            break;
        }
        col = 0;
        row += 1;
    }
    check_size((row + 1) as u64, width as u64)?;
    Ok((row + 1, width))
}

pub fn decode_tsv(text: &str) -> Result<Vec<Vec<String>>> {
    let (height, width) = scan_tsv(text, |_, _, _| {})?;
    let mut rows = vec![Vec::new(); height];
    scan_tsv(text, |i, s, quoted| {
        rows[i].push(if quoted && s.ends_with('"') {
            s[1..s.len() - 1].replace("\"\"", "\"")
        } else {
            s.into()
        });
    })?;
    for row in &mut rows {
        row.resize(width, String::new());
    }
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClipCell {
    pub value: CellValue,
    pub display: String,
    pub formula: Option<String>,
    pub style: Option<Arc<ResolvedStyle>>,
}

impl AsRef<str> for ClipCell {
    fn as_ref(&self) -> &str {
        &self.display
    }
}

impl ClipCell {
    fn external(display: String) -> Self {
        let value = if display.is_empty() {
            CellValue::Empty
        } else {
            CellValue::Text(display.clone())
        };
        Self {
            value,
            display,
            formula: None,
            style: None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ClipTable {
    pub cells: Vec<Vec<ClipCell>>,
    /// One-based, relative to the visible rectangle.
    pub merges: Vec<CellRange>,
}

impl ClipTable {
    pub fn from_tsv(text: &str) -> Result<Self> {
        Ok(Self {
            cells: decode_tsv(text)?
                .into_iter()
                .map(|row| row.into_iter().map(ClipCell::external).collect())
                .collect(),
            merges: vec![],
        })
    }
    pub fn tsv(&self) -> String {
        encode_tsv(&self.cells)
    }
}

fn css_color(color: &Option<StyleColor>) -> Option<String> {
    let StyleColor::Rgb(rgb) = color.as_ref()? else {
        return None;
    };
    let hex = rgb.get(rgb.len().saturating_sub(6)..)?;
    (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("#{hex}"))
}

fn css(s: &ResolvedStyle) -> String {
    let f = &s.font;
    let a = &s.alignment;
    let mut out = format!(
        "text-align:{:?};vertical-align:{:?};",
        a.horizontal, a.vertical
    )
    .to_lowercase()
    .replace("vertical-align:center", "vertical-align:middle");
    let quoted = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    if !f.name.is_empty() {
        let _ = write!(out, "font-family:\"{}\";", quoted(&f.name));
    }
    if f.size_pt > 0. {
        let _ = write!(out, "font-size:{}pt;", f.size_pt);
    }
    if f.bold {
        out.push_str("font-weight:bold;");
    }
    if f.italic {
        out.push_str("font-style:italic;");
    }
    if f.underline || f.strike {
        out.push_str("text-decoration:");
        if f.underline {
            out.push_str("underline ");
        }
        if f.strike {
            out.push_str("line-through");
        }
        out.push(';');
    }
    if a.wrap_text {
        out.push_str("white-space:pre-wrap;");
    }
    if let Some(c) = css_color(&f.color) {
        let _ = write!(out, "color:{c};");
    }
    if let Some(c) = css_color(&s.fill.fg_color) {
        let _ = write!(out, "background-color:{c};");
    }
    if let Some(n) = &s.num_fmt {
        let _ = write!(out, "mso-number-format:\"{}\";", quoted(n));
    }
    let b = &s.border;
    for (side, e) in [
        ("left", &b.left),
        ("right", &b.right),
        ("top", &b.top),
        ("bottom", &b.bottom),
    ] {
        use BorderLineStyle::*;
        let line = match e.style {
            None => continue,
            Medium => "2px solid",
            Thick => "3px solid",
            Double => "3px double",
            Dashed => "1px dashed",
            Dotted => "1px dotted",
            _ => "1px solid",
        };
        let color = css_color(&e.color).unwrap_or_default();
        let _ = write!(out, "border-{side}:{line} {color};");
    }
    out
}

fn parse_css(css: &str) -> ResolvedStyle {
    let mut s = ResolvedStyle::default();
    let color = |v: &str| {
        if let Some(rgb) = v.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
            let mut channels = rgb.split(',').map(|x| x.trim().parse::<u8>().ok());
            return Some(StyleColor::Rgb(format!(
                "FF{:02X}{:02X}{:02X}",
                channels.next()??,
                channels.next()??,
                channels.next()??
            )));
        }
        let hex = v.strip_prefix('#')?;
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(StyleColor::Rgb(format!(
                "FF{}",
                hex.to_ascii_uppercase()
                    .chars()
                    .flat_map(|ch| [ch, ch])
                    .collect::<String>()
            )));
        }
        (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| StyleColor::Rgb(format!("FF{}", hex.to_ascii_uppercase())))
    };
    // Number formats use semicolons between positive, negative, zero and text sections.
    let (mut quote, mut escaped) = (None, false);
    let declarations = css.split(|ch| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            _ if quote == Some(ch) => quote = None,
            ';' if quote.is_none() => return true,
            _ => {}
        }
        false
    });
    for (key, raw) in declarations.filter_map(|p| p.split_once(':')) {
        let raw = raw.trim();
        let string = || {
            raw.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(raw)
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
        };
        let lower = raw.to_lowercase();
        let v = lower.as_str();
        match key.trim().to_lowercase().as_str() {
            "font-family" => s.font.name = string(),
            "font-size" => {
                s.font.size_pt = v
                    .trim_end_matches("pt")
                    .parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite() && *x > 0.)
                    .unwrap_or_default()
            }
            "font-weight" => s.font.bold = matches!(v, "bold" | "700" | "800" | "900"),
            "font-style" => s.font.italic = v == "italic",
            "text-decoration" => {
                s.font.underline = v.contains("underline");
                s.font.strike = v.contains("line-through");
            }
            "white-space" => s.alignment.wrap_text = v == "pre-wrap",
            "color" => s.font.color = color(v),
            "background" | "background-color" => {
                s.fill.fg_color = color(v);
                s.fill.pattern = Some("solid".into());
            }
            "mso-number-format" | "numfmt" => s.num_fmt = Some(string()),
            "text-align" => {
                s.alignment.horizontal = match v {
                    "left" => HorizontalAlign::Left,
                    "center" => HorizontalAlign::Center,
                    "right" => HorizontalAlign::Right,
                    "justify" => HorizontalAlign::Justify,
                    _ => HorizontalAlign::General,
                }
            }
            "vertical-align" => {
                s.alignment.vertical = match v {
                    "top" => VerticalAlign::Top,
                    "middle" | "center" => VerticalAlign::Center,
                    "justify" => VerticalAlign::Justify,
                    _ => VerticalAlign::Bottom,
                }
            }
            k if k.starts_with("border") => {
                use BorderLineStyle::*;
                let style = if v.contains("double") {
                    Double
                } else if v.contains("dotted") {
                    Dotted
                } else if v.contains("dashed") {
                    Dashed
                } else if v.contains("none") {
                    None
                } else if v.contains("3px") {
                    Thick
                } else if v.contains("2px") {
                    Medium
                } else {
                    Thin
                };
                let edge = BorderEdge {
                    style,
                    color: v.split_whitespace().find_map(color),
                };
                let b = &mut s.border;
                for (side, e) in [
                    ("border-left", &mut b.left),
                    ("border-right", &mut b.right),
                    ("border-top", &mut b.top),
                    ("border-bottom", &mut b.bottom),
                ] {
                    if k == "border" || k == side {
                        *e = edge.clone();
                    }
                }
            }
            _ => {}
        }
    }
    s
}

pub fn encode_html_table(table: &ClipTable, marker: &str) -> String {
    let mut out = format!("<table data-bf-clip=\"{}\">", escape(marker));
    let mut spans = BTreeMap::new();
    for r in &table.merges {
        for row in r.start.row..=r.end.row {
            for col in r.start.col..=r.end.col {
                spans.insert(CellCoord { row, col }, r);
            }
        }
    }
    for (i, row) in table.cells.iter().enumerate() {
        out.push_str("<tr>");
        for (j, c) in row.iter().enumerate() {
            let coord = CellCoord {
                row: i as u32 + 1,
                col: j as u32 + 1,
            };
            if let Some(r) = spans.get(&coord) {
                if coord != r.start {
                    continue;
                }
                let _ = write!(
                    out,
                    "<td rowspan=\"{}\" colspan=\"{}\"",
                    r.end.row - coord.row + 1,
                    r.end.col - coord.col + 1
                );
            } else {
                out.push_str("<td");
            }
            if let Some(s) = &c.style {
                let _ = write!(out, " style=\"{}\"", escape(&css(s)));
            }
            out.push('>');
            out.push_str(&escape(&c.display).replace("&#10;", "<br>"));
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
    out
}

pub fn decode_html_table(html: &str) -> Result<ClipTable> {
    ensure!(html.len() <= MAX_HTML, "HTML exceeds 8 MiB");
    let mut doc = DomDocument::parse(html);
    let table = doc.query_selector("table").context("No table")?;
    let mut placements = Vec::new();
    // Exclusive end row of the last span in each column. No dense grid until all spans fit.
    let mut occupied = Vec::new();
    let mut height = 0;
    for (i, tr) in doc
        .query_selector_all_from(table, "tr")
        .into_iter()
        .filter(|&id| doc.ancestor_tag(id, "table") == Some(table))
        .enumerate()
    {
        let mut j = 0;
        height = height.max(i + 1);
        for &td in &doc.node(tr).unwrap().children {
            let Some(el) = doc.element(td) else { continue };
            if !matches!(el.tag.as_str(), "td" | "th") {
                continue;
            }
            while occupied.get(j).is_some_and(|&end| end > i) {
                j += 1;
            }
            let span = |key| el.get_attr(key).unwrap_or("1").trim().parse::<u64>();
            let (rows, cols) = (span("rowspan")?, span("colspan")?);
            check_size(rows, cols)?;
            let bottom = (i as u64).checked_add(rows).context("Row overflow")?;
            let right = (j as u64).checked_add(cols).context("Column overflow")?;
            height = height.max(bottom as usize);
            check_size(height as u64, right.max(occupied.len() as u64))?;
            let end = right as usize;
            if end > occupied.len() {
                occupied.resize(end, 0);
            }
            ensure!(
                occupied[j..end].iter().all(|&n| n <= i),
                "Overlapping table spans"
            );
            occupied[j..end].fill(bottom as usize);
            let start = CellCoord {
                row: i as u32 + 1,
                col: j as u32 + 1,
            };
            placements.push((
                td,
                CellRange {
                    start,
                    end: CellCoord {
                        row: bottom as u32,
                        col: right as u32,
                    },
                },
            ));
            j = end;
        }
    }
    check_size(height as u64, occupied.len() as u64)?;
    for br in doc.query_selector_all_from(table, "br") {
        doc.set_text_content(br, "\n");
    }
    let mut cells = vec![vec![ClipCell::external(String::new()); occupied.len()]; height];
    let mut merges = Vec::new();
    for (id, r) in placements {
        let mut c = ClipCell::external(doc.visible_text_content(id));
        c.style = doc.get_attr(id, "style").map(|s| Arc::new(parse_css(s)));
        cells[r.start.row as usize - 1][r.start.col as usize - 1] = c;
        if !r.is_single() {
            merges.push(r);
        }
    }
    Ok(ClipTable { cells, merges })
}

fn contains(r: CellRange, c: CellCoord) -> bool {
    (r.start.row..=r.end.row).contains(&c.row) && (r.start.col..=r.end.col).contains(&c.col)
}

fn rectangle(sel: &CellSelection) -> Result<CellRange> {
    let mut r = sel.range;
    for a in sel.all_ranges() {
        ensure!(a.is_valid(), "Select a valid range");
        r.start.row = r.start.row.min(a.start.row);
        r.start.col = r.start.col.min(a.start.col);
        r.end.row = r.end.row.max(a.end.row);
        r.end.col = r.end.col.max(a.end.col);
    }
    ensure!(r.cell_count() <= MAX_CELLS, "Select up to 1,000,000 cells");
    if !sel.additional.is_empty() {
        for row in r.start.row..=r.end.row {
            ensure!(
                (r.start.col..=r.end.col).all(|col| sel.contains(CellCoord { row, col })),
                "Copy each separate range individually"
            );
        }
    }
    Ok(r)
}

// The engine resolves a style from its index. Resolve once per index per batch.
fn cached_style(
    styles: &mut BTreeMap<Option<u32>, Arc<ResolvedStyle>>,
    session: &WorkbookSession,
    sheet_id: u32,
    coord: CellCoord,
    index: Option<u32>,
) -> Result<Arc<ResolvedStyle>> {
    if let std::collections::btree_map::Entry::Vacant(e) = styles.entry(index) {
        e.insert(Arc::new(session.cell_style(sheet_id, coord)?));
    }
    Ok(styles[&index].clone())
}

fn snapshot(
    session: &WorkbookSession,
    sheet_id: u32,
    r: CellRange,
) -> Result<(Vec<u32>, ClipTable)> {
    let grid = session
        .active_grid(sheet_id)
        .context("Source sheet unavailable")?;
    let hidden = session.hidden_row_reasons(sheet_id).filter;
    let visible: Vec<_> = (r.start.row..=r.end.row)
        .filter(|row| !hidden.contains(row))
        .collect();
    ensure!(!visible.is_empty(), "Select visible rows");
    let mut styles = BTreeMap::new();
    let mut cells = Vec::new();
    for &row in &visible {
        let mut line = Vec::new();
        for col in r.start.col..=r.end.col {
            let data = grid.cells.get(&(row, col));
            let index = data.and_then(|c| c.style_index);
            line.push(ClipCell {
                value: data.map_or(CellValue::Empty, |c| c.value.clone()),
                display: data.map_or_else(String::new, |c| c.display.clone()),
                formula: data
                    .filter(|c| !c.formula_hidden)
                    .and_then(|c| c.formula.clone()),
                style: Some(cached_style(
                    &mut styles,
                    session,
                    sheet_id,
                    CellCoord { row, col },
                    index,
                )?),
            });
        }
        cells.push(line);
    }
    let sheet = session
        .view_meta()
        .sheets
        .into_iter()
        .find(|s| s.sheet_id == sheet_id)
        .context("Missing source")?;
    let mut merges = Vec::new();
    for m in sheet.merges {
        if contains(r, m.start)
            && contains(r, m.end)
            && hidden.range(m.start.row..=m.end.row).next().is_none()
        {
            let relative = |c: CellCoord| CellCoord {
                row: visible.binary_search(&c.row).unwrap() as u32 + 1,
                col: c.col - r.start.col + 1,
            };
            merges.push(CellRange::new(relative(m.start), relative(m.end)));
        }
    }
    Ok((visible, ClipTable { cells, merges }))
}

#[derive(Debug)]
pub struct InternalClip {
    pub sheet_id: u32,
    pub range: CellRange,
    pub visible_rows: Vec<u32>,
    pub is_cut: bool,
    pub marker: String,
    pub tsv: String,
    pub html: String,
    pub table: ClipTable,
    explicit_move: bool,
    explicit_copy: bool,
}

impl InternalClip {
    pub fn capture(
        session: &WorkbookSession,
        sheet_id: u32,
        selection: &CellSelection,
        is_cut: bool,
    ) -> Result<Self> {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let range = rectangle(selection)?;
        let (visible_rows, table) = snapshot(session, sheet_id, range)?;
        let tsv = table.tsv();
        let marker = format!(
            "{}:{:016x}",
            GENERATION.fetch_add(1, Ordering::Relaxed),
            RandomState::new().hash_one(&tsv)
        );
        let html = encode_html_table(&table, &marker);
        Ok(Self {
            sheet_id,
            range,
            visible_rows,
            is_cut,
            marker,
            tsv,
            html,
            table,
            explicit_move: false,
            explicit_copy: false,
        })
    }

    /// Called only on explicit copy/cut. Return the escape sequence for the terminal writer.
    pub fn publish(&self, io: &mut dyn ClipboardIo, in_tmux: bool) -> Option<String> {
        io.write_html_and_text(&self.html, &self.tsv)
            .err()
            .map(|_| bitefoundry_tui_mouse::encode_osc52_with_tmux(&self.tsv, in_tmux))
    }

    pub fn cancel(&mut self) {
        self.is_cut = false;
        self.explicit_move = false;
        self.explicit_copy = false;
        self.marker.clear();
    }

    /// A cut still waiting to be moved, by Paste or by Move cut cells.
    pub fn has_pending_cut(&self) -> bool {
        self.is_cut || self.explicit_move
    }

    fn invalidate_read(&mut self) {
        self.explicit_move |= self.is_cut;
        self.explicit_copy |= !self.is_cut && !self.marker.is_empty();
        self.is_cut = false;
        self.marker.clear();
    }

    pub fn source_changed(&mut self, sheet_id: u32, range: CellRange) {
        let r = self.range;
        if (self.is_cut || self.explicit_move)
            && sheet_id == self.sheet_id
            && r.start.row <= range.end.row
            && r.end.row >= range.start.row
            && r.start.col <= range.end.col
            && r.end.col >= range.start.col
        {
            self.cancel();
        }
    }

    /// Use only on a deliberate internal move command, including after a failed OS read.
    pub fn paste_internal_move(
        &mut self,
        session: &mut WorkbookSession,
        opts: EditOptions,
    ) -> Result<()> {
        ensure!(
            self.has_pending_cut(),
            "No pending cut. Cut the source, then use Paste or Move cut cells"
        );
        if !snapshot(session, self.sheet_id, self.range)
            .is_ok_and(|(rows, t)| rows == self.visible_rows && t == self.table)
        {
            self.cancel();
            bail!("Source changed. Cut the source again");
        }
        let pos = session.position.clone();
        let dst = destination(session, &self.table, PasteSpecial::All)?;
        ensure!(
            self.visible_rows.len() as u32 == self.range.end.row - self.range.start.row + 1
                && dst.rows.len() == self.visible_rows.len()
                && dst.width == self.table.cells[0].len()
                && dst.rows.last().unwrap() - dst.rows[0] + 1 == dst.rows.len() as u32,
            "Move one contiguous rectangle, or copy visible cells instead"
        );
        session.move_range(
            self.sheet_id,
            self.range,
            pos.active_sheet_id,
            CellCoord {
                row: dst.rows[0],
                col: dst.col,
            },
            opts,
            pos,
        )?;
        // A planned move is consumed when the studio commits it.
        if session.paste_plan.is_none() {
            self.cancel();
        }
        Ok(())
    }

    pub fn paste_internal(
        &mut self,
        session: &mut WorkbookSession,
        mode: PasteSpecial,
        opts: EditOptions,
    ) -> Result<()> {
        ensure!(
            !self.marker.is_empty() || self.explicit_copy,
            "The clipboard changed. Copy the source again, or use Move cut cells for a pending cut"
        );
        if self.is_cut {
            ensure!(mode == PasteSpecial::All, "Cut supports only Paste All");
            return self.paste_internal_move(session, opts);
        }
        let edits = plan(session, &self.table, Some(self), mode)?;
        apply(session, edits, opts)
    }
}

/// A matching text flavor alone never authorizes a formula copy or destructive move.
pub fn paste(
    session: &mut WorkbookSession,
    io: &mut dyn ClipboardIo,
    mut internal: Option<&mut InternalClip>,
    mode: PasteSpecial,
    opts: EditOptions,
) -> Result<()> {
    let html = io.read_html().ok();
    if let (Some(clip), Some(h)) = (internal.as_deref_mut(), html.as_ref()) {
        if !clip.marker.is_empty()
            && h == &clip.html
            && h.contains(&format!("data-bf-clip=\"{}\"", clip.marker))
        {
            // The text flavor may have been replaced independently, or between reads.
            match io.read_text() {
                Ok(text) if text == clip.tsv => return clip.paste_internal(session, mode, opts),
                Ok(text) => return paste_tsv(session, &text, Some(clip), mode, opts),
                Err(_) => {
                    clip.invalidate_read();
                    let table = decode_html_table(h)?;
                    return apply(session, plan(session, &table, None, mode)?, opts);
                }
            }
        }
    }
    let table = html.as_deref().and_then(|h| decode_html_table(h).ok());
    let text = if table.is_none() {
        io.read_text().ok()
    } else {
        None
    };
    if let Some(clip) = internal {
        if html.is_none() && text.is_none() {
            clip.invalidate_read();
        } else {
            clip.cancel();
        }
    }
    let table = match table {
        Some(t) => t,
        None => ClipTable::from_tsv(&text.context(
            "No clipboard data. Use Paste copied cells or Move cut cells from the command palette",
        )?)?,
    };
    apply(session, plan(session, &table, None, mode)?, opts)
}

/// Terminal paste is always external, even when the text matches a previous copy.
pub fn paste_tsv(
    session: &mut WorkbookSession,
    text: &str,
    internal: Option<&mut InternalClip>,
    mode: PasteSpecial,
    opts: EditOptions,
) -> Result<()> {
    if let Some(c) = internal {
        c.cancel();
    }
    apply(
        session,
        plan(session, &ClipTable::from_tsv(text)?, None, mode)?,
        opts,
    )
}

fn apply(session: &mut WorkbookSession, edits: Vec<XlsxEdit>, opts: EditOptions) -> Result<()> {
    ensure!(!edits.is_empty(), "No matching cells to paste");
    session.apply_edits(&edits, opts, session.position.clone())?;
    Ok(())
}

struct Destination {
    rows: Vec<u32>,
    col: u32,
    width: usize,
    tile_rows: usize,
    tile_cols: usize,
}

fn destination(
    session: &WorkbookSession,
    table: &ClipTable,
    mode: PasteSpecial,
) -> Result<Destination> {
    let pos = &session.position;
    let r = rectangle(&pos.selection)?;
    let hidden = session.hidden_row_reasons(pos.active_sheet_id).filter;
    let (mut h, mut w) = (table.cells.len(), table.cells[0].len());
    if mode == PasteSpecial::Transpose {
        std::mem::swap(&mut h, &mut w);
    }
    check_size(h as u64, w as u64)?;
    let col = r.start.col;
    let required_col = u64::from(col) + w as u64 - 1;
    ensure!(
        required_col <= u64::from(CellCoord::MAX_COL),
        "Paste exceeds the last column from {}",
        r.start
    );
    let visible = || (r.start.row..=CellCoord::MAX_ROW).filter(|row| !hidden.contains(row));
    let required_row = visible()
        .nth(h - 1)
        .with_context(|| format!("Not enough visible rows from {}", r.start))?;
    let (height, width) = if r.is_single() {
        (h, w)
    } else {
        (
            (r.end.row - r.start.row + 1) as usize - hidden.range(r.start.row..=r.end.row).count(),
            (r.end.col - col + 1) as usize,
        )
    };
    check_size(height as u64, width as u64)?;
    ensure!(
        height.is_multiple_of(h) && width.is_multiple_of(w),
        "Select {}:{} or a whole multiple of that range",
        r.start,
        CellCoord {
            row: required_row,
            col: required_col as u32
        }
    );
    Ok(Destination {
        rows: visible().take(height).collect(),
        col,
        width,
        tile_rows: h,
        tile_cols: w,
    })
}

fn style_patch(s: &ResolvedStyle) -> StylePatch {
    use PatchField::{Clear, Keep, Set};
    let f = &s.font;
    let a = &s.alignment;
    StylePatch {
        num_fmt: s.num_fmt.clone().map_or(Clear, Set),
        font_name: if f.name.is_empty() {
            Keep
        } else {
            Set(f.name.clone())
        },
        font_size_pt: if f.size_pt > 0. { Set(f.size_pt) } else { Keep },
        bold: Set(f.bold),
        italic: Set(f.italic),
        underline: Set(f.underline),
        strike: Set(f.strike),
        font_color: f.color.clone().map_or(Clear, Set),
        fill_color: s.fill.fg_color.clone().map_or(Clear, Set),
        border_left: Set(s.border.left.clone()),
        border_right: Set(s.border.right.clone()),
        border_top: Set(s.border.top.clone()),
        border_bottom: Set(s.border.bottom.clone()),
        horizontal: Set(a.horizontal),
        vertical: Set(a.vertical),
        wrap_text: Set(a.wrap_text),
        indent: Set(a.indent),
        text_rotation: Set(a.text_rotation),
        ..Default::default()
    }
}

fn literal(v: &CellValue) -> EditValue {
    match v {
        CellValue::Empty => EditValue::Empty,
        CellValue::Text(s) => EditValue::Text(s.clone()),
        CellValue::Number(n) => EditValue::Number(*n),
        CellValue::Bool(b) => EditValue::Bool(*b),
        CellValue::Error(e) => EditValue::Error(e.clone()),
    }
}

pub(crate) fn plan(
    session: &WorkbookSession,
    table: &ClipTable,
    internal: Option<&InternalClip>,
    mode: PasteSpecial,
) -> Result<Vec<XlsxEdit>> {
    let sheet_id = session.position.active_sheet_id;
    let d = destination(session, table, mode)?;
    let view = session.view_meta();
    let sheet = view
        .sheets
        .iter()
        .find(|s| s.sheet_id == sheet_id)
        .context("Destination sheet unavailable")?;
    let sheets: Vec<_> = view.sheets.iter().map(|s| s.name.clone()).collect();
    let origin = internal
        .and_then(|clip| view.sheets.iter().find(|s| s.sheet_id == clip.sheet_id))
        .unwrap_or(sheet);
    let transpose = mode == PasteSpecial::Transpose;
    let map = |i, j| if transpose { (j, i) } else { (i, j) };
    let mut edits = Vec::new();
    let mut merges = BTreeMap::new();
    if matches!(mode, PasteSpecial::All | PasteSpecial::Transpose) {
        for i in (0..d.rows.len()).step_by(d.tile_rows) {
            for j in (0..d.width).step_by(d.tile_cols) {
                for m in &table.merges {
                    let dest = |c: CellCoord| {
                        let (y, x) = map(c.row as usize - 1, c.col as usize - 1);
                        CellCoord {
                            row: d.rows[i + y],
                            col: d.col + (j + x) as u32,
                        }
                    };
                    let r = CellRange::new(dest(m.start), dest(m.end));
                    ensure!(
                        r.cell_count() == m.cell_count(),
                        "Merge crosses a filtered row at {}",
                        r.start
                    );
                    merges.insert(r.start, r);
                }
            }
        }
    }
    let mut covered = BTreeSet::new();
    for r in &sheet.merges {
        let row = d.rows.partition_point(|&n| n < r.start.row);
        if d.rows.get(row).is_some_and(|&n| n <= r.end.row)
            && r.end.col >= d.col
            && r.start.col < d.col + d.width as u32
        {
            ensure!(
                merges.remove(&r.start) == Some(*r),
                "Unmerge {} before pasting",
                r.start
            );
            for y in r.start.row..=r.end.row {
                for x in r.start.col..=r.end.col {
                    let c = CellCoord { row: y, col: x };
                    if c != r.start {
                        covered.insert(c);
                    }
                }
            }
        }
    }
    let arrays = session.array_ranges(sheet_id);
    let grid = session
        .active_grid(sheet_id)
        .context("Open a visible destination sheet")?;
    let mut styles = BTreeMap::new();
    for (i, &row) in d.rows.iter().enumerate() {
        for j in 0..d.width {
            let coord = CellCoord {
                row,
                col: d.col + j as u32,
            };
            if covered.contains(&coord) {
                continue;
            }
            let (y, x) = map(i % d.tile_rows, j % d.tile_cols);
            let c = &table.cells[y][x];
            if mode != PasteSpecial::Formats {
                let value = if let Some((src, formula)) = internal
                    .filter(|_| mode != PasteSpecial::Values)
                    .zip(c.formula.as_ref())
                {
                    let kind = TransformKind::CopyOffset {
                        row_delta: i64::from(row) - i64::from(src.visible_rows[y]),
                        col_delta: i64::from(coord.col) - i64::from(src.range.start.col + x as u32),
                    };
                    EditValue::Formula(transform_formula(formula, &origin.name, &sheets, &kind))
                } else if mode == PasteSpecial::Formulas {
                    let Some(f) = c.display.strip_prefix('=').filter(|_| internal.is_none()) else {
                        continue;
                    };
                    EditValue::Formula(f.into())
                } else {
                    literal(&c.value)
                };
                ensure!(
                    !arrays.iter().any(|(_, r, _)| contains(*r, coord)),
                    "Cannot overwrite array at {coord}"
                );
                edits.push(XlsxEdit::Set {
                    sheet_id,
                    coord,
                    value,
                });
            }
            if !matches!(mode, PasteSpecial::Formulas | PasteSpecial::Values) {
                if let Some(style) = &c.style {
                    // Keep plain copies on the engine's batched Set path when formats already match.
                    let index = grid
                        .cells
                        .get(&(row, coord.col))
                        .and_then(|c| c.style_index);
                    if mode != PasteSpecial::Formats
                        && **style == *cached_style(&mut styles, session, sheet_id, coord, index)?
                    {
                        continue;
                    }
                    edits.push(XlsxEdit::Format {
                        sheet_id,
                        range: CellRange::single(coord),
                        patch: style_patch(style),
                    });
                }
            }
        }
    }
    edits.extend(merges.into_values().map(|range| {
        XlsxEdit::Merge(MergeEdit::Merge {
            sheet_id,
            range,
            allow_data_loss: false,
        })
    }));
    Ok(edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::geom::A1;
    use bitefoundry_xlsx::{AxisEdit, FilterColumnRule, FilterEdit, FilterOwner, SheetEdit};

    const OPT: EditOptions = EditOptions {
        strip_signatures: false,
        force_unprotect: false,
    };

    fn range(addr: &str) -> CellRange {
        CellRange::parse(addr).unwrap()
    }
    fn select(addr: &str) -> CellSelection {
        let range = range(addr);
        CellSelection {
            range,
            ..CellSelection::single(range.start)
        }
    }
    fn set(addr: &str, value: EditValue) -> XlsxEdit {
        XlsxEdit::Set {
            sheet_id: 1,
            coord: range(addr).start,
            value,
        }
    }
    fn session(edits: &[XlsxEdit]) -> Result<WorkbookSession> {
        let mut s = WorkbookSession::blank()?;
        s.apply_edits(edits, OPT, s.position.clone())?;
        Ok(s)
    }
    fn cell<'a>(s: &'a WorkbookSession, addr: &str) -> &'a bitefoundry_xlsx::CellData {
        let c = range(addr).start;
        &s.active_grid(1).unwrap().cells[&(c.row, c.col)]
    }
    fn dst(s: &mut WorkbookSession, addr: &str) {
        s.position.selection = select(addr);
    }

    #[test]
    fn explicit_copy_survives_other_reads_and_planned_move_stays_pending() -> Result<()> {
        let all = PasteSpecial::All;
        let mut s = session(&[set("A1", EditValue::Number(1.))])?;
        let mut copy = InternalClip::capture(&s, 1, &select("A1"), false)?;
        copy.invalidate_read();
        dst(&mut s, "B1");
        copy.paste_internal(&mut s, all, OPT)?;
        assert_eq!(cell(&s, "B1").value, CellValue::Number(1.));
        copy.cancel();
        assert!(copy.paste_internal(&mut s, all, OPT).is_err());
        let mut cut = InternalClip::capture(&s, 1, &select("A1"), true)?;
        cut.invalidate_read();
        assert!(cut.has_pending_cut() && cut.paste_internal(&mut s, all, OPT).is_err());
        dst(&mut s, "C1");
        s.paste_plan = Some(vec![]);
        cut.paste_internal_move(&mut s, OPT)?;
        assert!(cut.has_pending_cut(), "a planned move waits for its commit");
        s.paste_plan = None;
        cut.paste_internal_move(&mut s, OPT)?;
        assert!(!cut.has_pending_cut());
        assert_eq!(cell(&s, "C1").value, CellValue::Number(1.));
        Ok(())
    }

    #[test]
    fn u7_tsv_quotes_record_terminator_and_empty_last_column() -> Result<()> {
        assert_eq!(decode_tsv("a\t\n")?, [["a", ""]]);
        assert_eq!(decode_tsv("a\t\r\n")?, [["a", ""]]);
        assert_eq!(decode_tsv("a\n\n")?, [["a"], [""]]);
        assert_eq!(decode_tsv("a\tb\nc")?, [["a", "b"], ["c", ""]]);
        for text in [
            "a\t\"b\nc\"\r\nd\t\"e\"\"f\"",
            "\"a\rb\"\t\"한\t글\"",
            "a\r\n\"\"",
            "\"\"",
        ] {
            assert_eq!(encode_tsv(&decode_tsv(text)?), text);
        }
        assert!(decode_tsv(&"\t".repeat(CellCoord::MAX_COL as usize)).is_err());
        Ok(())
    }

    #[test]
    fn u7_static_html_preserves_spans_styles_and_escapes() -> Result<()> {
        let style = parse_css("mso-number-format:'0.00;[Red]-0.00;\"zero\"';color:rgb(1,2,3)");
        assert_eq!(style.num_fmt.as_deref(), Some("0.00;[Red]-0.00;\"zero\""));
        assert_eq!(style.font.color, Some(StyleColor::Rgb("FF010203".into())));
        assert_eq!(parse_css(&css(&style)), style);
        let table = decode_html_table(
            r#"<table><tr><th rowspan="2" colspan="2" style="font-family:Sans;font-size:12pt;font-weight:bold;color:#abcdef;background-color:#112233;border:1px dashed #112233;text-align:right;vertical-align:top;mso-number-format:0.00">a&amp;b<br>c<script>bad</script></th><td onclick="bad()">&lt;x&gt;</td></tr><tr><td>한글</td></tr></table>"#,
        )?;
        assert_eq!(table.merges, [range("A1:B2")]);
        assert_eq!(table.tsv(), "\"a&b\nc\"\t\t<x>\r\n\t\t한글");
        let html = encode_html_table(&table, "1:2");
        assert!(html.contains("data-bf-clip=\"1:2\""));
        assert!(!html.contains("bad"));
        let parsed = decode_html_table(&html)?;
        assert_eq!(parsed, table);
        assert_eq!(ClipTable::from_tsv(&parsed.tsv())?.tsv(), parsed.tsv());
        Ok(())
    }

    #[test]
    fn u7_bad_html_uses_tsv_without_span_expansion() -> Result<()> {
        for html in [
            format!(
                "<table><tr><td>bad</td></tr></table>{}",
                " ".repeat(MAX_HTML)
            ),
            "<table><tr><td>a<td rowspan=2>b<tr><td colspan=2>x</table>".into(),
            "<table><tr><td rowspan=18446744073709551615 colspan=2>x</table>".into(),
            "<table><tr><td rowspan=1001 colspan=1000>x</table>".into(),
            "<div>no table</div>".into(),
        ] {
            let mut s = WorkbookSession::blank()?;
            let mut io = MemoryClipboard {
                html: Some(html),
                text: Some("=1+2\t0012".into()),
                ..Default::default()
            };
            paste(&mut s, &mut io, None, PasteSpecial::All, OPT)?;
            assert_eq!(cell(&s, "A1").value, CellValue::Text("=1+2".into()));
            assert_eq!(cell(&s, "B1").value, CellValue::Text("0012".into()));
        }
        Ok(())
    }

    #[test]
    fn u7_external_formula_requires_explicit_formulas() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        paste_tsv(&mut s, "=1+2\tx", None, PasteSpecial::Values, OPT)?;
        assert_eq!(cell(&s, "A1").formula, None);
        paste_tsv(&mut s, "=1+2\ty", None, PasteSpecial::Formulas, OPT)?;
        assert_eq!(cell(&s, "A1").formula.as_deref(), Some("1+2"));
        assert_eq!(cell(&s, "B1").display, "x");
        Ok(())
    }

    #[test]
    fn u7_os_overwrite_same_text_and_tampered_marker_cannot_move() -> Result<()> {
        for change in 0..5 {
            let mut s = session(&[set("A1", EditValue::Formula("1+2".into()))])?;
            let mut clip = InternalClip::capture(&s, 1, &select("A1"), true)?;
            let mut io = MemoryClipboard::default();
            assert!(clip.publish(&mut io, false).is_none());
            assert_eq!(io.text.as_deref(), Some("3"));
            match change {
                0 => io.html = None,
                1 => {
                    io.html = None;
                    io.text = Some("outside".into());
                }
                2 => io.html = Some(clip.html.replace(">3</td>", ">4</td>")),
                4 => io.text = Some("new".into()),
                _ => io.html = Some(clip.html.replace(&clip.marker, "other")),
            }
            dst(&mut s, "B1");
            paste(&mut s, &mut io, Some(&mut clip), PasteSpecial::All, OPT)?;
            assert!(!clip.is_cut && clip.marker.is_empty());
            assert!(clip.paste_internal_move(&mut s, OPT).is_err());
            assert!(cell(&s, "A1").formula.is_some());
            assert_eq!(cell(&s, "B1").formula, None);
            assert_eq!(
                cell(&s, "B1").display,
                ["3", "outside", "4", "3", "new"][change]
            );
        }
        Ok(())
    }

    #[test]
    fn u7_headless_and_read_failure_need_explicit_move() -> Result<()> {
        for headless in [true, false] {
            let mut s = session(&[set("A1", EditValue::Number(7.))])?;
            let mut clip = InternalClip::capture(&s, 1, &select("A1"), true)?;
            let mut io = MemoryClipboard {
                headless,
                read_failure: true,
                ..Default::default()
            };
            assert_eq!(
                clip.publish(&mut io, true),
                headless.then(|| bitefoundry_tui_mouse::encode_osc52_with_tmux("7", true))
            );
            dst(&mut s, "C1");
            assert!(paste(&mut s, &mut io, Some(&mut clip), PasteSpecial::All, OPT).is_err());
            assert!(!clip.is_cut);
            assert_eq!(cell(&s, "A1").display, "7");
            clip.paste_internal_move(&mut s, OPT)?;
            assert_eq!(cell(&s, "C1").value, CellValue::Number(7.));
            assert!(clip.paste_internal_move(&mut s, OPT).is_err());
        }
        Ok(())
    }

    #[test]
    fn u7_overlap_move_is_atomic_and_only_consumed_on_success() -> Result<()> {
        let mut s = session(&[
            set("A1", EditValue::Number(1.)),
            set("B1", EditValue::Number(2.)),
            set("E1", EditValue::Formula("A1".into())),
        ])?;
        let mut clip = InternalClip::capture(&s, 1, &select("A1:B1"), true)?;
        let mut io = MemoryClipboard::default();
        clip.publish(&mut io, false);
        dst(&mut s, "XFD1");
        assert!(paste(&mut s, &mut io, Some(&mut clip), PasteSpecial::All, OPT).is_err());
        assert!(clip.is_cut);
        dst(&mut s, "B1");
        assert!(paste(&mut s, &mut io, Some(&mut clip), PasteSpecial::Values, OPT).is_err());
        paste(&mut s, &mut io, Some(&mut clip), PasteSpecial::All, OPT)?;
        assert_eq!(cell(&s, "B1").display, "1");
        assert_eq!(cell(&s, "C1").display, "2");
        assert_eq!(cell(&s, "E1").formula.as_deref(), Some("B1"));
        assert!(!clip.is_cut);
        assert!(s.undo()?);
        assert_eq!(cell(&s, "A1").display, "1");
        assert_eq!(cell(&s, "B1").display, "2");
        assert_eq!(cell(&s, "E1").formula.as_deref(), Some("A1"));
        Ok(())
    }

    #[test]
    fn u7_escape_changed_source_and_separate_areas() -> Result<()> {
        let mut s = session(&[set("A1", EditValue::Number(1.))])?;
        let mut sel = select("A1");
        sel.additional.push(range("C1"));
        assert!(InternalClip::capture(&s, 1, &sel, true).is_err());
        assert_eq!(sel.additional, [range("C1")]);
        sel.additional.push(range("B1"));
        let mut clip = InternalClip::capture(&s, 1, &sel, true)?;
        clip.cancel();
        assert!(clip.marker.is_empty() && !clip.is_cut);
        let mut clip = InternalClip::capture(&s, 1, &sel, true)?;
        apply(&mut s, vec![set("B1", EditValue::Number(2.))], OPT)?;
        dst(&mut s, "A3");
        assert!(clip.paste_internal_move(&mut s, OPT).is_err());
        assert!(!clip.is_cut);
        assert_eq!(cell(&s, "A1").display, "1");
        let mut clip = InternalClip::capture(&s, 1, &sel, true)?;
        clip.source_changed(1, range("C1:D3"));
        assert!(!clip.is_cut);
        Ok(())
    }

    #[test]
    fn u7_typed_values_keep_format_formats_keep_contents() -> Result<()> {
        let bold = |a| XlsxEdit::Format {
            sheet_id: 1,
            range: range(a),
            patch: StylePatch {
                bold: PatchField::Set(true),
                ..Default::default()
            },
        };
        let mut s = session(&[
            set("A1", EditValue::Error("#N/A".into())),
            set("B1", EditValue::Bool(true)),
            set("C1", EditValue::Text("0012".into())),
            set("D1", EditValue::Formula("2+2".into())),
            bold("A2:D2"),
        ])?;
        let mut clip = InternalClip::capture(&s, 1, &select("A1:D1"), false)?;
        dst(&mut s, "A2");
        let edits = plan(&s, &clip.table, Some(&clip), PasteSpecial::Values)?;
        assert!(matches!(&edits[0],XlsxEdit::Set{value:EditValue::Error(e),..} if e=="#N/A"));
        clip.paste_internal(&mut s, PasteSpecial::Values, OPT)?;
        assert_eq!(cell(&s, "A2").value, CellValue::Error("#N/A".into()));
        assert_eq!(cell(&s, "B2").value, CellValue::Bool(true));
        assert_eq!(cell(&s, "C2").value, CellValue::Text("0012".into()));
        assert_eq!(cell(&s, "D2").value, CellValue::Number(4.));
        assert!(s.cell_style(1, range("D2").start)?.font.bold);
        clip.paste_internal(&mut s, PasteSpecial::Formulas, OPT)?;
        assert_eq!(cell(&s, "D2").formula.as_deref(), Some("2+2"));
        assert!(s.cell_style(1, range("D2").start)?.font.bold);
        clip.paste_internal(&mut s, PasteSpecial::Formats, OPT)?;
        assert!(!s.cell_style(1, range("D2").start)?.font.bold);
        assert_eq!(cell(&s, "D2").formula.as_deref(), Some("2+2"));
        Ok(())
    }

    #[test]
    fn u7_transpose_tiles_actual_offsets_bounds_and_shape() -> Result<()> {
        let mut s = session(&[
            set("A1", EditValue::Number(1.)),
            set("B1", EditValue::Formula("A1+$A$1".into())),
        ])?;
        let mut clip = InternalClip::capture(&s, 1, &select("A1:B1"), false)?;
        dst(&mut s, "D2:E5");
        clip.paste_internal(&mut s, PasteSpecial::Transpose, OPT)?;
        assert_eq!(cell(&s, "D3").formula.as_deref(), Some("C3+$A$1"));
        assert_eq!(cell(&s, "E5").formula.as_deref(), Some("D5+$A$1"));
        assert_eq!(cell(&s, "D4").display, "1");
        assert!(s.undo()?);
        dst(&mut s, "B3:D3");
        assert!(clip
            .paste_internal(&mut s, PasteSpecial::All, OPT)
            .unwrap_err()
            .to_string()
            .contains("B3:C3"));
        dst(&mut s, "A1:Z100000");
        assert!(clip
            .paste_internal(&mut s, PasteSpecial::Values, OPT)
            .is_err());
        dst(&mut s, "XFD1048576");
        assert!(clip
            .paste_internal(&mut s, PasteSpecial::Transpose, OPT)
            .is_err());
        Ok(())
    }

    #[test]
    fn u7_copy_paste_skips_only_filtered_rows() -> Result<()> {
        let owner = FilterOwner::Worksheet;
        let mut s = session(&[
            set("A1", EditValue::Text("key".into())),
            set("A2", EditValue::Text("yes".into())),
            set("A3", EditValue::Text("no".into())),
            set("A4", EditValue::Text("yes".into())),
            set("B2", EditValue::Number(2.)),
            set("B3", EditValue::Number(3.)),
            set("B4", EditValue::Number(4.)),
            XlsxEdit::Rows(AxisEdit::SetHidden {
                sheet_id: 1,
                start: 4,
                end: 4,
                hidden: true,
            }),
            XlsxEdit::Filter(FilterEdit::Toggle {
                sheet_id: 1,
                owner: owner.clone(),
                range: range("A1:B4"),
            }),
            XlsxEdit::Filter(FilterEdit::SetColumn {
                sheet_id: 1,
                owner,
                col_offset: 0,
                rule: FilterColumnRule::Values {
                    values: vec!["yes".into()],
                    include_blank: false,
                },
            }),
        ])?;
        let mut clip = InternalClip::capture(&s, 1, &select("B2:B4"), false)?;
        assert_eq!(clip.visible_rows, [2, 4]);
        dst(&mut s, "C2");
        clip.paste_internal(&mut s, PasteSpecial::Values, OPT)?;
        assert_eq!(cell(&s, "C2").display, "2");
        assert_eq!(cell(&s, "C4").display, "4");
        assert!(!s.active_grid(1).unwrap().cells.contains_key(&(3, 3)));
        Ok(())
    }

    #[test]
    fn u7_all_recreates_intact_merges_and_cross_sheet_move_follows_refs() -> Result<()> {
        let mut s = session(&[
            set("A1", EditValue::Number(7.)),
            set("F1", EditValue::Formula("A1".into())),
            XlsxEdit::Merge(MergeEdit::Merge {
                sheet_id: 1,
                range: range("A1:B1"),
                allow_data_loss: false,
            }),
            XlsxEdit::Sheet(SheetEdit::Add {
                name: "Data".into(),
                after_sheet_id: None,
                sheet_id: Some(2),
            }),
        ])?;
        let mut clip = InternalClip::capture(&s, 1, &select("A1:B1"), false)?;
        assert_eq!(clip.table.merges, [range("A1:B1")]);
        dst(&mut s, "C1");
        clip.paste_internal(&mut s, PasteSpecial::All, OPT)?;
        assert!(s.view_meta().sheets[0].merges.contains(&range("C1:D1")));
        let mut clip = InternalClip::capture(&s, 1, &select("A1:B1"), true)?;
        s.position.active_sheet_id = 2;
        dst(&mut s, "B3");
        clip.paste_internal_move(&mut s, OPT)?;
        assert_eq!(s.active_grid(2).unwrap().cells[&(3, 2)].display, "7");
        assert!(cell(&s, "F1").formula.as_ref().unwrap().contains("!B3"));
        assert!(s.undo()?);
        assert_eq!(cell(&s, "A1").coord, A1);
        Ok(())
    }
}
