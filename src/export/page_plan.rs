//! Zoom-independent pagination. Only the two axes are paginated up front, so
//! a sparse sheet does not allocate a dense grid (or their Cartesian product).
use super::scene::ChartScene;
use crate::ops::{session::paints, StyleCache, WorkbookSession};
use crate::studio::{geom::AxisMetrics, rules_ui::merge_cf_style};
use anyhow::{ensure, Context, Result};
use bitefoundry_xlsx::{rules::EvaluatedCf, *};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, MAIN_SEPARATOR};
use tiny_skia::Rect;

pub const INCH: f64 = 72.;
pub const MM: f64 = INCH / 25.4;
/// Policy cap on the pages one plan may lay out, checked after fitting.
pub const MAX_PRINT_PAGES: usize = 10_000;
/// The smallest print scale, which gives each page the most room.
const MIN_SCALE: f64 = 0.1;
pub type ChartBuilder<'a> = dyn Fn(&ChartInfo, f32, f32) -> ChartScene + 'a;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PrintScope {
    #[default]
    CurrentSheet,
    EntireWorkbook,
    Selection(CellRange),
}

pub struct PositionedChart {
    pub rect_pt: Rect,
    pub clip_pt: Rect,
    pub scene: ChartScene,
}
pub struct PageCell {
    pub coord: CellCoord,
    pub rect_pt: Rect,
    pub clip_pt: Rect,
    pub style: ResolvedStyle,
    pub formatted: FormattedCell,
    pub numeric: bool,
}
pub struct PageScene {
    pub width_pt: f32,
    pub height_pt: f32,
    pub margins_pt: PageMargins,
    pub scale: f32,
    pub sheet: String,
    /// Left, center and right sections with their fields expanded.
    pub header: [String; 3],
    pub footer: [String; 3],
    pub rows: Vec<Band>,
    pub cols: Vec<Band>,
    pub print_headings: bool,
    pub print_gridlines: bool,
    pub cells: Vec<PageCell>,
    pub charts: Vec<PositionedChart>,
    pub unprintable_objects: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Band {
    pub index: u32,
    pub start: f32,
    pub size: f32,
}

struct Axis {
    metrics: AxisMetrics,
    titles: Vec<u32>,
    body: Vec<u32>,
    breaks: BTreeSet<u32>,
    available: f64,
    heading: f64,
    pages: Vec<std::ops::Range<usize>>,
}

/// Row heights or column widths in points, from the `sheetFormatPr` defaults.
pub(crate) fn axis_metrics(view: &SheetViewMeta, row: bool, mdw: f64) -> AxisMetrics {
    let pt = |chars| styles::px_from_mdw_width(chars, mdw) as f64 * 0.75;
    let (sizes, hidden, default, fallback) = if row {
        (
            &view.row_heights,
            &view.hidden_rows,
            view.default_row_height,
            15.,
        )
    } else {
        let default = view.default_col_width.map(pt);
        (&view.col_widths, &view.hidden_cols, default, 54.)
    };
    let base = default.filter(|n| n.is_finite() && *n > 0.);
    AxisMetrics::new(
        base.unwrap_or(fallback),
        sizes
            .iter()
            .map(|(&i, &n)| (i, if row { n } else { pt(n) }))
            .chain(hidden.iter().map(|&i| (i, 0.))),
    )
}

impl Axis {
    fn new(
        metrics: AxisMetrics,
        p: &PageSetupInfo,
        r: CellRange,
        row: bool,
        space: f64,
    ) -> Result<Self> {
        let (start, end, across, last, repeat, breaks, heading) = if row {
            let (s, e) = (r.start, r.end);
            (
                s.row,
                e.row,
                s.col,
                e.col,
                p.repeat_rows,
                &p.row_breaks,
                15.,
            )
        } else {
            let (s, e) = (r.start, r.end);
            (
                s.col,
                e.col,
                s.row,
                e.row,
                p.repeat_cols,
                &p.col_breaks,
                36.,
            )
        };
        let (a, b) = repeat.unwrap_or((0, 0));
        ensure!(
            repeat.is_none()
                || (a > 0
                    && a <= b
                    && b <= if row {
                        CellCoord::MAX_ROW
                    } else {
                        CellCoord::MAX_COL
                    }),
            "invalid print titles"
        );
        let visible = |i: &u32| *i > 0 && metrics.size_of(*i) > 0.;
        let mut titles: Vec<_> = (a..=b).filter(visible).collect();
        let body: Vec<_> = (start..=end)
            .filter(visible)
            .filter(|i| !(a..=b).contains(i))
            .collect();
        if body.is_empty() && !titles.iter().any(|i| (start..=end).contains(i)) {
            titles.clear();
        }
        let breaks = breaks
            .iter()
            .filter(|br| br.min < last && br.max >= across - 1)
            .map(|br| br.id)
            .collect();
        Ok(Self {
            metrics,
            titles,
            body,
            breaks,
            available: space,
            heading: if p.headings { heading } else { 0. },
            pages: vec![],
        })
    }
    fn title_size(&self) -> f64 {
        self.titles.iter().map(|&i| self.metrics.size_of(i)).sum()
    }
    // Test actual line boundaries, including manual breaks across hidden rows.
    fn paginate(&mut self, scale: f64, limit: u32) -> Result<bool> {
        let room = self.available / scale - self.heading - self.title_size();
        ensure!(
            room > 0.,
            "no body space left: reduce repeat titles, headings, margins or scale"
        );
        self.pages.clear();
        let (mut start, mut used, mut fits) = (0, 0., true);
        for (i, &index) in self.body.iter().enumerate() {
            let n = self.metrics.size_of(index);
            if i > start
                && (used + n > room + 1e-8
                    || self.breaks.range(self.body[i - 1]..index).next().is_some())
            {
                self.pages.push(start..i);
                start = i;
                used = 0.;
            }
            used += n;
            fits &= n <= room + 1e-8;
        }
        self.pages.push(start..self.body.len());
        Ok(limit == 0 || (fits && self.pages.len() <= limit as usize))
    }
    fn bands(&self, page: usize, offset: f64, scale: f64, center: bool) -> Vec<Band> {
        let body = &self.body[self.pages[page].clone()];
        let available = self.available / scale - self.heading;
        let total = self.title_size() + body.iter().map(|&i| self.metrics.size_of(i)).sum::<f64>();
        let mut pt = offset
            + scale
                * (self.heading
                    + if center {
                        (available - total).max(0.) / 2.
                    } else {
                        0.
                    });
        self.titles
            .iter()
            .chain(body)
            .map(|&index| {
                let size = self.metrics.size_of(index) * scale;
                let band = Band {
                    index,
                    start: pt as f32,
                    size: size as f32,
                };
                pt += size;
                band
            })
            .collect()
    }
    fn chart_extent(
        &self,
        bands: &[Band],
        from: u32,
        to: u32,
        off: i64,
        end: i64,
        scale: f64,
    ) -> (f32, f32) {
        let anchor = bands.get(self.titles.len()).unwrap_or(&bands[0]);
        let pos =
            |i: u32, emu: i64| self.metrics.offset_of(i.saturating_add(1)) + emu as f64 / 12700.;
        let x = pos(from, off);
        (
            anchor.start + ((x - self.metrics.offset_of(anchor.index)) * scale) as f32,
            ((pos(to, end) - x) * scale) as f32,
        )
    }
}

struct Group {
    sheet: usize,
    x: Axis,
    y: Axis,
    /// `PageOrder::OverThenDown`: pages run across, then down.
    across: bool,
    scale: f64,
    width: f64,
    height: f64,
    margins: PageMargins,
}
impl Group {
    fn count(&self) -> usize {
        self.x.pages.len() * self.y.pages.len()
    }
    /// Row and column page of the `i`th page of this area.
    fn at(&self, i: usize) -> (usize, usize) {
        let (rows, cols) = (self.y.pages.len(), self.x.pages.len());
        if self.across {
            (i / cols, i % cols)
        } else {
            (i % rows, i / rows)
        }
    }
    fn paginate(&mut self, p: &PageSetupInfo, percent: u32) -> Result<bool> {
        self.scale = percent as f64 / 100.;
        let x = self.x.paginate(self.scale, p.fit_to_width.unwrap_or(1))?;
        let y = self.y.paginate(self.scale, p.fit_to_height.unwrap_or(1))?;
        Ok(x && y)
    }
    fn new(
        sheet: usize,
        v: &SheetViewMeta,
        p: &PageSetupInfo,
        r: CellRange,
        mdw: f64,
    ) -> Result<Self> {
        ensure!(r.is_valid(), "invalid print area");
        let a4 = (210. * MM, 297. * MM);
        let (mut width, mut height) = paper(p.paper_size.unwrap_or(9)).unwrap_or(a4);
        if p.orientation == PageOrientation::Landscape {
            std::mem::swap(&mut width, &mut height)
        }
        let mut m = p.margins.unwrap_or(PageMargins {
            left: 0.7,
            right: 0.7,
            top: 0.75,
            bottom: 0.75,
            header: 0.3,
            footer: 0.3,
        });
        for n in [
            &mut m.left,
            &mut m.right,
            &mut m.top,
            &mut m.bottom,
            &mut m.header,
            &mut m.footer,
        ] {
            *n *= INCH;
            ensure!(n.is_finite() && *n >= 0., "invalid print margin");
        }
        let (w, h) = (width - m.left - m.right, height - m.top - m.bottom);
        let (xm, ym) = (axis_metrics(v, false, mdw), axis_metrics(v, true, mdw));
        // Pages needed even at the smallest scale, before listing every row and column.
        let least = |m: &AxisMetrics, a: u32, b: u32, space: f64| {
            ((m.offset_of(b.saturating_add(1)) - m.offset_of(a)) * MIN_SCALE / space)
                .ceil()
                .max(1.)
        };
        let pages = least(&xm, r.start.col, r.end.col, w) * least(&ym, r.start.row, r.end.row, h);
        ensure!(
            pages <= MAX_PRINT_PAGES as f64,
            "print area needs more than {MAX_PRINT_PAGES} pages; print a smaller area"
        );
        Ok(Self {
            sheet,
            x: Axis::new(xm, p, r, false, w)?,
            y: Axis::new(ym, p, r, true, h)?,
            across: matches!(p.page_order, PageOrder::OverThenDown),
            scale: 1.,
            width,
            height,
            margins: m,
        })
    }
}

/// ECMA-376 Part 1 §18.3.1.63 `paperSize` codes as portrait points.
fn paper(code: u32) -> Option<(f64, f64)> {
    let (w, h, unit) = match code {
        1 | 2 | 18 => (8.5, 11., INCH),
        3 | 17 => (11., 17., INCH),
        4 => (17., 11., INCH),
        5 => (8.5, 14., INCH),
        6 => (5.5, 8.5, INCH),
        7 => (7.25, 10.5, INCH),
        8 | 67 => (297., 420., MM),
        9 | 10 | 55 => (210., 297., MM),
        11 | 61 => (148., 210., MM),
        // Excel prints 12 and 13 on JIS B4 and B5.
        12 => (257., 364., MM),
        13 | 62 => (182., 257., MM),
        14 | 41 => (8.5, 13., INCH),
        15 => (215., 275., MM),
        16 => (10., 14., INCH),
        19 => (3.875, 8.875, INCH),
        20 => (4.125, 9.5, INCH),
        21 => (4.5, 10.375, INCH),
        22 => (4.75, 11., INCH),
        23 => (5., 11.5, INCH),
        24 => (17., 22., INCH),
        25 => (22., 34., INCH),
        26 => (34., 44., INCH),
        27 => (110., 220., MM),
        28 => (162., 229., MM),
        29 => (324., 458., MM),
        30 => (229., 324., MM),
        31 => (114., 162., MM),
        32 => (114., 229., MM),
        33 | 42 => (250., 353., MM),
        34 => (176., 250., MM),
        35 => (176., 125., MM),
        36 => (110., 230., MM),
        37 => (3.875, 7.5, INCH),
        38 => (3.625, 6.5, INCH),
        39 => (14.875, 11., INCH),
        40 => (8.5, 12., INCH),
        43 => (200., 148., MM),
        44 => (9., 11., INCH),
        45 => (10., 11., INCH),
        46 => (15., 11., INCH),
        47 => (220., 220., MM),
        50 | 56 => (9.275, 12., INCH),
        51 => (9.275, 15., INCH),
        52 => (11.69, 18., INCH),
        53 => (236., 322., MM),
        54 => (8.275, 11., INCH),
        57 => (227., 356., MM),
        58 => (305., 487., MM),
        59 => (8.5, 12.69, INCH),
        60 => (210., 330., MM),
        63 | 68 => (322., 445., MM),
        64 => (174., 235., MM),
        65 => (201., 276., MM),
        66 => (420., 594., MM),
        _ => return None,
    };
    Some((w * unit, h * unit))
}

/// A value or formula, as opposed to a style alone.
fn content(c: &CellData) -> bool {
    c.value != CellValue::Empty || c.formula.is_some() || c.formula_hidden
}

fn used(
    book: &WorkbookSession,
    grid: &SheetGridData,
    v: &SheetViewMeta,
    charts: &[ChartInfo],
    cf: &BTreeMap<CellCoord, EvaluatedCf>,
) -> Option<CellRange> {
    let mut area = None;
    let mut add = |r: CellRange| {
        area = Some(area.map_or(r, |a: CellRange| CellRange {
            start: CellRange::new(a.start, r.start).start,
            end: CellRange::new(a.end, r.end).end,
        }));
    };
    let mut styles = StyleCache::default();
    for c in grid.cells.values() {
        if content(c) || paints(&styles.at(book.workbook(), c.style_index)) {
            add(CellRange::single(c.coord))
        }
    }
    for &r in &v.merges {
        if grid.cells.contains_key(&(r.start.row, r.start.col)) {
            add(r)
        }
    }
    // A conditional format can paint a blank cell.
    for &coord in cf.keys() {
        add(CellRange::single(coord))
    }
    for c in charts.iter().filter(|c| supported(c)) {
        let a = c.anchor;
        if let Some(start) =
            CellCoord::new(a.from_row.saturating_add(1), a.from_col.saturating_add(1))
        {
            let end = CellCoord {
                row: a
                    .to_row
                    .saturating_add(u32::from(a.to_row_off > 0))
                    .clamp(start.row, CellCoord::MAX_ROW),
                col: a
                    .to_col
                    .saturating_add(u32::from(a.to_col_off > 0))
                    .clamp(start.col, CellCoord::MAX_COL),
            };
            add(CellRange::new(start, end));
        }
    }
    area
}
fn supported(c: &ChartInfo) -> bool {
    !c.is_3d_unsupported && c.unsupported_plot.is_none()
}

struct Sheet {
    view: SheetViewMeta,
    setup: PageSetupInfo,
    charts: Vec<ChartInfo>,
    cf: BTreeMap<CellCoord, EvaluatedCf>,
    notices: Vec<String>,
}
pub struct PagePlan<'a> {
    pub(crate) book: &'a WorkbookSession,
    sheets: Vec<Sheet>,
    groups: Vec<Group>,
    builder: Option<&'a ChartBuilder<'a>>,
    pub fit_conflict: Option<String>,
    /// Expand `&Z` to the workbook folder; off for API callers.
    pub local_paths: bool,
}
impl<'a> PagePlan<'a> {
    /// An optional transient setup replaces the current sheet's settings.
    pub fn new(
        book: &'a WorkbookSession,
        scope: PrintScope,
        setup: Option<&PageSetupInfo>,
        builder: Option<&'a ChartBuilder<'a>>,
    ) -> Result<Self> {
        let plan = Self::build(book, scope, setup, builder, true)?;
        ensure!(
            !plan.groups.is_empty(),
            "no printable cells; select a visible range"
        );
        Ok(plan)
    }
    /// All used cells of the active sheet, shrunk onto few pages that ignore its print area.
    /// Conditional formats are left out: evaluating them runs the calculation engine.
    pub(crate) fn for_audit(book: &'a WorkbookSession) -> Result<Self> {
        let setup = PageSetupInfo {
            paper_size: Some(66),
            scale: Some(10),
            header_footer: book
                .page_setup(book.position.active_sheet_id)?
                .header_footer,
            ..Default::default()
        };
        Self::build(book, PrintScope::CurrentSheet, Some(&setup), None, false)
    }
    fn build(
        book: &'a WorkbookSession,
        scope: PrintScope,
        setup: Option<&PageSetupInfo>,
        builder: Option<&'a ChartBuilder<'a>>,
        rules: bool,
    ) -> Result<Self> {
        let mut plan = Self {
            book,
            sheets: vec![],
            groups: vec![],
            builder,
            fit_conflict: None,
            local_paths: false,
        };
        let active = book.position.active_sheet_id;
        let mdw = super::pdf_png::measure_digit(book.normal_font_spec());
        for view in book.view_meta().sheets {
            let id = view.sheet_id;
            if scope != PrintScope::EntireWorkbook && id != active {
                continue;
            }
            let Some(grid) = book.active_grid(id) else {
                continue;
            };
            let p = match setup.filter(|_| id == active) {
                Some(s) => s.clone(),
                None => book.page_setup(id)?,
            };
            let charts = book.charts(id)?;
            let mut notices: Vec<_> = charts
                .iter()
                .filter(|c| builder.is_none() || !supported(c))
                .map(|c| format!("Chart {} unavailable", c.id))
                .collect();
            if !book.sparklines(id)?.is_empty() {
                notices.push("Sparklines omitted".into())
            }
            let d = book.workbook().drawing_object_counts(id)?;
            for (n, kind) in [
                (book.comments(id)?.len(), "comments"),
                (d.pictures, "pictures"),
                (d.shapes, "shapes"),
                (d.connectors, "connectors"),
                (d.groups, "groups"),
            ] {
                if n > 0 {
                    notices.push(format!("{n} {kind} omitted"))
                }
            }
            if let Some(n) = p.paper_size.filter(|&n| paper(n).is_none()) {
                notices.push(format!("Paper size {n} unknown; printed on A4"))
            }
            let cf = if rules {
                book.evaluate_conditional_formats(id)?
            } else {
                Default::default()
            };
            let areas = match scope {
                PrintScope::Selection(r) => vec![r],
                _ if !p.print_area.is_empty() => p.print_area.clone(),
                _ => used(book, grid, &view, &charts, &cf).into_iter().collect(),
            };
            for r in areas {
                let mut g = Group::new(plan.sheets.len(), &view, &p, r, mdw)?;
                if [&g.x, &g.y]
                    .iter()
                    .any(|a| a.body.is_empty() && a.titles.is_empty())
                {
                    continue;
                }
                if p.fit_to_page {
                    // Largest whole percentage satisfying both axes. 0 = automatic.
                    let (mut lo, mut hi) = (10, 100);
                    if !g.paginate(&p, lo)? {
                        plan.fit_conflict=Some(format!(
                            "{} needs {} × {} pages at 10%. Check manual breaks or increase page counts.",
                            view.name, g.x.pages.len(), g.y.pages.len()
                        ));
                    } else {
                        while lo < hi {
                            let mid = (lo + hi).div_ceil(2);
                            if g.paginate(&p, mid).unwrap_or(false) {
                                lo = mid
                            } else {
                                hi = mid - 1
                            }
                        }
                        g.paginate(&p, lo)?;
                    }
                } else {
                    let n = p.scale.unwrap_or(100);
                    ensure!((10..=400).contains(&n), "print scale must be 10..=400%");
                    g.paginate(&p, n)?;
                }
                plan.groups.push(g);
                ensure!(
                    plan.page_count() <= MAX_PRINT_PAGES,
                    "printing needs {} pages; the limit is {MAX_PRINT_PAGES}",
                    plan.page_count()
                );
            }
            plan.sheets.push(Sheet {
                view,
                setup: p,
                charts,
                cf,
                notices,
            });
        }
        Ok(plan)
    }
    pub fn page_count(&self) -> usize {
        self.groups.iter().map(Group::count).sum()
    }
    /// Sheet notices of every printed sheet, each once.
    pub fn unprintable_objects(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let notices = self.sheets.iter().flat_map(|s| &s.notices);
        notices.filter(|n| seen.insert(*n)).cloned().collect()
    }
    /// Row and column page counts of the first print area.
    pub fn area_pages(&self) -> (usize, usize) {
        let g = &self.groups[0];
        (g.y.pages.len(), g.x.pages.len())
    }
    /// Index of the first print area's page at a row and column page.
    pub fn page_at(&self, row: usize, col: usize) -> usize {
        let g = &self.groups[0];
        if g.across {
            row * g.x.pages.len() + col
        } else {
            col * g.y.pages.len() + row
        }
    }
    /// Zero-based page number in print-area order, then in the sheet's page order.
    pub fn page(&self, index: usize) -> Result<PageScene> {
        let mut i = index;
        let g = self
            .groups
            .iter()
            .find(|g| {
                if i < g.count() {
                    true
                } else {
                    i -= g.count();
                    false
                }
            })
            .context("page outside print range")?;
        let sheet = &self.sheets[g.sheet];
        let p = &sheet.setup;
        let m = g.margins;
        let (row, col) = g.at(i);
        let rows = g.y.bands(row, m.top, g.scale, p.vertical_centered);
        let cols = g.x.bands(col, m.left, g.scale, p.horizontal_centered);
        let h = &p.header_footer;
        let (header, footer) = if h.different_first && index == 0 {
            (&h.first_header, &h.first_footer)
        } else if h.different_odd_even && index % 2 == 1 {
            (&h.even_header, &h.even_footer)
        } else {
            (&h.odd_header, &h.odd_footer)
        };
        let field = |code| match code {
            'P' => Some((index + 1).to_string()),
            'N' => Some(self.page_count().to_string()),
            'A' => Some(sheet.view.name.clone()),
            'F' => Some(self.book.display_title().to_owned()),
            'Z' if self.local_paths => {
                let dir = self.book.path().and_then(Path::parent);
                dir.map(|d| format!("{}{MAIN_SEPARATOR}", d.display()))
            }
            _ => None,
        };
        let expand = |s: &Option<String>| sections(s.as_deref().unwrap_or_default(), field);
        let mut page = PageScene {
            width_pt: g.width as f32,
            height_pt: g.height as f32,
            margins_pt: m,
            scale: g.scale as f32,
            sheet: sheet.view.name.clone(),
            rows,
            cols,
            print_gridlines: p.grid_lines,
            print_headings: p.headings,
            header: expand(header),
            footer: expand(footer),
            cells: vec![],
            charts: vec![],
            unprintable_objects: sheet.notices.clone(),
        };
        page.populate(self.book, sheet, g, self.builder, [col == 0, row == 0])?;
        Ok(page)
    }
}

/// Split a header or footer at `&L`, `&C` and `&R` and expand its fields in one
/// pass, so expanded text is never read as a code. Font, size, color and
/// emphasis codes are dropped.
fn sections(s: &str, field: impl Fn(char) -> Option<String>) -> [String; 3] {
    let mut out = <[String; 3]>::default();
    let mut at = 1;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '&' {
            out[at].push(c);
            continue;
        }
        match chars.next() {
            Some('L') => at = 0,
            Some('C') => at = 1,
            Some('R') => at = 2,
            Some('&') => out[at].push('&'),
            Some('"') => {
                chars.by_ref().find(|&c| c == '"');
            }
            Some('K') => {
                chars.by_ref().take(6).for_each(drop);
            }
            Some(d) if d.is_ascii_digit() => {
                let rest = chars.as_str();
                let n = rest
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(rest.len());
                chars = rest[n..].chars();
            }
            Some(code) => out[at].extend(field(code)),
            None => {}
        }
    }
    out
}

fn span(axis: &Axis, bands: &[Band], a: u32, b: u32, s: f32) -> (f32, f32, f32, f32) {
    let mut visible = bands.iter().filter(|v| (a..=b).contains(&v.index));
    let first = visible.next().unwrap();
    let last = visible.next_back().unwrap_or(first);
    let delta = |i, j| (axis.metrics.offset_of(j) - axis.metrics.offset_of(i)) as f32 * s;
    (
        first.start - delta(a, first.index),
        delta(a, b + 1),
        first.start,
        last.start + last.size - first.start,
    )
}
impl PageScene {
    fn populate(
        &mut self,
        book: &WorkbookSession,
        sheet: &Sheet,
        g: &Group,
        builder: Option<&ChartBuilder<'_>>,
        [first_col, first_row]: [bool; 2],
    ) -> Result<()> {
        let id = sheet.view.sheet_id;
        let grid = book.active_grid(id).context("missing printable sheet")?;
        let bounds = Rect::from_ltrb(
            self.cols[0].start,
            self.rows[0].start,
            (g.width - g.margins.right) as f32,
            (g.height - g.margins.bottom) as f32,
        )
        .context("invalid print margins")?;
        let mut merged = BTreeSet::new();
        let mut styles = StyleCache::default();
        for row in &self.rows {
            let merges: Vec<_> = sheet
                .view
                .merges
                .iter()
                .filter(|m| (m.start.row..=m.end.row).contains(&row.index))
                .collect();
            for col in &self.cols {
                let coord = CellCoord {
                    row: row.index,
                    col: col.index,
                };
                let merge = merges
                    .iter()
                    .find(|m| (m.start.col..=m.end.col).contains(&col.index));
                let (anchor, rect, clip) = if let Some(m) = merge {
                    if !merged.insert(m.start) {
                        continue;
                    }
                    let (x, w, l, cw) = span(&g.x, &self.cols, m.start.col, m.end.col, self.scale);
                    let (y, h, t, ch) = span(&g.y, &self.rows, m.start.row, m.end.row, self.scale);
                    (
                        m.start,
                        Rect::from_xywh(x, y, w, h),
                        Rect::from_xywh(l, t, cw, ch),
                    )
                } else {
                    let r = Rect::from_xywh(col.start, row.start, col.size, row.size);
                    (coord, r, r)
                };
                let Some(clip_pt) = clip.and_then(|r| bounds.intersect(&r)) else {
                    continue;
                };
                let Some(rect_pt) = rect else { continue };
                let cell = grid.cells.get(&(anchor.row, anchor.col));
                let base = match cell {
                    Some(c) => styles.at(book.workbook(), c.style_index),
                    None => styles.blank(book, id, anchor),
                };
                let cf = sheet.cf.get(&anchor);
                let blank = !cell.is_some_and(content);
                if blank && cf.is_none() && !self.print_gridlines && !paints(&base) {
                    continue;
                }
                let style = match cf {
                    Some(cf) => merge_cf_style(&base, cf).0,
                    None => ResolvedStyle::clone(&base),
                };
                // A merge inside the titles repeats with its value. One running from
                // the titles into the body carries only its fill and outer border.
                let spills = |axis: &Axis, a: u32, b: u32| {
                    axis.titles.binary_search(&a).is_ok()
                        && axis.titles.last().is_some_and(|&t| b > t)
                };
                let repeated_merge = merge.is_some_and(|m| {
                    (!first_row && spills(&g.y, m.start.row, m.end.row))
                        || (!first_col && spills(&g.x, m.start.col, m.end.col))
                });
                let value = cell
                    .filter(|_| anchor == coord && !repeated_merge)
                    .map_or(&CellValue::Empty, |c| &c.value);
                let formatted = format::format_cell_styled(
                    value,
                    cell.and_then(|c| c.num_fmt.as_deref())
                        .or(style.num_fmt.as_deref()),
                    book.date1904(),
                );
                self.cells.push(PageCell {
                    coord: anchor,
                    rect_pt,
                    clip_pt,
                    style,
                    formatted,
                    numeric: matches!(value, CellValue::Number(_)),
                });
            }
        }
        if let Some(build) = builder {
            let start = |bands: &[Band], axis: &Axis, first: bool| {
                if first {
                    bands[0].start
                } else {
                    bands.get(axis.titles.len()).unwrap_or(&bands[0]).start
                }
            };
            let end = |bands: &[Band]| {
                let b = bands.last().unwrap();
                b.start + b.size
            };
            let Some(body) = Rect::from_ltrb(
                start(&self.cols, &g.x, first_col),
                start(&self.rows, &g.y, first_row),
                end(&self.cols),
                end(&self.rows),
            )
            .and_then(|r| r.intersect(&bounds)) else {
                return Ok(());
            };
            for c in sheet.charts.iter().filter(|c| supported(c)) {
                let a = c.anchor;
                let (x, w) = g.x.chart_extent(
                    &self.cols,
                    a.from_col,
                    a.to_col,
                    a.from_col_off,
                    a.to_col_off,
                    g.scale,
                );
                let (y, h) = g.y.chart_extent(
                    &self.rows,
                    a.from_row,
                    a.to_row,
                    a.from_row_off,
                    a.to_row_off,
                    g.scale,
                );
                let Some(rect_pt) = Rect::from_xywh(x, y, w, h) else {
                    continue;
                };
                if let Some(clip_pt) = body.intersect(&rect_pt) {
                    self.charts.push(PositionedChart {
                        rect_pt,
                        clip_pt,
                        scene: build(c, w, h),
                    });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_expand_fields_once() {
        let field = |c| match c {
            'P' => Some("&R1".to_string()),
            'F' => Some("a.xlsx".into()),
            _ => None,
        };
        assert_eq!(
            sections("&L&\"Arial,Bold\"&12&KFF0000&F &P&C&&mid&B&R&Z&D", field),
            ["a.xlsx &R1".to_string(), "&mid".into(), String::new()]
        );
    }

    #[test]
    fn paper_codes_and_sheet_defaults() {
        assert_eq!(paper(9), paper(10));
        assert!(paper(0).is_none() && paper(48).is_none() && paper(69).is_none());
        let (w, h) = paper(66).unwrap();
        assert!((w - 420. * MM).abs() < 1e-9 && (h - 594. * MM).abs() < 1e-9);
        let view = SheetViewMeta {
            default_row_height: Some(30.),
            default_col_width: Some(20.),
            ..Default::default()
        };
        assert_eq!(axis_metrics(&view, true, 7.).size_of(4), 30.);
        let col = styles::px_from_mdw_width(20., 7.) as f64 * 0.75;
        assert_eq!(axis_metrics(&view, false, 7.).size_of(4), col);
        assert_eq!(
            axis_metrics(&SheetViewMeta::default(), true, 7.).size_of(4),
            15.
        );
    }
}
