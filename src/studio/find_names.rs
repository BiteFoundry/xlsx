//! Drawer state. Searches and replacement plans always use the current working copy.
use crate::ops::WorkbookSession;
use anyhow::Result;
use bitefoundry_xlsx::{
    CellCoord, CellRange, DefinedNameInfo, FindMatch, FindMode, FindQuery, FindScope, NameEdit,
    ReplacePlan, SheetTarget, SheetVisibility, XlsxEdit,
};

#[derive(Debug, PartialEq)]
pub enum JumpTarget {
    Visible(u32, CellCoord),
    Hidden(u32, String),
}

#[derive(Debug)]
pub struct FindState {
    pub query: String,
    pub replacement: String,
    pub matches: Vec<FindMatch>,
    pub replace_tab: bool,
    pub scope: FindScope,
    pub mode: FindMode,
    pub case_sensitive: bool,
    pub whole_cell: bool,
    pub active_idx: usize,
    pub pre_search_pos: Option<(u32, CellCoord)>,
    pub pending_unhide_sheet: Option<(u32, String)>,
}

impl Default for FindState {
    fn default() -> Self {
        Self {
            query: String::new(),
            replacement: String::new(),
            matches: Vec::new(),
            replace_tab: false,
            scope: FindScope::Workbook,
            mode: FindMode::Values,
            case_sensitive: false,
            whole_cell: false,
            active_idx: 0,
            pre_search_pos: None,
            pending_unhide_sheet: None,
        }
    }
}

impl FindState {
    fn request(&self) -> FindQuery {
        FindQuery {
            scope: self.scope,
            mode: self.mode,
            text: self.query.clone(),
            case_sensitive: self.case_sensitive,
            whole_cell: self.whole_cell,
        }
    }

    pub fn refresh(&mut self, session: &WorkbookSession) -> Result<()> {
        let pos = &session.position;
        self.pre_search_pos
            .get_or_insert((pos.active_sheet_id, pos.selection.active));
        self.active_idx = 0;
        self.pending_unhide_sheet = None;
        self.matches.clear();
        if !self.query.is_empty() {
            self.matches = session.find_cells(&self.request())?;
        }
        Ok(())
    }

    fn step(&mut self, forward: bool) -> Option<&FindMatch> {
        self.pending_unhide_sheet = None;
        let len = self.matches.len();
        if len == 0 {
            return None;
        }
        self.active_idx = (self.active_idx + if forward { 1 } else { len - 1 }) % len;
        self.matches.get(self.active_idx)
    }

    pub fn next_match(&mut self) -> Option<&FindMatch> {
        self.step(true)
    }
    pub fn prev_match(&mut self) -> Option<&FindMatch> {
        self.step(false)
    }

    pub fn jump_target(&mut self, session: &WorkbookSession) -> Option<JumpTarget> {
        self.pending_unhide_sheet = None;
        let hit = self.matches.get(self.active_idx)?;
        let sheet = session
            .view_meta()
            .sheets
            .into_iter()
            .find(|s| s.sheet_id == hit.sheet_id)?;
        match sheet.visibility {
            SheetVisibility::Visible => Some(JumpTarget::Visible(hit.sheet_id, hit.coord)),
            SheetVisibility::Hidden => {
                self.pending_unhide_sheet = Some((hit.sheet_id, sheet.name.clone()));
                Some(JumpTarget::Hidden(hit.sheet_id, sheet.name))
            }
            SheetVisibility::VeryHidden => None,
        }
    }

    pub fn restore_pre_search(&mut self) -> Option<(u32, CellCoord)> {
        self.pending_unhide_sheet = None;
        self.pre_search_pos.take()
    }

    /// The returned plan freezes edits, skipped_formulas and the hits used by session.replace_preview.
    pub fn plan_replace_all(&self, session: &WorkbookSession) -> Result<ReplacePlan> {
        Ok(session.plan_replace(&self.request(), &self.replacement)?)
    }
}

#[derive(Debug, Default)]
pub struct NamesState {
    pub names: Vec<DefinedNameInfo>,
}

impl NamesState {
    pub fn refresh(&mut self, session: &WorkbookSession) {
        self.names = session.defined_names();
    }

    pub fn set(name: DefinedNameInfo) -> XlsxEdit {
        XlsxEdit::Name(NameEdit::Set {
            name: name.name,
            formula: name.formula,
            local_sheet_id: name.local_sheet_id,
            hidden: name.hidden,
        })
    }

    pub fn delete(name: &DefinedNameInfo) -> XlsxEdit {
        XlsxEdit::Name(NameEdit::Delete {
            name: name.name.clone(),
            local_sheet_id: name.local_sheet_id,
        })
    }
}

/// Shared with the Name Box. Constants shadow global addresses but have no jump target.
/// A selection can span several areas on one sheet.
pub fn resolve_name_target(
    session: &WorkbookSession,
    active_sheet_id: u32,
    input: &str,
) -> Option<(u32, Vec<CellRange>)> {
    let meta = session.view_meta();
    let active = meta.sheets.iter().find(|s| s.sheet_id == active_sheet_id)?;
    let key = input.trim().to_lowercase();
    let name = [Some(active.workbook_tab_index as u32), None]
        .into_iter()
        .find_map(|scope| {
            meta.defined_names
                .iter()
                .find(|n| n.local_sheet_id == scope && n.name.to_lowercase() == key)
        })?;
    let mut quoted = false;
    let mut ranges = Vec::new();
    let mut target_id = None;
    for area in name.formula.trim().trim_start_matches('=').split(|ch| {
        if ch == '\'' {
            quoted = !quoted;
        }
        ch == ',' && !quoted
    }) {
        let target = SheetTarget::parse(area, Some(&active.name)).ok()?;
        let id = meta
            .sheets
            .iter()
            .find(|s| s.name.to_lowercase() == target.sheet.to_lowercase())?
            .sheet_id;
        if *target_id.get_or_insert(id) != id {
            return None;
        }
        ranges.push(target.range);
    }
    Some((target_id?, ranges))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::geom::A1;
    use bitefoundry_xlsx::{EditValue, SheetEdit};

    fn apply(s: &mut WorkbookSession, edits: &[XlsxEdit]) -> Result<()> {
        s.apply_edits(edits, Default::default(), s.position.clone())?;
        Ok(())
    }

    #[test]
    fn u8_find_cycles_prompts_restores_and_previews_working_values() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let set = |sheet_id, row, value| XlsxEdit::Set {
            sheet_id,
            coord: CellCoord { row, col: 1 },
            value,
        };
        apply(
            &mut s,
            &[
                XlsxEdit::Sheet(SheetEdit::Add {
                    name: "Other".into(),
                    after_sheet_id: Some(1),
                    sheet_id: Some(2),
                }),
                set(1, 2, EditValue::Number(3.)),
                set(1, 1, EditValue::Formula("1+2".into())),
                set(2, 1, EditValue::Number(3.)),
            ],
        )?;
        let hide = |visibility| {
            XlsxEdit::Sheet(SheetEdit::SetVisibility {
                sheet_id: 2,
                visibility,
            })
        };
        apply(&mut s, &[hide(SheetVisibility::Hidden)])?;
        let mut f = FindState {
            query: "3".into(),
            replacement: "5".into(),
            whole_cell: true,
            ..Default::default()
        };
        f.refresh(&s)?;
        assert_eq!(f.matches.len(), 3);
        assert_eq!(f.jump_target(&s), Some(JumpTarget::Visible(1, A1)));
        assert_eq!(f.prev_match().unwrap().sheet_id, 2);
        assert_eq!(
            f.jump_target(&s),
            Some(JumpTarget::Hidden(2, "Other".into()))
        );
        assert_eq!(f.pending_unhide_sheet, Some((2, "Other".into())));
        assert_eq!(f.next_match().unwrap().coord, A1);
        assert!(f.pending_unhide_sheet.is_none());
        assert_eq!(f.next_match().unwrap().coord.row, 2);
        let plan = f.plan_replace_all(&s)?;
        assert_eq!(plan.skipped_formulas, 1);
        assert_eq!(plan.edits.len(), 2);
        assert_eq!(s.replace_preview(&plan)[0].3, "5");
        apply(&mut s, &plan.edits)?;
        assert_eq!(
            s.active_grid(1).unwrap().cells[&(1, 1)].formula.as_deref(),
            Some("1+2")
        );
        assert!(s.undo()?);
        apply(&mut s, &[hide(SheetVisibility::VeryHidden)])?;
        f.next_match();
        assert_eq!(f.jump_target(&s), None);
        assert!(f.pending_unhide_sheet.is_none());
        s.position.selection.active.row = 9;
        f.mode = FindMode::Formulas;
        f.scope = FindScope::Sheet { sheet_id: 1 };
        f.query = "1+2".into();
        f.whole_cell = false;
        f.refresh(&s)?;
        assert_eq!(f.matches.len(), 1);
        assert_eq!(f.restore_pre_search(), Some((1, A1)));
        assert_eq!(f.restore_pre_search(), None);
        Ok(())
    }

    #[test]
    fn u8_local_names_shadow_global_even_for_constants() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let name = |local_sheet_id, formula: &str| DefinedNameInfo {
            name: "Targets".into(),
            formula: formula.into(),
            local_sheet_id,
            hidden: false,
        };
        let global = name(None, "Sheet1!$D$2");
        let local = name(Some(0), "'Q,1'!$A$2:$A$4,'Q,1'!$C$1");
        apply(
            &mut s,
            &[
                XlsxEdit::Sheet(SheetEdit::Add {
                    name: "Q,1".into(),
                    after_sheet_id: Some(1),
                    sheet_id: Some(2),
                }),
                NamesState::set(global),
                NamesState::set(local.clone()),
            ],
        )?;
        let mut n = NamesState::default();
        n.refresh(&s);
        assert_eq!(n.names.len(), 2);
        assert_eq!(
            resolve_name_target(&s, 1, " targets "),
            Some((
                2,
                vec![
                    CellRange::parse("A2:A4").unwrap(),
                    CellRange::parse("C1").unwrap()
                ]
            ))
        );
        let fallback = Some((1, vec![CellRange::parse("D2").unwrap()]));
        assert_eq!(resolve_name_target(&s, 2, "TARGETS"), fallback);
        apply(&mut s, &[NamesState::set(name(Some(0), "42"))])?;
        assert_eq!(resolve_name_target(&s, 1, "Targets"), None);
        apply(&mut s, &[NamesState::delete(&local)])?;
        assert_eq!(resolve_name_target(&s, 1, "Targets"), fallback);
        Ok(())
    }
}
