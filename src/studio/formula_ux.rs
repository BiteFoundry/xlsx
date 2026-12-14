//! Formula editing uses byte offsets throughout, except at the calculation API.
use super::{
    formula_catalog,
    geom::{AutocompleteView, ColoredRef, PointState, TraceOverlay},
};
use crate::ops::{SheetTabInfo, WorkbookSession};
use bitefoundry_xlsx::{
    calc::ExpectedTokens, letters_to_col, CellCoord, CellData, CellRange, CellValue,
};
use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
};

pub fn byte_to_char(s: &str, byte_idx: usize) -> usize {
    s[..s.floor_char_boundary(byte_idx)].chars().count()
}

pub fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map_or(s.len(), |(i, _)| i)
}

pub fn compute_autocomplete(
    session: &mut WorkbookSession,
    sheet_id: u32,
    origin: CellCoord,
    draft: &str,
    caret_byte: usize,
) -> Option<AutocompleteView> {
    let ctx = session
        .formula_completion(sheet_id, origin, draft, byte_to_char(draft, caret_byte))
        .ok()?;
    // The session already includes the leading '=' in replace_from.
    let mut view = AutocompleteView {
        replace_from: char_to_byte(draft, ctx.replace_from),
        ..Default::default()
    };
    for token in ctx.expecting {
        match token {
            ExpectedTokens::FunctionName(prefix) => {
                let meta = session.view_meta();
                let tab = meta
                    .sheets
                    .iter()
                    .find(|s| s.sheet_id == sheet_id)?
                    .workbook_tab_index;
                let names: Vec<_> = meta
                    .defined_names
                    .into_iter()
                    .filter(|n| !n.hidden && n.local_sheet_id.is_none_or(|id| id as usize == tab))
                    .map(|n| n.name)
                    .collect();
                view.items = formula_catalog::search(&prefix, &names);
            }
            ExpectedTokens::Argument(name, n) => {
                if let Some(f) = formula_catalog::lookup(&name) {
                    view.active_arg = Some((f.name.into(), n as usize));
                }
            }
            _ => {}
        }
    }
    (!view.items.is_empty() || view.active_arg.is_some()).then_some(view)
}

impl AutocompleteView {
    /// Full signature and the byte range to emphasize for the 1-based argument.
    pub fn active_signature(&self) -> Option<(String, Range<usize>)> {
        let (name, n) = self.active_arg.as_ref()?;
        let f = formula_catalog::lookup(name)?;
        let i = n.checked_sub(1)?;
        let i = if i < f.params.len() {
            i
        } else {
            f.params.iter().position(|p| *p == "...")?
        };
        let start = f.name.len() + 1 + f.params[..i].iter().map(|p| p.len() + 2).sum::<usize>();
        Some((f.signature(), start..start + f.params[i].len()))
    }
}

fn splice(draft: &str, start: usize, end: usize, text: &str) -> (String, usize) {
    let end = draft.floor_char_boundary(end);
    let start = draft.floor_char_boundary(start.min(end));
    let mut updated = draft.to_owned();
    updated.replace_range(start..end, text);
    (updated, start + text.len())
}

pub fn apply_completion(
    draft: &str,
    caret_byte: usize,
    view: &AutocompleteView,
) -> (String, usize) {
    let Some(item) = view.items.get(view.selected) else {
        return (draft.into(), draft.floor_char_boundary(caret_byte));
    };
    let mut text = item.name.clone();
    if !item.is_defined_name && !draft[draft.floor_char_boundary(caret_byte)..].starts_with('(') {
        text.push('(');
    }
    splice(draft, view.replace_from, caret_byte, &text)
}

pub fn cycle_reference_at_caret(
    session: &mut WorkbookSession,
    draft: &str,
    caret_byte: usize,
) -> Option<(String, usize)> {
    let caret = byte_to_char(draft, caret_byte);
    let (updated, _, end) = session.cycle_reference(draft, caret, caret).ok()?;
    (updated != draft).then(|| {
        let caret = char_to_byte(&updated, end);
        (updated, caret)
    })
}

type Target = (u32, CellRange);

struct Reference {
    span: Range<usize>,
    sheet: Option<String>,
    range: CellRange,
}

impl Reference {
    fn resolve(&self, origin: u32, sheets: &[SheetTabInfo]) -> Option<Target> {
        let id = match &self.sheet {
            None => origin,
            Some(name) => {
                sheets
                    .iter()
                    .find(|s| s.name.to_lowercase() == name.to_lowercase())?
                    .sheet_id
            }
        };
        Some((id, self.range))
    }
}

fn parse_range(token: &str) -> Option<CellRange> {
    if let Some(r) = CellRange::parse(token) {
        return Some(r);
    }
    let (a, b) = token.split_once(':')?;
    let (a, b) = (
        a.trim().trim_start_matches('$'),
        b.trim().trim_start_matches('$'),
    );
    let (start, end) = if let Some(col) = letters_to_col(a) {
        (
            CellCoord::new(1, col)?,
            CellCoord::new(CellCoord::MAX_ROW, letters_to_col(b)?)?,
        )
    } else {
        (
            CellCoord::new(a.parse().ok()?, 1)?,
            CellCoord::new(b.parse().ok()?, CellCoord::MAX_COL)?,
        )
    };
    Some(CellRange::new(start, end))
}

#[derive(Default)]
struct Tokens {
    refs: Vec<Reference>,
    dynamic: bool,
    open_literal: bool,
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '$' | '\\')
}

fn word_end(draft: &str, start: usize) -> usize {
    draft.len() - draft[start..].trim_start_matches(word).len()
}

// Incomplete drafts need token spans even while the expression cannot parse.
// Consume doubled quotes and nested structured references as single units.
fn quoted_end(s: &str, quote: char) -> Option<usize> {
    let mut chars = s.char_indices().skip(1).peekable();
    let mut depth = 1;
    while let Some((i, c)) = chars.next() {
        if quote == '[' {
            match c {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return Some(i + 1);
            }
        } else if c == quote && chars.next_if(|(_, next)| *next == quote).is_none() {
            return Some(i + 1);
        }
    }
    None
}

fn tokenize(draft: &str) -> Tokens {
    let mut tokens = Tokens::default();
    let mut i = 0;
    while let Some(ch) = draft[i..].chars().next() {
        let start = i;
        let mut external = false;
        if matches!(ch, '"' | '[') {
            let Some(len) = quoted_end(&draft[i..], ch) else {
                tokens.open_literal = true;
                break;
            };
            i += len;
            if ch == '"' {
                continue;
            }
            external = true;
        } else if !word(ch) && ch != '\'' {
            i += ch.len_utf8();
            continue;
        }

        let head = i;
        let quoted = draft[i..].starts_with('\'');
        if quoted {
            let Some(len) = quoted_end(&draft[i..], '\'') else {
                tokens.open_literal = true;
                break;
            };
            i += len;
        } else {
            i = word_end(draft, head);
        }
        let name = &draft[head..i];
        let (sheet, addr) = if draft[i..].starts_with('!') {
            let addr = i + 1;
            i = word_end(draft, addr);
            external |= name.contains('[');
            let name = if quoted {
                &name[1..name.len() - 1]
            } else {
                name
            };
            (Some(name.replace("''", "'")), addr)
        } else if quoted || external {
            continue;
        } else {
            if draft[i..].trim_start().starts_with('(') {
                tokens.dynamic |=
                    name.eq_ignore_ascii_case("INDIRECT") || name.eq_ignore_ascii_case("OFFSET");
                continue;
            }
            (None, head)
        };
        let range = draft[i..].trim_start().strip_prefix(':').and_then(|tail| {
            let end = word_end(draft, draft.len() - tail.trim_start().len());
            let range = parse_range(&draft[addr..end])?;
            i = end;
            Some(range)
        });
        if !external && !draft[i..].starts_with('[') {
            if let Some(range) = range.or_else(|| CellRange::parse(&draft[addr..i])) {
                tokens.refs.push(Reference {
                    span: start..i,
                    sheet,
                    range,
                });
            }
        }
    }
    tokens
}

fn colored(targets: impl Iterator<Item = Target>) -> Vec<ColoredRef> {
    targets
        .enumerate()
        .map(|(i, (sheet_id, range))| ColoredRef {
            sheet_id,
            range,
            color_index: (i % 8) as u8,
            label: if i < 20 {
                char::from_u32(0x2460 + i as u32).unwrap().to_string()
            } else {
                format!("({})", i + 1)
            },
        })
        .collect()
}

pub fn extract_colored_refs(
    draft: &str,
    origin_sheet_id: u32,
    sheets: &[SheetTabInfo],
) -> Vec<ColoredRef> {
    colored(
        tokenize(draft)
            .refs
            .iter()
            .filter_map(|r| r.resolve(origin_sheet_id, sheets)),
    )
}

/// The existing reference under F2, or an empty span for a new Point pick.
pub fn point_token(draft: &str, caret_byte: usize) -> Option<Range<usize>> {
    let caret = draft.floor_char_boundary(caret_byte);
    let head = &draft[..caret];
    if !head.starts_with('=') {
        return None;
    }
    if let Some(r) = tokenize(draft)
        .refs
        .into_iter()
        .find(|r| (r.span.start..=r.span.end).contains(&caret))
    {
        return Some(r.span);
    }
    (head
        .trim_end()
        .ends_with(['=', '+', '-', '*', '/', '^', '&', '<', '>', ',', '(', ':'])
        && !tokenize(head).open_literal)
        .then_some(caret..caret)
}

pub fn can_enter_point_mode(draft: &str, caret_byte: usize) -> bool {
    point_token(draft, caret_byte).is_some()
}

pub fn splice_point_reference(
    draft: &str,
    point: &mut PointState,
    target_sheet: &SheetTabInfo,
    origin_sheet_id: u32,
    range: CellRange,
) -> (String, usize) {
    let mut text = if target_sheet.sheet_id == origin_sheet_id {
        String::new()
    } else {
        format!("'{}'!", target_sheet.name.replace('\'', "''"))
    };
    text.push_str(&range.start.to_a1());
    if !range.is_single() {
        text.push(':');
        text.push_str(&range.end.to_a1());
    }
    // Retain the resolved ids of picks on other tabs across a drag.
    let mut sheets = vec![target_sheet.clone()];
    for (r, old) in tokenize(draft).refs.into_iter().zip(&point.colored_refs) {
        if let Some(name) = r.sheet {
            sheets.push(SheetTabInfo {
                name,
                sheet_id: old.sheet_id,
            });
        }
    }
    let (updated, end) = splice(draft, point.token_start, point.token_end, &text);
    point.token_end = end;
    point.active_ref = Some((target_sheet.sheet_id, range));
    point.colored_refs = extract_colored_refs(&updated, origin_sheet_id, &sheets);
    (updated, end)
}

type Node = (u32, CellCoord);

fn cells<'a>(
    session: &'a WorkbookSession,
    sheets: &'a [SheetTabInfo],
) -> impl Iterator<Item = (Node, &'a CellData)> {
    sheets
        .iter()
        .filter_map(|s| Some((s.sheet_id, session.active_grid(s.sheet_id)?)))
        .flat_map(|(id, grid)| grid.cells.values().map(move |c| ((id, c.coord), c)))
}

fn visible_formula(cell: &CellData) -> Option<&str> {
    cell.formula.as_deref().filter(|_| !cell.formula_hidden)
}

#[derive(Default)]
struct Graph {
    refs: BTreeMap<Node, Vec<Target>>,
    dynamic: BTreeMap<Node, String>,
}

impl Graph {
    fn build<'a>(
        cells: impl Iterator<Item = (Node, &'a CellData)>,
        sheets: &[SheetTabInfo],
    ) -> Self {
        let mut graph = Self::default();
        for (node, cell) in cells {
            let Some(formula) = visible_formula(cell) else {
                continue;
            };
            let tokens = tokenize(formula);
            if tokens.dynamic {
                graph.dynamic.insert(node, formula.into());
            }
            graph.refs.insert(
                node,
                tokens
                    .refs
                    .iter()
                    .filter_map(|r| r.resolve(node.0, sheets))
                    .collect(),
            );
        }
        graph
    }

    // Visit only populated formula nodes in an interval, even for A:A or 1:1.
    fn inputs(&self, node: Node) -> Vec<Node> {
        let mut inputs = Vec::new();
        for &(sheet, range) in self.refs.get(&node).into_iter().flatten() {
            for (&key, _) in self.refs.range((sheet, range.start)..=(sheet, range.end)) {
                if (range.start.col..=range.end.col).contains(&key.1.col) {
                    inputs.push(key);
                }
            }
        }
        inputs
    }

    // Iterative path-based strongly connected components. Keep a component
    // open until its root exits, so overlapping cycles share all members.
    fn walk(
        roots: impl Iterator<Item = Node>,
        mut edges: impl FnMut(Node) -> Vec<Node>,
    ) -> HashSet<Node> {
        let mut visited = HashSet::new();
        let mut cycles = HashSet::new();
        let mut pending = Vec::new();
        let mut components = Vec::new();
        let mut active = BTreeMap::new();
        let mut stack = Vec::new();
        for root in roots {
            stack.push((root, false));
            while let Some((node, leaving)) = stack.pop() {
                if leaving {
                    let start = active[&node];
                    if components.last() == Some(&start) {
                        components.pop();
                        if pending.len() > start + 1 {
                            cycles.extend(&pending[start..]);
                        }
                        for member in pending.drain(start..) {
                            active.remove(&member);
                        }
                    }
                } else if visited.insert(node) {
                    active.insert(node, pending.len());
                    components.push(pending.len());
                    pending.push(node);
                    stack.push((node, true));
                    stack.extend(edges(node).into_iter().rev().map(|n| (n, false)));
                } else if let Some(&index) = active.get(&node) {
                    cycles.insert(node); // Includes direct self-references.
                    while components.last().is_some_and(|&start| start > index) {
                        components.pop();
                    }
                }
            }
        }
        cycles
    }

    fn trace(&self, origin: Node, reverse: bool) -> TraceOverlay {
        let mut overlay = TraceOverlay {
            origin,
            precedents: vec![],
            dependents: vec![],
            has_cycle: false,
            notes: vec![],
        };
        let mut singles = BTreeMap::<Node, Vec<Node>>::new();
        let mut intervals = BTreeMap::<u32, Vec<(CellRange, Node)>>::new();
        if reverse {
            for (&node, targets) in &self.refs {
                for &(sheet, range) in targets {
                    if range.is_single() {
                        singles.entry((sheet, range.start)).or_default().push(node);
                    } else {
                        intervals.entry(sheet).or_default().push((range, node));
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        let cycles = Self::walk([origin].into_iter(), |node| {
            let (sheet, coord) = node;
            if let Some(formula) = self.dynamic.get(&node) {
                overlay.notes.push(format!(
                    "Dynamic reference in sheet {sheet} at {coord} ({formula})"
                ));
            }
            if reverse {
                let mut next = singles.remove(&node).unwrap_or_default();
                for &(range, source) in intervals.get(&sheet).into_iter().flatten() {
                    if (range.start.row..=range.end.row).contains(&coord.row)
                        && (range.start.col..=range.end.col).contains(&coord.col)
                    {
                        next.push(source);
                    }
                }
                for &(id, c) in &next {
                    if seen.insert((id, c, c)) {
                        overlay.dependents.push((id, CellRange::single(c)));
                    }
                }
                next
            } else {
                for &(id, r) in self.refs.get(&node).into_iter().flatten() {
                    if seen.insert((id, r.start, r.end)) {
                        overlay.precedents.push((id, r));
                    }
                }
                self.inputs(node)
            }
        });
        overlay.has_cycle = !cycles.is_empty();
        overlay
    }
}

pub fn trace_precedents(
    session: &WorkbookSession,
    sheet_id: u32,
    coord: CellCoord,
) -> TraceOverlay {
    let sheets = session.visible_sheets();
    Graph::build(cells(session, &sheets), &sheets).trace((sheet_id, coord), false)
}

pub fn trace_dependents(
    session: &WorkbookSession,
    sheet_id: u32,
    coord: CellCoord,
) -> TraceOverlay {
    let sheets = session.visible_sheets();
    Graph::build(cells(session, &sheets), &sheets).trace((sheet_id, coord), true)
}

#[derive(Debug, Clone)]
pub struct ErrorEntry {
    pub sheet_id: u32,
    pub coord: CellCoord,
    pub formula: Option<String>,
    pub error: String,
    pub message: String,
    pub related: Vec<Target>,
}

impl ErrorEntry {
    fn from_cell(node: Node, cell: &CellData, graph: &Graph, circular: bool) -> Option<Self> {
        let error = match &cell.value {
            _ if circular => "#CIRC!",
            CellValue::Error(error) => error,
            _ => return None,
        };
        let reason = match error {
            "#DIV/0!" => "Division by zero",
            "#REF!" => "Invalid reference",
            "#N/A" => "Value unavailable",
            "#VALUE!" => "Invalid value or argument type",
            "#NAME?" => "Unrecognized name",
            "#SPILL!" => "Spill range blocked",
            "#NUM!" => "Invalid numeric result",
            "#NULL!" => "Ranges do not intersect",
            "#CALC!" => "Calculation failed",
            "#CIRC!" | "#CIRCULAR!" => "Circular reference",
            _ => "Cell error",
        };
        Some(Self {
            sheet_id: node.0,
            coord: node.1,
            formula: visible_formula(cell).map(String::from),
            error: error.into(),
            message: format!("{error} {reason}"),
            related: graph.refs.get(&node).cloned().unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ErrorInspector {
    pub sheet_id: u32,
    pub coord: CellCoord,
    pub message: String,
    pub errors: Vec<ErrorEntry>,
    pub selected: usize,
}

impl ErrorInspector {
    pub fn scan_workbook(session: &WorkbookSession) -> Self {
        let sheets = session.visible_sheets();
        let graph = Graph::build(cells(session, &sheets), &sheets);
        // Circular references have no cached error in the file.
        let cycles = Graph::walk(graph.refs.keys().copied(), |node| graph.inputs(node));
        let errors: Vec<_> = cells(session, &sheets)
            .filter_map(|(node, cell)| {
                ErrorEntry::from_cell(node, cell, &graph, cycles.contains(&node))
            })
            .collect();
        let first = errors.first();
        Self {
            sheet_id: first.map_or(session.position.active_sheet_id, |e| e.sheet_id),
            coord: first.map_or(session.position.selection.active, |e| e.coord),
            message: first.map_or_else(|| "No errors found".into(), |e| e.message.clone()),
            errors,
            selected: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::geom::A1;
    use bitefoundry_xlsx::{EditValue, NameEdit, SheetEdit, XlsxEdit};

    fn at(s: &str) -> CellCoord {
        CellCoord::from_a1(s).unwrap()
    }

    fn set(sheet_id: u32, address: &str, formula: &str) -> XlsxEdit {
        XlsxEdit::Set {
            sheet_id,
            coord: at(address),
            value: EditValue::Formula(formula.into()),
        }
    }

    fn tab(sheet_id: u32, name: &str) -> SheetTabInfo {
        SheetTabInfo {
            sheet_id,
            name: name.into(),
        }
    }

    #[test]
    fn caret_bridge_round_trips_and_clamps_partial_codepoints() {
        for s in ["", "='서울'!A1+'예산'!B2", "🧮한글📈"] {
            for byte in 0..=s.len() + 1 {
                let pos = byte_to_char(s, byte);
                assert_eq!(char_to_byte(s, pos), s.floor_char_boundary(byte));
            }
            assert_eq!(byte_to_char(s, usize::MAX), s.chars().count());
            assert_eq!(char_to_byte(s, usize::MAX), s.len());
        }
    }

    #[test]
    fn completion_splices_only_the_prefix_and_respects_defined_names() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        let edits = ["Summer", "SuperSecret"].map(|name| {
            XlsxEdit::Name(NameEdit::Set {
                name: name.into(),
                formula: "42".into(),
                local_sheet_id: None,
                hidden: name == "SuperSecret",
            })
        });
        s.apply_edits(&edits, Default::default(), s.position.clone())?;
        for head in ["=", "=\"예산🧮\"&", "='서울'!A1+"] {
            let draft = format!("{head}SU+B1");
            let caret = head.len() + 2;
            let mut view = compute_autocomplete(&mut s, 1, A1, &draft, caret).unwrap();
            assert_eq!(view.replace_from, head.len());
            assert_eq!(
                apply_completion(&draft, caret, &view),
                (format!("{head}SUM(+B1"), head.len() + 4)
            );
            view.selected = view.items.len() - 1;
            assert_eq!(
                apply_completion(&draft, caret, &view),
                (format!("{head}Summer+B1"), head.len() + 6)
            );
        }
        Ok(())
    }

    #[test]
    fn active_argument_ignores_nested_and_quoted_commas() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        for draft in [
            "=IF(A1>0,SUM(B1:B3),",
            r#"=IF(A1="a,b","c,""d,", "#,
            "=IF(A1>0,SUM(B1,B2),",
        ] {
            let view = compute_autocomplete(&mut s, 1, A1, draft, draft.len()).unwrap();
            assert_eq!(view.active_arg, Some(("IF".into(), 3)));
            let (signature, span) = view.active_signature().unwrap();
            assert_eq!(&signature[span], "[value_if_false]");
            assert_eq!(
                apply_completion(draft, draft.len(), &view),
                (draft.into(), draft.len())
            );
        }
        let draft = "=IF(A1>0,SUM(";
        let view = compute_autocomplete(&mut s, 1, A1, draft, draft.len()).unwrap();
        assert_eq!(view.active_arg, Some(("SUM".into(), 1)));
        Ok(())
    }

    #[test]
    fn f4_cycles_korean_sheet_in_place() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        let mut draft = "='서울'!A1+B2".to_string();
        let mut caret = draft.len() - 3;
        for reference in ["$A$1", "A$1", "$A1", "A1"] {
            (draft, caret) = cycle_reference_at_caret(&mut s, &draft, caret).unwrap();
            assert_eq!(draft, format!("='서울'!{reference}+B2"));
            assert_eq!(caret, draft.len() - 3);
        }
        for text in ["=123", "=\"A1\""] {
            assert!(cycle_reference_at_caret(&mut s, text, 3).is_none());
        }
        Ok(())
    }

    #[test]
    fn point_picks_retain_origin_trailing_text_and_other_tabs() {
        let here = tab(1, "Sheet1");
        let other = tab(7, "Q1!Plan");
        let mut point = PointState {
            origin: at("E2"),
            origin_sheet_id: 1,
            token_start: 5,
            token_end: 5,
            active_ref: None,
            colored_refs: vec![],
        };
        let (draft, caret) = splice_point_reference(
            "=SUM(,C1)",
            &mut point,
            &here,
            1,
            CellRange::single(at("B2")),
        );
        assert_eq!((&*draft, caret), ("=SUM(B2,C1)", 7));
        let range = CellRange::parse("B2:B10").unwrap();
        let (draft, caret) = splice_point_reference(&draft, &mut point, &here, 1, range);
        assert_eq!(draft, "=SUM(B2:B10,C1)");
        assert_eq!(point.token_end, caret);
        assert_eq!(point.active_ref, Some((1, range)));
        point.token_start = caret + 1;
        point.token_end = caret + 3;
        let (draft, caret) =
            splice_point_reference(&draft, &mut point, &other, 1, CellRange::single(at("D2")));
        assert_eq!(draft, "=SUM(B2:B10,'Q1!Plan'!D2)");
        assert_eq!(caret, draft.len() - 1);
        assert_eq!(point.origin, at("E2"));
        assert_eq!(
            point.colored_refs,
            extract_colored_refs(&draft, 1, &[other])
        );
        assert_eq!(point.colored_refs[1].label, "②");
        assert_eq!(point.colored_refs[1].sheet_id, 7);
        let (draft, _) = splice_point_reference(&draft, &mut point, &tab(8, "O'Brien"), 1, range);
        assert_eq!(draft, "=SUM(B2:B10,'O''Brien'!B2:B10)");
        point.token_start = 5;
        point.token_end = draft.find(',').unwrap();
        let (draft, caret) = splice_point_reference(&draft, &mut point, &tab(9, "서울"), 1, range);
        assert_eq!(&draft[..caret], "=SUM('서울'!B2:B10");
        assert_eq!(point.colored_refs[1].sheet_id, 8);
        assert_eq!(point.colored_refs[0].sheet_id, 9);
    }

    #[test]
    fn token_boundaries_exclude_literals_external_links_and_function_names() {
        let draft = r#"="A1"&"B2""D4"+[1]Book!A1+'[2]Tab'!B3+LOG10($C$2)+Table1[[A1],[B2]]+'서울'!A$1:$B3+'Q1!Plan'!D2+예산!A1"#;
        let refs = extract_colored_refs(
            draft,
            1,
            &[tab(2, "서울"), tab(3, "Q1!Plan"), tab(4, "예산")],
        );
        assert_eq!(refs.len(), 4);
        for (i, r) in refs.iter().enumerate() {
            assert_eq!(r.sheet_id, i as u32 + 1);
            assert_eq!(r.color_index, i as u8);
        }
        assert_eq!(refs[0].label, "①");
        assert_eq!(refs[0].range, CellRange::single(at("C2")));
        assert_eq!(refs[1].range, CellRange::parse("A1:B3").unwrap());
        let pos = draft.find("$B3").unwrap();
        assert_eq!(&draft[point_token(draft, pos).unwrap()], "'서울'!A$1:$B3");
        let spaced = extract_colored_refs("=A1 : B3 + $A : $C", 1, &[]);
        assert_eq!(spaced.len(), 2);
        assert_eq!(spaced[1].range, CellRange::parse("A1:C1048576").unwrap());
        for op in "=+-*/^&<>,(:".chars() {
            let draft = format!("=1{op} ");
            assert!(can_enter_point_mode(&draft, draft.len()));
        }
        for draft in [
            "=123",
            "=SUM(1)",
            "=\"A1+",
            "=SUM(\"a,",
            "=INDIRECT(\"A1\")",
            "A1",
        ] {
            assert!(!can_enter_point_mode(draft, draft.len()), "{draft}");
        }
    }

    #[test]
    fn traces_cross_sheets_without_expanding_rows_or_columns() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        s.apply_edits(
            &[XlsxEdit::Sheet(SheetEdit::Add {
                name: "Q1!Plan".into(),
                after_sheet_id: None,
                sheet_id: Some(2),
            })],
            Default::default(),
            s.position.clone(),
        )?;
        s.apply_edits_deferred(
            &[
                set(1, "B2", "SUM('Q1!Plan'!$A:$A)"),
                set(1, "B3", "SUM(1:1)"),
                set(1, "C3", "INDIRECT(\"A1\")+OFFSET(B3,0,1)"),
                set(1, "C4", "B3+C3"),
            ],
            Default::default(),
            s.position.clone(),
        )?;
        let column = trace_precedents(&s, 1, at("B2"));
        assert_eq!(
            column.precedents,
            vec![(2, CellRange::parse("A1:A1048576").unwrap())]
        );
        let row = trace_precedents(&s, 1, at("B3"));
        assert_eq!(
            row.precedents,
            vec![(1, CellRange::parse("A1:XFD1").unwrap())]
        );
        let reverse = trace_dependents(&s, 2, at("A1000000"));
        assert_eq!(reverse.dependents, vec![(1, CellRange::single(at("B2")))]);
        assert_eq!(trace_dependents(&s, 1, at("XFD1")).dependents.len(), 3);
        let shared = trace_precedents(&s, 1, at("C4"));
        assert!(!shared.has_cycle);
        assert_eq!(shared.notes.len(), 1);
        assert!(shared.notes[0].contains("INDIRECT") && shared.notes[0].contains("OFFSET"));
        Ok(())
    }

    #[test]
    fn traces_and_inspector_detect_uncached_cycles() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        s.apply_edits_deferred(
            &[
                set(1, "A1", "B1"),
                set(1, "B1", "A1"),
                set(1, "C1", "C1"),
                set(1, "D1", "A1"),
                set(1, "E1", "F1+G1"),
                set(1, "F1", "E1"),
                set(1, "G1", "F1"),
            ],
            Default::default(),
            s.position.clone(),
        )?;
        assert!(trace_precedents(&s, 1, A1).has_cycle);
        assert!(trace_dependents(&s, 1, A1).has_cycle);
        assert!(trace_precedents(&s, 1, at("C1")).has_cycle);
        assert_eq!(trace_precedents(&s, 1, A1).precedents.len(), 2);
        let report = ErrorInspector::scan_workbook(&s);
        assert_eq!(report.errors.len(), 6);
        assert!(!report.errors.iter().any(|e| e.coord == at("D1")));
        assert!(report.errors.iter().all(|e| e.error == "#CIRC!"));
        Ok(())
    }

    #[test]
    fn hidden_formula_text_and_dependencies_are_masked_even_if_present() {
        let cell = CellData {
            coord: A1,
            value: CellValue::Error("#REF!".into()),
            display: "#REF!".into(),
            formula: Some("OFFSET(B1,0,1)".into()),
            formula_hidden: true,
            style_index: None,
            num_fmt: None,
        };
        let node = (1, A1);
        let graph = Graph::build([(node, &cell)].into_iter(), &[]);
        let p = graph.trace(node, false);
        assert!(p.precedents.is_empty() && p.notes.is_empty());
        assert!(graph.trace((1, at("B1")), true).dependents.is_empty());
        let error = ErrorEntry::from_cell(node, &cell, &graph, false).unwrap();
        assert!(error.formula.is_none() && error.related.is_empty());
        assert!(!error.message.contains("OFFSET"));
    }

    #[test]
    fn inspector_reports_real_errors_and_ignores_text() -> anyhow::Result<()> {
        let mut s = WorkbookSession::blank()?;
        assert!(ErrorInspector::scan_workbook(&s).errors.is_empty());
        let codes = [
            "#DIV/0!", "#REF!", "#N/A", "#VALUE!", "#NAME?", "#SPILL!", "#NUM!", "#NULL!", "#CALC!",
        ];
        let mut edits = vec![
            set(1, "A1", "1/Z1"),
            XlsxEdit::Set {
                sheet_id: 1,
                coord: at("A2"),
                value: EditValue::Text("#REF!".into()),
            },
        ];
        for (i, code) in codes.iter().enumerate().skip(1) {
            edits.push(XlsxEdit::Set {
                sheet_id: 1,
                coord: CellCoord::new(1, i as u32 + 1).unwrap(),
                value: EditValue::Error((*code).into()),
            });
        }
        s.apply_edits(&edits, Default::default(), s.position.clone())?;
        let report = ErrorInspector::scan_workbook(&s);
        assert_eq!((report.selected, report.sheet_id, report.coord), (0, 1, A1));
        assert_eq!(report.errors.len(), codes.len());
        for (entry, code) in report.errors.iter().zip(codes) {
            assert_eq!(entry.error, code);
            assert!(!entry.message.contains("Cell error"));
        }
        assert!(report.errors[0].formula.as_ref().unwrap().contains("Z1"));
        assert_eq!(
            report.errors[0].related,
            vec![(1, CellRange::single(at("Z1")))]
        );
        Ok(())
    }
}
