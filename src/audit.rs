//! What a reader of the workbook would trip over, found without calculating or saving anything.
//! `xlsx audit` and the MCP `audit` op share this report.
use crate::{
    api::{bad, page, string, Result},
    export::{page_plan::*, pdf_png},
    fonts,
    ops::{read, write, PathScope, StyleCache, WorkbookSession},
    studio::{charts_render, grid_pixel, popovers::measure_mdw},
};
use bitefoundry_pixel_ui::{DrawCtx, PixelSurface, StudioPalette};
use bitefoundry_xlsx::{format::format_cell_styled, *};
use cosmic_text::SwashCache;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tiny_skia::Rect;

const CHECKS: [&str; 7] = [
    "cell_error",
    "numeric_overflow",
    "numeric_display_rounding",
    "wrapped_text_clipped",
    "unresolved_placeholder",
    "unnamed_series",
    "missing_glyphs",
];
/// The size a chart is laid out at to read its labels.
const CHART_PT: (f32, f32) = (480., 288.);

/// The report on `a["path"]`: as many findings from `offset` on as fit in `max` characters.
pub(crate) fn report(scope: &PathScope, a: &Value, max: usize) -> Result<Value> {
    let mut book = WorkbookSession::open(&scope.resolve(string(a, "path")?)?)?;
    pdf_png::require_fonts().map_err(bad)?;
    let mut findings = vec![];
    for mut error in read::errors(&book, None)? {
        let message = match error["message"].take() {
            Value::Null => json!(format!("The cell shows {}", text(&error, "error"))),
            message => message,
        };
        add(&mut findings, "cell_error", error, message);
    }
    let (_, warning) =
        pdf_png::with_glyph_warning(|| layout(&mut book, &mut findings)).map_err(bad)?;
    names(&book, &mut findings)?;
    if let Some(warning) = warning {
        let message = json!(warning.hint);
        let mut found = json!(warning);
        for key in ["code", "hint"] {
            found.as_object_mut().unwrap().remove(key);
        }
        add(&mut findings, "missing_glyphs", found, message);
    }
    let info = findings.iter().filter(|f| f["severity"] == "info").count();
    let base = json!({
        "checks_run": CHECKS,
        "summary": {
            "sheets": book.workbook().info().sheets.len(),
            "warnings": findings.len() - info,
            "info": info,
        },
    });
    let (total, offset) = (findings.len(), a["offset"].as_u64().unwrap_or(0) as usize);
    let rest = findings.into_iter().skip(offset);
    page(base, "findings", rest, offset, total, max)
}

pub(crate) fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn add(findings: &mut Vec<Value>, check: &str, mut found: Value, message: impl Into<Value>) {
    found["check"] = json!(check);
    found["severity"] = json!(match check {
        "numeric_display_rounding" => "info",
        _ => "warning",
    });
    found["message"] = message.into();
    findings.push(found);
}

/// Numbers and wrapped text as the visible sheets lay them out. Shaping every text on the way
/// also counts the missing glyphs.
fn layout(book: &mut WorkbookSession, findings: &mut Vec<Value>) -> anyhow::Result<()> {
    let mut fonts = fonts::system();
    let mdw = measure_mdw(&mut fonts, &book.normal_font_spec());
    let displays = write::chart_displays(book)?;
    let views = book.view_meta().sheets;
    for tab in book.visible_sheets() {
        let id = tab.sheet_id;
        book.position.active_sheet_id = id;
        let book = &*book;
        let (Some(grid), Some(view)) = (
            book.active_grid(id),
            views.iter().find(|v| v.sheet_id == id),
        ) else {
            continue;
        };
        let mut pixel = [0; 4];
        let mut ctx = DrawCtx {
            surf: &mut PixelSurface::new(&mut pixel, 1, 1),
            palette: &StudioPalette::LIGHT,
            fonts: &mut fonts,
            swash: &mut SwashCache::new(),
        };
        numbers(book, grid, view, mdw, &mut ctx, findings)?;

        let plan = PagePlan::for_audit(book)?;
        let mut seen = BTreeSet::new();
        for i in 0..plan.page_count() {
            let mut page = plan.page(i)?;
            for c in &page.cells {
                let s = &c.style;
                if !s.alignment.wrap_text
                    || s.alignment.text_rotation != 0
                    || c.formatted.text.is_empty()
                    || !seen.insert(c.coord)
                {
                    continue;
                }
                // A merge can continue on the next page, so its own height counts, not `clip_pt`.
                let room = c.rect_pt.height().max(c.clip_pt.height()) / page.scale;
                let size = pdf_png::font_size(s);
                let height =
                    pdf_png::text_height(&c.formatted.text, s, c.rect_pt.width() / page.scale);
                // The leading of the last line may be cut without losing any ink.
                if height - size * 0.15 > room {
                    let found = json!({"sheet":tab.name,"address":c.coord.to_a1(),"needed_pt":round(height),"height_pt":round(room)});
                    let message = "Wrapped text is taller than its row and is cut off. Autofit the row or make it taller.";
                    add(findings, "wrapped_text_clipped", found, message);
                }
            }
            if i == 0 {
                for c in book.charts(id)? {
                    let (w, h) = CHART_PT;
                    let rect_pt = Rect::from_xywh(0., 0., w, h).expect("chart size");
                    page.charts.push(PositionedChart {
                        rect_pt,
                        clip_pt: rect_pt,
                        scene: write::chart_scene(book, &displays, &c, w, h),
                    });
                }
            }
            pdf_png::shape_page(&page)?;
        }
    }
    Ok(())
}

fn round(pt: f32) -> f64 {
    (f64::from(pt) * 10.).round() / 10.
}

/// Cells that show a data bar instead of their number, by the rules the grid follows.
/// Evaluating an expression or a formula threshold runs the calculation engine, so a copy of the
/// workbook takes those rules out: such an expression never matches and such a threshold is the
/// lowest value.
fn hidden_by_bars(book: &WorkbookSession, sheet_id: u32) -> anyhow::Result<BTreeSet<CellCoord>> {
    let rules = book.conditional_formats(sheet_id)?;
    if rules.iter().all(|r| r.show_value) {
        return Ok(BTreeSet::new());
    }
    let mut edits = vec![];
    for mut rule in rules {
        let mut calculated = rule.kind == CfRuleKind::Expression;
        if calculated {
            rule.formulas.clear();
        }
        for t in &mut rule.thresholds {
            if t.kind == CfValueType::Formula {
                (t.kind, t.value) = (CfValueType::Min, None);
                calculated = true;
            }
        }
        if calculated {
            edits.push(XlsxEdit::ConditionalFormat(RuleEdit::Upsert {
                sheet_id,
                rule,
            }));
        }
    }
    let cf = if edits.is_empty() {
        book.evaluate_conditional_formats(sheet_id)?
    } else {
        let mut copy = book.workbook().duplicate()?;
        let opts = EditOptions {
            strip_signatures: true,
            force_unprotect: true,
        };
        copy.apply_in_memory_deferred(&edits, opts)?;
        copy.evaluate_conditional_formats(sheet_id)?
    };
    Ok(cf
        .into_iter()
        .filter(|(_, e)| e.bar_fraction.is_some() && !e.show_value)
        .map(|(coord, _)| coord)
        .collect())
}

fn numbers(
    book: &WorkbookSession,
    grid: &SheetGridData,
    view: &SheetViewMeta,
    mdw: f64,
    ctx: &mut DrawCtx<'_>,
    findings: &mut Vec<Value>,
) -> anyhow::Result<()> {
    let hidden = hidden_by_bars(book, view.sheet_id)?;
    let (rows, cols) = (
        axis_metrics(view, true, mdw),
        axis_metrics(view, false, mdw),
    );
    let mut styles = StyleCache::default();
    let mut cells: Vec<_> = grid.cells.values().collect();
    cells.sort_by_key(|c| (c.coord.row, c.coord.col));
    for c in cells {
        let CellValue::Number(n) = c.value else {
            continue;
        };
        if hidden.contains(&c.coord) {
            continue;
        }
        let at = CellRange::single(c.coord);
        let merge = view.merges.iter().find(|m| read::intersects(**m, at));
        let r = merge.copied().unwrap_or(at);
        let px = |axis: &crate::studio::geom::AxisMetrics, a: u32, b: u32| {
            ((axis.offset_of(b + 1) - axis.offset_of(a)) / 0.75) as f32
        };
        let width = px(&cols, r.start.col, r.end.col);
        if r.start != c.coord || width <= 2. || px(&rows, r.start.row, r.end.row) <= 2. {
            continue;
        }
        let style = styles.at(book.workbook(), c.style_index);
        let format = style.num_fmt.as_deref().or(c.num_fmt.as_deref());
        let full = format_cell_styled(&c.value, format, book.date1904());
        // The grid fits only a plainly formatted number; an accounting format is cut instead.
        let shown = if full.accounting_split.is_none() && full.text == c.display {
            grid_pixel::shown_number(ctx, &style, c, n, width)
        } else {
            full.text
        };
        let found = json!({"sheet":view.name,"address":c.coord.to_a1(),"value":n,"shown":shown});
        if !shown.is_empty() && shown.chars().all(|c| c == '#') {
            let message = if c.display.chars().all(|c| c == '#') {
                "The number is no valid date, so the cell shows only #. Correct the value or the format."
            } else {
                "The column is too narrow for the number, so the cell shows only #. Widen the column."
            };
            add(findings, "numeric_overflow", found, message);
        } else if loses_precision(n, &shown, format.unwrap_or("General")) {
            let message = format!("The cell shows {shown}, but its value is {n}.");
            add(findings, "numeric_display_rounding", found, message);
        }
    }
    Ok(())
}

/// Whether `shown` has fewer digits than `n`, compared at the 15 digits a cell stores. Percent,
/// scaling and exponents only move the decimal point, so the digits alone decide.
fn loses_precision(n: f64, shown: &str, format: &str) -> bool {
    let (mut code, mut literal, mut chars) = (String::new(), String::new(), format.chars());
    // The format without its literals, which show digits that are not the number's.
    let mut bare = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => literal.extend(chars.by_ref().take_while(|&c| c != '"')),
            '\\' | '_' | '*' => literal.extend(chars.next()),
            '[' => {
                let tag: String = chars.by_ref().take_while(|&c| c != ']').collect();
                // Elapsed time such as [h]; colors, conditions and locales are longer.
                if tag.chars().all(|c| "hmsHMS".contains(c)) {
                    code.push_str(&tag);
                }
                // A currency or locale tag is a literal too; a condition picks the section.
                if !tag.starts_with('$') {
                    bare.extend(["[", &tag, "]"]);
                }
            }
            c => {
                code.push(c);
                bare.push(c);
            }
        }
    }
    let date = code.chars().any(|c| "ymdhsYMDHS".contains(c));
    let digit = |c: char| c.is_ascii_digit();
    if date || !shown.contains(digit) {
        return false;
    }
    let number;
    let shown = if literal.contains(digit) {
        if !code.contains(['0', '#', '?']) && !code.to_ascii_lowercase().contains("general") {
            return false;
        }
        number = format_cell_styled(&CellValue::Number(n), Some(&bare), false).text;
        if !number.contains(digit) {
            return false;
        }
        &number
    } else {
        shown
    };
    if code.contains('/') && shown.contains('/') {
        let shown = shown.trim_start_matches(|c| !digit(c));
        let (whole, part) = shown.rsplit_once(' ').unwrap_or(("0", shown));
        let ratio = part.split_once('/').and_then(|(a, b)| {
            Some(whole.parse::<f64>().ok()? + a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)
        });
        return ratio.is_some_and(|x| (x - n.abs()).abs() > n.abs() * 1e-14);
    }
    let digits = |s: &str| {
        let exponent = s.char_indices().find(|&(i, c)| {
            let rest = s[i..].get(1..).unwrap_or_default();
            matches!(c, 'E' | 'e') && rest.trim_start_matches(['+', '-']).starts_with(digit)
        });
        let mantissa = &s[..exponent.map_or(s.len(), |(i, _)| i)];
        let digits: String = mantissa.chars().filter(|&c| digit(c)).collect();
        digits.trim_matches('0').to_owned()
    };
    digits(&format!("{n:.14e}")) != digits(shown)
}

/// Text left over from a template, and chart series that only have a default name.
fn names(book: &WorkbookSession, findings: &mut Vec<Value>) -> Result<()> {
    let wb = book.workbook();
    for s in &wb.info().sheets {
        let mut check = |text: &str, mut found: Value| {
            if let Some(token) = placeholder(text) {
                found["sheet"] = json!(s.name);
                found["text"] = json!(text.chars().take(80).collect::<String>());
                let message = format!("{token} was never filled in.");
                add(findings, "unresolved_placeholder", found, message);
            }
        };
        let hidden;
        let grid = match book.active_grid(s.sheet_id) {
            Some(grid) => grid,
            None => {
                hidden = wb.read_sheet(&s.name)?;
                &hidden
            }
        };
        let mut cells: Vec<_> = grid.cells.values().collect();
        cells.sort_by_key(|c| (c.coord.row, c.coord.col));
        for c in cells {
            if let CellValue::Text(text) = &c.value {
                check(text, json!({"address":c.coord.to_a1()}));
            }
        }
        let h = wb.page_setup(s.sheet_id)?.header_footer;
        for (place, texts) in [
            ("header", [h.odd_header, h.even_header, h.first_header]),
            ("footer", [h.odd_footer, h.even_footer, h.first_footer]),
        ] {
            for text in texts.iter().flatten() {
                check(text, json!({"part":place}));
            }
        }
        let charts = wb.charts(s.sheet_id)?;
        for c in &charts {
            for text in [&c.title, &c.category_axis_title, &c.value_axis_title] {
                check(text.as_deref().unwrap_or_default(), json!({"chart":c.id}));
            }
        }
        for c in &charts {
            for (i, name) in charts_render::series_names(wb, s.sheet_id, c)
                .iter()
                .enumerate()
            {
                let default = format!("Series {}", i + 1);
                if name
                    .as_ref()
                    .is_none_or(|n| n.trim().is_empty() || *n == default)
                {
                    let found = json!({"sheet":s.name,"chart":c.id,"series":i+1});
                    let message = format!("The series is only called {default}. Give it a name.");
                    add(findings, "unnamed_series", found, message);
                }
            }
        }
    }
    Ok(())
}

fn placeholder(text: &str) -> Option<&str> {
    if let Some(from) = text.find("{{") {
        if let Some(len) = text[from..].find("}}") {
            return Some(&text[from..from + len + 2]);
        }
    }
    let lower = text.to_ascii_lowercase();
    ["<todo>", "lorem ipsum"].iter().find_map(|token| {
        let from = lower.find(token)?;
        Some(&text[from..from + token.len()])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precision_compares_digits_across_formats() {
        for (n, shown, format, lossy) in [
            (1234.5678, "1,234.57", "#,##0.00", true),
            (1234.5, "1,234.50", "#,##0.00", false),
            (0.1234, "12%", "0%", true),
            (0.12, "12%", "0%", false),
            (1e6, "1M", "0,,\"M\"", false),
            (1.25e6, "1M", "0,,\"M\"", true),
            (-1500., "($1,500)", "$#,##0_);($#,##0)", false),
            (0.004, "0.00", "0.00", true),
            (0., "0.00", "0.00", false),
            (123456789012345., "1.23E14", "General", true),
            (1e14, "1.00E14", "General", false),
            (1.5, "1 1/2", "# ?/?", false),
            (0.3, "2/7", "# ?/?", true),
            (0.1 + 0.2, "0.3", "General", false),
            (45000.5, "2023-03-15", "yyyy-mm-dd", false),
            (0.51, "12", "[h]", false),
            (2.4, "Q1 2", "\"Q1 \"0", true),
            (2., "Q1 2", "\"Q1 \"0", false),
            (2.4, "Q1 2.4", "\"Q1 \"0.0", false),
            (12.4, "12 m2", "0 \"m2\"", true),
            (12., "12 m2", "0 \"m2\"", false),
            (2.4, "12", "\\10", true),
            (2., "12", "\\10", false),
            (2.4, "Q1", "\"Q1\"", false),
            (-2.4, "N1", "0;\"N1\"", false),
            (-2.4, "N1 2", "0.0;\"N1 \"0", true),
            (5., "5 EUR", "0 \"EUR\"", false),
        ] {
            assert_eq!(loses_precision(n, shown, format), lossy, "{n} {shown}");
        }
    }

    #[test]
    fn placeholders_are_found_whole() {
        assert_eq!(placeholder("Dear {{ name }},"), Some("{{ name }}"));
        assert_eq!(placeholder("한글 <todo> x"), Some("<todo>"));
        assert_eq!(placeholder("Lorem Ipsum dolor"), Some("Lorem Ipsum"));
        for text in ["{{open", "}} {{", "TODO list", "{x}", ""] {
            assert_eq!(placeholder(text), None);
        }
    }
}
