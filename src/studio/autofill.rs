//! Axis-locked fill preview, series recognition and single-step history.
pub use super::geom::{AutoFillOption, AutoFillPreview};
use super::{format_inspector::style_patch, geom::CellSelection, popovers::contains};
use crate::ops::{OpsError, SessionError, StyleCache, WorkbookSession};
use bitefoundry_xlsx::{
    format_excel_date, CellCoord, CellData, CellRange, CellValue, EditOptions, EditValue,
    ResolvedStyle, XlsxEdit, XlsxError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Return just the new cells, never the source. Retain the first axis during a drag.
pub fn compute_fill_target(
    source: CellRange,
    pointer: CellCoord,
) -> Option<(CellRange, FillDirection)> {
    let a = source.start;
    let b = source.end;
    let dr = pointer.row.abs_diff(pointer.row.clamp(a.row, b.row));
    let dc = pointer.col.abs_diff(pointer.col.clamp(a.col, b.col));
    fill_on_axis(source, pointer, dr >= dc)
}

fn fill_on_axis(
    source: CellRange,
    p: CellCoord,
    vertical: bool,
) -> Option<(CellRange, FillDirection)> {
    use FillDirection::*;
    let (mut a, mut b) = (source.start, source.end);
    let dir = if vertical && p.row > b.row {
        a.row = b.row + 1;
        b.row = p.row;
        Down
    } else if vertical && p.row < a.row {
        b.row = a.row - 1;
        a.row = p.row;
        Up
    } else if !vertical && p.col > b.col {
        a.col = b.col + 1;
        b.col = p.col;
        Right
    } else if !vertical && p.col < a.col {
        b.col = a.col - 1;
        a.col = p.col;
        Left
    } else {
        return None;
    };
    Some((CellRange::new(a, b), dir))
}

impl FillDirection {
    pub fn drag_target(self, source: CellRange, pointer: CellCoord) -> Option<(CellRange, Self)> {
        fill_on_axis(source, pointer, matches!(self, Self::Up | Self::Down))
    }
}

#[derive(Debug)]
pub struct AutoFillPlan {
    pub edits: Vec<XlsxEdit>,
    pub sheet_id: u32,
    pub source: CellRange,
    pub target: CellRange,
    pub option: AutoFillOption,
}

const DAYS: [[&str; 7]; 4] = [
    ["월", "화", "수", "목", "금", "토", "일"],
    [
        "월요일",
        "화요일",
        "수요일",
        "목요일",
        "금요일",
        "토요일",
        "일요일",
    ],
    ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"],
    [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ],
];

/// Serial arithmetic also handles the 1900 system's fictitious February 29.
fn month_end(serial: f64, epoch: bool) -> bool {
    format_excel_date(serial + 1., epoch).is_some_and(|s| s.ends_with("-01"))
        && (epoch || serial >= 1.)
}
fn adjacent_end(serial: f64, forward: bool, epoch: bool) -> f64 {
    if forward {
        (28..=31)
            .map(|d| serial + d as f64)
            .find(|&n| month_end(n, epoch))
            .unwrap_or(serial + 31.)
    } else {
        let day = format_excel_date(serial, epoch)
            .and_then(|s| s[8..].parse::<f64>().ok())
            .unwrap_or(31.);
        serial - day
    }
}

enum Series {
    Linear(f64, f64),
    MonthEnd(f64, bool, bool),
    Weekday(&'static [&'static str; 7], isize, isize),
    Cycle,
}

impl Series {
    /// Seeds are in drag order, so arithmetic and repeating patterns reverse together.
    fn detect(cells: &[Option<&CellData>], reverse: bool, epoch: bool) -> Self {
        let sign = if reverse { -1 } else { 1 };
        let mut nums = Vec::new();
        let mut dates = 0;
        for cell in cells {
            let Some(c) = cell.filter(|c| c.formula.is_none() && !c.formula_hidden) else {
                return Self::Cycle;
            };
            if let CellValue::Number(n) = c.value {
                nums.push(n);
                // The engine renders date tokens as ISO dates, including custom date/time
                // sections. This avoids misclassifying quoted units such as "ms".
                if c.num_fmt.is_some()
                    && format_excel_date(n, epoch).is_some_and(|s| c.display.starts_with(&s))
                {
                    dates += 1
                }
            }
        }
        if nums.is_empty() {
            for days in &DAYS {
                let Some(first) = days
                    .iter()
                    .position(|&s| matches!(&cells[0].unwrap().value,CellValue::Text(t) if t==s))
                else {
                    continue;
                };
                for step in [sign, -sign] {
                    if cells.iter().enumerate().all(|(i, c)| {
                        let day = days[(first as isize + i as isize * step).rem_euclid(7) as usize];
                        matches!(&c.unwrap().value,CellValue::Text(t) if t==day)
                    }) {
                        return Self::Weekday(days, first as isize, step);
                    }
                }
            }
            return Self::Cycle;
        }
        if nums.len() != cells.len() || (dates != 0 && dates != nums.len()) {
            return Self::Cycle;
        }
        if nums.len() == 1 {
            return Self::Linear(nums[0], if dates == 1 { sign as f64 } else { 0. });
        }
        let step = nums[1] - nums[0];
        if dates != 0
            && month_end(nums[0], epoch)
            && nums
                .windows(2)
                .all(|w| month_end(w[1], epoch) && adjacent_end(w[0], step > 0., epoch) == w[1])
        {
            return Self::MonthEnd(*nums.last().unwrap(), step > 0., epoch);
        }
        if nums
            .windows(2)
            .all(|w| ((w[1] - w[0]) - step).abs() <= f64::EPSILON * 4. * w[1].abs().max(w[0].abs()))
        {
            Self::Linear(nums[0], step)
        } else {
            Self::Cycle
        }
    }

    fn next(&mut self, index: usize) -> Option<EditValue> {
        Some(match self {
            Self::Linear(first, step) => EditValue::Number(*first + *step * index as f64),
            Self::MonthEnd(last, forward, epoch) => {
                *last = adjacent_end(*last, *forward, *epoch);
                EditValue::Number(*last)
            }
            Self::Weekday(days, start, step) => EditValue::Text(
                days[(*start + *step * index as isize).rem_euclid(7) as usize].into(),
            ),
            Self::Cycle => return None,
        })
    }
}

fn validate_seed(
    cell: Option<&CellData>,
    sheet: &str,
    option: AutoFillOption,
) -> Result<(), SessionError> {
    if let Some(c) = cell.filter(|c| c.formula_hidden && option != AutoFillOption::FormatsOnly) {
        return Err(XlsxError::ProtectedSheet {
            sheet: sheet.into(),
            coord: Some(c.coord.to_a1()),
        }
        .into());
    }
    Ok(())
}

fn copy_value(
    session: &mut WorkbookSession,
    id: u32,
    from: CellCoord,
    to: CellCoord,
) -> Result<EditValue, SessionError> {
    let cell = session
        .active_grid(id)
        .and_then(|g| g.cells.get(&(from.row, from.col)));
    if cell.is_some_and(|c| c.formula.is_some()) {
        return session.extend_to(id, from, to).map(EditValue::Formula);
    }
    Ok(match cell.map(|c| &c.value) {
        None | Some(CellValue::Empty) => EditValue::Empty,
        Some(CellValue::Text(s)) => EditValue::Text(s.clone()),
        Some(CellValue::Number(n)) => EditValue::Number(*n),
        Some(CellValue::Bool(b)) => EditValue::Bool(*b),
        Some(CellValue::Error(e)) => EditValue::Error(e.clone()),
    })
}

fn merge_shape(
    merges: &[CellRange],
    range: CellRange,
    at: CellCoord,
) -> Result<Option<[u32; 4]>, SessionError> {
    let Some(m) = merges.iter().find(|m| contains(**m, at)) else {
        return Ok(None);
    };
    if !contains(range, m.start) || !contains(range, m.end) {
        return Err(OpsError::BadRequest(format!("{at}: partial merge")).into());
    }
    Ok(Some([
        at.row - m.start.row,
        at.col - m.start.col,
        m.end.row - at.row,
        m.end.col - at.col,
    ]))
}

pub fn plan_autofill(
    session: &mut WorkbookSession,
    sheet_id: u32,
    source: CellRange,
    target: CellRange,
    option: AutoFillOption,
) -> Result<AutoFillPlan, SessionError> {
    use AutoFillOption::*;
    let mut plan = AutoFillPlan {
        sheet_id,
        source,
        target,
        option,
        edits: vec![],
    };
    if source == target {
        return Ok(plan);
    }
    let vertical = source.start.col == target.start.col && source.end.col == target.end.col;
    let reverse = target.start.row < source.start.row || target.start.col < source.start.col;
    let pointer = if reverse { target.start } else { target.end };
    let Some((dest, _)) = fill_on_axis(source, pointer, vertical) else {
        return Err(
            OpsError::BadRequest(format!("{}: expected one fill axis", target.start)).into(),
        );
    };
    // Accept either an extension or the full selection including its seeds.
    let union = CellRange::new(source.start.min(dest.start), source.end.max(dest.end));
    if target != dest && target != union {
        return Err(OpsError::BadRequest(format!(
            "{}: expected adjacent fill range",
            target.start
        ))
        .into());
    }
    let grid = session
        .active_grid(sheet_id)
        .ok_or_else(|| XlsxError::SheetNotFound(sheet_id.to_string()))?;
    let hidden = session.hidden_row_reasons(sheet_id).filter;
    let sheet = session
        .view_meta()
        .sheets
        .into_iter()
        .find(|s| s.sheet_id == sheet_id)
        .unwrap();
    let protected = session.is_protected(sheet_id);
    let lanes = if vertical {
        source.start.col..=source.end.col
    } else {
        source.start.row..=source.end.row
    };
    let axis = |r: CellRange| {
        let mut indices: Vec<_> = if vertical {
            (r.start.row..=r.end.row)
                .filter(|row| !hidden.contains(row))
                .collect()
        } else {
            (r.start.col..=r.end.col).collect()
        };
        if reverse {
            indices.reverse()
        }
        indices
    };
    let seeds = axis(source);
    let targets = axis(dest);
    if seeds.is_empty() || targets.is_empty() {
        return Ok(plan);
    }
    let coord = |lane, i| {
        if vertical {
            CellCoord { row: i, col: lane }
        } else {
            CellCoord { row: lane, col: i }
        }
    };
    let cell = |c: CellCoord| grid.cells.get(&(c.row, c.col));
    let mut series = Vec::new();
    for lane in lanes.filter(|row| vertical || !hidden.contains(row)) {
        let mut values = Vec::new();
        for &i in &seeds {
            let seed = cell(coord(lane, i));
            validate_seed(seed, &sheet.name, option)?;
            values.push(seed);
        }
        let pattern = if matches!(option, FillSeries | WithoutFormats) {
            Series::detect(&values, reverse, session.date1904())
        } else {
            Series::Cycle
        };
        series.push((lane, pattern))
    }
    // Finish preflight for every lane before extending even one formula.
    for (j, &i) in targets.iter().enumerate() {
        for &(lane, _) in &series {
            let from = coord(lane, seeds[j % seeds.len()]);
            let to = coord(lane, i);
            if merge_shape(&sheet.merges, source, from)? != merge_shape(&sheet.merges, dest, to)? {
                return Err(OpsError::BadRequest(format!("{to}: incompatible merge")).into());
            }
            if protected && session.cell_style(sheet_id, to)?.protection.locked {
                return Err(XlsxError::ProtectedSheet {
                    sheet: sheet.name,
                    coord: Some(to.to_a1()),
                }
                .into());
            }
        }
    }
    let mut styles = StyleCache::default();
    for (j, &i) in targets.iter().enumerate() {
        for (lane, pattern) in &mut series {
            let from = coord(*lane, seeds[j % seeds.len()]);
            let to = coord(*lane, i);
            if option != FormatsOnly {
                let value = match pattern.next(seeds.len() + j) {
                    Some(v) => v,
                    None => copy_value(session, sheet_id, from, to)?,
                };
                plan.edits.push(XlsxEdit::Set {
                    sheet_id,
                    coord: to,
                    value,
                });
            }
            if option != WithoutFormats {
                plan.edits.push(XlsxEdit::Format {
                    sheet_id,
                    range: CellRange::single(to),
                    patch: style_patch(match stored_style(session, sheet_id, from) {
                        Some(i) => ResolvedStyle::clone(&styles.at(session.workbook(), i)),
                        None => session.cell_style(sheet_id, from)?,
                    }),
                });
            }
        }
    }
    Ok(plan)
}

/// The effective style index of a stored cell.
fn stored_style(session: &WorkbookSession, sheet_id: u32, at: CellCoord) -> Option<Option<u32>> {
    let grid = session.active_grid(sheet_id)?;
    grid.cells.get(&(at.row, at.col)).map(|c| c.style_index)
}

pub fn fill_down(
    session: &mut WorkbookSession,
    id: u32,
    range: CellRange,
) -> Result<AutoFillPlan, SessionError> {
    let mut source = range;
    source.end.row = source.start.row;
    plan_autofill(session, id, source, range, AutoFillOption::CopyCells)
}
pub fn fill_right(
    session: &mut WorkbookSession,
    id: u32,
    range: CellRange,
) -> Result<AutoFillPlan, SessionError> {
    let mut source = range;
    source.end.col = source.start.col;
    plan_autofill(session, id, source, range, AutoFillOption::CopyCells)
}

/// The caller keeps the option bar open only for the immediately preceding fill.
pub fn apply_or_swap_autofill(
    session: &mut WorkbookSession,
    plan: &AutoFillPlan,
    swap: bool,
    options: EditOptions,
) -> Result<bool, SessionError> {
    if plan.edits.is_empty() {
        return Ok(false);
    }
    let mut after = session.position.clone();
    after.active_sheet_id = plan.sheet_id;
    after.selection = CellSelection::single(plan.source.start);
    after.selection.range = CellRange::new(
        plan.source.start.min(plan.target.start),
        plan.source.end.max(plan.target.end),
    );
    if swap {
        session.replace_last_history(&plan.edits, options, after)
    } else {
        session.apply_edits(&plan.edits, options, after)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::AutoFillOption::*;
    use super::*;
    use crate::ops::OverwritePolicy;
    use bitefoundry_xlsx::{
        EditValue::{Formula, Number, Text},
        FilterColumnRule, FilterEdit,
        FilterOwner::Worksheet,
        MergeEdit,
        PatchField::Set,
        StylePatch,
    };

    fn r(addr: &str) -> CellRange {
        CellRange::parse(addr).unwrap()
    }
    fn set(addr: &str, value: EditValue) -> XlsxEdit {
        XlsxEdit::Set {
            sheet_id: 1,
            coord: r(addr).start,
            value,
        }
    }
    fn book(edits: &[XlsxEdit]) -> WorkbookSession {
        let mut s = WorkbookSession::blank().unwrap();
        s.apply_edits(edits, Default::default(), s.position.clone())
            .unwrap();
        s
    }
    fn values(plan: AutoFillPlan) -> Vec<EditValue> {
        plan.edits
            .into_iter()
            .filter_map(|e| match e {
                XlsxEdit::Set { value, .. } => Some(value),
                _ => None,
            })
            .collect()
    }
    fn fill(s: &mut WorkbookSession, src: &str, dst: &str) -> Vec<EditValue> {
        values(plan_autofill(s, 1, r(src), r(dst), FillSeries).unwrap())
    }
    fn text(s: &str) -> EditValue {
        Text(s.into())
    }

    #[test]
    fn axis_is_retained_even_when_pointer_crosses_a_corner() {
        let src = r("C3:D4");
        let (target, dir) = compute_fill_target(src, r("E9").start).unwrap();
        assert_eq!((target, dir), (r("C5:D9"), FillDirection::Down));
        assert_eq!(
            dir.drag_target(src, r("W2").start),
            Some((r("C2:D2"), FillDirection::Up))
        );
        assert_eq!(
            compute_fill_target(src, r("A4").start),
            Some((r("A3:B4"), FillDirection::Left))
        );
        assert_eq!(compute_fill_target(src, r("C3").start), None);
        let mut s = book(&[]);
        let p = plan_autofill(&mut s, 1, src, src, FillSeries).unwrap();
        assert!(!apply_or_swap_autofill(&mut s, &p, false, Default::default()).unwrap());
        assert!(!s.is_dirty());
    }

    #[test]
    fn single_arithmetic_reverse_irregular_and_leading_zeros() {
        let mut s = book(&[
            set("A1", Number(7.)),
            set("B3", Number(2.)),
            set("B4", Number(5.)),
            set("B5", Number(9.)),
            set("C1", text("0012")),
            set("D1", text("part")),
            set("E1", Number(4.)),
        ]);
        assert_eq!(fill(&mut s, "A1", "A2:A3"), [Number(7.), Number(7.)]);
        assert_eq!(fill(&mut s, "B3:B4", "B5:B6"), [Number(8.), Number(11.)]);
        assert_eq!(fill(&mut s, "B3:B4", "B1:B2"), [Number(-1.), Number(-4.)]);
        assert_eq!(fill(&mut s, "B3:B5", "B6:B7"), [Number(2.), Number(5.)]);
        assert_eq!(
            fill(&mut s, "C1:E1", "F1:I1"),
            [text("0012"), text("part"), Number(4.), text("0012")]
        );
    }

    #[test]
    fn calendars_and_consecutive_month_ends() {
        let mut s = book(&[
            set("A1", Number(45350.)),
            set("B1", Number(45322.)),
            set("B2", Number(45351.)),
            set("C1", Number(59.)),
            XlsxEdit::Format {
                sheet_id: 1,
                range: r("A1:C2"),
                patch: StylePatch {
                    num_fmt: Set("yyyy-mm-dd".into()),
                    ..Default::default()
                },
            },
        ]);
        assert_eq!(
            fill(&mut s, "A1", "A2:A3"),
            [Number(45351.), Number(45352.)]
        );
        assert_eq!(
            fill(&mut s, "B1:B2", "B3:B4"),
            [Number(45382.), Number(45412.)]
        );
        assert_eq!(fill(&mut s, "C1", "C2:C3"), [Number(60.), Number(61.)]);
        assert_eq!(adjacent_end(45351., false, false), 45322.);
        assert_eq!(adjacent_end(30., true, true), 59.);
        assert_eq!(adjacent_end(59., true, true), 90.);
        assert_eq!(adjacent_end(31., true, false), 60.);
    }

    #[test]
    fn weekday_lists_across_independent_lanes() {
        let mut s = book(&[
            set("A1", text("월")),
            set("A2", text("화")),
            set("B2", text("일요일")),
            set("C2", text("Fri")),
            set("D2", text("Saturday")),
        ]);
        assert_eq!(fill(&mut s, "A1:A2", "A3:A4"), [text("수"), text("목")]);
        assert_eq!(
            fill(&mut s, "B2:D2", "B3:D4"),
            [
                text("월요일"),
                text("Sat"),
                text("Sunday"),
                text("화요일"),
                text("Sun"),
                text("Monday")
            ]
        );
        assert_eq!(fill(&mut s, "D2", "D1"), [text("Friday")]);
    }

    #[test]
    fn real_formula_offsets_across_filtered_rows() {
        let mut s = book(&[
            set("A1", text("header")),
            set("A2", text("keep")),
            set("A3", text("drop")),
            set("A4", text("keep")),
            set("B2", Formula("=C2*$D$1+C$3+$E2".into())),
            XlsxEdit::Filter(FilterEdit::Toggle {
                sheet_id: 1,
                owner: Worksheet,
                range: r("A1:A4"),
            }),
            XlsxEdit::Filter(FilterEdit::SetColumn {
                sheet_id: 1,
                owner: Worksheet,
                col_offset: 0,
                rule: FilterColumnRule::Values {
                    values: vec!["keep".into()],
                    include_blank: false,
                },
            }),
        ]);
        assert!(s.hidden_row_reasons(1).filter.contains(&3));
        let plan = plan_autofill(&mut s, 1, r("B2"), r("B3:B4"), FillSeries).unwrap();
        assert_eq!(plan.edits.len(), 2);
        assert_eq!(plan.edits[0], set("B4", Formula("=C4*$D$1+C$3+$E4".into())));
        assert!(matches!(plan.edits[1],XlsxEdit::Format{range,..} if range==r("B4")));
        apply_or_swap_autofill(&mut s, &plan, false, Default::default()).unwrap();
        let grid = s.active_grid(1).unwrap();
        assert!(!grid.cells.contains_key(&(3, 2)));
        assert!(grid.cells[&(4, 2)].formula.is_some());
    }

    #[test]
    fn protected_mask_is_not_a_value_seed() {
        let cell = CellData {
            coord: r("C1").start,
            value: CellValue::Number(5.),
            display: "5".into(),
            formula: None,
            formula_hidden: true,
            style_index: None,
            num_fmt: None,
        };
        for option in [CopyCells, WithoutFormats, FillSeries] {
            let err = validate_seed(Some(&cell), "Sheet1", option).unwrap_err();
            assert!(err.to_string().contains("C1"));
        }
        assert!(validate_seed(Some(&cell), "Sheet1", FormatsOnly).is_ok());
    }

    #[test]
    fn merge_mismatch_prevents_all_writes() {
        let merge = |addr| {
            XlsxEdit::Merge(MergeEdit::Merge {
                sheet_id: 1,
                range: r(addr),
                allow_data_loss: false,
            })
        };
        let mut s = book(&[set("A1", Number(3.)), merge("A1:B1"), merge("A2:B2")]);
        let error = plan_autofill(&mut s, 1, r("A1:B1"), r("A2:B3"), CopyCells).unwrap_err();
        assert!(error.to_string().contains("A3"));
        assert!(!s.active_grid(1).unwrap().cells.contains_key(&(2, 1)));
        let plan = plan_autofill(&mut s, 1, r("A1:B1"), r("A2:B2"), CopyCells).unwrap();
        apply_or_swap_autofill(&mut s, &plan, false, Default::default()).unwrap();
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(2, 1)].value,
            CellValue::Number(3.)
        );
    }

    #[test]
    fn keyboard_fill_copies_first_row_or_column() {
        let mut s = book(&[
            set("A1", text("0012")),
            set("B1", Number(5.)),
            set("A2", Number(4.)),
        ]);
        assert_eq!(
            values(fill_down(&mut s, 1, r("A1:B3")).unwrap()),
            [text("0012"), Number(5.), text("0012"), Number(5.)]
        );
        assert_eq!(
            values(fill_right(&mut s, 1, r("A1:C2")).unwrap()),
            [text("0012"), Number(4.), text("0012"), Number(4.)]
        );
    }

    #[test]
    fn save_swap_resave_undo_and_formats_only_restore_the_original_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fill.xlsx");
        let mut s = book(&[
            set("A1", Number(2.)),
            set("A2", Number(5.)),
            set("A3", Number(42.)),
            XlsxEdit::Format {
                sheet_id: 1,
                range: r("A1:A2"),
                patch: StylePatch {
                    bold: Set(true),
                    ..Default::default()
                },
            },
        ]);
        let dest = r("A3").start;
        let run = |s: &mut WorkbookSession, option, swap| {
            let plan = plan_autofill(s, 1, r("A1:A2"), r("A3"), option).unwrap();
            assert!(apply_or_swap_autofill(s, &plan, swap, Default::default()).unwrap())
        };
        let number = |s: &WorkbookSession| s.active_grid(1).unwrap().cells[&(3, 1)].value.clone();
        run(&mut s, CopyCells, false);
        assert_eq!(number(&s), CellValue::Number(2.));
        s.save_as(&path, OverwritePolicy::Ask).unwrap();
        assert!(!s.is_dirty());
        run(&mut s, WithoutFormats, true);
        assert!(s.is_dirty());
        assert!(!s.cell_style(1, dest).unwrap().font.bold);
        s.save().unwrap();
        assert_eq!(
            number(&WorkbookSession::open(&path).unwrap()),
            CellValue::Number(8.)
        );
        run(&mut s, FormatsOnly, true);
        assert_eq!(number(&s), CellValue::Number(42.));
        assert!(s.cell_style(1, dest).unwrap().font.bold);
        assert!(s.undo().unwrap());
        assert_eq!(number(&s), CellValue::Number(42.));
        assert!(!s.cell_style(1, dest).unwrap().font.bold);
    }
}
