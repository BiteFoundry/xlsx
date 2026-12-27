//! Vector and raster sinks for the same point-space paths and text runs.
use super::{
    page_plan::*,
    save,
    scene::{check_rgba_cap, ChartDrawOp::*, ChartTextAlign},
    target, PathScope,
};
use crate::fonts::{self, GlyphWarning, MissingGlyphs};
use crate::ops::session::fill_color;
use crate::studio::{popovers::measure_mdw, print_preview::color};
use anyhow::{ensure, Context, Result};
use bitefoundry_media::{
    encode_banded_png_rgba, encode_contact_sheet_streaming, ContactSheetLayout,
    ContactSheetOptions, GridCols, DEFAULT_BAND_BUDGET_BYTES,
};
use bitefoundry_pixel_ui::MAX_SURFACE_RGBA_BYTES;
use bitefoundry_xlsx::{
    col_to_letters, BorderLineStyle, HorizontalAlign, NormalFontSpec, ResolvedStyle, VerticalAlign,
};
use cosmic_text::{
    fontdb, Attrs, Buffer, Color, Family, FontSystem, LayoutRun, Metrics, Shaping, Style,
    SwashCache, Weight, Wrap,
};
use krilla::{
    color::rgb,
    geom as kg,
    num::NormalizedF32,
    page::PageSettings,
    paint::{Fill, Stroke, StrokeDash},
    surface::Surface,
    text::{Font, GlyphId, KrillaGlyph, Tag},
    Data, Document,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
};
use tiny_skia::{self as sk, PathBuilder, Pixmap, Rect, Transform};

type Rgba = [u8; 4];
const BLACK: Rgba = [0, 0, 0, 255];
/// Policy cap on raster resolution.
pub const MAX_DPI: f64 = 600.;
/// Rows rendered at once when a page streams in bands.
const BAND_ROWS: u32 = 1024;

fn embeddable(data: &[u8], index: u32) -> bool {
    use read_fonts::{FontRef, TableProvider};
    FontRef::from_index(data, index)
        .and_then(|f| f.os2())
        .is_ok_and(|os2| {
            let fs = os2.fs_type();
            matches!(fs & 0x000F, 0 | 4 | 8) && (fs & 0x0100) == 0 && (fs & 0x0200) == 0
        })
}

// Filter the database before *any* shaping, including MDW and implicit fallback.
// Rebuild FontSystem so no fallback/cache entry points to an excluded face.
fn print_fonts() -> FontSystem {
    let (locale, mut db) = fonts::system().into_locale_and_db();
    let excluded: Vec<_> = db
        .faces()
        .filter(|f| db.with_face_data(f.id, embeddable) != Some(true))
        .map(|f| f.id)
        .collect();
    for id in excluded {
        db.remove_face(id)
    }
    FontSystem::new_with_locale_and_db(locale, db)
}
thread_local! {
    static FONTS: RefCell<(FontSystem,SwashCache)> = RefCell::new((print_fonts(),SwashCache::new()));
    static MISSING: RefCell<MissingGlyphs> = RefCell::default();
}
/// Runs one export, preview or print and reports the characters it had no glyph for.
pub fn with_glyph_warning<T>(
    render: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<GlyphWarning>)> {
    MISSING.take();
    let out = render()?;
    Ok((out, MISSING.take().warning()))
}
/// Fails without a single usable print font, before anything is drawn.
pub(crate) fn require_fonts() -> Result<()> {
    FONTS.with_borrow(|(fonts, _)| fonts::ensure_usable(fonts))
}
pub(super) fn measure_digit(spec: NormalFontSpec) -> f64 {
    FONTS.with_borrow_mut(|(fonts, _)| measure_mdw(fonts, &spec).max(1.))
}

/// The laid out text and its height, wrapped to `width` when the cell style says so.
fn shape(
    fonts: &mut FontSystem,
    text: &str,
    style: Option<&ResolvedStyle>,
    width: f32,
    size: f32,
) -> (Buffer, f32) {
    let mut attrs = Attrs::new();
    let mut buf = Buffer::new_empty(Metrics::new(size, size * 1.15));
    buf.set_wrap(Wrap::None);
    if let Some(s) = style {
        if !s.font.name.is_empty() {
            attrs = attrs.family(Family::Name(&s.font.name))
        }
        if s.font.bold {
            attrs = attrs.weight(Weight::BOLD)
        }
        if s.font.italic {
            attrs = attrs.style(Style::Italic)
        }
        if s.alignment.wrap_text {
            buf.set_size(Some((width - size * 0.3).max(1.)), None);
            buf.set_wrap(Wrap::WordOrGlyph)
        }
    }
    buf.set_text(text, &attrs, Shaping::Advanced, None);
    buf.shape_until_scroll(fonts, false);
    let height = buf.layout_runs().map(|l| l.line_height).sum();
    (buf, height)
}
pub(crate) fn font_size(s: &ResolvedStyle) -> f32 {
    if s.font.size_pt > 0. {
        s.font.size_pt as f32
    } else {
        11.
    }
}
/// Height in points of a cell's text, laid out as a printed page would.
pub(crate) fn text_height(text: &str, s: &ResolvedStyle, width: f32) -> f32 {
    FONTS.with_borrow_mut(|(fonts, _)| shape(fonts, text, Some(s), width, font_size(s)).1)
}
/// Shapes the text of a page, so that `with_glyph_warning` sees what it is missing.
pub(crate) fn shape_page(page: &PageScene) -> Result<()> {
    Sink::Shape.page(page)
}

type Cache = HashMap<(fontdb::ID, u16), Font>;
enum Sink<'a, 'b> {
    Pdf(&'a mut Surface<'b>, &'a mut Cache),
    Raster(&'a mut Pixmap, Transform, Option<sk::Mask>),
    /// Shapes every text to find missing glyphs and draws nothing.
    Shape,
}

fn pdf_path(path: &sk::Path) -> kg::Path {
    use sk::PathSegment::*;
    let mut p = kg::PathBuilder::new();
    for seg in path.segments() {
        match seg {
            MoveTo(a) => p.move_to(a.x, a.y),
            LineTo(a) => p.line_to(a.x, a.y),
            QuadTo(a, b) => p.quad_to(a.x, a.y, b.x, b.y),
            CubicTo(a, b, c) => p.cubic_to(a.x, a.y, b.x, b.y, c.x, c.y),
            Close => p.close(),
        }
    }
    p.finish().unwrap()
}
fn fill([r, g, b, a]: Rgba) -> Fill {
    Fill {
        paint: rgb::Color::new(r, g, b).into(),
        opacity: NormalizedF32::new(a as f32 / 255.).unwrap(),
        rule: Default::default(),
    }
}
impl Sink<'_, '_> {
    fn path(&mut self, p: &sk::Path, ink: Rgba, width: Option<f32>, dash: &[f32]) {
        match self {
            Self::Shape => {}
            Self::Pdf(s, _) => {
                let f = fill(ink);
                if let Some(width) = width {
                    s.set_fill(None);
                    s.set_stroke(Some(Stroke {
                        width,
                        paint: f.paint,
                        opacity: f.opacity,
                        dash: (!dash.is_empty()).then(|| StrokeDash {
                            array: dash.to_vec(),
                            offset: 0.,
                        }),
                        ..Default::default()
                    }));
                } else {
                    s.set_stroke(None);
                    s.set_fill(Some(f))
                }
                s.draw_path(&pdf_path(p));
            }
            Self::Raster(pix, t, mask) => {
                let mut paint = sk::Paint::default();
                let [r, g, b, a] = ink;
                paint.set_color_rgba8(r, g, b, a);
                if let Some(width) = width {
                    pix.stroke_path(
                        p,
                        &paint,
                        &sk::Stroke {
                            width,
                            dash: sk::StrokeDash::new(dash.to_vec(), 0.),
                            ..Default::default()
                        },
                        *t,
                        mask.as_ref(),
                    )
                } else {
                    pix.fill_path(p, &paint, sk::FillRule::Winding, *t, mask.as_ref())
                }
            }
        }
    }

    fn run(
        &mut self,
        run: LayoutRun<'_>,
        [x, y]: [f32; 2],
        ink: Rgba,
        clip: Rect,
        fonts: &mut FontSystem,
        swash: &mut SwashCache,
    ) -> Result<()> {
        match self {
            Self::Shape => {}
            Self::Pdf(s, cache) => {
                s.push_clip_path(
                    &pdf_path(&PathBuilder::from_rect(clip)),
                    &Default::default(),
                );
                s.set_fill(Some(fill(ink)));
                s.set_stroke(None);
                for group in run
                    .glyphs
                    .chunk_by(|a, b| a.font_id == b.font_id && a.font_weight == b.font_weight)
                {
                    let first = &group[0];
                    let key = (first.font_id, first.font_weight.0);
                    if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(key) {
                        let font = fonts
                            .db()
                            .with_face_data(key.0, |data, index| {
                                let bytes = Data::from(data.to_vec());
                                Font::new_variable(
                                    bytes.clone(),
                                    index,
                                    &[(Tag::new(b"wght"), key.1 as f32)],
                                )
                                .or_else(|| Font::new(bytes, index))
                            })
                            .flatten()
                            .context("cannot embed print font")?;
                        e.insert(font);
                    }
                    let glyphs: Vec<_> = group
                        .iter()
                        .map(|g| KrillaGlyph {
                            glyph_id: GlyphId::new(g.glyph_id.into()),
                            text_range: run
                                .text
                                .get(g.start..g.end)
                                .map_or(0..0, |_| g.start..g.end),
                            x_advance: g.w / g.font_size,
                            x_offset: g.x_offset,
                            y_offset: g.y_offset,
                            y_advance: 0.,
                            location: None,
                        })
                        .collect();
                    s.draw_glyphs(
                        kg::Point::from_xy(x + first.x, y + first.y),
                        &glyphs,
                        cache[&key].clone(),
                        run.text,
                        first.font_size,
                        false,
                    );
                }
                s.pop();
            }
            Self::Raster(pix, t, _) => {
                let [r, green, b, a] = ink;
                let Some(c) = clip
                    .transform(*t)
                    .and_then(|r| r.round_out())
                    .and_then(|r| {
                        r.intersect(
                            &sk::IntRect::from_xywh(0, 0, pix.width(), pix.height()).unwrap(),
                        )
                    })
                else {
                    return Ok(());
                };
                let w = pix.width();
                for glyph in run.glyphs {
                    let g = glyph.physical((x * t.sx, y * t.sy), t.sx);
                    swash.with_pixels(fonts, g.cache_key, Color::rgb(r, green, b), |dx, dy, p| {
                        let (u, v) = (g.x + dx, g.y + dy + t.ty as i32);
                        if u < c.left() || u >= c.right() || v < c.top() || v >= c.bottom() {
                            return;
                        }
                        let i = ((v as u32 * w + u as u32) * 4) as usize;
                        let alpha = p.a() as u32 * a as u32 / 255;
                        for (d, src) in
                            pix.data_mut()[i..i + 3]
                                .iter_mut()
                                .zip([p.r(), p.g(), p.b()])
                        {
                            *d =
                                ((src as u32 * alpha + *d as u32 * (255 - alpha) + 127) / 255) as u8
                        }
                    });
                }
            }
        }
        Ok(())
    }

    fn text(
        &mut self,
        text: &str,
        clip: Rect,
        rect: Rect,
        size: f32,
        ink: Rgba,
        layout: Layout<'_>,
    ) -> Result<()> {
        if text.is_empty() || size <= 0. || !size.is_finite() {
            return Ok(());
        }
        // Every band draws the whole page, so only its first one counts missing glyphs.
        let first_band = match self {
            Self::Pdf(..) | Self::Shape => true,
            Self::Raster(_, t, _) => t.ty == 0.,
        };
        FONTS.with_borrow_mut(|(fonts, swash)| {
            let style = match layout {
                Layout::Cell(s, _) => Some(s),
                _ => None,
            };
            let (buf, height) = shape(fonts, text, style, rect.width(), size);
            for run in buf.layout_runs() {
                if first_band {
                    let font = match layout {
                        Layout::Cell(s, _) => s.font.name.as_str(),
                        Layout::Turned(_, _, font) => font,
                        Layout::Label(..) => "",
                    };
                    MISSING.with_borrow_mut(|m| m.add(&run, font));
                }
                let w = run.line_w;
                let (x, y) = match layout {
                    Layout::Label(x, y, a) => (
                        x - match a {
                            ChartTextAlign::Left => 0.,
                            ChartTextAlign::Center => w / 2.,
                            ChartTextAlign::Right => w,
                        },
                        y,
                    ),
                    Layout::Turned(x, y, _) => (x - w / 2., y),
                    Layout::Cell(s, num) => {
                        let pad = size * (0.15 + s.alignment.indent as f32);
                        let x = match s.alignment.horizontal {
                            HorizontalAlign::Center | HorizontalAlign::CenterContinuous => {
                                (rect.width() - w) / 2.
                            }
                            HorizontalAlign::Right => rect.width() - w - pad,
                            HorizontalAlign::General if num => rect.width() - w - pad,
                            _ => pad,
                        };
                        let y = match s.alignment.vertical {
                            VerticalAlign::Top => 0.,
                            VerticalAlign::Center => (rect.height() - height) / 2.,
                            _ => rect.height() - height,
                        };
                        (rect.x() + x, rect.y() + y.max(0.) + run.line_y)
                    }
                };
                self.run(run, [x, y], ink, clip, fonts, swash)?;
                let Layout::Cell(s, _) = layout else { continue };
                let (a, b) = (x.max(clip.left()), (x + w).min(clip.right()));
                for (on, dy) in [
                    (s.font.underline, size * 0.12),
                    (s.font.strike, -size * 0.3),
                ] {
                    let at = y + dy;
                    if on && a < b && clip.top() <= at && at <= clip.bottom() {
                        let mut p = PathBuilder::new();
                        p.move_to(a, at);
                        p.line_to(b, at);
                        if let Some(p) = p.finish() {
                            self.path(&p, ink, Some((size / 14.).max(0.5)), &[])
                        }
                    }
                }
            }
            Ok(())
        })
    }

    /// PDF text turned about the cell center. Raster pages draw it unturned.
    fn rotated(&mut self, c: &PageCell, size: f32, ink: Rgba, degrees: f32) -> Result<()> {
        let rect = c.rect_pt;
        let (cx, cy) = (rect.x() + rect.width() / 2., rect.y() + rect.height() / 2.);
        let open = Rect::from_xywh(cx - 1e4, cy - 1e4, 2e4, 2e4).context("invalid cell")?;
        if let Self::Pdf(s, _) = self {
            s.push_clip_path(
                &pdf_path(&PathBuilder::from_rect(c.clip_pt)),
                &Default::default(),
            );
            s.push_transform(&kg::Transform::from_rotate_at(degrees, cx, cy));
        }
        let turned = Layout::Turned(cx, cy + size * 0.35, &c.style.font.name);
        self.text(&c.formatted.text, open, open, size, ink, turned)?;
        if let Self::Pdf(s, _) = self {
            s.pop();
            s.pop();
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
enum Layout<'a> {
    Cell(&'a ResolvedStyle, bool),
    Label(f32, f32, ChartTextAlign),
    /// Turned cell text about its center, with the font the cell asks for.
    Turned(f32, f32, &'a str),
}

impl Sink<'_, '_> {
    fn chart(&mut self, c: &PositionedChart) -> Result<()> {
        let clip = PathBuilder::from_rect(c.clip_pt);
        match self {
            Self::Pdf(s, _) => s.push_clip_path(&pdf_path(&clip), &Default::default()),
            Self::Raster(pix, t, mask) => {
                let mut m = sk::Mask::new(pix.width(), pix.height()).context("invalid clip")?;
                m.fill_path(&clip, sk::FillRule::Winding, false, *t);
                *mask = Some(m)
            }
            Self::Shape => {}
        }
        let (x, y) = (c.rect_pt.x(), c.rect_pt.y());
        for op in &c.scene.ops {
            let mut p = PathBuilder::new();
            let (ink, width) = match *op {
                FillRect {
                    rect: [u, v, w, h],
                    color,
                }
                | StrokeRect {
                    rect: [u, v, w, h],
                    color,
                    ..
                } => {
                    let Some(r) = Rect::from_xywh(x + u, y + v, w, h) else {
                        continue;
                    };
                    p.push_rect(r);
                    (
                        color,
                        if let StrokeRect { width, .. } = *op {
                            Some(width)
                        } else {
                            None
                        },
                    )
                }
                StrokeLine {
                    from: [a, b],
                    to: [u, v],
                    color,
                    width,
                } => {
                    p.move_to(x + a, y + b);
                    p.line_to(x + u, y + v);
                    (color, Some(width))
                }
                Polygon { ref points, color }
                | Polyline {
                    ref points, color, ..
                } => {
                    let Some((&[a, b], rest)) = points.split_first() else {
                        continue;
                    };
                    p.move_to(x + a, y + b);
                    for &[u, v] in rest {
                        p.line_to(x + u, y + v)
                    }
                    (
                        color,
                        if let Polyline { width, .. } = *op {
                            Some(width)
                        } else {
                            p.close();
                            None
                        },
                    )
                }
                Circle {
                    center: [a, b],
                    radius,
                    color,
                } => {
                    p.push_circle(x + a, y + b, radius);
                    (color, None)
                }
                PieSlice {
                    center: [a, b],
                    radius: r,
                    start_rad: start,
                    sweep_rad: sweep,
                    color,
                } => {
                    let (u, v) = (x + a, y + b);
                    let n = (sweep.abs() / std::f32::consts::FRAC_PI_2)
                        .ceil()
                        .clamp(1., 4.) as u32;
                    let step = sweep / n as f32;
                    let k = (step / 4.).tan() * 4. / 3.;
                    p.move_to(u, v);
                    p.line_to(u + r * start.cos(), v + r * start.sin());
                    for i in 0..n {
                        let t = start + step * i as f32;
                        let (s, c) = t.sin_cos();
                        let (d, e) = (t + step).sin_cos();
                        p.cubic_to(
                            u + r * (c - s * k),
                            v + r * (s + c * k),
                            u + r * (e + d * k),
                            v + r * (d - e * k),
                            u + r * e,
                            v + r * d,
                        );
                    }
                    p.close();
                    (color, None)
                }
                TextLabel {
                    x: a,
                    y: b,
                    ref text,
                    font_size_pt,
                    align,
                    color,
                } => {
                    self.text(
                        text,
                        c.clip_pt,
                        c.rect_pt,
                        font_size_pt,
                        color,
                        Layout::Label(x + a, y + b, align),
                    )?;
                    continue;
                }
            };
            if let Some(path) = p.finish() {
                self.path(&path, ink, width, &[])
            }
        }
        match self {
            Self::Pdf(s, _) => s.pop(),
            Self::Raster(_, _, m) => *m = None,
            Self::Shape => {}
        }
        Ok(())
    }

    fn page(&mut self, page: &PageScene) -> Result<()> {
        // Checked here and not per text, so that an empty page fails like any other.
        require_fonts()?;
        let scale = page.scale;
        let bounds =
            Rect::from_xywh(0., 0., page.width_pt, page.height_pt).context("invalid page size")?;
        let m = page.margins_pt;
        for (sections, y) in [
            (&page.header, m.header as f32 + 9.),
            (&page.footer, page.height_pt - m.footer as f32),
        ] {
            for (s, (x, pos)) in sections.iter().zip([
                (m.left as f32, ChartTextAlign::Left),
                (page.width_pt / 2., ChartTextAlign::Center),
                (page.width_pt - m.right as f32, ChartTextAlign::Right),
            ]) {
                self.text(s, bounds, bounds, 9., BLACK, Layout::Label(x, y, pos))?
            }
        }
        if page.print_headings {
            for c in &page.cols {
                self.text(
                    &col_to_letters(c.index),
                    bounds,
                    bounds,
                    9. * scale,
                    BLACK,
                    Layout::Label(
                        c.start + c.size / 2.,
                        page.rows[0].start - 3. * scale,
                        ChartTextAlign::Center,
                    ),
                )?;
            }
            for r in &page.rows {
                self.text(
                    &r.index.to_string(),
                    bounds,
                    bounds,
                    9. * scale,
                    BLACK,
                    Layout::Label(
                        page.cols[0].start - 3. * scale,
                        r.start + r.size / 2. + 3. * scale,
                        ChartTextAlign::Right,
                    ),
                )?;
            }
        }
        for c in &page.cells {
            let r = c.clip_pt;
            let s = &c.style;
            if let Some(fill) = fill_color(s).and_then(color) {
                self.path(&PathBuilder::from_rect(r), fill, None, &[])
            }
            let (l, t, b, u) = (r.left(), r.top(), r.bottom(), r.right());
            let border = &s.border;
            for (edge, from, to, visible) in [
                (&border.top, [l, t], [u, t], t == c.rect_pt.top()),
                (&border.bottom, [l, b], [u, b], b == c.rect_pt.bottom()),
                (&border.left, [l, t], [l, b], l == c.rect_pt.left()),
                (&border.right, [u, t], [u, b], u == c.rect_pt.right()),
            ] {
                use BorderLineStyle::*;
                let (ink, w, dash): (Rgba, f32, &[f32]) = match edge.style {
                    None if page.print_gridlines => ([195, 195, 195, 255], 0.5, &[]),
                    None => continue,
                    _ if !visible => continue,
                    other => (
                        edge.color.as_ref().and_then(color).unwrap_or(BLACK),
                        match other {
                            Thick => 2.,
                            Medium | MediumDashed | MediumDashDot | MediumDashDotDot
                            | SlantDashDot => 1.5,
                            Double => 0.5,
                            Hair => 0.25,
                            _ => 0.75,
                        },
                        match other {
                            Dashed | MediumDashed => &[3., 1.5],
                            Dotted => &[0.75, 0.75],
                            DashDot | MediumDashDot | SlantDashDot => &[3., 1.5, 0.75, 1.5],
                            DashDotDot | MediumDashDotDot => &[3., 1.5, 0.75, 1.5, 0.75, 1.5],
                            _ => &[],
                        },
                    ),
                };
                let dash: Vec<f32> = dash.iter().map(|d| d * scale).collect();
                // A double border is two thin lines either side of the edge.
                let offsets: &[f32] = if edge.style == Double {
                    &[-0.75, 0.75]
                } else {
                    &[0.]
                };
                for o in offsets {
                    let (dx, dy) = if from[1] == to[1] {
                        (0., o * scale)
                    } else {
                        (o * scale, 0.)
                    };
                    let mut p = PathBuilder::new();
                    p.move_to(from[0] + dx, from[1] + dy);
                    p.line_to(to[0] + dx, to[1] + dy);
                    self.path(&p.finish().unwrap(), ink, Some(w * scale), &dash);
                }
            }
            let ink = c
                .formatted
                .color
                .as_ref()
                .or(s.font.color.as_ref())
                .and_then(color)
                .unwrap_or(BLACK);
            let size = font_size(s) * scale;
            let turn = match s.alignment.text_rotation {
                n @ 1..=90 => -(n as f32),
                n @ 91..=180 => (n - 90) as f32,
                _ => 0.,
            };
            let aligned = |h| {
                let mut s = ResolvedStyle::clone(s);
                s.alignment.horizontal = h;
                s
            };
            if turn != 0. && matches!(self, Self::Pdf(..)) {
                self.rotated(c, size, ink, turn)?;
            } else if let Some((symbol, amount)) = &c.formatted.accounting_split {
                // The currency symbol keeps to the left edge, the amount to the right.
                for (text, h) in [
                    (symbol, HorizontalAlign::Left),
                    (amount, HorizontalAlign::Right),
                ] {
                    let style = aligned(h);
                    self.text(text, r, c.rect_pt, size, ink, Layout::Cell(&style, false))?;
                }
            } else {
                let layout = Layout::Cell(s, c.numeric);
                self.text(&c.formatted.text, r, c.rect_pt, size, ink, layout)?;
            }
        }
        for c in &page.charts {
            self.chart(c)?
        }
        Ok(())
    }
}

fn validate(plan: &PagePlan<'_>, pages: &Range<usize>) -> Result<()> {
    ensure!(
        !pages.is_empty() && pages.end <= plan.page_count(),
        "invalid page range"
    );
    Ok(())
}

pub fn pdf_bytes(plan: &PagePlan<'_>, pages: Range<usize>) -> Result<Vec<u8>> {
    validate(plan, &pages)?;
    let mut doc = Document::new();
    let mut cache = Cache::new();
    for i in pages {
        let scene = plan.page(i)?;
        let settings = PageSettings::from_wh(scene.width_pt, scene.height_pt)
            .context("invalid PDF dimensions")?;
        let mut page = doc.start_page_with(settings);
        Sink::Pdf(&mut page.surface(), &mut cache).page(&scene)?;
    }
    doc.finish()
        .map_err(|e| anyhow::anyhow!("PDF export failed: {e:?}"))
}

pub fn export_pdf(
    plan: &PagePlan<'_>,
    pages: Range<usize>,
    scope: &PathScope,
    path: &str,
    overwrite: bool,
) -> Result<()> {
    target(scope, plan.book, path, overwrite)?;
    save(scope, plan.book, path, overwrite, &pdf_bytes(plan, pages)?)
}

/// Keep the returned path alive for asynchronous desktop print handlers.
pub fn print_pdf(plan: &PagePlan<'_>, pages: Range<usize>) -> Result<tempfile::TempPath> {
    print_with(&pdf_bytes(plan, pages)?, |p| {
        Ok(bitefoundry_runtime::desktop::print_pdf(p)?)
    })
}
fn print_with(
    bytes: &[u8],
    printer: impl FnOnce(&Path) -> Result<()>,
) -> Result<tempfile::TempPath> {
    let path = tempfile::Builder::new()
        .prefix("xlsx-print-")
        .suffix(".pdf")
        .tempfile()?
        .into_temp_path();
    bitefoundry_runtime::write_atomic_no_follow(&path, bytes)?;
    printer(&path).context("printer unavailable; save the document as PDF instead")?;
    Ok(path)
}

pub fn dimensions(page: &PageScene, dpi: f64) -> Result<(u32, u32)> {
    let px = |pt: f32| -> Result<u32> {
        let n = (pt as f64 * dpi / INCH).ceil();
        ensure!(
            n.is_finite() && (1.0..=i32::MAX as f64).contains(&n),
            "invalid pixel dimension"
        );
        Ok(n as u32)
    };
    ensure!(
        dpi.is_finite() && dpi > 0. && dpi <= MAX_DPI,
        "DPI must be above 0 and at most {MAX_DPI}"
    );
    let (w, h) = (px(page.width_pt)?, px(page.height_pt)?);
    (w as u64)
        .checked_mul(h as u64)
        .and_then(|n| n.checked_mul(4))
        .context("pixel count overflow")?;
    // The tallest band `write_png` allocates at once.
    check_rgba_cap(w, h.min(BAND_ROWS))?;
    Ok((w, h))
}

fn band(page: &PageScene, dpi: f64, w: u32, y: u32, h: u32) -> Result<Pixmap> {
    check_rgba_cap(w, h)?;
    let mut pix = Pixmap::new(w, h).context("invalid PNG dimensions")?;
    pix.fill(sk::Color::WHITE);
    let scale = (dpi / INCH) as f32;
    Sink::Raster(
        &mut pix,
        Transform::from_row(scale, 0., 0., scale, 0., -(y as f32)),
        None,
    )
    .page(page)?;
    Ok(pix)
}

pub fn preview(page: &PageScene, dpi: f64) -> Result<Pixmap> {
    let (w, h) = dimensions(page, dpi)?;
    band(page, dpi, w, 0, h)
}

pub fn write_png(page: &PageScene, dpi: f64, mut out: impl Write) -> Result<()> {
    let (w, h) = dimensions(page, dpi)?;
    if check_rgba_cap(w, h).is_ok() {
        out.write_all(&band(page, dpi, w, 0, h)?.encode_png()?)?;
    } else {
        let mut enc = png::Encoder::new(out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header()?;
        let mut stream = writer.stream_writer()?;
        let rows = (MAX_SURFACE_RGBA_BYTES / 4 / w as usize).min(BAND_ROWS as usize);
        for y in (0..h).step_by(rows) {
            stream
                .write_all(&band(page, dpi, w, y, (h - y).min(rows as u32))?.take_demultiplied())?;
        }
        stream.finish()?;
        writer.finish()?;
    }
    Ok(())
}

/// One page as a PNG in memory.
pub fn page_png(page: &PageScene, dpi: f64) -> Result<Vec<u8>> {
    let (w, h) = dimensions(page, dpi)?;
    encode_banded_png_rgba(w, h, DEFAULT_BAND_BUDGET_BYTES, |y, rows, rgba| {
        rgba.copy_from_slice(band(page, dpi, w, y, rows)?.data());
        Ok(())
    })
}

/// `pages`, in that order, on one contact sheet PNG in memory.
pub fn grid_png(plan: &PagePlan<'_>, pages: &[usize], dpi: f64, cols: GridCols) -> Result<Vec<u8>> {
    let mut sizes = Vec::new();
    for &i in pages {
        sizes.push(dimensions(&plan.page(i)?, dpi)?);
    }
    let cell_w = sizes.iter().map(|s| s.0).max().unwrap_or(0);
    let cell_h = sizes.iter().map(|s| s.1).max().unwrap_or(0);
    let options = ContactSheetOptions::default();
    let layout = ContactSheetLayout::new(pages.len(), cell_w, cell_h, cols, &options)?;
    let labels: Vec<_> = pages.iter().map(|i| format!("Page {}", i + 1)).collect();
    // A page stays laid out only while the bands cross it.
    let mut scenes: Vec<Option<PageScene>> = pages.iter().map(|_| None).collect();
    encode_contact_sheet_streaming(
        &layout,
        &labels,
        DEFAULT_BAND_BUDGET_BYTES,
        |tile, y, rows, rgba| {
            let (w, h) = sizes[tile];
            let (left, top) = ((cell_w - w) / 2, (cell_h - h) / 2);
            let (from, to) = (y.max(top), (y + rows).min(top + h));
            if from < to {
                let scene = match &mut scenes[tile] {
                    Some(scene) => scene,
                    empty => empty.insert(plan.page(pages[tile])?),
                };
                let pix = band(scene, dpi, w, from - top, to - from)?;
                let (cell, row, left) = (cell_w as usize * 4, w as usize * 4, left as usize * 4);
                let cells = rgba.chunks_exact_mut(cell).skip((from - y) as usize);
                for (dst, src) in cells.zip(pix.data().chunks_exact(row)) {
                    dst[left..left + row].copy_from_slice(src);
                }
            }
            if y + rows >= top + h {
                scenes[tile] = None;
            }
            Ok(())
        },
    )
}

/// Save `bytes` as a new file; an existing one is never replaced.
pub fn save_new(plan: &PagePlan<'_>, scope: &PathScope, path: &str, bytes: &[u8]) -> Result<()> {
    let dst = target(scope, plan.book, path, false)?;
    let lock = dst.write_lock();
    let _guard = lock
        .try_lock()
        .map_err(|_| anyhow::anyhow!("export in progress"))?;
    let dir = dst.raw_path.parent().context("missing output directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    ensure!(
        target(scope, plan.book, path, false)?.canonical == dst.canonical,
        "output changed during export"
    );
    tmp.persist_noclobber(&dst.raw_path)?;
    Ok(())
}

/// Check all identities before rendering. Stage in the destination directory so
/// even a failed streaming encoder cannot leave a partial page at its target.
pub fn export_png(
    plan: &PagePlan<'_>,
    pages: Range<usize>,
    scope: &PathScope,
    path: &str,
    dpi: f64,
    overwrite: bool,
) -> Result<Vec<PathBuf>> {
    use same_file::Handle;
    use std::collections::HashSet;
    validate(plan, &pages)?;
    let base = Path::new(path);
    let stem = base
        .file_stem()
        .context("missing PNG filename")?
        .to_string_lossy();
    let mut targets = Vec::new();
    let mut names = HashSet::new();
    let mut identities = HashSet::new();
    for i in 1..=pages.len() {
        let name = if pages.len() == 1 {
            path.to_owned()
        } else {
            base.with_file_name(format!("{stem}-{i:03}.png"))
                .to_string_lossy()
                .into_owned()
        };
        let dst = target(scope, plan.book, &name, overwrite)?;
        ensure!(
            names.insert(dst.canonical.clone())
                && (!dst.raw_path.try_exists()?
                    || identities.insert(Handle::from_path(&dst.raw_path)?)),
            "duplicate PNG target"
        );
        targets.push((name, dst));
    }
    drop(identities);
    let locks: Vec<_> = targets.iter().map(|(_, d)| d.write_lock()).collect();
    let _guards: Vec<_> = locks
        .iter()
        .map(|l| {
            l.try_lock()
                .map_err(|_| anyhow::anyhow!("export in progress"))
        })
        .collect::<Result<_>>()?;
    let mut created = Vec::new();
    let result = pages
        .zip(&targets)
        .try_for_each(|(i, (name, dst))| -> Result<()> {
            let path = &dst.raw_path;
            let mut tmp = tempfile::NamedTempFile::new_in(
                path.parent().context("missing output directory")?,
            )?;
            write_png(&plan.page(i)?, dpi, &mut tmp)?;
            tmp.as_file().sync_all()?;
            ensure!(
                target(scope, plan.book, name, overwrite)?.canonical == dst.canonical,
                "output changed during export"
            );
            if overwrite && path.try_exists()? {
                tmp.persist(path)?;
            } else {
                let handle = Handle::from_file(tmp.as_file().try_clone()?)?;
                tmp.persist_noclobber(path)?;
                created.push((path, handle));
            }
            Ok(())
        });
    if let Err(e) = result {
        for (path, handle) in created {
            if Handle::from_path(path).is_ok_and(|h| h == handle) {
                let _ = std::fs::remove_file(path);
            }
        }
        return Err(e);
    }
    Ok(targets.into_iter().map(|(_, d)| d.raw_path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_once_closed_handle_kept_until_release() -> Result<()> {
        let mut calls = 0;
        let path = print_with(b"%PDF-", |path| {
            calls += 1;
            assert_eq!(path.extension().unwrap(), "pdf");
            assert_eq!(std::fs::read(path)?, b"%PDF-");
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(path)?;
            }
            Ok(())
        })?;
        let file = path.to_path_buf();
        assert!(file.exists());
        drop(path);
        assert!(!file.exists());
        assert!(print_with(b"%PDF-", |_| {
            calls += 1;
            anyhow::bail!("no printer")
        })
        .is_err());
        assert_eq!(calls, 2);
        Ok(())
    }

    #[test]
    fn rejects_restricted_bitmap_and_no_subset_flags() {
        FONTS.with_borrow(|(fonts, _)| {
            let db = fonts.db();
            for face in db.faces() {
                let tested = db.with_face_data(face.id, |data, index| {
                    use read_fonts::FontRef;
                    let f = FontRef::from_index(data, index).unwrap();
                    let table = f.table_data(read_fonts::types::Tag::new(b"OS/2")).unwrap();
                    let slice = table.as_bytes();
                    if slice[1] < 3 {
                        return false;
                    }
                    let offset = slice.as_ptr() as usize - data.as_ptr() as usize + 8;
                    let mut bytes = data.to_vec();
                    for flags in [2u16, 256, 512] {
                        bytes[offset..offset + 2].copy_from_slice(&flags.to_be_bytes());
                        assert!(!embeddable(&bytes, index));
                    }
                    true
                });
                if tested == Some(true) {
                    return;
                }
            }
        })
    }
}
