//! Drafts produce engine edits. No UI action mutates the current session here.
use super::popovers::contains;
use crate::ops::WorkbookSession;
use anyhow::{ensure, Context, Result};
use bitefoundry_xlsx::{
    rules::EvaluatedCf, CellCoord, CellRange, ClearKind, ConditionalFormatRule, DataValidationRule,
    EditOptions, EditValue, ProtectionEdit, ResolvedStyle, RuleEdit, SheetProtection, StyleColor,
    ValidationAlert, ValidationEdit, ValidationKind, ValidationResult, WorkbookProtection,
    XlsxEdit, XlsxError, XlsxWorkbook,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::BTreeMap;

#[derive(Debug, PartialEq)]
pub struct DataBarRender {
    pub fraction: f64,
    pub axis: f64,
    pub color: Option<StyleColor>,
    pub axis_color: Option<StyleColor>,
    pub show_value: bool,
}
pub fn merge_cf_style(
    base: &ResolvedStyle,
    cf: &EvaluatedCf,
) -> (ResolvedStyle, Option<DataBarRender>) {
    // EvaluatedCf already resolves priority, explicit false font flags and color scales.
    // Only these four components can be replaced by a differential style.
    let mut style = base.clone();
    style.font.clone_from(&cf.style.font);
    style.fill.clone_from(&cf.style.fill);
    style.border.clone_from(&cf.style.border);
    style.num_fmt.clone_from(&cf.style.num_fmt);
    (
        style,
        cf.bar_fraction.map(|fraction| DataBarRender {
            fraction,
            axis: cf.axis.unwrap_or_default(),
            color: cf.bar_color.clone(),
            axis_color: cf.axis_color.clone(),
            show_value: cf.show_value,
        }),
    )
}

#[derive(Debug)]
pub struct CfRulesManager {
    pub sheet_id: u32,
    pub rules: Vec<ConditionalFormatRule>,
    pub selected: usize,
}
impl CfRulesManager {
    pub fn open(session: &WorkbookSession, sheet_id: u32) -> Result<Self> {
        let mut rules = session.conditional_formats(sheet_id)?;
        rules.sort_by_key(|r| r.priority);
        Ok(Self {
            sheet_id,
            rules,
            selected: 0,
        })
    }
    /// Empty IDs insert. Use a clone of the selected rule to preserve IDs on edit.
    pub fn save(&self, mut rule: ConditionalFormatRule) -> XlsxEdit {
        if rule.id.is_empty() {
            rule.priority = self
                .rules
                .last()
                .map_or(1, |r| r.priority.saturating_add(1));
        }
        XlsxEdit::ConditionalFormat(RuleEdit::Upsert {
            sheet_id: self.sheet_id,
            rule,
        })
    }
    pub fn toggle_stop(&self) -> Option<XlsxEdit> {
        let mut rule = self.rules.get(self.selected)?.clone();
        rule.stop_if_true = !rule.stop_if_true;
        Some(self.save(rule))
    }
    pub fn delete(&self) -> Option<XlsxEdit> {
        Some(XlsxEdit::ConditionalFormat(RuleEdit::Delete {
            sheet_id: self.sheet_id,
            id: self.rules.get(self.selected)?.id.clone(),
        }))
    }
    pub fn move_priority(&self, up: bool) -> Option<XlsxEdit> {
        let dest = self.selected.checked_add_signed(if up { -1 } else { 1 })?;
        self.rules.get(dest)?;
        self.rules.get(self.selected)?;
        let mut ids: Vec<_> = self.rules.iter().map(|r| r.id.clone()).collect();
        ids.swap(self.selected, dest);
        Some(XlsxEdit::ConditionalFormat(RuleEdit::Reorder {
            sheet_id: self.sheet_id,
            ids,
        }))
    }
}

#[derive(Debug)]
pub struct ValidationEditor {
    pub sheet_id: u32,
    pub rule: DataValidationRule,
}
impl ValidationEditor {
    pub fn open(session: &WorkbookSession, sheet_id: u32, range: CellRange) -> Result<Self> {
        let rule = session
            .data_validations(sheet_id)?
            .into_iter()
            .find(|r| r.ranges.iter().any(|&a| contains(a, range.start)))
            .unwrap_or(DataValidationRule {
                id: String::new(),
                ranges: vec![range],
                kind: ValidationKind::Any,
                operator: None,
                formula1: None,
                formula2: None,
                allow_blank: true,
                show_dropdown: true,
                show_input_message: true,
                prompt_title: None,
                prompt: None,
                show_error_message: true,
                error_style: ValidationAlert::Stop,
                error_title: None,
                error: None,
            });
        Ok(Self { sheet_id, rule })
    }
    pub fn save(&self) -> XlsxEdit {
        XlsxEdit::Validation(ValidationEdit::Upsert {
            sheet_id: self.sheet_id,
            rule: self.rule.clone(),
        })
    }
    pub fn delete(&self) -> Option<XlsxEdit> {
        (!self.rule.id.is_empty()).then(|| {
            XlsxEdit::Validation(ValidationEdit::Delete {
                sheet_id: self.sheet_id,
                id: self.rule.id.clone(),
            })
        })
    }
}

#[derive(Debug)]
pub struct ValidationDropdown {
    pub options: Vec<String>,
    pub selected: usize,
    pub closed: bool,
}
impl ValidationDropdown {
    /// None lets Alt+Down fall through to the filter menu.
    pub fn shortcut(
        key: KeyEvent,
        session: &WorkbookSession,
        sheet_id: u32,
        coord: CellCoord,
    ) -> Result<Option<Self>> {
        if key.code != KeyCode::Down || key.modifiers != KeyModifiers::ALT {
            return Ok(None);
        }
        let Some(rule) = session.data_validations(sheet_id)?.into_iter().find(|r| {
            r.kind == ValidationKind::List
                && r.show_dropdown
                && r.ranges.iter().any(|&a| contains(a, coord))
        }) else {
            return Ok(None);
        };
        let options = session.resolve_list_options(sheet_id, &rule)?;
        Ok((!options.is_empty()).then_some(Self {
            options,
            selected: 0,
            closed: false,
        }))
    }
    pub fn key(&mut self, key: KeyCode) -> Option<EditValue> {
        if self.closed {
            return None;
        }
        match key {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down if self.selected + 1 < self.options.len() => self.selected += 1,
            KeyCode::Esc => self.closed = true,
            KeyCode::Enter => {
                self.closed = true;
                return self
                    .options
                    .get(self.selected)
                    .map(|v| EditValue::Text(v.clone()));
            }
            _ => {}
        }
        None
    }
}

#[derive(Debug, Default)]
pub struct BatchValidationOutcome {
    pub stop: Option<(usize, CellCoord, String, String)>,
    pub warnings: Vec<(CellCoord, String, String)>,
    pub infos: Vec<(CellCoord, String, String)>,
}

/// Preflight the final Set and Clear values for typing, paste and CSV. The engine returns
/// Stop with the original one-based edit index, but discards nonblocking alerts.
pub fn precheck_edits(
    session: &WorkbookSession,
    edits: &[XlsxEdit],
) -> Result<BatchValidationOutcome> {
    let mut out = BatchValidationOutcome::default();
    let mut writes = BTreeMap::new();
    let mut rules = BTreeMap::new();
    let staged = edits.iter().any(|e| matches!(e, XlsxEdit::Validation(_)));
    for (i, e) in edits.iter().enumerate() {
        let id = match *e {
            XlsxEdit::Set { sheet_id, .. }
            | XlsxEdit::Clear {
                sheet_id,
                kind: ClearKind::All | ClearKind::Contents,
                ..
            } => sheet_id,
            _ => continue,
        };
        let rs = match rules.entry(id) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(session.data_validations(id)?)
            }
            std::collections::btree_map::Entry::Occupied(v) => v.into_mut(),
        };
        let relevant = |c| staged || rs.iter().any(|r| r.ranges.iter().any(|&a| contains(a, c)));
        match *e {
            XlsxEdit::Set { coord, .. } if relevant(coord) => {
                writes.insert((id, coord), i + 1);
            }
            XlsxEdit::Clear { range, .. } => {
                // A whole-column clear touches only stored and pending cells.
                if let Some(grid) = session.active_grid(id) {
                    for cell in grid
                        .cells
                        .values()
                        .filter(|c| contains(range, c.coord) && relevant(c.coord))
                    {
                        writes.insert((id, cell.coord), i + 1);
                    }
                }
                for (&(sheet, c), index) in &mut writes {
                    if sheet == id && contains(range, c) {
                        *index = i + 1;
                    }
                }
            }
            _ => {}
        }
    }
    if writes.is_empty() {
        return Ok(out);
    }
    // Isolate recalculation and cross-cell references for the entire batch. Never
    // pass an empty placeholder as the candidate for a formula.
    let bytes = match session
        .workbook()
        .apply_edits_bytes(edits, EditOptions::default())
    {
        Ok((bytes, _)) => bytes,
        Err(XlsxError::ValidationFailed {
            index,
            coord,
            title,
            message,
            ..
        }) => {
            out.stop = Some((
                index,
                CellCoord::from_a1(&coord).context("Invalid validation address")?,
                title.unwrap_or_default(),
                message,
            ));
            return Ok(out);
        }
        Err(e) => return Err(e.into()),
    };
    if !staged
        && rules
            .values()
            .flatten()
            .all(|r| r.error_style == ValidationAlert::Stop)
    {
        return Ok(out);
    }
    let snapshot = XlsxWorkbook::from_bytes(bytes, Default::default())?;
    for (&id, rs) in &mut rules {
        *rs = snapshot.data_validations(id)?;
    }
    let mut writes: Vec<_> = writes.into_iter().collect();
    writes.sort_by_key(|w| w.1);
    for ((id, c), i) in writes {
        if !rules[&id].iter().any(|r| {
            r.error_style != ValidationAlert::Stop && r.ranges.iter().any(|&a| contains(a, c))
        }) {
            continue;
        }
        let sheet = snapshot
            .info()
            .sheets
            .iter()
            .find(|s| s.sheet_id == id)
            .context("Missing validation sheet")?;
        let v = snapshot.get_cell(&sheet.name, c)?.value;
        match snapshot.validate_cell_value(id, c, &v, &[])? {
            ValidationResult::Valid => {}
            ValidationResult::Warning { title, message } => {
                out.warnings.push((c, title.unwrap_or_default(), message))
            }
            ValidationResult::Info { title, message } => {
                out.infos.push((c, title.unwrap_or_default(), message))
            }
            ValidationResult::Stop { title, message } => {
                out.stop = Some((i, c, title.unwrap_or_default(), message));
                break;
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct ProtectionDialog {
    pub sheet_id: u32,
    pub sheet: SheetProtection,
    pub workbook: WorkbookProtection,
    original: (SheetProtection, WorkbookProtection),
    pub confirm_unprotect: bool,
}
impl ProtectionDialog {
    pub fn open(session: &WorkbookSession, sheet_id: u32) -> Result<Self> {
        let sheet = session.sheet_protection(sheet_id)?;
        let workbook = session.workbook_protection();
        Ok(Self {
            sheet_id,
            sheet,
            workbook,
            original: (sheet, workbook),
            confirm_unprotect: false,
        })
    }
    pub fn summary(&self) -> String {
        let p = self.sheet;
        let mut groups = [vec![], vec![]];
        for (label, restricted) in [
            ("select locked", p.select_locked_cells),
            ("select unlocked", p.select_unlocked_cells),
            ("format cells", p.format_cells),
            ("format columns", p.format_columns),
            ("format rows", p.format_rows),
            ("insert columns", p.insert_columns),
            ("insert rows", p.insert_rows),
            ("delete columns", p.delete_columns),
            ("delete rows", p.delete_rows),
            ("objects", p.objects),
            ("scenarios", p.scenarios),
            ("sort", p.sort),
            ("filter", p.auto_filter),
        ] {
            groups[usize::from(p.protected && restricted)].push(label);
        }
        groups[usize::from(self.workbook.lock_structure)].push("workbook structure");
        groups[usize::from(self.workbook.lock_windows)].push("workbook windows");
        format!(
            "Allowed: {}\nRestricted: {}",
            groups[0].join(", "),
            groups[1].join(", ")
        )
    }
    pub fn edits(&self) -> Result<(Vec<XlsxEdit>, EditOptions)> {
        let (s, w) = self.original;
        let unlock = (s.protected && !self.sheet.protected)
            || (w.lock_structure && !self.workbook.lock_structure)
            || (w.lock_windows && !self.workbook.lock_windows);
        ensure!(!unlock || self.confirm_unprotect, "Confirm unprotect first");
        let sheet_id = self.sheet_id;
        let mut edits = vec![];
        if s != self.sheet && (s.protected || self.sheet.protected) {
            edits.push(XlsxEdit::Protection(if self.sheet.protected {
                ProtectionEdit::SetSheet {
                    sheet_id,
                    protection: self.sheet,
                }
            } else {
                ProtectionEdit::ClearSheet { sheet_id }
            }));
        }
        if w != self.workbook {
            edits.push(XlsxEdit::Protection(
                if self.workbook == WorkbookProtection::default() {
                    ProtectionEdit::ClearWorkbook
                } else {
                    ProtectionEdit::SetWorkbook {
                        protection: self.workbook,
                    }
                },
            ));
        }
        Ok((
            edits,
            EditOptions {
                force_unprotect: unlock,
                ..Default::default()
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_xlsx::{CfRuleKind, DxfFont, DxfStyle, ValidationOp};

    fn at(a: &str) -> CellCoord {
        CellCoord::from_a1(a).unwrap()
    }
    fn set(a: &str, value: EditValue) -> XlsxEdit {
        XlsxEdit::Set {
            sheet_id: 1,
            coord: at(a),
            value,
        }
    }
    fn commit(s: &mut WorkbookSession, edits: &[XlsxEdit]) -> Result<()> {
        s.apply_edits(edits, Default::default(), s.position.clone())?;
        Ok(())
    }

    #[test]
    fn post_batch_values_alerts_and_atomic_stop() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        for (cell, alert) in [
            ("A1", ValidationAlert::Warning),
            ("B1", ValidationAlert::Information),
            ("C1", ValidationAlert::Stop),
        ] {
            let mut v = ValidationEditor::open(&s, 1, CellRange::single(at(cell)))?;
            let r = &mut v.rule;
            r.kind = ValidationKind::Whole;
            r.operator = Some(ValidationOp::LessThan);
            r.formula1 = Some("$D$1".into());
            r.error_style = alert;
            r.error_title = Some("Limit".into());
            r.error = Some("Too large".into());
            r.prompt_title = Some("Enter a number".into());
            commit(&mut s, &[v.save()])?;
        }
        let mut edits = vec![
            set("A1", EditValue::Number(10.)),
            set("B1", EditValue::Number(12.)),
            set("C1", EditValue::Formula("2+3".into())),
            set("D1", EditValue::Number(4.)),
        ];
        let out = precheck_edits(&s, &edits)?;
        assert_eq!(
            out.stop,
            Some((3, at("C1"), "Limit".into(), "Too large".into()))
        );
        edits[3] = set("D1", EditValue::Number(6.));
        let out = precheck_edits(&s, &edits)?;
        assert!(out.stop.is_none());
        assert_eq!(
            out.warnings,
            [(at("A1"), "Limit".into(), "Too large".into())]
        );
        assert_eq!(out.infos, [(at("B1"), "Limit".into(), "Too large".into())]);
        assert!(s.active_grid(1).unwrap().cells.is_empty());
        edits.push(set("A1", EditValue::Empty));
        assert!(precheck_edits(&s, &edits)?.warnings.is_empty());
        Ok(())
    }

    #[test]
    fn custom_rule_checks_entire_candidate_and_clears() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let mut editor = ValidationEditor::open(&s, 1, CellRange::single(at("C5")))?;
        editor.rule.kind = ValidationKind::Custom;
        editor.rule.formula1 = Some("AND(C5>0,C5<$B5,ROW()=5)".into());
        editor.rule.allow_blank = false;
        commit(&mut s, &[editor.save()])?;
        let candidates = [
            set("C5", EditValue::Number(12.)),
            set("B5", EditValue::Number(16.)),
        ];
        assert!(precheck_edits(&s, &candidates)?.stop.is_none());
        commit(&mut s, &candidates)?;
        let clear = XlsxEdit::Clear {
            sheet_id: 1,
            range: CellRange::parse("C1:C10").unwrap(),
            kind: ClearKind::Contents,
        };
        assert_eq!(precheck_edits(&s, &[clear])?.stop.unwrap().1, at("C5"));
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(5, 3)].value,
            bitefoundry_xlsx::CellValue::Number(12.)
        );
        Ok(())
    }

    #[test]
    fn dropdown_keyboard_and_delete() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let a = at("A1");
        let mut editor = ValidationEditor::open(&s, 1, CellRange::single(a))?;
        editor.rule.kind = ValidationKind::List;
        editor.rule.formula1 = Some("\"One,Two,Three\"".into());
        commit(&mut s, &[editor.save()])?;
        let key = KeyEvent::new(KeyCode::Down, KeyModifiers::ALT);
        let mut d = ValidationDropdown::shortcut(key, &s, 1, a)?.unwrap();
        d.key(KeyCode::Up);
        d.key(KeyCode::Down);
        assert_eq!(d.key(KeyCode::Enter), Some(EditValue::Text("Two".into())));
        assert!(d.closed);
        let mut d = ValidationDropdown::shortcut(key, &s, 1, a)?.unwrap();
        d.key(KeyCode::Esc);
        assert!(d.key(KeyCode::Enter).is_none());
        let editor = ValidationEditor::open(&s, 1, CellRange::single(a))?;
        commit(&mut s, &[editor.delete().unwrap()])?;
        assert!(ValidationDropdown::shortcut(key, &s, 1, a)?.is_none());
        Ok(())
    }

    #[test]
    fn priority_and_effective_cf_preserve_inheritance() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        commit(&mut s, &[set("A1", EditValue::Number(5.))])?;
        let mut rule = ConditionalFormatRule {
            id: String::new(),
            ranges: vec![CellRange::single(at("A1"))],
            priority: 0,
            stop_if_true: false,
            kind: CfRuleKind::UniqueValues,
            operator: None,
            formulas: vec![],
            dxf_id: None,
            dxf: Some(Box::new(DxfStyle {
                font: Some(DxfFont {
                    bold: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            thresholds: vec![],
            colors: vec![],
            show_value: true,
        };
        for kind in [CfRuleKind::UniqueValues, CfRuleKind::DuplicateValues] {
            rule.kind = kind;
            let m = CfRulesManager::open(&s, 1)?;
            commit(&mut s, &[m.save(rule.clone())])?;
        }
        let m = CfRulesManager::open(&s, 1)?;
        assert!(m.move_priority(true).is_none());
        commit(&mut s, &[m.move_priority(false).unwrap()])?;
        let m = CfRulesManager::open(&s, 1)?;
        assert_eq!(m.rules[0].kind, CfRuleKind::DuplicateValues);
        commit(&mut s, &[m.toggle_stop().unwrap()])?;
        let m = CfRulesManager::open(&s, 1)?;
        assert!(m.rules[0].stop_if_true);
        commit(&mut s, &[m.delete().unwrap()])?;
        let mut cf = s
            .evaluate_conditional_formats(1)?
            .remove(&at("A1"))
            .unwrap();
        let mut base = s.cell_style(1, at("A1"))?;
        base.alignment.wrap_text = true;
        cf.style.fill.fg_color = Some(StyleColor::Rgb("FF00FF".into()));
        cf.axis = Some(0.4);
        cf.bar_fraction = Some(-0.25);
        cf.bar_color = Some(StyleColor::Rgb("330000".into()));
        cf.show_value = false;
        let (style, bar) = merge_cf_style(&base, &cf);
        assert!(style.font.bold && style.alignment.wrap_text);
        assert_eq!(style.fill.fg_color, cf.style.fill.fg_color);
        let bar = bar.unwrap();
        assert_eq!(
            (bar.axis, bar.fraction, bar.color),
            (0.4, -0.25, cf.bar_color)
        );
        assert!(!bar.show_value);
        Ok(())
    }

    #[test]
    fn protection_requires_confirmation_to_clear() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let mut d = ProtectionDialog::open(&s, 1)?;
        d.sheet.protected = true;
        d.sheet.sort = true;
        d.workbook.lock_structure = true;
        assert!(d.summary().contains("Restricted: sort, workbook structure"));
        let (edits, opts) = d.edits()?;
        assert!(!opts.force_unprotect);
        commit(&mut s, &edits)?;
        let mut d = ProtectionDialog::open(&s, 1)?;
        d.sheet.protected = false;
        d.workbook.lock_structure = false;
        assert!(d.edits().is_err());
        d.confirm_unprotect = true;
        let (edits, opts) = d.edits()?;
        assert!(opts.force_unprotect);
        s.apply_edits(&edits, opts, s.position.clone())?;
        assert!(!s.sheet_protection(1)?.protected);
        assert!(!s.workbook_protection().lock_structure);
        Ok(())
    }
}
