//! Which MCP op wrote the formula or validation rule an engine error comes from.
//!
//! The engine reports edits by position and formulas or rules by where they are when the error
//! occurs. One op can expand to several edits and later edits move formulas and rules, so the
//! writer is found by replaying the planned edits with the engine's trace events.

use super::{OpsError, SessionError};
use bitefoundry_xlsx::{
    AxisEdit, CellCoord, CellRange, ClearKind, EditOptions, EditTrace, EditValue, FailureKey,
    InputValue, MergeEdit, ProtectionEdit, RawSet, SheetEdit, ShiftDirection, TraceEvent,
    ValidationEdit, XlsxEdit, XlsxError, XlsxWorkbook,
};
use std::collections::BTreeMap;

type Cells = BTreeMap<(u32, CellCoord), usize>;

#[derive(Default)]
pub(crate) struct Blame {
    /// 0-based op of the failure. `None` for a failure no op of this request caused.
    pub op: Option<usize>,
    /// The op each planned edit comes from.
    pub origins: Vec<usize>,
    /// Formula cells and the number of `dv:N` rules each `Duplicate` copies, by edit position.
    copies: BTreeMap<usize, (Vec<CellCoord>, usize)>,
    events: Vec<(usize, TraceEvent)>,
    in_engine: bool,
}

impl Blame {
    /// `edits` were planned against `wb` and follow the first `at` edits of the batch.
    pub fn record_copies(
        &mut self,
        wb: &XlsxWorkbook,
        at: usize,
        edits: &mut [XlsxEdit],
    ) -> Result<(), OpsError> {
        for (i, edit) in edits.iter_mut().enumerate() {
            let XlsxEdit::Sheet(SheetEdit::Duplicate {
                source_sheet_id: source,
                sheet_id,
                ..
            }) = edit
            else {
                continue;
            };
            // The engine would pick the same ID.
            sheet_id.get_or_insert_with(|| wb.next_sheet_id());
            let sheets = &wb.info().sheets;
            let Some(sheet) = sheets.iter().find(|s| s.sheet_id == *source) else {
                continue;
            };
            let cells = wb.read_sheet(&sheet.name)?.cells.into_values();
            let formulas = cells
                .filter(|c| c.formula.is_some() || c.formula_hidden)
                .map(|c| c.coord)
                .collect();
            self.copies
                .insert(at + i, (formulas, normal_rules(wb, *source)?));
        }
        Ok(())
    }

    /// Names the op whose planning failed, unless the engine already did.
    pub fn planning(&mut self, op: usize, error: OpsError) -> OpsError {
        // Other kinds are about the file, not the op.
        if !self.in_engine && matches!(error, OpsError::BadRequest(_)) {
            self.op = Some(op);
        }
        error
    }

    /// Takes in one traced engine call that applied `edits` to the original workbook `wb`.
    pub fn settle<T>(
        &mut self,
        wb: &XlsxWorkbook,
        edits: &[XlsxEdit],
        trace: EditTrace,
        outcome: Result<T, SessionError>,
    ) -> Result<T, OpsError> {
        let events = trace.events.into_iter().map(|e| {
            let (TraceEvent::Sorted { index, .. } | TraceEvent::ValidationsRemoved { index, .. }) =
                &e;
            (index.saturating_sub(1), e)
        });
        self.events = events.collect();
        let error = match outcome {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        self.in_engine = true;
        self.op = match &error {
            SessionError::Engine(XlsxError::BatchError { index, .. })
            | SessionError::ValidationFailed { index, .. }
            | SessionError::MergeDataLoss { index, .. } => self.origins.get(index - 1).copied(),
            _ => (trace.failure.as_ref()).and_then(|key| self.writer(wb, edits, key)),
        };
        // The engine's own edit number counts expanded edits, so it is left out.
        Err(match error {
            SessionError::Engine(XlsxError::BatchError {
                sheet,
                coord,
                message,
                ..
            }) => OpsError::BadRequest(match (sheet.as_str(), coord.as_str()) {
                ("", _) => message,
                (_, "") => format!("{sheet}: {message}"),
                _ => format!("{sheet}!{coord}: {message}"),
            }),
            SessionError::NeedsDeferredConfirm { reason } => {
                OpsError::BadRequest(match trace.failure {
                    Some(FailureKey::Validation { .. }) => {
                        format!("{reason}: a validation rule on it cannot be evaluated")
                    }
                    _ => format!("{reason}. Set defer: true to recalculate on open instead"),
                })
            }
            other => other.into(),
        })
    }

    fn writer(&self, wb: &XlsxWorkbook, edits: &[XlsxEdit], key: &FailureKey) -> Option<usize> {
        let mut cells = Cells::new();
        // Ordinary `dv:N` rules by position. Read-only `dvx:N` rules only ever come with a
        // duplicated sheet.
        let mut rules = BTreeMap::<u32, Vec<Option<usize>>>::new();
        let mut extended = BTreeMap::<u32, usize>::new();
        // A cell failure needs no rules, whose replay starts from those already in the file.
        let track_rules = matches!(key, FailureKey::Validation { .. });
        if track_rules {
            for s in &wb.info().sheets {
                rules.insert(s.sheet_id, vec![None; normal_rules(wb, s.sheet_id).ok()?]);
            }
        }
        let mut events = self.events.iter().peekable();
        for (i, (edit, &op)) in edits.iter().zip(&self.origins).enumerate() {
            replay_cells(&mut cells, edit, op);
            match edit {
                XlsxEdit::RawSet(raw) if !track_rules => {
                    for (key, formula) in rewritten(wb, &edits[..=i], raw).unwrap_or_default() {
                        if formula {
                            cells.insert(key, op);
                        } else {
                            cells.remove(&key);
                        }
                    }
                }
                XlsxEdit::Validation(ValidationEdit::Upsert { sheet_id, rule }) if track_rules => {
                    let slots = rules.entry(*sheet_id).or_default();
                    match slot(&rule.id) {
                        Some(n) => *slots.get_mut(n)? = Some(op),
                        None => slots.push(Some(op)),
                    }
                }
                XlsxEdit::Validation(ValidationEdit::Delete { sheet_id, id }) if track_rules => {
                    let slots = rules.entry(*sheet_id).or_default();
                    slots.remove(slot(id).filter(|&n| n < slots.len())?);
                }
                XlsxEdit::Sheet(SheetEdit::Delete { sheet_id }) => {
                    rules.remove(sheet_id);
                    extended.remove(sheet_id);
                }
                XlsxEdit::Sheet(SheetEdit::Duplicate {
                    sheet_id: Some(id), ..
                }) => {
                    let (formulas, count) = self.copies.get(&i)?;
                    cells.extend(formulas.iter().map(|&c| ((*id, c), op)));
                    rules.insert(*id, vec![Some(op); *count]);
                    extended.insert(*id, op);
                }
                _ => {}
            }
            while let Some((_, event)) = events.next_if(|(at, _)| *at == i) {
                match event {
                    TraceEvent::Sorted {
                        sheet_id,
                        range,
                        row_map,
                        ..
                    } => relocate(&mut cells, *sheet_id, |c| {
                        let row = row_map.get(&c.row).filter(|_| within(*range, c));
                        Some(CellCoord {
                            row: row.copied().unwrap_or(c.row),
                            ..c
                        })
                    }),
                    TraceEvent::ValidationsRemoved {
                        sheet_id,
                        rules: gone,
                        ..
                    } => {
                        let slots = rules.entry(*sheet_id).or_default();
                        let mut n = 0;
                        slots.retain(|_| {
                            n += 1;
                            !gone.contains(&n)
                        });
                    }
                }
            }
        }
        match key {
            FailureKey::Cell { sheet_id, coord } => cells.get(&(*sheet_id, *coord)).copied(),
            FailureKey::Validation { sheet_id, id } => match slot(id) {
                Some(n) => *rules.get(sheet_id)?.get(n)?,
                None => extended.get(sheet_id).copied(),
            },
        }
    }
}

/// The cells whose formula `raw`, the last of `edits`, adds, changes or removes, and whether they
/// have one now. `None` when it does not edit a sheet.
fn rewritten(
    wb: &XlsxWorkbook,
    edits: &[XlsxEdit],
    raw: &RawSet,
) -> Option<Vec<((u32, CellCoord), bool)>> {
    let part = raw.part_path.trim_start_matches('/');
    // Nothing is saved from here, so protection is lifted to compare hidden formulas too.
    let opts = EditOptions {
        strip_signatures: true,
        force_unprotect: true,
    };
    let formulas = |edits: &[XlsxEdit]| {
        let view = wb.staged_view(edits, false, opts).ok()?;
        let mut sheets = view.info().sheets.iter();
        let sheet = sheets.find(|s| s.part_path.eq_ignore_ascii_case(part))?;
        let sheet_id = sheet.sheet_id;
        let open = XlsxEdit::Protection(ProtectionEdit::ClearSheet { sheet_id });
        let open = view.staged_view(&[open], false, opts).ok()?;
        let cells = open.read_sheet(&sheet.name).ok()?.cells.into_values();
        let formulas = cells.filter_map(|c| Some(((sheet_id, c.coord), c.formula?)));
        Some(formulas.collect::<BTreeMap<_, _>>())
    };
    let old = formulas(&edits[..edits.len() - 1])?;
    let new = formulas(edits)?;
    let gone = old.keys().filter(|k| !new.contains_key(k));
    let written = new.iter().filter(|(k, f)| old.get(k) != Some(f));
    Some(
        (gone.map(|k| (*k, false)))
            .chain(written.map(|(k, _)| (*k, true)))
            .collect(),
    )
}

fn normal_rules(wb: &XlsxWorkbook, sheet_id: u32) -> Result<usize, OpsError> {
    let rules = wb.data_validations(sheet_id)?;
    Ok(rules.iter().filter(|r| slot(&r.id).is_some()).count())
}

/// 0-based position of an ordinary `dv:N` rule; `None` for `dvx:N` and new rules.
fn slot(id: &str) -> Option<usize> {
    id.strip_prefix("dv:")?
        .parse::<usize>()
        .ok()?
        .checked_sub(1)
}

fn within(r: CellRange, c: CellCoord) -> bool {
    (r.start.row..=r.end.row).contains(&c.row) && (r.start.col..=r.end.col).contains(&c.col)
}

/// Moves every entry of one sheet at once, so swapped rows cannot overwrite each other.
fn relocate(cells: &mut Cells, sheet: u32, to: impl Fn(CellCoord) -> Option<CellCoord>) {
    let old = std::mem::take(cells);
    cells.extend(old.into_iter().filter_map(|((id, c), op)| {
        let c = if id == sheet { to(c)? } else { c };
        Some(((id, c), op))
    }));
}

fn shift(at: u32, axis: &AxisEdit) -> Option<u32> {
    match *axis {
        AxisEdit::Insert {
            at: start, count, ..
        } if at >= start => Some(at + count),
        AxisEdit::Delete {
            at: start, count, ..
        } if at >= start => (at >= start + count).then(|| at - count),
        _ => Some(at),
    }
}

fn replay_cells(cells: &mut Cells, edit: &XlsxEdit, op: usize) {
    match edit {
        XlsxEdit::Set {
            sheet_id,
            coord,
            value,
        } => {
            if matches!(value, EditValue::Formula(_)) {
                cells.insert((*sheet_id, *coord), op);
            } else {
                cells.remove(&(*sheet_id, *coord));
            }
        }
        XlsxEdit::SetRange {
            sheet_id,
            start,
            rows,
            parse_formulas,
            ..
        } => {
            for (row, values) in (start.row..).zip(rows) {
                for (col, value) in (start.col..).zip(values) {
                    let key = (*sheet_id, CellCoord { row, col });
                    match value {
                        InputValue::Text(s)
                            if *parse_formulas && s.len() > 1 && s.starts_with('=') =>
                        {
                            cells.insert(key, op)
                        }
                        _ => cells.remove(&key),
                    };
                }
            }
        }
        XlsxEdit::ShiftCells {
            sheet_id,
            address: r,
            direction,
        } => {
            let rows = matches!(direction, ShiftDirection::Up | ShiftDirection::Down);
            let (at, end) = if rows {
                (r.start.row, r.end.row)
            } else {
                (r.start.col, r.end.col)
            };
            let (sheet_id, count) = (*sheet_id, end - at + 1);
            let axis = match direction {
                ShiftDirection::Right | ShiftDirection::Down => AxisEdit::Insert {
                    sheet_id,
                    at,
                    count,
                },
                _ => AxisEdit::Delete {
                    sheet_id,
                    at,
                    count,
                },
            };
            relocate(cells, sheet_id, |c| {
                Some(if rows && (r.start.col..=r.end.col).contains(&c.col) {
                    CellCoord {
                        row: shift(c.row, &axis)?,
                        ..c
                    }
                } else if !rows && (r.start.row..=r.end.row).contains(&c.row) {
                    CellCoord {
                        col: shift(c.col, &axis)?,
                        ..c
                    }
                } else {
                    c
                })
            })
        }
        XlsxEdit::Clear {
            sheet_id,
            range,
            kind: ClearKind::Contents | ClearKind::All,
        } => cells.retain(|&(id, c), _| id != *sheet_id || !within(*range, c)),
        XlsxEdit::Merge(MergeEdit::Merge {
            sheet_id, range, ..
        }) => cells.retain(|&(id, c), _| id != *sheet_id || c == range.start || !within(*range, c)),
        XlsxEdit::Rows(
            axis @ (AxisEdit::Insert { sheet_id, .. } | AxisEdit::Delete { sheet_id, .. }),
        ) => relocate(cells, *sheet_id, |c| {
            Some(CellCoord {
                row: shift(c.row, axis)?,
                ..c
            })
        }),
        XlsxEdit::Columns(
            axis @ (AxisEdit::Insert { sheet_id, .. } | AxisEdit::Delete { sheet_id, .. }),
        ) => relocate(cells, *sheet_id, |c| {
            Some(CellCoord {
                col: shift(c.col, axis)?,
                ..c
            })
        }),
        XlsxEdit::MoveRange {
            src_sheet_id,
            src_range,
            dst_sheet_id,
            dst_origin,
        } => {
            let (from, to) = (src_range.start, *dst_origin);
            let land = |c: CellCoord| CellCoord {
                row: c.row - from.row + to.row,
                col: c.col - from.col + to.col,
            };
            let target = CellRange::new(to, land(src_range.end));
            let moved: Vec<_> = (cells.iter())
                .filter(|(&(id, c), _)| id == *src_sheet_id && within(*src_range, c))
                .map(|(&(_, c), &op)| ((*dst_sheet_id, land(c)), op))
                .collect();
            cells.retain(|&(id, c), _| {
                !(id == *src_sheet_id && within(*src_range, c)
                    || id == *dst_sheet_id && within(target, c))
            });
            cells.extend(moved);
        }
        XlsxEdit::Sheet(SheetEdit::Delete { sheet_id }) => {
            cells.retain(|&(id, _), _| id != *sheet_id)
        }
        _ => {}
    }
}
