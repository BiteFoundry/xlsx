//! Zoom-independent pagination. Only the two axes are paginated up front, so
//! a sparse sheet does not allocate a dense grid (or their Cartesian product).
use super::scene::ChartScene;
use crate::ops::{session::paints, StyleCache, WorkbookSession};
use crate::studio::{geom::AxisMetrics, rules_ui::merge_cf_style};
use anyhow::{ensure, Context, Result};
use bitefoundry_xlsx::{rules::EvaluatedCf, *};
use std::collections::{BTreeMap, BTreeSet};
use tiny_skia::Rect;

pub const INCH: f64 = 72.;
pub const MM: f64 = INCH / 25.4;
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
    pub header: String,
    pub footer: String,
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

impl Axis {
    fn new(
        view: &SheetViewMeta,
        p: &PageSetupInfo,
        r: CellRange,
        row: bool,
        space: f64,
        mdw: f64,
    ) -> Result<Self> {
        let (start, end, across, last, repeat, breaks, sizes, hidden, base, heading) = if row {
            (
                r.start.row,
                r.end.row,
                r.start.col,
                r.end.col,
                p.repeat_rows,
                &p.row_breaks,
                &view.row_heights,
                &view.hidden_rows,
                15.,
                15.,
            )
        } else {
            (
                r.start.col,
                r.end.col,
                r.start.row,
                r.end.row,
                p.repeat_cols,
                &p.col_breaks,
                &view.col_widths,
                &view.hidden_cols,
                54.,
                36.,
            )
        };
        let metrics = AxisMetrics::new(
            base,
            sizes
                .iter()
                .map(|(&i, &n)| {
                    (
                        i,
                        if row {
                            n
                        } else {
                            styles::px_from_mdw_width(n, mdw) as f64 * 0.75
                        },
                    )
                })
                .chain(hidden.iter().map(|&i| (i, 0.))),
        );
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
    scale: f64,
    width: f64,
    height: f64,
    margins: PageMargins,
}
impl Group {
    fn count(&self) -> usize {
        self.x.pages.len() * self.y.pages.len()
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
        let (mut width, mut height) = match p.paper_size.unwrap_or(9) {
            1 | 2 => (8.5 * INCH, 11. * INCH),
            3 => (11. * INCH, 17. * INCH),
            4 => (17. * INCH, 11. * INCH),
            5 => (8.5 * INCH, 14. * INCH),
            8 => (297. * MM, 420. * MM),
            9 | 10 => (210. * MM, 297. * MM),
            11 => (148. * MM, 210. * MM),
            12 => (257. * MM, 364. * MM),
            13 => (182. * MM, 257. * MM),
            n => anyhow::bail!("unsupported paper size {n}; choose A4 or Letter"),
        };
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
        let x = Axis::new(v, p, r, false, width - m.left - m.right, mdw)?;
        let y = Axis::new(v, p, r, true, height - m.top - m.bottom, mdw)?;
        Ok(Self {
            sheet,
            x,
            y,
            scale: 1.,
            width,
            height,
            margins: m,
        })
    }
}

fn used(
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
    for c in grid.cells.values() {
        if c.value != CellValue::Empty
            || c.formula.is_some()
            || c.formula_hidden
            || c.style_index.is_some()
        {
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
}
impl<'a> PagePlan<'a> {
    /// An optional transient setup replaces the current sheet's settings.
    pub fn new(
        book: &'a WorkbookSession,
        scope: PrintScope,
        setup: Option<&PageSetupInfo>,
        builder: Option<&'a ChartBuilder<'a>>,
    ) -> Result<Self> {
        let mut plan = Self {
            book,
            sheets: vec![],
            groups: vec![],
            builder,
            fit_conflict: None,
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
            let cf = book.evaluate_conditional_formats(id)?;
            let areas = match scope {
                PrintScope::Selection(r) => vec![r],
                _ if !p.print_area.is_empty() => p.print_area.clone(),
                _ => used(grid, &view, &charts, &cf).into_iter().collect(),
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
            }
            plan.sheets.push(Sheet {
                view,
                setup: p,
                charts,
                cf,
                notices,
            });
        }
        ensure!(
            !plan.groups.is_empty(),
            "no printable cells; select a visible range"
        );
        Ok(plan)
    }
    pub fn page_count(&self) -> usize {
        self.groups.iter().map(Group::count).sum()
    }
    /// Zero-based page number in print-area order, down then across.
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
        let rows =
            g.y.bands(i % g.y.pages.len(), m.top, g.scale, p.vertical_centered);
        let cols =
            g.x.bands(i / g.y.pages.len(), m.left, g.scale, p.horizontal_centered);
        let h = &p.header_footer;
        let (header, footer) = if h.different_first && index == 0 {
            (&h.first_header, &h.first_footer)
        } else if h.different_odd_even && index % 2 == 1 {
            (&h.even_header, &h.even_footer)
        } else {
            (&h.odd_header, &h.odd_footer)
        };
        let expand = |s: &Option<String>| {
            s.clone()
                .unwrap_or_default()
                .replace("&P", &(index + 1).to_string())
                .replace("&N", &self.page_count().to_string())
                .replace("&A", &sheet.view.name)
        };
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
        page.populate(
            self.book,
            sheet,
            g,
            self.builder,
            [i < g.y.pages.len(), i.is_multiple_of(g.y.pages.len())],
        )?;
        Ok(page)
    }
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
                if cell.is_none() && cf.is_none() && !self.print_gridlines && !paints(&base) {
                    continue;
                }
                let style = match cf {
                    Some(cf) => merge_cf_style(&base, cf).0,
                    None => ResolvedStyle::clone(&base),
                };
                // Continuations carry the fill and outer border only.
                let repeated_merge = merge.is_some()
                    && ((!first_row && g.y.titles.binary_search(&anchor.row).is_ok())
                        || (!first_col && g.x.titles.binary_search(&anchor.col).is_ok()));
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
