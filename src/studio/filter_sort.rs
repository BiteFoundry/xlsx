//! Draft state only. Applying a dialog produces one session edit.
use super::geom::CellSelection;
use crate::ops::WorkbookSession;
use anyhow::{ensure, Context, Result};
use bitefoundry_xlsx::{
    CellData, CellRange, CellValue, FilterColumnRule, FilterEdit, FilterOp, FilterOwner, SortEdit,
    SortKey, XlsxEdit,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone)]
pub struct SortModal {
    pub edit: SortEdit,
    pub selected: usize,
    pub suggest_expand: Option<CellRange>,
}

impl SortModal {
    pub fn open(session: &WorkbookSession, sheet_id: u32, selection: &CellSelection) -> Self {
        let range = selection.range;
        let mut area = range;
        let mut headers = BTreeSet::new();
        let mut populated = BTreeSet::new();
        let mut different_type = false;
        let view = session
            .view_meta()
            .sheets
            .into_iter()
            .find(|s| s.sheet_id == sheet_id);
        let table = view.as_ref().and_then(|v| {
            v.auto_filters.iter().find(|f| {
                matches!(f.owner, FilterOwner::Table { .. })
                    && f.range.start.row <= range.start.row
                    && f.range.end.row >= range.end.row
                    && f.range.start.col <= range.start.col
                    && f.range.end.col >= range.end.col
            })
        });
        if let Some(grid) = session.active_grid(sheet_id) {
            let rows = grid
                .cells
                .range((range.start.row, 0)..=(range.end.row, u32::MAX));
            for (&(_, col), c) in rows.clone() {
                if !matches!(c.value, CellValue::Empty) || c.formula.is_some() {
                    populated.insert(col);
                }
            }
            if range.start.col == range.end.col {
                let left = table.map_or(1, |t| t.range.start.col);
                let right = table.map_or(grid.max_col, |t| t.range.end.col);
                while area.start.col > left && populated.contains(&(area.start.col - 1)) {
                    area.start.col -= 1;
                }
                while area.end.col < right && populated.contains(&(area.end.col + 1)) {
                    area.end.col += 1;
                }
            }
            for (&(row, col), c) in rows {
                if !(area.start.col..=area.end.col).contains(&col) {
                    continue;
                }
                if row == area.start.row {
                    if let CellValue::Text(s) = &c.value {
                        if !s.trim().is_empty() {
                            headers.insert(s.trim().to_lowercase());
                        }
                    }
                } else if !matches!(c.value, CellValue::Text(_) | CellValue::Empty) {
                    different_type = true;
                }
            }
        }
        Self {
            edit: SortEdit {
                sheet_id,
                range: area,
                owner: table.map_or(FilterOwner::Worksheet, |t| t.owner.clone()),
                has_header: different_type
                    && headers.len() as u32 == area.end.col - area.start.col + 1,
                case_sensitive: false,
                keys: vec![SortKey {
                    col_offset: selection.active.col.clamp(area.start.col, area.end.col)
                        - area.start.col,
                    descending: false,
                }],
            },
            selected: 0,
            suggest_expand: (area != range).then_some(area),
        }
    }

    pub fn add_key(&mut self, col_offset: u32) {
        if col_offset <= self.edit.range.end.col - self.edit.range.start.col
            && !self.edit.keys.iter().any(|k| k.col_offset == col_offset)
        {
            self.selected = self.edit.keys.len();
            self.edit.keys.push(SortKey {
                col_offset,
                descending: false,
            });
        }
    }
    pub fn remove_key(&mut self) {
        if self.edit.keys.len() > 1 {
            self.edit.keys.remove(self.selected);
            self.selected = self.selected.min(self.edit.keys.len() - 1);
        }
    }
    fn move_to(&mut self, to: usize) {
        if to < self.edit.keys.len() {
            self.edit.keys.swap(self.selected, to);
            self.selected = to;
        }
    }
    pub fn move_up(&mut self) {
        self.move_to(self.selected.saturating_sub(1));
    }
    pub fn move_down(&mut self) {
        self.move_to(self.selected + 1);
    }
    pub fn toggle_descending(&mut self) {
        self.edit.keys[self.selected].descending ^= true;
    }
    pub fn toggle_header(&mut self) {
        self.edit.has_header ^= true;
    }
    pub fn toggle_case_sensitive(&mut self) {
        self.edit.case_sensitive ^= true;
    }
    pub fn build_edit(&self) -> XlsxEdit {
        XlsxEdit::Sort(self.edit.clone())
    }
}

// Match the engine's custom filters, including ~ escapes. Backtrack only to the latest '*'.
fn wildcard(text: &str, pattern: &str) -> bool {
    let mut p = pattern.chars().peekable();
    let mut t = text.chars();
    let mut star = None;
    while let Some(c) = t.clone().next() {
        if p.next_if_eq(&'*').is_some() {
            star = Some((p.clone(), t.clone()));
            continue;
        }
        let hit = match p.next() {
            Some('?') => true,
            Some('~') if matches!(p.peek(), Some('?' | '*' | '~')) => p.next() == Some(c),
            ch => ch == Some(c),
        };
        if hit {
            t.next();
            continue;
        }
        let Some((resume, rest)) = &mut star else {
            return false;
        };
        p = resume.clone();
        rest.next();
        t = rest.clone();
    }
    p.all(|ch| ch == '*')
}

fn accepts(rule: &FilterColumnRule, cell: Option<&CellData>) -> bool {
    use FilterOp::*;
    let value = cell.map_or(&CellValue::Empty, |c| &c.value);
    let blank =
        matches!(value, CellValue::Empty) || matches!(value, CellValue::Text(s) if s.is_empty());
    let text = cell.map_or("", |c| &c.display).to_lowercase();
    let test = |(op, arg): &(FilterOp, String)| {
        let number = match value {
            CellValue::Number(n) => arg.parse::<f64>().ok().and_then(|x| n.partial_cmp(&x)),
            _ => None,
        };
        let arg = arg.to_lowercase();
        if matches!(op, Equal | NotEqual) {
            let same = if arg.is_empty() {
                blank
            } else {
                number.map_or_else(|| !blank && wildcard(&text, &arg), |o| o.is_eq())
            };
            return same == (*op == Equal);
        }
        if blank {
            return false;
        }
        let cmp = number.unwrap_or_else(|| text.cmp(&arg));
        match op {
            LessThan => cmp.is_lt(),
            LessThanOrEqual => cmp.is_le(),
            GreaterThan => cmp.is_gt(),
            GreaterThanOrEqual => cmp.is_ge(),
            _ => unreachable!(),
        }
    };
    match rule {
        FilterColumnRule::Clear => true,
        FilterColumnRule::Values {
            values,
            include_blank,
        } => {
            if blank {
                *include_blank
            } else {
                values.iter().any(|v| v.to_lowercase() == text)
            }
        }
        FilterColumnRule::Custom { and, predicates } => {
            if *and {
                predicates.iter().all(test)
            } else {
                predicates.iter().any(test)
            }
        }
        // Top 10, dynamic and color filters are not evaluated here; list every value.
        FilterColumnRule::Unsupported { .. } => true,
    }
}

#[derive(Debug, Clone)]
pub struct AutoFilterPopover {
    pub owner: FilterOwner,
    pub col_id: u32,
    pub search: String,
    /// Display text, count and check state. The empty string denotes blanks.
    pub options: Vec<(String, usize, bool)>,
    pub custom: Option<FilterColumnRule>,
}

impl AutoFilterPopover {
    pub fn open(
        session: &WorkbookSession,
        sheet_id: u32,
        owner: FilterOwner,
        col_id: u32,
    ) -> Result<Self> {
        let grid = session
            .active_grid(sheet_id)
            .context("Open a visible sheet")?;
        let view = session
            .view_meta()
            .sheets
            .into_iter()
            .find(|s| s.sheet_id == sheet_id)
            .context("Missing sheet")?;
        let filter = view
            .auto_filters
            .iter()
            .find(|f| f.owner == owner)
            .context("Enable AutoFilter first")?;
        let r = filter.range;
        ensure!(
            col_id <= r.end.col - r.start.col,
            "Column outside AutoFilter"
        );
        let current = filter
            .columns
            .iter()
            .find(|k| k.col_offset == col_id)
            .map(|k| &k.rule);
        let mut counts = BTreeMap::<String, (String, usize, bool)>::new();
        let mut lower = HashMap::<&str, String>::new();
        let mut count = |label, n, checked: &dyn Fn() -> bool| {
            let key = lower.entry(label).or_insert_with(|| label.to_lowercase());
            match counts.get_mut(key.as_str()) {
                Some(entry) => entry.1 += n,
                None => drop(counts.insert(key.clone(), (label.to_owned(), n, checked()))),
            }
        };
        let (first, last) = (
            r.start.row + filter.header_row_count,
            r.end.row.saturating_sub(filter.totals_row_count),
        );
        // Only rows with a cell in the filter range are read; the rest are blank rows.
        let mut populated = 0;
        let cells = (first <= last)
            .then(|| grid.cells.range((first, r.start.col)..=(last, r.end.col)))
            .into_iter()
            .flatten()
            .filter(|(&(_, col), _)| (r.start.col..=r.end.col).contains(&col));
        let mut rows = cells.map(|(&(row, _), _)| row).collect::<Vec<_>>();
        rows.dedup();
        for row in rows {
            populated += 1;
            let cell = |offset| grid.cells.get(&(row, r.start.col + offset));
            if filter
                .columns
                .iter()
                .all(|k| k.col_offset == col_id || accepts(&k.rule, cell(k.col_offset)))
            {
                let c = cell(col_id);
                let label = c.map_or("", |c| c.display.as_str());
                count(label, 1, &|| current.is_none_or(|rule| accepts(rule, c)));
            }
        }
        let blanks = (last + 1).saturating_sub(first) as usize - populated;
        let blank_ok =
            (filter.columns.iter()).all(|k| k.col_offset == col_id || accepts(&k.rule, None));
        if blanks > 0 && blank_ok {
            count("", blanks, &|| {
                current.is_none_or(|rule| accepts(rule, None))
            });
        }
        Ok(Self {
            owner,
            col_id,
            search: String::new(),
            options: counts.into_values().collect(),
            custom: current
                .filter(|r| matches!(r, FilterColumnRule::Custom { .. }))
                .cloned(),
        })
    }

    pub fn visible_indices(&self) -> impl Iterator<Item = usize> + '_ {
        let search = self.search.to_lowercase();
        self.options
            .iter()
            .enumerate()
            .filter_map(move |(i, (s, _, _))| s.to_lowercase().contains(&search).then_some(i))
    }
    pub fn toggle_select_all(&mut self) {
        let indices: Vec<_> = self.visible_indices().collect();
        if indices.is_empty() {
            return;
        }
        self.custom = None;
        let check = indices.iter().any(|&i| !self.options[i].2);
        for i in indices {
            self.options[i].2 = check;
        }
    }
    pub fn toggle(&mut self, index: usize) {
        self.custom = None;
        self.options[index].2 ^= true;
    }
    pub fn set_custom(&mut self, and: bool, predicates: Vec<(FilterOp, String)>) -> Result<()> {
        ensure!(
            (1..=2).contains(&predicates.len()),
            "Choose one or two conditions"
        );
        self.custom = Some(FilterColumnRule::Custom { and, predicates });
        Ok(())
    }
    pub fn clear_column(&mut self) {
        self.custom = None;
        for item in &mut self.options {
            item.2 = true;
        }
    }
    pub fn cancel(self) {}
    pub fn build_edit(&self, sheet_id: u32) -> XlsxEdit {
        let rule = self.custom.clone().unwrap_or_else(|| {
            if self.options.iter().all(|v| v.2) {
                return FilterColumnRule::Clear;
            }
            FilterColumnRule::Values {
                values: self
                    .options
                    .iter()
                    .filter(|v| v.2 && !v.0.is_empty())
                    .map(|v| v.0.clone())
                    .collect(),
                include_blank: self.options.iter().any(|v| v.2 && v.0.is_empty()),
            }
        });
        XlsxEdit::Filter(FilterEdit::SetColumn {
            sheet_id,
            owner: self.owner.clone(),
            col_offset: self.col_id,
            rule,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_xlsx::{CellCoord, EditValue};

    fn data() -> Result<WorkbookSession> {
        let mut s = WorkbookSession::blank()?;
        let mut edits = vec![];
        for (i, row) in [
            ["Group", "Value", "", "Far"],
            ["alpha", "1", "", "99"],
            ["beta", "2", "", "88"],
            ["alpha", "3", "", "77"],
            ["other", "4", "", ""],
        ]
        .iter()
        .enumerate()
        {
            for (j, text) in row.iter().enumerate() {
                if !text.is_empty() {
                    edits.push(XlsxEdit::Set {
                        sheet_id: 1,
                        coord: CellCoord::new(i as u32 + 1, j as u32 + 1).unwrap(),
                        value: EditValue::parse_user_input(text),
                    });
                }
            }
        }
        s.apply_edits(&edits, Default::default(), s.position.clone())?;
        Ok(s)
    }

    #[test]
    fn header_only_filter_lists_no_values() -> Result<()> {
        let mut s = data()?;
        let owner = FilterOwner::Worksheet;
        let range = CellRange::parse("A1:B1").unwrap();
        let toggle = XlsxEdit::Filter(FilterEdit::Toggle {
            sheet_id: 1,
            owner: owner.clone(),
            range,
        });
        s.apply_edits(&[toggle], Default::default(), s.position.clone())?;
        assert!(AutoFilterPopover::open(&s, 1, owner, 0)?.options.is_empty());
        Ok(())
    }

    #[test]
    fn u8_filter_counts_ignore_own_condition_and_search_limits_select_all() -> Result<()> {
        let mut s = data()?;
        let owner = FilterOwner::Worksheet;
        let range = CellRange::parse("A1:B5").unwrap();
        let edit = |s: &mut WorkbookSession, e| {
            s.apply_edits(&[e], Default::default(), s.position.clone())
        };
        edit(
            &mut s,
            XlsxEdit::Filter(FilterEdit::Toggle {
                sheet_id: 1,
                owner: owner.clone(),
                range,
            }),
        )?;
        let mut b = AutoFilterPopover::open(&s, 1, owner.clone(), 1)?;
        b.set_custom(
            true,
            vec![
                (FilterOp::GreaterThanOrEqual, "1".into()),
                (FilterOp::LessThan, "4".into()),
            ],
        )?;
        edit(&mut s, b.build_edit(1))?;
        let mut a = AutoFilterPopover::open(&s, 1, owner.clone(), 0)?;
        assert_eq!(
            a.options,
            vec![("alpha".into(), 2, true), ("beta".into(), 1, true)]
        );
        a.search = "PH".into();
        a.toggle_select_all();
        assert_eq!(
            a.options,
            vec![("alpha".into(), 2, false), ("beta".into(), 1, true)]
        );
        edit(&mut s, a.build_edit(1))?;
        assert_eq!(s.hidden_row_reasons(1).filter, BTreeSet::from([2, 4, 5]));
        let mut reopened = AutoFilterPopover::open(&s, 1, owner.clone(), 0)?;
        assert_eq!(reopened.options, a.options);
        reopened.set_custom(
            false,
            vec![
                (FilterOp::Equal, "AL*".into()),
                (FilterOp::Equal, "oth?r".into()),
            ],
        )?;
        edit(&mut s, reopened.build_edit(1))?;
        let mut b = AutoFilterPopover::open(&s, 1, owner.clone(), 1)?;
        assert_eq!(
            b.options,
            vec![
                ("1".into(), 1, true),
                ("3".into(), 1, true),
                ("4".into(), 1, false)
            ]
        );
        b.clear_column();
        edit(&mut s, b.build_edit(1))?;
        AutoFilterPopover::open(&s, 1, owner, 0)?.cancel();
        assert_eq!(s.hidden_row_reasons(1).filter, BTreeSet::from([3]));
        assert!(wildcard("a*bc", "a~*?*"));
        assert!(!wildcard("abc", "a~*?*"));
        Ok(())
    }

    #[test]
    fn u8_sort_expands_to_first_gap_and_keeps_key_offsets() -> Result<()> {
        let mut s = data()?;
        let mut sel = CellSelection {
            range: CellRange::parse("B1:B5").unwrap(),
            ..CellSelection::single(CellCoord::from_a1("B1").unwrap())
        };
        let mut modal = SortModal::open(&s, 1, &sel);
        assert_eq!(modal.suggest_expand, CellRange::parse("A1:B5"));
        assert!(modal.edit.has_header);
        assert_eq!(modal.edit.keys[0].col_offset, 1);
        modal.add_key(0);
        modal.toggle_descending();
        modal.move_up();
        assert!(modal.edit.keys[0].descending);
        modal.move_down();
        modal.remove_key();
        modal.toggle_case_sensitive();
        modal.toggle_header();
        assert!(modal.edit.case_sensitive && !modal.edit.has_header);
        modal.toggle_header();
        modal.toggle_descending();
        modal.add_key(0);
        s.apply_edits(
            &[modal.build_edit()],
            Default::default(),
            s.position.clone(),
        )?;
        let g = s.active_grid(1).unwrap();
        assert_eq!(g.cells[&(2, 1)].display, "other");
        assert_eq!(g.cells[&(1, 1)].display, "Group");
        assert_eq!(g.cells[&(2, 4)].display, "99");
        sel.range = CellRange::parse("A2:B5").unwrap();
        assert!(!SortModal::open(&s, 1, &sel).edit.has_header);
        Ok(())
    }
}
