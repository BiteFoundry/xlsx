//! The fonts every renderer starts from, and the characters none of them can draw.
use cosmic_text::{
    Attrs, AttrsOwned, Buffer, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, LayoutRun,
    Metrics, Shaping, Wrap,
};
use serde::Serialize;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const FONT_DIR_ENV: &str = "BITEFOUNDRY_FONT_DIR";
static FONT_DIR: OnceLock<PathBuf> = OnceLock::new();

pub(crate) const NO_FONTS: &str = "no usable fonts found. Install a font (fonts-noto-cjk covers Korean, Japanese and Chinese), or start xlsx with --font-dir DIR or BITEFOUNDRY_FONT_DIR";

/// Load the fonts under `dir`, or else `BITEFOUNDRY_FONT_DIR`, besides the installed ones.
/// Set once at startup, before anything is rendered.
pub fn init(dir: Option<&Path>) -> anyhow::Result<()> {
    let env = std::env::var_os(FONT_DIR_ENV).filter(|d| !d.is_empty());
    let Some(dir) = dir.map(Path::to_owned).or(env.map(PathBuf::from)) else {
        return Ok(());
    };
    anyhow::ensure!(
        dir.is_dir(),
        "font directory not found: {}. Check --font-dir or {FONT_DIR_ENV}",
        dir.display()
    );
    let _ = FONT_DIR.set(dir);
    Ok(())
}

/// The installed fonts and those of the startup font directory.
pub(crate) fn system() -> FontSystem {
    let mut fonts = FontSystem::new();
    if let Some(dir) = FONT_DIR.get() {
        fonts.db_mut().load_fonts_dir(dir);
    }
    fonts
}

/// Shaping panics without a font, so callers check before they measure or draw.
pub(crate) fn ensure_usable(fonts: &FontSystem) -> anyhow::Result<()> {
    anyhow::ensure!(fonts.db().faces().next().is_some(), NO_FONTS);
    Ok(())
}

/// One structured entry of a result's root `warnings`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GlyphWarning {
    pub code: &'static str,
    /// Text clusters drawn as an empty box.
    pub count: usize,
    pub scripts: Vec<&'static str>,
    pub requested_fonts: Vec<String>,
    pub sample_chars: String,
    pub hint: &'static str,
}

impl GlyphWarning {
    /// The warning on one line of the studio.
    pub fn notice(&self) -> String {
        let (scripts, sample) = (self.scripts.join(", "), &self.sample_chars);
        format!("No font for {scripts} ({sample}). Install one or use --font-dir")
    }
}

/// Text clusters of the final layout that no loaded font has a glyph for.
#[derive(Clone, Debug, Default)]
pub(crate) struct MissingGlyphs {
    count: usize,
    scripts: BTreeSet<&'static str>,
    requested_fonts: BTreeSet<String>,
    sample: String,
}

impl MissingGlyphs {
    /// Count the clusters of `run` that shaped to `.notdef`.
    pub fn add(&mut self, run: &LayoutRun<'_>, font: &str) {
        let mut last = None;
        for g in run.glyphs.iter().filter(|g| g.glyph_id == 0) {
            let cluster = run.text.get(g.start..g.end).unwrap_or_default();
            let mut drawn = cluster
                .chars()
                .filter(|c| !c.is_whitespace() && !c.is_control())
                .peekable();
            if drawn.peek().is_none() || last.replace(g.start) == Some(g.start) {
                continue;
            }
            self.count += 1;
            for c in drawn {
                self.scripts.insert(script(c));
                self.sample(c);
            }
            if !font.is_empty() && !self.requested_fonts.contains(font) {
                self.requested_fonts.insert(font.to_owned());
            }
        }
    }

    fn sample(&mut self, c: char) {
        if self.sample.chars().count() < 12 && !self.sample.contains(c) {
            self.sample.push(c);
        }
    }

    fn merge(&mut self, other: &Self) {
        self.count += other.count;
        self.scripts.extend(&other.scripts);
        self.requested_fonts
            .extend(other.requested_fonts.iter().cloned());
        other.sample.chars().for_each(|c| self.sample(c));
    }

    pub fn warning(self) -> Option<GlyphWarning> {
        (self.count > 0).then(|| GlyphWarning {
            code: "missing_glyphs",
            count: self.count,
            scripts: self.scripts.into_iter().collect(),
            requested_fonts: self.requested_fonts.into_iter().collect(),
            sample_chars: self.sample,
            hint: "No loaded font has these characters, so they are drawn as empty boxes. Install a font that covers them (fonts-noto-cjk for Korean, Japanese and Chinese), or start xlsx with --font-dir DIR or BITEFOUNDRY_FONT_DIR.",
        })
    }
}

type Lines = HashMap<(String, AttrsOwned, u32, Option<u32>), MissingGlyphs>;

/// The missing glyphs of the text one studio frame draws.
#[derive(Debug, Default)]
pub struct FrameGlyphs {
    missing: MissingGlyphs,
    /// What each line of this frame and of the last one is missing, to shape a line only once.
    lines: Lines,
    last: Lines,
}

impl FrameGlyphs {
    pub(crate) fn begin(&mut self) {
        self.missing = MissingGlyphs::default();
        self.last = std::mem::take(&mut self.lines);
    }

    /// Count a drawn line, cut to `width` with an ellipsis as `DrawCtx::draw_text` does.
    pub(crate) fn add(
        &mut self,
        fonts: &mut FontSystem,
        text: &str,
        px: f32,
        attrs: &Attrs<'_>,
        width: Option<f32>,
    ) {
        if text.is_empty() || px <= 0. || width.is_some_and(|w| w <= 0.) {
            return;
        }
        let width_bits = width.map(f32::to_bits);
        let key = (
            text.into(),
            AttrsOwned::new(attrs),
            px.to_bits(),
            width_bits,
        );
        let last = &mut self.last;
        let line = self.lines.entry(key).or_insert_with_key(|key| {
            last.remove(key).unwrap_or_else(|| {
                let mut buf = Buffer::new_empty(Metrics::new(px, px * 1.2));
                buf.set_wrap(Wrap::None);
                if width.is_some() {
                    buf.set_size(width, None);
                    buf.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
                }
                buf.set_text(text, attrs, Shaping::Advanced, None);
                buf.shape_until_scroll(fonts, false);
                let font = match attrs.family {
                    Family::Name(name) => name,
                    _ => "",
                };
                let mut missing = MissingGlyphs::default();
                if let Some(run) = buf.layout_runs().next() {
                    missing.add(&run, font);
                }
                missing
            })
        });
        self.missing.merge(line);
    }

    pub(crate) fn warning(&self) -> Option<GlyphWarning> {
        self.missing.clone().warning()
    }
}

/// The ISO 15924 code of the scripts people install fonts for; `Zyyy` for anything else.
fn script(c: char) -> &'static str {
    match u32::from(c) {
        0x41..=0x5A | 0x61..=0x7A | 0xAA..=0x24F | 0x1E00..=0x1EFF => "Latn",
        0x370..=0x3FF | 0x1F00..=0x1FFF => "Grek",
        0x400..=0x52F => "Cyrl",
        0x530..=0x58F => "Armn",
        0x590..=0x5FF => "Hebr",
        0x600..=0x6FF | 0x750..=0x77F | 0x8A0..=0x8FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFE => "Arab",
        0x900..=0x97F => "Deva",
        0x980..=0x9FF => "Beng",
        0xB80..=0xBFF => "Taml",
        0xE00..=0xE7F => "Thai",
        0x10A0..=0x10FF => "Geor",
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => "Hang",
        0x3041..=0x309F => "Hira",
        0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => "Kana",
        0x2E80..=0x2FDF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x323AF => "Hani",
        _ => "Zyyy",
    }
}
