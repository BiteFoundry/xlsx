//! Chart coordinates are points. Drawing anchors use unzoomed logical pixels.
use super::{geom::AxisMetrics, popovers::contains};
use crate::export::scene::{
    ChartDrawOp as Op, ChartHoverTarget, ChartScene, ChartTextAlign as Align,
};
use anyhow::{ensure, Result};
use bitefoundry_runtime::safe_text::sanitize_terminal_inline;
use bitefoundry_tui_chrome::truncate_width;
use bitefoundry_xlsx::{
    charts::{ChartDisplay, SparklineAxes},
    CellCoord, CellRange, CellValue, ChartEdit, ChartGrouping, ChartInfo,
    ChartKind::*,
    ChartSeries, EmptyCellsMode, LegendPos, SheetTarget, SparklineGroupInfo, SparklineKind,
    StyleColor, TwoCellAnchor, XlsxEdit, XlsxWorkbook,
};
use std::f32::consts::{FRAC_PI_2, TAU};

type Color = [u8; 4];
type Rect = [f32; 4];
const INK: Color = [39, 51, 73, 255];
const PAPER: Color = [255; 4];
const GRID: Color = [222, 228, 236, 255];
const PALETTE: [Color; 6] = [
    [42, 104, 191, 255],
    [221, 91, 52, 255],
    [14, 139, 117, 255],
    [135, 86, 179, 255],
    [213, 152, 33, 255],
    [60, 161, 192, 255],
];
fn palette(i: usize) -> Color {
    PALETTE[i % PALETTE.len()]
}
fn color(style: &Option<StyleColor>, fallback: Color) -> Color {
    if let Some(StyleColor::Rgb(hex)) = style {
        if let Ok(v) = u32::from_str_radix(hex.trim_start_matches('#'), 16) {
            let [_, r, g, b] = v.to_be_bytes();
            return [r, g, b, 255];
        }
    }
    fallback
}
fn text(scene: &mut ChartScene, x: f32, y: f32, s: &str, align: Align, width: f32) {
    let text = truncate_width(&sanitize_terminal_inline(s), (width / 5.) as usize);
    if !text.is_empty() {
        scene.ops.push(Op::TextLabel {
            x,
            y,
            text,
            font_size_pt: 9.,
            align,
            color: INK,
        });
    }
}
fn line(scene: &mut ChartScene, from: [f32; 2], to: [f32; 2], color: Color) {
    scene.ops.push(Op::StrokeLine {
        from,
        to,
        width: 0.75,
        color,
    });
}
fn target(f: &str, sheet: &str) -> Option<SheetTarget> {
    SheetTarget::parse(f.trim_start_matches('='), Some(sheet)).ok()
}
pub fn affected_chart_ids(
    charts: &[ChartInfo],
    changed_sheet: &str,
    changed_coords: &[CellCoord],
) -> Vec<String> {
    let hit = |f: &str| {
        target(f, changed_sheet).is_some_and(|t| {
            t.sheet.eq_ignore_ascii_case(changed_sheet)
                && changed_coords.iter().any(|&c| contains(t.range, c))
        })
    };
    charts
        .iter()
        .filter(|c| {
            c.external_source.is_none()
                && c.series.iter().any(|s| {
                    hit(&s.values_formula)
                        || s.categories_formula.as_deref().is_some_and(hit)
                        || s.name_formula.as_deref().is_some_and(hit)
                })
        })
        .map(|c| c.id.clone())
        .collect()
}

fn number(value: &CellValue, mode: EmptyCellsMode) -> Option<f64> {
    match value {
        CellValue::Number(n) if n.is_finite() => Some(*n),
        CellValue::Empty if mode == EmptyCellsMode::Zero => Some(0.),
        _ => None,
    }
}
fn label(value: &CellValue) -> String {
    match value {
        CellValue::Number(n) => n.to_string(),
        CellValue::Text(t) | CellValue::Error(t) => t.clone(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::Empty => String::new(),
    }
}

struct Source<'a> {
    wb: &'a XlsxWorkbook,
    owner: &'a str,
    views: Vec<bitefoundry_xlsx::SheetViewMeta>,
}
impl<'a> Source<'a> {
    fn new(wb: &'a XlsxWorkbook, id: u32, visible_only: bool) -> Self {
        let owner = wb
            .info()
            .sheets
            .iter()
            .find(|s| s.sheet_id == id)
            .map_or("", |s| s.name.as_str());
        let views = if visible_only {
            wb.view_meta().sheets
        } else {
            vec![]
        };
        Self { wb, owner, views }
    }
    fn local(&self, c: &ChartInfo, f: &str) -> Option<SheetTarget> {
        target(f, self.owner).filter(|_| c.external_source.is_none())
    }
    fn name(&self, c: &ChartInfo, s: &ChartSeries) -> Option<String> {
        (s.name_formula.as_deref())
            .and_then(|f| self.local(c, f))
            .and_then(|t| self.read(Some(&t), &[]).first().map(label))
            .filter(|n| !n.is_empty())
            .or_else(|| s.name.clone())
    }
    // Preserve sparse positions, including blanks between two populated cells.
    fn read(&self, t: Option<&SheetTarget>, cache: &[CellValue]) -> Vec<CellValue> {
        let Some(t) = t else { return cache.to_vec() };
        let r = t.range;
        if r.start.row != r.end.row && r.start.col != r.end.col {
            return cache.to_vec();
        }
        let Ok(cells) = self.wb.get_range(t) else {
            return cache.to_vec();
        };
        if cells.is_empty() && !cache.is_empty() {
            return cache.to_vec();
        }
        let mut values = vec![CellValue::Empty; r.cell_count() as usize];
        for c in cells {
            values[((c.coord.row - r.start.row) + (c.coord.col - r.start.col)) as usize] = c.value;
        }
        values
    }
    fn hidden(&self, t: Option<&SheetTarget>, i: usize) -> bool {
        t.is_some_and(|t| {
            self.views
                .iter()
                .find(|v| v.name.eq_ignore_ascii_case(&t.sheet))
                .is_some_and(|v| {
                    let c = coord_at(t.range, i);
                    v.hidden_rows.contains(&c.row) || v.hidden_cols.contains(&c.col)
                })
        })
    }
}
fn coord_at(r: CellRange, i: usize) -> CellCoord {
    let mut c = r.start;
    if r.start.row == r.end.row {
        c.col += i as u32;
    } else {
        c.row += i as u32;
    }
    c
}
struct Point {
    category: String,
    address: Option<String>,
    x: Option<f64>,
    value: Option<f64>,
    base: f64,
    end: f64,
}
struct Series {
    name: String,
    color: Color,
    points: Vec<Point>,
}
/// The name of each series: its reference cell, or else the text saved with the chart.
pub(crate) fn series_names(wb: &XlsxWorkbook, id: u32, c: &ChartInfo) -> Vec<Option<String>> {
    let src = Source::new(wb, id, false);
    c.series.iter().map(|s| src.name(c, s)).collect()
}
fn data(wb: &XlsxWorkbook, id: u32, c: &ChartInfo, visible_only: bool) -> Vec<Series> {
    let src = Source::new(wb, id, visible_only);
    let local = |f: &str| src.local(c, f);
    c.series
        .iter()
        .take(if c.kind == Pie { 1 } else { usize::MAX })
        .enumerate()
        .map(|(i, s)| {
            let addresses = target(&s.values_formula, src.owner);
            let values = addresses.as_ref().filter(|_| c.external_source.is_none());
            let cats = s.categories_formula.as_deref().and_then(local);
            let categories = src.read(cats.as_ref(), &s.categories);
            let name = src
                .name(c, s)
                .unwrap_or_else(|| format!("Series {}", i + 1));
            let points = src
                .read(values, &s.values)
                .iter()
                .enumerate()
                .filter(|(j, _)| !src.hidden(values, *j) && !src.hidden(cats.as_ref(), *j))
                .map(|(j, v)| {
                    let cat = categories.get(j);
                    let x = if cat.is_none() && categories.is_empty() {
                        Some((j + 1) as f64)
                    } else {
                        cat.and_then(|v| number(v, EmptyCellsMode::Gap))
                    };
                    let value =
                        number(v, c.empty_cells).filter(|_| c.kind != Scatter || x.is_some());
                    let address = addresses
                        .as_ref()
                        .filter(|t| (j as u64) < t.range.cell_count())
                        .map(|t| format!("{}!{}", t.sheet, coord_at(t.range, j)));
                    Point {
                        category: cat.map(label).unwrap_or_else(|| (j + 1).to_string()),
                        address,
                        x,
                        value,
                        base: 0.,
                        end: value.unwrap_or_default(),
                    }
                })
                .collect();
            Series {
                name,
                color: color(&s.color, palette(i)),
                points,
            }
        })
        .collect()
}
fn hover(s: &Series, p: &Point, [x, y, w, h]: Rect) -> ChartHoverTarget {
    ChartHoverTarget {
        x,
        y,
        w,
        h,
        series: s.name.clone(),
        category: p.category.clone(),
        value: p.value.unwrap_or_default().to_string(),
        address: p.address.clone(),
    }
}

/// Slice targets are emitted in the same order as wedges, from the outer ring inward.
pub fn hover_hit(scene: &ChartScene, x_pt: f32, y_pt: f32) -> Option<&ChartHoverTarget> {
    let mut targets = scene.hover_targets.iter().rev();
    let mut slices = false;
    for op in scene.ops.iter().rev() {
        match *op {
            Op::Circle {
                center: [x, y],
                radius,
                color: PAPER,
            } if (x_pt - x).hypot(y_pt - y) < radius
                && (slices || scene.ops.iter().any(|op| matches!(op, Op::PieSlice { .. }))) =>
            {
                return None
            }
            Op::PieSlice {
                center: [x, y],
                radius,
                start_rad,
                sweep_rad,
                ..
            } => {
                slices = true;
                let hit = targets.next()?;
                let angle = ((y_pt - y).atan2(x_pt - x) - start_rad).rem_euclid(TAU);
                if (x_pt - x).hypot(y_pt - y) <= radius && angle <= sweep_rad {
                    return Some(hit);
                }
            }
            _ => {}
        }
    }
    if slices {
        return None;
    }
    targets.find(|t| x_pt >= t.x && x_pt <= t.x + t.w && y_pt >= t.y && y_pt <= t.y + t.h)
}

fn legend(scene: &mut ChartScene, rect: &mut Rect, pos: LegendPos, entries: Vec<(&str, Color)>) {
    let [x, y, w, h] = *rect;
    let side = matches!(
        pos,
        LegendPos::Left | LegendPos::Right | LegendPos::TopRight
    );
    let width = if side {
        (w * 0.28).min(90.)
    } else {
        w / entries.len().min((w / 45.) as usize).max(1) as f32
    };
    let (left, top) = match pos {
        LegendPos::Left => {
            rect[0] += width;
            (x, y)
        }
        LegendPos::Right | LegendPos::TopRight => (x + w - width, y),
        LegendPos::Top => {
            rect[1] += 15.;
            (x, y)
        }
        LegendPos::Bottom => (x, y + h - 12.),
    };
    if side {
        rect[2] -= width;
    } else {
        rect[3] -= 15.;
    }
    for (i, (name, color)) in entries.into_iter().enumerate() {
        let (a, b) = if side {
            (left, top + i as f32 * 13.)
        } else {
            (left + i as f32 * width, top)
        };
        if b + 10. > y + h || a + width > x + w + 0.1 {
            break;
        }
        scene.ops.push(Op::FillRect {
            rect: [a, b + 3., 7., 7.],
            color,
        });
        text(scene, a + 10., b + 10., name, Align::Left, width - 12.);
    }
}

pub fn build_chart_scene(
    wb: &XlsxWorkbook,
    sheet_id: u32,
    chart: &ChartInfo,
    display: &ChartDisplay,
    width_pt: f32,
    height_pt: f32,
) -> ChartScene {
    let mut scene = ChartScene {
        width_pt,
        height_pt,
        title: chart.title.clone(),
        ..Default::default()
    };
    scene.ops.push(Op::FillRect {
        rect: [0., 0., width_pt, height_pt],
        color: PAPER,
    });
    let mid = width_pt / 2.;
    let mut top = 6.;
    if let Some(title) = &chart.title {
        text(
            &mut scene,
            mid,
            top + 10.,
            title,
            Align::Center,
            width_pt - 12.,
        );
        top += 17.;
    }
    if let Some(source) = &chart.external_source {
        let badge = format!("External · {source}");
        scene.ops.push(Op::FillRect {
            rect: [6., top, width_pt - 12., 14.],
            color: GRID,
        });
        text(
            &mut scene,
            mid,
            top + 10.,
            &badge,
            Align::Center,
            width_pt - 16.,
        );
        top += 18.;
    }
    if chart.is_3d_unsupported || chart.unsupported_plot.is_some() {
        let kind = chart
            .unsupported_plot
            .clone()
            .unwrap_or_else(|| format!("3D {}", super::text_ui::words(&chart.kind)));
        text(
            &mut scene,
            mid,
            top + 15.,
            &format!("Read-only · {kind}"),
            Align::Center,
            width_pt - 10.,
        );
        let names = chart
            .series
            .iter()
            .filter_map(|s| s.name.as_deref())
            .collect::<Vec<_>>()
            .join(", ");
        text(
            &mut scene,
            mid,
            top + 32.,
            &format!("{} series · {names}", chart.series.len()),
            Align::Center,
            width_pt - 10.,
        );
        return scene;
    }
    let mut series = data(wb, sheet_id, chart, display.plot_visible_only);
    let round = matches!(chart.kind, Pie | Doughnut);
    let mut rect = [6., top, width_pt - 12., height_pt - top - 6.];
    if let Some(pos) = chart.legend.filter(|_| !series.is_empty()) {
        let entries = if round {
            series[0]
                .points
                .iter()
                .enumerate()
                .map(|(i, p)| (p.category.as_str(), palette(i)))
                .collect()
        } else {
            series.iter().map(|s| (s.name.as_str(), s.color)).collect()
        };
        legend(&mut scene, &mut rect, pos, entries);
    }
    if round {
        rings(
            &mut scene,
            &series,
            chart.kind == Pie,
            display.data_labels,
            rect,
        );
    } else if series
        .iter()
        .flat_map(|s| &s.points)
        .any(|p| p.value.is_some())
    {
        cartesian(&mut scene, &mut series, chart, display.data_labels, rect);
    }
    if scene.hover_targets.is_empty() {
        text(
            &mut scene,
            mid,
            (height_pt + top) / 2.,
            "No data",
            Align::Center,
            width_pt,
        );
    }
    scene
}

// Reserve label space across all series and paint the labels last.
#[derive(Default)]
struct Labels {
    slots: std::collections::HashSet<(i32, i32)>,
    entries: Vec<([f32; 2], Option<[f32; 2]>, String)>,
}
impl Labels {
    fn add(&mut self, [x, y]: [f32; 2], leader: Option<[f32; 2]>, value: &str) {
        let (a, b) = ((x / 16.).floor() as i32, (y / 6.).floor() as i32);
        let cells = [(a, b), (a + 1, b), (a, b + 1), (a + 1, b + 1)];
        if cells.iter().all(|p| !self.slots.contains(p)) {
            self.slots.extend(cells);
            self.entries.push(([x, y], leader, value.into()));
        }
    }
    fn paint(self, scene: &mut ChartScene) {
        for ([x, y], leader, value) in self.entries {
            if let Some(from) = leader {
                line(scene, from, [x, y], INK);
            }
            let w = (value.len().min(6) * 5 + 2) as f32;
            scene.ops.push(Op::FillRect {
                rect: [x - w / 2., y - 5., w, 10.],
                color: [255, 255, 255, 210],
            });
            text(scene, x, y + 3., &value, Align::Center, 30.);
        }
    }
}
fn rings(scene: &mut ChartScene, series: &[Series], pie: bool, labels: bool, [x, y, w, h]: Rect) {
    let center = [x + w / 2., y + h / 2.];
    let outer = w.min(h) / 2. - if labels { 16. } else { 1. };
    if outer <= 0. || series.is_empty() {
        return;
    }
    let hole = if pie { 0. } else { outer * 0.4 };
    let step = (outer - hole) / series.len() as f32;
    let point = |angle: f32, r: f32| [center[0] + r * angle.cos(), center[1] + r * angle.sin()];
    let mut annotations = Labels::default();
    for (ring, s) in series.iter().enumerate() {
        let radius = outer - ring as f32 * step;
        let sum: f64 = s.points.iter().filter_map(|p| p.value).map(f64::abs).sum();
        if ring > 0 {
            scene.ops.push(Op::Circle {
                center,
                radius,
                color: PAPER,
            });
        }
        if sum == 0. {
            continue;
        }
        let mut start = -FRAC_PI_2;
        for (i, p) in s.points.iter().enumerate() {
            let sweep = TAU * (p.value.unwrap_or_default().abs() / sum) as f32;
            if sweep <= 0. {
                continue;
            }
            scene.ops.push(Op::PieSlice {
                center,
                radius,
                start_rad: start,
                sweep_rad: sweep,
                color: palette(i),
            });
            let inner = (radius - step).max(0.);
            let mut lo = point(start, inner);
            let mut hi = lo;
            for theta in [
                start,
                start + sweep,
                0.,
                FRAC_PI_2,
                2. * FRAC_PI_2,
                3. * FRAC_PI_2,
            ] {
                if (theta - start).rem_euclid(TAU) > sweep + 0.00001 {
                    continue;
                }
                for r in [inner, radius] {
                    for (axis, v) in point(theta, r).into_iter().enumerate() {
                        lo[axis] = lo[axis].min(v);
                        hi[axis] = hi[axis].max(v);
                    }
                }
            }
            let hit = hover(s, p, [lo[0], lo[1], hi[0] - lo[0], hi[1] - lo[1]]);
            if labels {
                let angle = start + sweep / 2.;
                let tiny = sweep * radius < 20.;
                let at = point(
                    angle,
                    if tiny {
                        outer + 11.
                    } else {
                        radius - step * 0.35
                    },
                );
                annotations.add(at, tiny.then(|| point(angle, radius)), &hit.value);
            }
            scene.hover_targets.push(hit);
            start += sweep;
        }
    }
    if !pie {
        scene.ops.push(Op::Circle {
            center,
            radius: hole,
            color: PAPER,
        });
    }
    annotations.paint(scene);
}

struct Axis {
    min: f64,
    max: f64,
    step: f64,
}
impl Axis {
    fn nice(mut min: f64, mut max: f64, span: f32) -> Self {
        if min == max {
            let pad = (min.abs() * 0.1).max(1.);
            min -= pad;
            max += pad;
        }
        let raw = (max - min) / f64::from((span / 40.).clamp(2., 8.));
        let unit = 10f64.powf(raw.log10().floor());
        let step = [1., 2., 5., 10.]
            .into_iter()
            .map(|n| n * unit)
            .find(|&v| v >= raw)
            .unwrap_or(raw);
        Self {
            min: (min / step).floor() * step,
            max: (max / step).ceil() * step,
            step,
        }
    }
    fn fraction(&self, v: f64) -> f32 {
        ((v - self.min) / (self.max - self.min)) as f32
    }
    fn ticks(&self) -> impl Iterator<Item = (f32, String)> + '_ {
        (0..=12)
            .map(|i| self.min + i as f64 * self.step)
            .take_while(|&v| v <= self.max + self.step * 0.01)
            .map(|v| {
                let digits = (-self.step.log10().floor()).clamp(0., 8.) as usize;
                let n = if v.abs() < self.step * 1e-8 { 0. } else { v };
                (
                    self.fraction(v),
                    if n.abs() >= 1e6 || (n != 0. && n.abs() < 1e-5) {
                        format!("{n:.1e}")
                    } else {
                        format!("{n:.digits$}")
                    },
                )
            })
    }
}
fn stack(series: &mut [Series], n: usize, percent: bool) {
    let mut totals = vec![[0.; 2]; n];
    if percent {
        for (i, p) in series.iter().flat_map(|s| s.points.iter().enumerate()) {
            let v = p.end;
            totals[i][usize::from(v < 0.)] += v.abs();
        }
    }
    let mut sums = vec![[0.; 2]; n];
    for s in series {
        for (i, p) in s.points.iter_mut().enumerate() {
            let sign = usize::from(p.end < 0.);
            p.base = sums[i][sign];
            if percent && totals[i][sign] > 0. {
                p.end = p.end / totals[i][sign] * 100.;
            }
            p.end += p.base;
            sums[i][sign] = p.end;
        }
    }
}
fn bounds(vals: impl Iterator<Item = f64>) -> (f64, f64) {
    vals.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
        (a.min(v), b.max(v))
    })
}
fn cartesian(
    scene: &mut ChartScene,
    series: &mut [Series],
    c: &ChartInfo,
    labels: bool,
    [x, y, w, h]: Rect,
) {
    let horizontal = c.kind == Bar;
    let scatter = c.kind == Scatter;
    let bars = matches!(c.kind, Col | Bar);
    let stacked = !scatter
        && matches!(
            c.grouping,
            ChartGrouping::Stacked | ChartGrouping::PercentStacked
        );
    let n = series
        .iter()
        .map(|s| s.points.len())
        .max()
        .unwrap_or_default();
    if stacked {
        stack(series, n, c.grouping == ChartGrouping::PercentStacked);
    }
    let (xt, yt) = if horizontal {
        (&c.value_axis_title, &c.category_axis_title)
    } else {
        (&c.category_axis_title, &c.value_axis_title)
    };
    let (left, top) = (x + 40., y + if yt.is_some() { 20. } else { 7. });
    let (right, bottom) = (x + w - 14., y + h - if xt.is_some() { 30. } else { 16. });
    if right <= left || bottom <= top {
        return;
    }
    if let Some(t) = xt {
        text(scene, (left + right) / 2., y + h - 1., t, Align::Center, w);
    }
    if let Some(t) = yt {
        text(scene, x, y + 9., t, Align::Left, w);
    }
    let (length, span) = if horizontal {
        (bottom - top, right - left)
    } else {
        (right - left, bottom - top)
    };
    let pos = |f: f32| {
        if horizontal {
            left + span * f
        } else {
            bottom - span * f
        }
    };
    let points = || {
        series
            .iter()
            .flat_map(|s| &s.points)
            .filter(|p| p.value.is_some())
    };
    let (lo, hi) = bounds(points().map(|p| p.end));
    let axis = if scatter {
        Axis::nice(lo, hi, span)
    } else {
        Axis::nice(lo.min(0.), hi.max(0.), span)
    };
    let value = |v| pos(axis.fraction(v));
    let zero = value(0f64.clamp(axis.min, axis.max));
    for (f, mut s) in axis.ticks() {
        if stacked && c.grouping == ChartGrouping::PercentStacked {
            s.push('%');
        }
        let v = pos(f);
        let color = if (v - zero).abs() < 0.01 { INK } else { GRID };
        if horizontal {
            line(scene, [v, top], [v, bottom], color);
            text(scene, v, bottom + 12., &s, Align::Center, 38.);
        } else {
            line(scene, [left, v], [right, v], color);
            text(scene, left - 4., v + 3., &s, Align::Right, 36.);
        }
    }
    let slot = length / n as f32;
    let category = |i: usize| {
        if horizontal {
            bottom - slot * (i as f32 + 0.5)
        } else {
            left + slot * (i as f32 + 0.5)
        }
    };
    let x_axis = if scatter {
        let (lo, hi) = bounds(points().filter_map(|p| p.x));
        let axis = Axis::nice(lo, hi, length);
        for (f, s) in axis.ticks() {
            let u = left + f * length;
            line(scene, [u, top], [u, bottom], GRID);
            text(scene, u, bottom + 12., &s, Align::Center, 36.);
        }
        Some(axis)
    } else {
        let stride = ((if horizontal { 13. } else { 38. }) / slot).ceil().max(1.) as usize;
        let longest = series.iter().max_by_key(|s| s.points.len()).unwrap();
        for i in (0..n).step_by(stride) {
            let s = &longest.points[i].category;
            if horizontal {
                text(scene, left - 4., category(i) + 3., s, Align::Right, 36.);
            } else {
                text(
                    scene,
                    category(i),
                    bottom + 12.,
                    s,
                    Align::Center,
                    slot * stride as f32,
                );
            }
        }
        None
    };
    let count = if stacked { 1 } else { series.len() };
    let width = slot * 0.76 / count as f32;
    let mut annotations = Labels::default();
    for (j, s) in series.iter().enumerate() {
        let color = s.color;
        let mut prev = None;
        for (i, p) in s.points.iter().enumerate() {
            if p.value.is_none() {
                if c.empty_cells != EmptyCellsMode::Span {
                    prev = None;
                }
                continue;
            }
            let u = x_axis
                .as_ref()
                .map_or_else(|| category(i), |a| left + length * a.fraction(p.x.unwrap()));
            let (a, b) = (value(p.base), value(p.end));
            let (rect, lx, ly) = if bars {
                let start = u - 0.38 * slot + if stacked { 0. } else { j as f32 * width };
                let size = (b - a).abs();
                let rect = if horizontal {
                    [a.min(b), start, size, width]
                } else {
                    [start, a.min(b), width, size]
                };
                if size > 0. {
                    scene.ops.push(Op::FillRect { rect, color });
                }
                (rect, rect[0] + rect[2] / 2., rect[1] + rect[3] / 2. + 3.)
            } else {
                if let Some((px, py, base)) = prev {
                    if c.kind == Area {
                        scene.ops.push(Op::Polygon {
                            points: vec![[px, base], [px, py], [u, b], [u, a]],
                            color: [color[0], color[1], color[2], 145],
                        });
                    }
                    scene.ops.push(Op::StrokeLine {
                        from: [px, py],
                        to: [u, b],
                        width: 1.5,
                        color,
                    });
                }
                prev = Some((u, b, a));
                scene.ops.push(Op::Circle {
                    center: [u, b],
                    radius: 2.6,
                    color,
                });
                ([u - 3., b - 3., 6., 6.], u, b - 5.)
            };
            let hit = hover(s, p, rect);
            if labels {
                annotations.add([lx, ly - 3.], None, &hit.value);
            }
            scene.hover_targets.push(hit);
        }
    }
    annotations.paint(scene);
}

fn spark_values(src: &Source<'_>, g: &SparklineGroupInfo, i: usize) -> Vec<Option<f64>> {
    let Some(item) = g.items.get(i) else {
        return vec![];
    };
    let t = target(&item.formula, src.owner);
    let mut values: Vec<_> = src
        .read(t.as_ref(), &[])
        .iter()
        .enumerate()
        .filter(|(i, _)| !src.hidden(t.as_ref(), *i))
        .map(|(_, v)| number(v, g.empty_cells))
        .collect();
    if g.right_to_left {
        values.reverse();
    }
    values
}
fn win(v: f64) -> f64 {
    if v == 0. {
        0.
    } else {
        v.signum()
    }
}
pub fn build_sparkline_scene(
    wb: &XlsxWorkbook,
    sheet_id: u32,
    group: &SparklineGroupInfo,
    axes: &SparklineAxes,
    item_idx: usize,
    width_pt: f32,
    height_pt: f32,
) -> ChartScene {
    let mut scene = ChartScene {
        width_pt,
        height_pt,
        ..Default::default()
    };
    let src = Source::new(wb, sheet_id, !group.display_hidden);
    let values = spark_values(&src, group, item_idx);
    let (low, high) = bounds(values.iter().flatten().copied());
    if low > high || width_pt <= 0. || height_pt <= 0. {
        return scene;
    }
    let (mut min, mut max) = (low, high);
    let stacked = group.kind == SparklineKind::Stacked;
    let is_line = group.kind == SparklineKind::Line;
    if stacked {
        (min, max) = (-1., 1.);
    } else if axes.group_min || axes.group_max {
        for i in (0..group.items.len()).filter(|&i| i != item_idx) {
            let (a, b) = bounds(spark_values(&src, group, i).into_iter().flatten());
            if axes.group_min {
                min = min.min(a);
            }
            if axes.group_max {
                max = max.max(b);
            }
        }
    }
    if !is_line {
        min = min.min(0.);
        max = max.max(0.);
    }
    let pad = (height_pt / 4.).min(width_pt / 4.).min(2.);
    let y = |v: f64| {
        if min == max {
            height_pt / 2.
        } else {
            pad + (height_pt - 2. * pad) * ((max - v) / (max - min)) as f32
        }
    };
    let colors = &group.colors;
    let main = color(&colors.series, palette(0));
    let axis = y(0.);
    if group.display_axis && min <= 0. && max >= 0. {
        line(
            &mut scene,
            [0., axis],
            [width_pt, axis],
            color(&colors.axis, INK),
        );
    }
    let mut prev = None;
    let width = width_pt / values.len() as f32;
    let mut markers = vec![];
    for (i, v) in values.iter().enumerate() {
        let Some(v) = *v else {
            if group.empty_cells != EmptyCellsMode::Span {
                prev = None;
            }
            continue;
        };
        let accent = [
            (group.high && v == high, &colors.high, palette(2)),
            (group.low && v == low, &colors.low, palette(1)),
            (
                group.first && i == usize::from(group.right_to_left) * (values.len() - 1),
                &colors.first,
                main,
            ),
            (
                group.last && i == usize::from(!group.right_to_left) * (values.len() - 1),
                &colors.last,
                main,
            ),
            (group.negative && v < 0., &colors.negative, palette(1)),
        ]
        .into_iter()
        .find(|t| t.0)
        .map(|(_, c, f)| color(c, f));
        let b = y(if stacked { win(v) } else { v });
        if is_line {
            let a = if values.len() == 1 {
                width_pt / 2.
            } else {
                pad + (width_pt - 2. * pad) * i as f32 / (values.len() - 1) as f32
            };
            let to = [a, b];
            if let Some(from) = prev {
                scene.ops.push(Op::StrokeLine {
                    from,
                    to,
                    width: group.line_weight as f32,
                    color: main,
                });
            }
            prev = Some(to);
            if group.markers || accent.is_some() || values.len() == 1 {
                markers.push(Op::Circle {
                    center: to,
                    radius: pad,
                    color: accent.unwrap_or_else(|| color(&colors.markers, main)),
                });
            }
        } else if b != axis {
            scene.ops.push(Op::FillRect {
                rect: [
                    (i as f32 + 0.1) * width,
                    b.min(axis),
                    width * 0.8,
                    (b - axis).abs(),
                ],
                color: accent.unwrap_or(main),
            });
        }
    }
    scene.ops.extend(markers);
    scene
}
fn blocks(values: &[Option<f64>], stacked: bool, max_cols: usize, scale: [char; 8]) -> String {
    let (min, max) = bounds(values.iter().flatten().copied());
    let n = max_cols.min(values.len());
    (0..n)
        .map(|i| {
            let j = i * (values.len() - 1) / n.saturating_sub(1).max(1);
            match values[j] {
                None => ' ',
                Some(v) if stacked => {
                    if v > 0. {
                        '▲'
                    } else if v < 0. {
                        '▼'
                    } else {
                        '–'
                    }
                }
                Some(v) => {
                    scale[if max == min {
                        3
                    } else {
                        ((v - min) / (max - min) * 7.).round() as usize
                    }]
                }
            }
        })
        .collect()
}
pub fn sparkline_text_bars(
    wb: &XlsxWorkbook,
    sheet_id: u32,
    group: &SparklineGroupInfo,
    item_idx: usize,
    max_cols: usize,
) -> String {
    let src = Source::new(wb, sheet_id, !group.display_hidden);
    blocks(
        &spark_values(&src, group, item_idx),
        group.kind == SparklineKind::Stacked,
        max_cols,
        ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'],
    )
}
pub fn chart_text_summary(
    wb: &XlsxWorkbook,
    sheet_id: u32,
    chart: &ChartInfo,
    width: usize,
    height: usize,
) -> Vec<String> {
    if height == 0 || width == 0 {
        return vec![];
    }
    let status = if chart.is_3d_unsupported || chart.unsupported_plot.is_some() {
        " [read-only]"
    } else if chart.external_source.is_some() {
        " [external]"
    } else {
        ""
    };
    let mut lines = vec![format!(
        "{}{status} {}",
        super::text_ui::words(&chart.kind),
        chart.title.as_deref().unwrap_or_default()
    )];
    let visible = wb
        .chart_display(sheet_id, &chart.id)
        .is_ok_and(|d| d.plot_visible_only);
    let series = data(wb, sheet_id, chart, visible);
    for s in series.iter().take(height - 1) {
        let values: Vec<_> = s.points.iter().map(|p| p.value).collect();
        let name = truncate_width(&s.name, width / 2);
        lines.push(format!(
            "{name} {}",
            blocks(
                &values,
                false,
                width.saturating_sub(width / 2 + 1),
                ['.', ':', '-', '=', '+', '*', '#', '@']
            )
        ));
    }
    if lines.len() < height {
        lines.push(format!(
            "Category | {}",
            series
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(" | ")
        ));
        for i in 0..height - lines.len() {
            let Some(p) = series.iter().find_map(|s| s.points.get(i)) else {
                break;
            };
            let row = series
                .iter()
                .map(|s| {
                    s.points
                        .get(i)
                        .and_then(|p| p.value)
                        .map_or_else(|| "-".into(), |v| v.to_string())
                })
                .collect::<Vec<_>>();
            lines.push(format!("{} | {}", p.category, row.join(" | ")));
        }
    }
    lines
        .into_iter()
        .map(|s| truncate_width(&sanitize_terminal_inline(&s), width))
        .collect()
}

const EMU: f64 = 9525.;
/// Metrics are unzoomed. Scale exactly once at the screen boundary.
pub fn anchor_px_rect(
    anchor: TwoCellAnchor,
    cols: &AxisMetrics,
    rows: &AxisMetrics,
    zoom: f32,
) -> Rect {
    let at = |m: &AxisMetrics, i: u32, off: i64| {
        (m.offset_of(i + 1) + off as f64 / EMU) * f64::from(zoom)
    };
    let x = at(cols, anchor.from_col, anchor.from_col_off);
    let y = at(rows, anchor.from_row, anchor.from_row_off);
    [
        x as f32,
        y as f32,
        (at(cols, anchor.to_col, anchor.to_col_off) - x) as f32,
        (at(rows, anchor.to_row, anchor.to_row_off) - y) as f32,
    ]
}
pub fn px_rect_to_anchor(
    [x, y, w, h]: Rect,
    cols: &AxisMetrics,
    rows: &AxisMetrics,
    zoom: f32,
) -> TwoCellAnchor {
    let at = |m: &AxisMetrics, p: f64, max: u32| {
        let px = (p / f64::from(zoom)).max(0.).min(m.offset_of(max + 1));
        let i = m.index_at(px).min(max);
        (i - 1, ((px - m.offset_of(i)) * EMU).round() as i64)
    };
    let (x, y) = (x as f64, y as f64);
    let (from_col, from_col_off) = at(cols, x, CellCoord::MAX_COL);
    let (from_row, from_row_off) = at(rows, y, CellCoord::MAX_ROW);
    let (to_col, to_col_off) = at(cols, x + w as f64, CellCoord::MAX_COL);
    let (to_row, to_row_off) = at(rows, y + h as f64, CellCoord::MAX_ROW);
    TwoCellAnchor {
        from_col,
        from_row,
        from_col_off,
        from_row_off,
        to_col,
        to_row,
        to_col_off,
        to_row_off,
    }
}
const HANDLES: [[f32; 2]; 8] = [
    [0., 0.],
    [0.5, 0.],
    [1., 0.],
    [1., 0.5],
    [1., 1.],
    [0.5, 1.],
    [0., 1.],
    [0., 0.5],
];
pub fn chart_handles([x, y, w, h]: Rect) -> [Rect; 8] {
    HANDLES.map(|[a, b]| [x + a * w - 3., y + b * h - 3., 6., 6.])
}
pub fn resize_anchor_by_handle(
    anchor: TwoCellAnchor,
    handle: usize,
    delta: [f32; 2],
    cols: &AxisMetrics,
    rows: &AxisMetrics,
    zoom: f32,
) -> TwoCellAnchor {
    let Some(h) = HANDLES.get(handle) else {
        return anchor;
    };
    let mut r = anchor_px_rect(anchor, cols, rows, zoom);
    for i in 0..2 {
        if h[i] == 0. {
            let d = delta[i].max(-r[i]).min(r[i + 2] - zoom);
            r[i] += d;
            r[i + 2] -= d;
        } else if h[i] == 1. {
            r[i + 2] = (r[i + 2] + delta[i]).max(zoom);
        }
    }
    px_rect_to_anchor(r, cols, rows, zoom)
}
pub fn nudge_anchor(
    anchor: TwoCellAnchor,
    delta: [f32; 2],
    cols: &AxisMetrics,
    rows: &AxisMetrics,
    zoom: f32,
) -> TwoCellAnchor {
    let mut r = anchor_px_rect(anchor, cols, rows, zoom);
    for i in 0..2 {
        r[i] = (r[i] + delta[i]).max(0.);
    }
    px_rect_to_anchor(r, cols, rows, zoom)
}
pub fn build_chart_move_edit(sheet_id: u32, id: &str, anchor: TwoCellAnchor) -> XlsxEdit {
    XlsxEdit::Chart(ChartEdit::Move {
        sheet_id,
        id: id.into(),
        anchor,
    })
}

#[derive(Debug)]
pub struct ChartInspector {
    pub sheet_id: u32,
    pub chart: ChartInfo,
    /// Separate from ChartEdit in the engine. Pass this to the preview and export scene.
    pub display: ChartDisplay,
    selection: Option<(String, CellRange)>,
    pub by_rows: bool,
    inserting: bool,
    read_only: bool,
}
impl ChartInspector {
    pub fn insert(
        sheet_id: u32,
        sheet: &str,
        selection: CellRange,
        anchor: TwoCellAnchor,
    ) -> Result<Self> {
        let chart = ChartInfo {
            id: String::new(),
            part_path: String::new(),
            anchor,
            kind: Col,
            grouping: ChartGrouping::Clustered,
            title: None,
            legend: Some(LegendPos::Right),
            category_axis_title: None,
            value_axis_title: None,
            empty_cells: EmptyCellsMode::Gap,
            series: vec![],
            is_3d_unsupported: false,
            unsupported_plot: None,
            external_source: None,
        };
        let mut state = Self {
            sheet_id,
            chart,
            display: ChartDisplay {
                data_labels: false,
                plot_visible_only: true,
            },
            selection: None,
            by_rows: false,
            read_only: false,
            inserting: true,
        };
        state.set_source(sheet, selection, false)?;
        Ok(state)
    }
    pub fn edit(sheet_id: u32, chart: ChartInfo, display: ChartDisplay) -> Self {
        Self {
            sheet_id,
            inserting: false,
            read_only: chart.is_3d_unsupported || chart.unsupported_plot.is_some(),
            chart,
            display,
            selection: None,
            by_rows: false,
        }
    }
    pub fn set_source(&mut self, sheet: &str, selection: CellRange, by_rows: bool) -> Result<()> {
        ensure!(
            !self.read_only && self.chart.external_source.is_none(),
            "Cannot replace this source"
        );
        ensure!(
            selection.is_valid()
                && selection.start.col < selection.end.col
                && selection.start.row < selection.end.row,
            "Select categories, headers and data"
        );
        self.selection = Some((sheet.into(), selection));
        self.set_by_rows(by_rows)
    }
    pub fn set_by_rows(&mut self, by_rows: bool) -> Result<()> {
        let Some((sheet, r)) = &self.selection else {
            anyhow::bail!("Select a source range first");
        };
        let (a, b) = (r.start, r.end);
        let (start, end) = if by_rows {
            (a.row, b.row)
        } else {
            (a.col, b.col)
        };
        let prefix = format!("'{}'!", sheet.replace('\'', "''"));
        let values = |i| {
            if by_rows {
                format!(
                    "{prefix}{}:{}",
                    CellCoord {
                        row: i,
                        col: a.col + 1
                    },
                    CellCoord { row: i, col: b.col }
                )
            } else {
                format!(
                    "{prefix}{}:{}",
                    CellCoord {
                        row: a.row + 1,
                        col: i
                    },
                    CellCoord { row: b.row, col: i }
                )
            }
        };
        self.by_rows = by_rows;
        self.chart.series = (start + 1..=end)
            .map(|i| {
                let header = if by_rows {
                    CellCoord { row: i, col: a.col }
                } else {
                    CellCoord { row: a.row, col: i }
                };
                ChartSeries {
                    name_formula: Some(format!("{prefix}{header}")),
                    categories_formula: Some(values(start)),
                    values_formula: values(i),
                    ..Default::default()
                }
            })
            .collect();
        Ok(())
    }
    pub fn save(&self) -> Result<XlsxEdit> {
        ensure!(
            !self.read_only
                && !self.chart.is_3d_unsupported
                && self.chart.unsupported_plot.is_none(),
            "Unsupported chart is read-only"
        );
        let mut chart = self.chart.clone();
        if chart.kind == Pie {
            chart.series.truncate(1);
        }
        chart.grouping = match (chart.kind, chart.grouping) {
            (Scatter | Pie | Doughnut, _) | (Line | Area, ChartGrouping::Clustered) => {
                ChartGrouping::Standard
            }
            (Col | Bar, ChartGrouping::Standard) => ChartGrouping::Clustered,
            (_, g) => g,
        };
        let sheet_id = self.sheet_id;
        Ok(XlsxEdit::Chart(if self.inserting {
            ChartEdit::Add { sheet_id, chart }
        } else {
            ChartEdit::Update { sheet_id, chart }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{export::scene::paint_chart_scene_pixmap, ops::WorkbookSession};
    use bitefoundry_xlsx::{AxisEdit, ChartKind, EditValue, SparklineColors, SparklineItem};
    use CellValue::{Empty, Error, Number as N};

    fn inspector() -> ChartInspector {
        ChartInspector::insert(
            1,
            "Sheet1",
            CellRange::parse("A1:C4").unwrap(),
            TwoCellAnchor {
                to_col: 5,
                to_row: 10,
                ..Default::default()
            },
        )
        .unwrap()
    }
    fn sample(kind: ChartKind) -> ChartInfo {
        let mut c = inspector().chart;
        c.id = "chart1".into();
        c.kind = kind;
        c.title = Some("Revenue".into());
        c.category_axis_title = Some("Time".into());
        c.value_axis_title = Some("USD".into());
        for (i, s) in c.series.iter_mut().enumerate() {
            s.name = Some(format!("Group {i}"));
            s.categories = vec![N(1.), N(2.), N(10.)];
            s.values = vec![N(4.), N(-8.), N(6.)];
        }
        c
    }
    fn scene(c: &ChartInfo) -> ChartScene {
        build_chart_scene(
            &XlsxWorkbook::create_blank().unwrap(),
            1,
            c,
            &ChartDisplay {
                data_labels: true,
                plot_visible_only: true,
            },
            360.,
            240.,
        )
    }
    fn has(s: &ChartScene, needle: &str) -> bool {
        s.ops
            .iter()
            .any(|op| matches!(op,Op::TextLabel{text,..} if text.contains(needle)))
    }

    #[test]
    fn six_plot_families_and_hidpi() -> Result<()> {
        for kind in [Col, Bar, Line, Area, Scatter, Pie, Doughnut] {
            let c = sample(kind);
            let s = scene(&c);
            assert!(has(&s, "Revenue"));
            assert_eq!(s.hover_targets.len(), if kind == Pie { 3 } else { 6 });
            if !matches!(kind, Pie | Doughnut) {
                assert!(has(&s, "USD") && has(&s, "Time"));
            }
            let pix = paint_chart_scene_pixmap(&s, 2.)?;
            assert_eq!((pix.width(), pix.height()), (720, 480));
            assert!(pix.pixels().iter().any(|p| p.red() < 100));
        }
        Ok(())
    }

    #[test]
    fn scatter_uses_numeric_distance_and_reports_address() {
        let c = sample(Scatter);
        let s = scene(&c);
        let t = &s.hover_targets[3..];
        assert!(((t[2].x - t[1].x) / (t[1].x - t[0].x) - 8.).abs() < 0.001);
        let hit = hover_hit(&s, t[1].x + 3., t[1].y + 3.).unwrap();
        assert_eq!(hit.address.as_deref(), Some("Sheet1!C3"));
        assert_eq!(
            (&*hit.series, &*hit.category, &*hit.value),
            ("Group 1", "2", "-8")
        );
        assert_eq!(hover_hit(&s, 0., 0.), None);
    }

    #[test]
    fn duplicate_series_labels_are_thinned_across_layers() {
        let c = sample(Scatter);
        let s = scene(&c);
        let labels = s
            .ops
            .iter()
            .filter(|op| matches!(op,Op::TextLabel{text,x,..} if text=="-8"&&*x>50.))
            .count();
        assert_eq!(labels, 1);
        assert_eq!(s.hover_targets.len(), 6);
    }

    #[test]
    fn bars_diverge_at_zero_and_stack_by_sign() {
        for kind in [Col, Bar] {
            let mut c = sample(kind);
            let clustered = scene(&c);
            let t = &clustered.hover_targets;
            assert_ne!((t[0].x, t[0].y), (t[3].x, t[3].y));
            for grouping in [ChartGrouping::Stacked, ChartGrouping::PercentStacked] {
                c.grouping = grouping;
                let s = scene(&c);
                let t = &s.hover_targets;
                if kind == Col {
                    assert!((t[0].y + t[0].h - t[1].y).abs() < 0.001);
                    assert!((t[1].y + t[1].h - t[4].y).abs() < 0.001);
                    assert!((t[3].y + t[3].h - t[0].y).abs() < 0.001);
                } else {
                    assert!((t[1].x + t[1].w - t[0].x).abs() < 0.001);
                    assert!((t[4].x + t[4].w - t[1].x).abs() < 0.001);
                }
                assert_eq!(has(&s, "%"), grouping == ChartGrouping::PercentStacked);
            }
        }
    }

    #[test]
    fn empty_modes_errors_and_area_fill() {
        for kind in [Line, Area] {
            let mut c = sample(kind);
            c.series.truncate(1);
            c.series[0].values = vec![N(2.), Empty, N(4.), Error("#N/A".into())];
            for (mode, n, segments) in [
                (EmptyCellsMode::Gap, 2, 0),
                (EmptyCellsMode::Zero, 3, 2),
                (EmptyCellsMode::Span, 2, 1),
            ] {
                c.empty_cells = mode;
                let s = scene(&c);
                assert_eq!(s.hover_targets.len(), n);
                assert_eq!(
                    s.ops
                        .iter()
                        .filter(|op| matches!(op, Op::StrokeLine { width: 1.5, .. }))
                        .count(),
                    segments
                );
                assert_eq!(
                    s.ops
                        .iter()
                        .filter(|op| matches!(op, Op::Polygon { .. }))
                        .count(),
                    if kind == Area { segments } else { 0 }
                );
            }
        }
    }

    #[test]
    fn pie_empty_and_tiny_leader_and_ring_hit() {
        let mut c = sample(Pie);
        c.series[0].values = vec![N(0.), N(0.)];
        let s = scene(&c);
        assert!(s.hover_targets.is_empty() && has(&s, "No data"));
        c.series[0].values = vec![N(1.), N(99.)];
        let s = scene(&c);
        assert!(s.ops.iter().any(|op| matches!(op, Op::StrokeLine { .. })));
        c.kind = Doughnut;
        let s = scene(&c);
        let (x, y, r) = s
            .ops
            .iter()
            .find_map(|op| match op {
                Op::PieSlice {
                    center: [x, y],
                    radius,
                    ..
                } => Some((*x, *y, *radius)),
                _ => None,
            })
            .unwrap();
        assert!(hover_hit(&s, x, y).is_none());
        assert_eq!(hover_hit(&s, x + 0.55 * r, y).unwrap().series, "Group 1");
        assert_eq!(hover_hit(&s, x + 0.9 * r, y).unwrap().series, "Group 0");
        assert!(hover_hit(&s, x + r, y + r).is_none());
    }

    #[test]
    fn read_only_card_external_cache_and_selective_invalidation() {
        let mut c = sample(Line);
        let display = ChartDisplay {
            data_labels: false,
            plot_visible_only: true,
        };
        c.is_3d_unsupported = true;
        let s = scene(&c);
        assert!(
            has(&s, "Read-only")
                && has(&s, "3D")
                && has(&s, "2 series")
                && s.hover_targets.is_empty()
        );
        assert!(ChartInspector::edit(1, c.clone(), display).save().is_err());
        c.is_3d_unsupported = false;
        let mut ext = c.clone();
        ext.external_source = Some("[remote.xlsx]".into());
        let s = scene(&ext);
        assert!(has(&s, "External") && s.hover_targets.len() == 6);
        let charts = [c, ext];
        for cell in ["B1", "A3", "C4"] {
            let coords = [CellCoord::from_a1(cell).unwrap()];
            assert_eq!(affected_chart_ids(&charts, "sheet1", &coords), ["chart1"]);
            assert!(affected_chart_ids(&charts, "Other", &coords).is_empty());
        }
        assert!(
            affected_chart_ids(&charts, "Sheet1", &[CellCoord::from_a1("Z2").unwrap()]).is_empty()
        );
    }

    #[test]
    fn handles_and_anchor_round_trip_at_zoom() {
        let x = AxisMetrics::new(64., [(2, 30.)]);
        let y = AxisMetrics::new(20., [(1, 12.)]);
        let a = px_rect_to_anchor([74., 16., 120., 60.], &x, &y, 1.);
        assert_eq!(
            (a.from_col, a.from_col_off, a.from_row_off),
            (1, 95250, 38100)
        );
        for z in [1., 1.25, 2.] {
            let rect = anchor_px_rect(a, &x, &y, z);
            assert_eq!(px_rect_to_anchor(rect, &x, &y, z), a);
            let handles = chart_handles(rect);
            assert_eq!(handles[0], [74. * z - 3., 16. * z - 3., 6., 6.]);
            assert_eq!(handles[4], [194. * z - 3., 76. * z - 3., 6., 6.]);
            for (i, [u, v]) in HANDLES.into_iter().enumerate() {
                let r = resize_anchor_by_handle(a, i, [z, z], &x, &y, z);
                let [_, _, w, h] = anchor_px_rect(r, &x, &y, 1.);
                assert_eq!((w, h), (120. + 2. * u - 1., 60. + 2. * v - 1.));
            }
            let moved = nudge_anchor(a, [z, 0.], &x, &y, z);
            assert_eq!(moved.from_col_off - a.from_col_off, 9525);
            assert!(
                matches!(build_chart_move_edit(1,"a",moved),XlsxEdit::Chart(ChartEdit::Move{anchor,..}) if anchor==moved)
            );
        }
    }

    fn book() -> Result<WorkbookSession> {
        let mut s = WorkbookSession::blank()?;
        let edits = [
            ("A2", 1.),
            ("A3", 2.),
            ("A4", 10.),
            ("B2", -5.),
            ("B3", 1.),
            ("B4", 5.),
            ("C2", 20.),
        ]
        .map(|(addr, n)| XlsxEdit::Set {
            sheet_id: 1,
            coord: CellCoord::from_a1(addr).unwrap(),
            value: EditValue::Number(n),
        });
        s.apply_edits(&edits, Default::default(), s.position.clone())?;
        Ok(s)
    }
    #[test]
    fn inspector_insert_switch_update_and_hidden_rows() -> Result<()> {
        let mut s = book()?;
        let mut draft = inspector();
        assert_eq!(draft.chart.series[0].values_formula, "'Sheet1'!B2:B4");
        draft.set_by_rows(true)?;
        assert_eq!(draft.chart.series.len(), 3);
        assert_eq!(
            draft.chart.series[0].categories_formula.as_deref(),
            Some("'Sheet1'!B1:C1")
        );
        draft.set_by_rows(false)?;
        s.apply_edits(&[draft.save()?], Default::default(), s.position.clone())?;
        let c = s.charts(1)?.remove(0);
        let mut d = ChartInspector::edit(1, c, draft.display);
        d.set_source("Sheet1", CellRange::parse("A1:C4").unwrap(), true)?;
        assert!(matches!(
            d.save()?,
            XlsxEdit::Chart(ChartEdit::Update { .. })
        ));
        d.set_by_rows(false)?;
        d.chart.title = Some("Updated".into());
        let hidden = XlsxEdit::Rows(AxisEdit::SetHidden {
            sheet_id: 1,
            start: 3,
            end: 3,
            hidden: true,
        });
        s.apply_edits(&[d.save()?, hidden], Default::default(), s.position.clone())?;
        let c = s.charts(1)?.remove(0);
        assert_eq!(c.title, d.chart.title);
        let render = |plot_visible_only| {
            build_chart_scene(
                s.workbook(),
                1,
                &c,
                &ChartDisplay {
                    plot_visible_only,
                    data_labels: true,
                },
                300.,
                200.,
            )
        };
        assert_eq!(render(true).hover_targets.len(), 3);
        assert_eq!(render(false).hover_targets.len(), 4);
        let summary = chart_text_summary(s.workbook(), 1, &c, 60, 10);
        assert!(summary.iter().any(|s| s.contains("Category |")));
        assert!(summary.iter().any(|s| s.contains("-5")));
        Ok(())
    }

    #[test]
    fn sparkline_scale_accents_and_text() -> Result<()> {
        let s = book()?;
        let wb = s.workbook();
        let mut g = SparklineGroupInfo {
            id: "g".into(),
            kind: SparklineKind::Line,
            items: [("D2", "B2:B4"), ("D3", "C2:C4")]
                .map(|(a, f)| SparklineItem {
                    coord: CellCoord::from_a1(a).unwrap(),
                    formula: f.into(),
                })
                .to_vec(),
            colors: SparklineColors::default(),
            line_weight: 1.,
            empty_cells: EmptyCellsMode::Gap,
            markers: true,
            high: true,
            low: true,
            first: false,
            last: false,
            negative: true,
            display_axis: true,
            display_hidden: false,
            right_to_left: false,
        };
        let render = |g: &SparklineGroupInfo, group_max| {
            build_sparkline_scene(
                wb,
                1,
                g,
                &SparklineAxes {
                    group_min: false,
                    group_max,
                },
                0,
                80.,
                30.,
            )
        };
        let high = |scene: ChartScene| {
            scene
                .ops
                .into_iter()
                .find_map(|op| match op {
                    Op::Circle { center, color, .. } if color == palette(2) => Some(center[1]),
                    _ => None,
                })
                .unwrap()
        };
        assert!(high(render(&g, true)) > high(render(&g, false)));
        assert_eq!(sparkline_text_bars(wb, 1, &g, 0, 2), "▁█");
        g.kind = SparklineKind::Column;
        let s = render(&g, false);
        assert_eq!(
            s.ops
                .iter()
                .filter(|op| matches!(op, Op::FillRect { .. }))
                .count(),
            3
        );
        assert!(paint_chart_scene_pixmap(&s, 2.)?
            .pixels()
            .iter()
            .any(|p| p.alpha() > 0));
        g.kind = SparklineKind::Stacked;
        assert_eq!(sparkline_text_bars(wb, 1, &g, 0, 3), "▼▲▲");
        let heights: Vec<_> = render(&g, false)
            .ops
            .into_iter()
            .filter_map(|op| match op {
                Op::FillRect { rect, .. } => Some(rect[3]),
                _ => None,
            })
            .collect();
        assert_eq!(heights, [13.; 3]);
        Ok(())
    }
}
