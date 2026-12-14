//! A shared display list in points, with a top-left origin and positive y down.
//! Rectangles are [x, y, width, height]. Input colors are straight RGBA.
use anyhow::{ensure, Context, Result};
use bitefoundry_pixel_ui::MAX_SURFACE_RGBA_BYTES;
use cosmic_text::{Attrs, Buffer, Color, Metrics, Shaping, Wrap};
use std::f32::consts::{FRAC_PI_2, TAU};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartScene {
    pub width_pt: f32,
    pub height_pt: f32,
    /// Descriptive metadata. Visible titles are explicit TextLabel operations.
    pub title: Option<String>,
    pub ops: Vec<ChartDrawOp>,
    pub hover_targets: Vec<ChartHoverTarget>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChartHoverTarget {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub series: String,
    pub category: String,
    pub value: String,
    pub address: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartTextAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChartDrawOp {
    FillRect {
        rect: [f32; 4],
        color: [u8; 4],
    },
    StrokeRect {
        rect: [f32; 4],
        width: f32,
        color: [u8; 4],
    },
    StrokeLine {
        from: [f32; 2],
        to: [f32; 2],
        width: f32,
        color: [u8; 4],
    },
    Polyline {
        points: Vec<[f32; 2]>,
        width: f32,
        color: [u8; 4],
    },
    Polygon {
        points: Vec<[f32; 2]>,
        color: [u8; 4],
    },
    /// Zero points right. Positive sweeps turn clockwise.
    PieSlice {
        center: [f32; 2],
        radius: f32,
        start_rad: f32,
        sweep_rad: f32,
        color: [u8; 4],
    },
    Circle {
        center: [f32; 2],
        radius: f32,
        color: [u8; 4],
    },
    /// Single line anchored at x on baseline y.
    TextLabel {
        x: f32,
        y: f32,
        text: String,
        font_size_pt: f32,
        align: ChartTextAlign,
        color: [u8; 4],
    },
}

/// Return the allocation size in bytes for a single surface or PNG band.
pub fn check_rgba_cap(width: u32, height: u32) -> Result<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| (1..=MAX_SURFACE_RGBA_BYTES).contains(n))
        .with_context(|| format!("invalid or oversized RGBA surface {width}x{height}"))
}

// Approximate the arc with cubic segments of at most a quarter turn.
fn pie(path: &mut PathBuilder, [x, y]: [f32; 2], r: f32, start: f32, sweep: f32) {
    if sweep.abs() >= TAU {
        path.push_circle(x, y, r);
        return;
    }
    let count = (sweep.abs() / FRAC_PI_2).ceil().max(1.) as u32;
    let step = sweep / count as f32;
    let k = 4. / 3. * (step / 4.).tan();
    let (mut s, mut c) = start.sin_cos();
    path.move_to(x, y);
    path.line_to(x + r * c, y + r * s);
    for i in 1..=count {
        let (sn, cn) = (start + step * i as f32).sin_cos();
        path.cubic_to(
            x + r * (c - k * s),
            y + r * (s + k * c),
            x + r * (cn + k * sn),
            y + r * (sn - k * cn),
            x + r * cn,
            y + r * sn,
        );
        (s, c) = (sn, cn);
    }
    path.close();
}

/// Paint in display-list order, returning premultiplied RGBA at `scale` pixels per point.
pub fn paint_chart_scene_pixmap(scene: &ChartScene, scale: f32) -> Result<Pixmap> {
    use ChartDrawOp::*;
    ensure!(scale.is_finite() && scale > 0., "invalid chart scale");
    let w = (scene.width_pt * scale).ceil() as u32;
    let h = (scene.height_pt * scale).ceil() as u32;
    check_rgba_cap(w, h)?;
    let mut pix = Pixmap::new(w, h).context("invalid chart dimensions")?;
    let transform = Transform::from_scale(scale, scale);
    for op in &scene.ops {
        let mut path = PathBuilder::new();
        let (color, stroke) = match *op {
            TextLabel {
                x,
                y,
                ref text,
                font_size_pt,
                align,
                color,
            } => {
                let px = font_size_pt * scale;
                ensure!(px.is_finite() && px > 0., "invalid label size");
                paint_label(&mut pix, [x * scale, y * scale], text, px, align, color);
                continue;
            }
            FillRect {
                rect: [x, y, w, h],
                color,
            }
            | StrokeRect {
                rect: [x, y, w, h],
                color,
                ..
            } => {
                let Some(rect) = Rect::from_xywh(x, y, w, h) else {
                    continue;
                };
                path.push_rect(rect);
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
                from: [x, y],
                to: [u, v],
                width,
                color,
            } => {
                path.move_to(x, y);
                path.line_to(u, v);
                (color, Some(width))
            }
            Polyline {
                ref points, color, ..
            }
            | Polygon { ref points, color } => {
                let Some((&[x, y], rest)) = points.split_first() else {
                    continue;
                };
                path.move_to(x, y);
                for &[u, v] in rest {
                    path.line_to(u, v);
                }
                if let Polyline { width, .. } = *op {
                    (color, Some(width))
                } else {
                    path.close();
                    (color, None)
                }
            }
            PieSlice {
                center,
                radius,
                start_rad,
                sweep_rad,
                color,
            } => {
                pie(&mut path, center, radius, start_rad, sweep_rad);
                (color, None)
            }
            Circle {
                center: [x, y],
                radius,
                color,
            } => {
                path.push_circle(x, y, radius);
                (color, None)
            }
        };
        let Some(path) = path.finish() else { continue };
        let mut paint = Paint::default();
        let [r, g, b, a] = color;
        paint.set_color_rgba8(r, g, b, a);
        if let Some(width) = stroke {
            pix.stroke_path(
                &path,
                &paint,
                &Stroke {
                    width,
                    ..Default::default()
                },
                transform,
                None,
            );
        } else {
            pix.fill_path(&path, &paint, FillRule::Winding, transform, None);
        }
    }
    Ok(pix)
}

fn paint_label(
    pix: &mut Pixmap,
    [x, y]: [f32; 2],
    text: &str,
    px: f32,
    align: ChartTextAlign,
    [r, g, b, a]: [u8; 4],
) {
    // Load system fonts lazily and reuse the glyph cache between frames.
    thread_local! {
        static FONTS: std::cell::RefCell<crate::studio::StudioFonts> = Default::default();
    }
    FONTS.with_borrow_mut(|cache| {
        let mut buf = Buffer::new_empty(Metrics::new(px, px * 1.2));
        buf.set_wrap(Wrap::None);
        buf.set_text(
            text.lines().next().unwrap_or_default(),
            &Attrs::new(),
            Shaping::Advanced,
            None,
        );
        buf.shape_until_scroll(&mut cache.fonts, false);
        let Some(run) = buf.layout_runs().next() else {
            return;
        };
        let left = x - match align {
            ChartTextAlign::Left => 0.,
            ChartTextAlign::Center => run.line_w * 0.5,
            ChartTextAlign::Right => run.line_w,
        };
        let top = y - run.line_y;
        let (w, h) = (pix.width(), pix.height());
        buf.draw(
            &mut cache.fonts,
            &mut cache.swash,
            Color::rgb(r, g, b),
            |dx, dy, _, _, ink| {
                let x = (left + dx as f32).round() as i32;
                let y = (top + dy as f32).round() as i32;
                if x < 0 || y < 0 || x as u32 >= w || y as u32 >= h {
                    return;
                }
                // Swash supplies coverage. Composite source-over into premultiplied pixels.
                let alpha = u32::from(ink.a()) * u32::from(a) / 255;
                let offset = ((y as u32 * w + x as u32) * 4) as usize;
                let src = [ink.r(), ink.g(), ink.b(), 255];
                for (d, s) in pix.data_mut()[offset..offset + 4].iter_mut().zip(src) {
                    *d = ((u32::from(s) * alpha + u32::from(*d) * (255 - alpha) + 127) / 255) as u8;
                }
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChartDrawOp::*;

    #[test]
    fn checks_surface_limit_before_rasterization() {
        assert_eq!(check_rgba_cap(8192, 4096).unwrap(), MAX_SURFACE_RGBA_BYTES);
        for (w, h) in [(0, 1), (1, 0), (8192, 4097), (u32::MAX, u32::MAX)] {
            assert!(check_rgba_cap(w, h).is_err());
        }
        let scene = ChartScene {
            width_pt: 8192.,
            height_pt: 4096.,
            ..Default::default()
        };
        for scale in [0., -1., f32::NAN, f32::INFINITY, 2.] {
            assert!(paint_chart_scene_pixmap(&scene, scale).is_err());
        }
    }

    #[test]
    fn shapes_scale_and_composite_in_order() -> Result<()> {
        let color = [255, 0, 0, 255];
        let scene = ChartScene {
            width_pt: 40.25,
            height_pt: 20.,
            ops: vec![
                FillRect {
                    rect: [0., 0., 8., 8.],
                    color,
                },
                StrokeRect {
                    rect: [10., 1., 8., 7.],
                    width: 2.,
                    color,
                },
                StrokeLine {
                    from: [20., 4.],
                    to: [28., 4.],
                    width: 2.,
                    color,
                },
                Polyline {
                    points: vec![[30., 1.], [34., 5.], [38., 1.]],
                    width: 2.,
                    color,
                },
                Polygon {
                    points: vec![[0., 11.], [8., 11.], [4., 19.]],
                    color,
                },
                PieSlice {
                    center: [15., 15.],
                    radius: 5.,
                    start_rad: 0.,
                    sweep_rad: FRAC_PI_2,
                    color,
                },
                Circle {
                    center: [25., 15.],
                    radius: 4.,
                    color,
                },
                Circle {
                    center: [4., 4.],
                    radius: 2.,
                    color: [0, 0, 255, 128],
                },
            ],
            ..Default::default()
        };
        let pix = paint_chart_scene_pixmap(&scene, 2.)?;
        assert_eq!((pix.width(), pix.height()), (81, 40));
        let at = |x, y| pix.pixel(x * 2u32, y * 2u32).unwrap();
        for (x, y) in [
            (1, 1),
            (10, 5),
            (21, 4),
            (32, 3),
            (4, 13),
            (17, 17),
            (25, 15),
        ] {
            assert_eq!(at(x, y).red(), 255, "{x},{y}");
        }
        for (x, y) in [(14, 5), (13, 17), (17, 13), (39, 19)] {
            assert_eq!(at(x, y).alpha(), 0, "{x},{y}");
        }
        assert_eq!(at(4, 4).blue(), 128);
        assert_eq!(at(4, 4).alpha(), 255);
        Ok(())
    }

    #[test]
    fn text_uses_baseline_alignment_and_opacity() -> Result<()> {
        if cosmic_text::FontSystem::new().db().faces().next().is_none() {
            return Ok(());
        }
        let scene = ChartScene {
            width_pt: 100.,
            height_pt: 40.,
            ops: vec![TextLabel {
                x: 50.,
                y: 30.,
                text: "12".into(),
                font_size_pt: 18.,
                align: ChartTextAlign::Right,
                color: [255, 0, 0, 128],
            }],
            ..Default::default()
        };
        let pix = paint_chart_scene_pixmap(&scene, 1.)?;
        assert!(pix.pixels().iter().any(|p| p.alpha() > 0));
        for (i, p) in pix
            .pixels()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.alpha() > 0)
        {
            assert!(i % 100 < 52 && i / 100 < 32);
            assert!(p.alpha() <= 128 && p.alpha() == p.red());
        }
        Ok(())
    }
}
