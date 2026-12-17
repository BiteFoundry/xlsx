//! Shared Ctrl+1 state. Only user actions write to the pending patch.
use super::geom::CellSelection;
use crate::ops::WorkbookSession;
use bitefoundry_xlsx::{
    format::format_cell_styled,
    BorderEdge, BorderLineStyle, CellCoord, CellValue, FormattedCell, HorizontalAlign,
    PatchField::{Clear, Keep, Set},
    ResolvedStyle, StyleColor, StylePatch, VerticalAlign, XlsxEdit,
};
use cosmic_text::FontSystem;
use std::collections::BTreeSet;

pub const TABS: [&str; 6] = [
    "Number",
    "Alignment",
    "Font",
    "Border",
    "Fill",
    "Protection",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    Number,
    Decimals,
    Horizontal,
    Vertical,
    Wrap,
    Indent,
    Rotation,
    Family,
    Size,
    Bold,
    Italic,
    Underline,
    Strike,
    FontColor,
    Preset,
    Left,
    Right,
    Top,
    Bottom,
    Fill,
    Locked,
    Hidden,
}

pub(super) const FIELDS: [&[Field]; 6] = {
    use Field::*;
    [
        &[Number, Decimals],
        &[Horizontal, Vertical, Wrap, Indent, Rotation],
        &[Family, Size, Bold, Italic, Underline, Strike, FontColor],
        &[Preset, Left, Right, Top, Bottom],
        &[Fill],
        &[Locked, Hidden],
    ]
};

#[derive(Debug, Clone, PartialEq)]
pub enum NumberCategory {
    General,
    Number,
    Currency(char),
    Accounting(char),
    Percent,
    Date,
    Time,
    Scientific,
    Custom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderPreset {
    None,
    All,
    Outline,
    Bottom,
    DoubleBottom,
}

pub fn font_families(fonts: &FontSystem, search: &str) -> Vec<String> {
    let query = search.to_lowercase();
    fonts
        .db()
        .faces()
        .flat_map(|face| &face.families)
        .filter(|(name, _)| name.to_lowercase().contains(&query))
        .map(|(name, _)| name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn hex_color(hex: &str) -> Option<StyleColor> {
    let rgb = hex.strip_prefix('#')?;
    (rgb.len() == 6 && rgb.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| StyleColor::Rgb(format!("FF{}", rgb.to_ascii_uppercase())))
}

/// Full direct formatting for the painter and AutoFill, including absent colors.
pub(super) fn style_patch(s: ResolvedStyle) -> StylePatch {
    let a = s.alignment;
    StylePatch {
        num_fmt: s.num_fmt.map_or(Clear, Set),
        font_name: if s.font.name.is_empty() {
            Clear
        } else {
            Set(s.font.name)
        },
        font_size_pt: if s.font.size_pt > 0. {
            Set(s.font.size_pt)
        } else {
            Clear
        },
        bold: Set(s.font.bold),
        italic: Set(s.font.italic),
        underline: Set(s.font.underline),
        strike: Set(s.font.strike),
        font_color: s.font.color.map_or(Clear, Set),
        fill_color: s.fill.fg_color.map_or(Clear, Set),
        border_left: Set(s.border.left),
        border_right: Set(s.border.right),
        border_top: Set(s.border.top),
        border_bottom: Set(s.border.bottom),
        horizontal: Set(a.horizontal),
        vertical: Set(a.vertical),
        indent: Set(a.indent),
        wrap_text: Set(a.wrap_text),
        text_rotation: Set(a.text_rotation),
        locked: Set(s.protection.locked),
        hidden: Set(s.protection.hidden),
        ..Default::default()
    }
}

#[derive(Debug, Default, Clone)]
pub struct FormatInspector {
    pub tab: usize,
    pub patch: StylePatch,
    pub active: ResolvedStyle,
    pub mixed: BTreeSet<Field>,
    pub recent: Vec<StyleColor>,
    field: usize,
    value: Option<CellValue>,
    date1904: bool,
}

impl FormatInspector {
    pub fn from_selection(
        session: &WorkbookSession,
        sheet_id: u32,
        selection: &CellSelection,
    ) -> Self {
        let mut state = Self {
            active: session
                .cell_style(sheet_id, selection.active)
                .unwrap_or_default(),
            date1904: session.date1904(),
            ..Self::default()
        };
        let Some(grid) = session.active_grid(sheet_id) else {
            return state;
        };
        let active = selection.active;
        state.value = grid
            .cells
            .get(&(active.row, active.col))
            .map(|c| c.value.clone());
        // Resolve each distinct XF once. The first gap supplies the workbook's true default.
        let mut seen = BTreeSet::new();
        for range in selection.all_ranges() {
            let (a, b) = (range.start, range.end);
            let mut gap = a;
            for (&(row, col), cell) in grid.cells.range((a.row, a.col)..=(b.row, b.col)) {
                if !(a.col..=b.col).contains(&col) {
                    continue;
                }
                if gap == cell.coord {
                    gap = if col == b.col {
                        CellCoord {
                            row: row + 1,
                            col: a.col,
                        }
                    } else {
                        CellCoord { row, col: col + 1 }
                    };
                }
                if seen.insert(cell.style_index.unwrap_or_default()) {
                    if let Ok(style) = session.cell_style(sheet_id, cell.coord) {
                        state.compare(&style)
                    }
                }
            }
            if gap.row <= b.row && seen.insert(0) {
                if let Ok(style) = session.cell_style(sheet_id, gap) {
                    state.compare(&style)
                }
            }
        }
        state
    }

    fn compare(&mut self, other: &ResolvedStyle) {
        macro_rules! check {
            ($($field:ident: $($path:ident).+),*) => {
                $(if self.active.$($path).+ != other.$($path).+ {self.mixed.insert(Field::$field);})*
            }
        }
        check!(Number:num_fmt, Decimals:num_fmt, Family:font.name, Size:font.size_pt,
            Bold:font.bold, Italic:font.italic, Underline:font.underline, Strike:font.strike,
            FontColor:font.color, Fill:fill, Left:border.left, Right:border.right, Top:border.top,
            Bottom:border.bottom, Horizontal:alignment.horizontal, Vertical:alignment.vertical,
            Wrap:alignment.wrap_text, Indent:alignment.indent, Rotation:alignment.text_rotation,
            Locked:protection.locked, Hidden:protection.hidden);
    }

    pub fn next_tab(&mut self) {
        self.tab = (self.tab + 1) % TABS.len();
        self.field = 0
    }
    pub fn prev_tab(&mut self) {
        self.tab = (self.tab + TABS.len() - 1) % TABS.len();
        self.field = 0
    }
    pub fn focused(&self) -> Field {
        let fields = FIELDS[self.tab];
        fields[self.field % fields.len()]
    }
    pub fn next_field(&mut self) {
        self.field = (self.field + 1) % FIELDS[self.tab].len()
    }
    pub fn prev_field(&mut self) {
        let n = FIELDS[self.tab].len();
        self.field = (self.field + n - 1) % n
    }

    pub fn toggle(&mut self, field: Field) {
        use Field::*;
        let a = &self.active;
        let p = &mut self.patch;
        let (slot, old) = match field {
            Bold => (&mut p.bold, a.font.bold),
            Italic => (&mut p.italic, a.font.italic),
            Underline => (&mut p.underline, a.font.underline),
            Strike => (&mut p.strike, a.font.strike),
            Wrap => (&mut p.wrap_text, a.alignment.wrap_text),
            Locked => (&mut p.locked, a.protection.locked),
            Hidden => (&mut p.hidden, a.protection.hidden),
            _ => return,
        };
        let mixed = self.mixed.contains(&field);
        *slot = match slot {
            Set(v) if !mixed && *v != old => Keep,
            Set(v) => Set(!*v),
            _ => Set(mixed || !old),
        };
    }

    pub fn set_family(&mut self, name: impl Into<String>) {
        self.patch.font_name = Set(name.into())
    }
    pub fn set_size(&mut self, pt: f64) {
        self.patch.font_size_pt = Set(pt.clamp(1., 409.))
    }
    pub fn step_size(&mut self, delta: f64) {
        let pt = match self.patch.font_size_pt {
            Set(pt) => pt,
            _ => self.active.font.size_pt,
        };
        self.set_size(pt + delta);
    }
    pub fn set_color(&mut self, fill: bool, color: Option<StyleColor>) {
        if let Some(c) = &color {
            self.recent.retain(|old| old != c);
            self.recent.insert(0, c.clone());
        }
        if fill {
            self.patch.fill_color = color.map_or(Clear, Set)
        } else {
            self.patch.font_color = Set(color.unwrap_or(StyleColor::Auto))
        }
    }

    pub fn border_preset(&mut self, preset: BorderPreset, mut edge: BorderEdge) {
        let p = &mut self.patch;
        p.border_left = Keep;
        p.border_right = Keep;
        p.border_top = Keep;
        p.border_bottom = Keep;
        p.border_inner = Keep;
        p.border_outline = Keep;
        match preset {
            BorderPreset::None => {
                p.border_outline = Clear;
                p.border_inner = Clear
            }
            BorderPreset::All => {
                p.border_inner = Set(edge.clone());
                p.border_outline = Set(edge)
            }
            BorderPreset::Outline => p.border_outline = Set(edge),
            BorderPreset::Bottom | BorderPreset::DoubleBottom => {
                if preset == BorderPreset::DoubleBottom {
                    edge.style = BorderLineStyle::Double
                }
                p.border_bottom = Set(edge);
            }
        }
    }
    pub fn toggle_edge(&mut self, field: Field, edge: BorderEdge) {
        let p = &mut self.patch;
        let b = &self.active.border;
        let (slot, old) = match field {
            Field::Left => (&mut p.border_left, &b.left),
            Field::Right => (&mut p.border_right, &b.right),
            Field::Top => (&mut p.border_top, &b.top),
            Field::Bottom => (&mut p.border_bottom, &b.bottom),
            _ => return,
        };
        let on = match if *slot == Keep {
            &p.border_outline
        } else {
            &*slot
        } {
            Set(_) => true,
            Clear => false,
            Keep => old.style != BorderLineStyle::None && !self.mixed.contains(&field),
        };
        *slot = if on { Clear } else { Set(edge) };
    }
    pub fn horizontal(&mut self, h: HorizontalAlign) {
        self.patch.horizontal = Set(h)
    }
    pub fn vertical(&mut self, v: VerticalAlign) {
        self.patch.vertical = Set(v)
    }
    pub fn indent(&mut self, delta: i32) {
        let old = match self.patch.indent {
            Set(v) => v,
            _ => self.active.alignment.indent,
        };
        self.patch.indent = Set(old.saturating_add_signed(delta));
    }
    pub fn rotate(&mut self, degrees: i32) {
        let angle = degrees.clamp(-90, 90);
        self.patch.text_rotation = Set(if angle < 0 { 90 - angle } else { angle } as u32);
    }

    pub fn set_number(&mut self, category: NumberCategory) {
        use NumberCategory::*;
        self.patch.num_fmt = match category {
            General => Clear,
            Number => Set("0.00".into()),
            Currency(c) => Set(format!("\"{c}\"#,##0.00")),
            Accounting(c) => Set(format!(
                "\"{c}\"* #,##0.00;\"{c}\"* (#,##0.00);\"{c}\"* \"-\""
            )),
            Percent => Set("0%".into()),
            Date => Set("yyyy-mm-dd".into()),
            Time => Set("hh:mm:ss".into()),
            Scientific => Set("0.00E+00".into()),
            Custom(code) => Set(code),
        }
    }
    fn number_code(&self) -> Option<&str> {
        match &self.patch.num_fmt {
            Set(code) => Some(code),
            Clear => None,
            Keep => self.active.num_fmt.as_deref(),
        }
    }
    pub fn step_decimals(&mut self, delta: i32) {
        let mut code = self.number_code().unwrap_or("General").to_string();
        if code.eq_ignore_ascii_case("General") {
            code = "0".into()
        }
        // Edit only the mantissa placeholders in each section, preserving quoted units.
        let mut chars = code.char_indices().peekable();
        let mut changes = Vec::new();
        let mut done = false;
        while let Some((_, ch)) = chars.next() {
            match ch {
                '"' | '[' => {
                    let close = if ch == '[' { ']' } else { '"' };
                    chars.by_ref().find(|(_, c)| *c == close);
                }
                '\\' | '_' | '*' => {
                    chars.next();
                }
                ';' => done = false,
                '0' | '#' | '?' if !done => {
                    done = true;
                    while chars.next_if(|(_, c)| "0#?,".contains(*c)).is_some() {}
                    let start = chars.peek().map_or(code.len(), |t| t.0);
                    let mut n = 0usize;
                    if chars.next_if(|(_, c)| *c == '.').is_some() {
                        while chars.next_if(|(_, c)| "0#?".contains(*c)).is_some() {
                            n += 1
                        }
                    }
                    let end = chars.peek().map_or(code.len(), |t| t.0);
                    changes.push((start..end, n.saturating_add_signed(delta as isize).min(30)));
                }
                _ => {}
            }
        }
        if !changes.is_empty() {
            for (span, n) in changes.into_iter().rev() {
                let decimal = if n == 0 {
                    String::new()
                } else {
                    format!(".{}", "0".repeat(n))
                };
                code.replace_range(span, &decimal);
            }
            self.patch.num_fmt = Set(code);
        }
    }
    pub fn sample(&self) -> FormattedCell {
        format_cell_styled(
            self.value.as_ref().unwrap_or(&CellValue::Empty),
            self.number_code(),
            self.date1904,
        )
    }
    pub fn build_edits(&self, sheet_id: u32, selection: &CellSelection) -> Vec<XlsxEdit> {
        if self.patch == StylePatch::default() {
            return vec![];
        }
        selection
            .all_ranges()
            .map(|range| XlsxEdit::Format {
                sheet_id,
                range,
                patch: self.patch.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::geom::A1;
    use super::*;
    use bitefoundry_xlsx::{CellRange, EditValue};

    #[test]
    fn sparse_mixed_styles_preview_and_partial_commit() {
        let mut s = WorkbookSession::blank().unwrap();
        let mut sel = CellSelection::single(A1);
        sel.range = CellRange::parse("A1:A1048576").unwrap();
        sel.additional.push(CellRange::parse("C3").unwrap());
        s.apply_edits(
            &[
                XlsxEdit::Set {
                    sheet_id: 1,
                    coord: A1,
                    value: EditValue::Number(0.125),
                },
                XlsxEdit::Format {
                    sheet_id: 1,
                    range: CellRange::single(A1),
                    patch: StylePatch {
                        bold: Set(true),
                        num_fmt: Set("0.000".into()),
                        ..Default::default()
                    },
                },
                XlsxEdit::Format {
                    sheet_id: 1,
                    range: sel.additional[0],
                    patch: StylePatch {
                        italic: Set(true),
                        ..Default::default()
                    },
                },
            ],
            Default::default(),
            s.position.clone(),
        )
        .unwrap();
        let mut inspector = FormatInspector::from_selection(&s, 1, &sel);
        assert_eq!(
            inspector.mixed,
            BTreeSet::from([Field::Bold, Field::Italic, Field::Number, Field::Decimals])
        );
        assert!(inspector.build_edits(1, &sel).is_empty());
        inspector.toggle(Field::Wrap);
        inspector.toggle(Field::Wrap);
        assert!(inspector.build_edits(1, &sel).is_empty());
        assert_eq!(inspector.sample().text, "0.125");
        inspector.set_number(NumberCategory::Percent);
        inspector.step_decimals(1);
        assert_eq!(inspector.sample().text, "12.5%");
        assert_eq!(
            inspector.patch,
            StylePatch {
                num_fmt: Set("0.0%".into()),
                ..Default::default()
            }
        );
        sel.range = CellRange::parse("A1:A2").unwrap();
        let edits = inspector.build_edits(1, &sel);
        assert_eq!(edits.len(), 2);
        s.apply_edits(&edits, Default::default(), s.position.clone())
            .unwrap();
        assert!(s.cell_style(1, A1).unwrap().font.bold);
        assert!(!s.cell_style(1, sel.range.end).unwrap().font.bold);
        assert!(
            s.cell_style(1, sel.additional[0].start)
                .unwrap()
                .font
                .italic
        );
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(1, 1)].value,
            CellValue::Number(0.125)
        );
    }

    #[test]
    fn controls_compose_without_losing_state() {
        let mut i = FormatInspector::default();
        i.prev_tab();
        assert_eq!(i.focused(), Field::Locked);
        i.prev_field();
        assert_eq!(i.focused(), Field::Hidden);
        i.toggle(i.focused());
        i.next_field();
        i.toggle(i.focused());
        i.next_tab();
        assert_eq!(i.tab, 0);
        for f in [
            Field::Bold,
            Field::Italic,
            Field::Strike,
            Field::Underline,
            Field::Wrap,
        ] {
            i.toggle(f)
        }
        i.set_size(10.5);
        i.step_size(1.);
        i.indent(2);
        i.indent(-1);
        i.rotate(-45);
        let c = hex_color("#10abCD").unwrap();
        assert_eq!(c, StyleColor::Rgb("FF10ABCD".into()));
        assert!(hex_color("#xyz000").is_none());
        i.set_color(true, Some(c.clone()));
        i.set_color(true, None);
        i.set_color(false, None);
        assert_eq!(i.recent, vec![c]);
        assert_eq!(i.patch.fill_color, Clear);
        assert_eq!(i.patch.font_color, Set(StyleColor::Auto));
        assert_eq!(i.patch.font_size_pt, Set(11.5));
        assert_eq!(i.patch.indent, Set(1));
        assert_eq!(i.patch.text_rotation, Set(135));
        assert_eq!(i.patch.hidden, Set(true));
        assert_eq!(i.patch.locked, Set(false));
        let line = BorderEdge {
            style: BorderLineStyle::Dashed,
            color: None,
        };
        i.border_preset(BorderPreset::All, line.clone());
        assert_eq!(i.patch.border_inner, Set(line.clone()));
        i.border_preset(BorderPreset::Outline, line.clone());
        assert_eq!(i.patch.border_inner, Keep);
        i.toggle_edge(Field::Left, line);
        assert_eq!(i.patch.border_left, Clear);
        i.value = Some(CellValue::Number(12.5));
        i.set_number(NumberCategory::Accounting('₩'));
        i.step_decimals(-1);
        assert_eq!(
            i.sample().accounting_split,
            Some(("₩".into(), "12.5".into()))
        );
        i.value = Some(CellValue::Number(0.));
        assert_eq!(i.sample().text, "₩-");
        i.set_number(NumberCategory::Custom("0.00\"m0\";[Red](0.00)".into()));
        i.step_decimals(-1);
        assert_eq!(i.patch.num_fmt, Set("0.0\"m0\";[Red](0.0)".into()));
    }
}
