use super::{get, info, list_sheets, open, target, PathScope, SheetTabInfo, WorkbookSession};
use crate::{
    api::{bad, decode, flag, page, string, Result},
    index::{default_db_path, XlsxIndex},
    studio::{formula_catalog, formula_ux},
};
use bitefoundry_xlsx::*;
use serde_json::{json, Value};

pub(super) fn sheet(wb: &XlsxWorkbook, name: &str) -> Result<SheetViewMeta> {
    wb.view_meta()
        .sheets
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| XlsxError::SheetNotFound(name.into()).into())
}
pub(super) fn locate(wb: &XlsxWorkbook, addr: &str) -> Result<(u32, CellRange)> {
    let t = target(wb, addr)?;
    Ok((sheet(wb, &t.sheet)?.sheet_id, t.range))
}
pub(super) fn query(wb: &XlsxWorkbook, a: &Value) -> Result<FindQuery> {
    let scope = match a["scope"].as_str() {
        None | Some("workbook") => FindScope::Workbook,
        Some(s) if wb.sheet_names().contains(&s) => FindScope::Sheet {
            sheet_id: sheet(wb, s)?.sheet_id,
        },
        Some(s) => {
            let (sheet_id, range) = locate(wb, s)?;
            FindScope::Range { sheet_id, range }
        }
    };
    Ok(FindQuery {
        scope,
        mode: if a["mode"] == "formulas" {
            FindMode::Formulas
        } else {
            FindMode::Values
        },
        text: string(a, "query")?.into(),
        case_sensitive: flag(a, "case_sensitive"),
        whole_cell: flag(a, "whole_cell"),
    })
}
pub(crate) fn intersects(a: CellRange, b: CellRange) -> bool {
    a.start.row <= b.end.row
        && b.start.row <= a.end.row
        && a.start.col <= b.end.col
        && b.start.col <= a.end.col
}
/// Errors and circular references of the visible sheets, then the saved errors of hidden ones.
/// Protected formulas stay hidden, and nothing is recalculated.
pub(crate) fn errors(book: &WorkbookSession, only: Option<u32>) -> Result<Vec<Value>> {
    let mut items = vec![];
    let wb = book.workbook();
    let mut sheets = wb.view_meta().sheets;
    sheets.retain(|s| only.is_none_or(|id| s.sheet_id == id));
    for e in formula_ux::ErrorInspector::scan_workbook(book).errors {
        if let Some(s) = sheets.iter().find(|s| s.sheet_id == e.sheet_id) {
            items.push(json!({"sheet":s.name,"address":e.coord.to_a1(),"error":e.error,"formula":e.formula,"message":e.message}))
        }
    }
    sheets.retain(|s| s.visibility != SheetVisibility::Visible);
    for s in sheets {
        for c in wb.read_sheet(&s.name)?.cells.into_values() {
            if let CellValue::Error(e) = c.value {
                items.push(json!({"sheet":s.name,"address":c.coord.to_a1(),"error":e,"formula":c.formula.filter(|_|!c.formula_hidden)}))
            }
        }
    }
    Ok(items)
}
pub(crate) fn run_local_search(scope: &PathScope, a: &Value, max: usize) -> anyhow::Result<String> {
    crate::api::validate("search", a, false)?;
    let query = string(a, "query")?;
    let dir = a["dir"]
        .as_str()
        .map(|s| scope.resolve_dir(s))
        .transpose()?;
    let offset = a["offset"].as_u64().unwrap_or_default() as usize;
    let path = default_db_path();
    let results = match XlsxIndex::open_readonly(&path).and_then(|index| match index {
        Some(db) => db.search(scope, query, dir.as_deref(), offset, max.max(1)),
        None => Ok(Default::default()),
    }) {
        Ok(results) => results,
        Err(err) if bitefoundry_sqlite::is_corruption_error(&err) => {
            let saved = bitefoundry_sqlite::quarantine_corrupt_db(&path)?;
            eprintln!("Corrupt index moved to {}", super::shown(&saved));
            Default::default()
        }
        Err(err) => return Err(err),
    };
    let result = page(
        json!({}),
        "hits",
        results.hits.into_iter().map(|h| json!(h)),
        offset,
        results.total,
        max,
    )?;
    let result = result.to_string();
    let n = result.chars().count();
    if n > max {
        return Err(crate::api::minimum(n).into());
    }
    Ok(result)
}

/// The inspect ops only the MCP catalog has, which also validates them.
pub(crate) fn package(scope: &PathScope, op: &str, a: &Value, max: usize) -> Result<Value> {
    let path = scope.resolve(string(a, "path")?)?;
    if op == "validate" {
        // Not opened as a workbook, so that a broken package is reported too.
        return Ok(json!(bitefoundry_xlsx::validate(&std::fs::read(&path)?)));
    }
    let wb = open(&path)?;
    let number = |k: &str| a[k].as_u64().map(|n| n as usize);
    let offset = number("offset").unwrap_or_default();
    if op == "raw" {
        let part = string(a, "part_path")?;
        let mut limit = number("limit").unwrap_or(max).min(max);
        loop {
            let raw = json!(wb.raw_xml(part, a["xpath"].as_str(), Some(offset), Some(limit))?);
            let size = raw.to_string().chars().count();
            if size <= max {
                return Ok(raw);
            }
            // Escaped quotes and the other fields take room too.
            limit = (limit * max / size).min(limit.saturating_sub(1));
            if limit == 0 {
                return Err(crate::api::minimum(size));
            }
        }
    }
    if op == "table" {
        let tables = wb.tables();
        let total = tables.len();
        let items = tables.into_iter().skip(offset).map(|t| {
            let range = super::range_a1(t.range);
            let mut item = json!(t);
            item["range"] = json!(range);
            item
        });
        return page(json!({}), "tables", items, offset, total, max);
    }
    let found = wb.query_workbook(&decode(&super::write::picked(
        a,
        "query sheet header_row limit offset",
    ))?)?;
    let items = found.matches.into_iter().map(|m| {
        let cells = m.cells.into_iter().map(|c| super::CellView {
            coord: c.coord,
            address: c.coord.to_a1(),
            value: c.value,
            display: c.display,
            formula: c.formula,
        });
        json!({"sheet":m.sheet,"address":m.address,"cells":cells.collect::<Vec<_>>()})
    });
    let mut result = page(json!({}), "matches", items, offset, found.total, max)?;
    if result["matches"] == json!([]) {
        // The next page would be this one again.
        result["next_offset"] = Value::Null;
    }
    Ok(result)
}

pub(crate) fn run(scope: &PathScope, name: &str, a: &Value, max: usize) -> Result<Value> {
    let offset = a["offset"].as_u64().unwrap_or_default() as usize;
    let list = |base, key, items: Vec<Value>| {
        let total = items.len();
        page(
            base,
            key,
            items.into_iter().skip(offset),
            offset,
            total,
            max,
        )
    };
    let empty = json!({});
    if name == "search" {
        let dir = a["dir"]
            .as_str()
            .map(|s| scope.resolve_dir(s))
            .transpose()?;
        let Some(index) = XlsxIndex::open_readonly(&default_db_path()).map_err(bad)? else {
            return list(empty, "hits", vec![]);
        };
        let results = index
            .search(
                scope,
                string(a, "query")?,
                dir.as_deref(),
                offset,
                max.max(1),
            )
            .map_err(bad)?;
        return page(
            empty,
            "hits",
            results.hits.into_iter().map(|h| json!(h)),
            offset,
            results.total,
            max,
        );
    }
    if name == "functions" {
        let (base, items) = if let Some(prefix) = a["prefix"].as_str() {
            if ["path", "address", "draft", "cursor"]
                .iter()
                .any(|k| a.get(k).is_some())
            {
                return Err(bad("use prefix or formula context"));
            }
            (empty, formula_catalog::search(prefix, &[]))
        } else {
            let path = scope.resolve(string(a, "path")?)?;
            let mut book = WorkbookSession::open(&path)?;
            let (id, r) = locate(book.workbook(), string(a, "address")?)?;
            let draft = string(a, "draft")?;
            let cursor = decode::<usize>(&a["cursor"])?;
            if cursor > draft.chars().count() {
                return Err(bad("cursor beyond draft"));
            }
            let view = formula_ux::compute_autocomplete(
                &mut book,
                id,
                r.start,
                draft,
                formula_ux::char_to_byte(draft, cursor),
            )
            .unwrap_or_default();
            (
                json!({"active_arg":view.active_arg,"replace_from":formula_ux::byte_to_char(draft,view.replace_from)}),
                view.items,
            )
        };
        return list(base,"functions",items.into_iter().map(|i|json!({"name":i.name,"signature":i.signature,"summary":i.summary,"defined_name":i.is_defined_name})).collect());
    }
    let path = scope.resolve(string(a, "path")?)?;
    let addr = a["address"].as_str();
    match name {
        "info" => return Ok(json!(info(&path)?)),
        "list-sheets" => return Ok(json!({"sheets":list_sheets(&path)?})),
        "get" => {
            let result = get(
                &path,
                addr.unwrap(),
                a.get("mode").map(decode).transpose()?.unwrap_or_default(),
            )?;
            let total = result.total;
            let start = total - result.cells.len();
            return page(
                json!({"sheet":result.sheet,"range":result.range}),
                "cells",
                // Serialize only the prefix that can fit and one lookahead cell for the cursor.
                result.cells.into_iter().map(|c| json!(c)),
                start,
                total,
                max,
            );
        }
        "page-preview" => return Ok(super::write::pages(scope, name, a, &path)?.0),
        _ => {}
    }
    let session = if name == "errors" {
        Some(WorkbookSession::open(&path)?)
    } else {
        None
    };
    let opened;
    let wb = if let Some(book) = &session {
        book.workbook()
    } else {
        opened = open(&path)?;
        &opened
    };
    let view = wb.view_meta();
    let filter = a["sheet"].as_str().map(|s| sheet(wb, s)).transpose()?;
    let mut items = vec![];
    if name == "find" {
        for h in wb.find_hits(&query(wb, a)?)? {
            let mut m = json!(h.matched);
            m["sheet"] = json!(h.sheet_name);
            m["address"] = json!(h.matched.coord.to_a1());
            items.push(m);
        }
        return list(empty, "matches", items);
    }
    if name == "list-names" {
        for n in view.defined_names {
            if filter.as_ref().is_none_or(|s| {
                n.local_sheet_id
                    .is_none_or(|id| id as usize == s.workbook_tab_index)
            }) {
                items.push(json!(n))
            }
        }
        return list(empty, "names", items);
    }
    let selection = addr.map(|s| locate(wb, s)).transpose()?;
    if name == "trace" {
        let (id, r) = selection.unwrap();
        let sheets: Vec<_> = view
            .sheets
            .iter()
            .map(|s| SheetTabInfo {
                sheet_id: s.sheet_id,
                name: s.name.clone(),
            })
            .collect();
        let reverse = a["direction"] == "dependents";
        for s in &sheets {
            if !reverse && s.sheet_id != id {
                continue;
            }
            for c in wb.read_sheet(&s.name)?.cells.into_values() {
                if c.formula_hidden || (!reverse && !intersects(r, CellRange::single(c.coord))) {
                    continue;
                }
                let Some(f) = c.formula else { continue };
                for edge in formula_ux::extract_colored_refs(&f, s.sheet_id, &sheets) {
                    let (sid, range) = if reverse {
                        if edge.sheet_id != id || !intersects(edge.range, r) {
                            continue;
                        }
                        (s.sheet_id, CellRange::single(c.coord))
                    } else {
                        (edge.sheet_id, edge.range)
                    };
                    if let Some(tab) = sheets.iter().find(|t| t.sheet_id == sid) {
                        items.push(json!({"sheet":tab.name,"address":super::range_a1(range)}))
                    }
                }
            }
        }
        return Ok(json!({"direction":a["direction"],"refs":items}));
    }
    if let Some(book) = &session {
        return list(empty, "errors", errors(book, filter.map(|s| s.sheet_id))?);
    }
    for s in view.sheets {
        let id = s.sheet_id;
        if filter.as_ref().is_some_and(|f| f.sheet_id != id)
            || selection.is_some_and(|(i, _)| i != id)
        {
            continue;
        }
        let hit = |r| selection.is_none_or(|(_, sel)| intersects(r, sel));
        match name {
            "inspect" => {
                let r = selection.unwrap().1;
                // Only sizes inside the address; truncated says others exist.
                let cols = s.col_widths.range(r.start.col..=r.end.col);
                let rows = s.row_heights.range(r.start.row..=r.end.row);
                let truncated = cols.clone().count() < s.col_widths.len()
                    || rows.clone().count() < s.row_heights.len();
                return Ok(
                    json!({"sheet":s.name,"style":wb.cell_style(&s.name,r.start)?,"merges":s.merges.into_iter().filter(|m|hit(*m)).collect::<Vec<_>>(),"col_widths":cols.collect::<std::collections::BTreeMap<_,_>>(),"row_heights":rows.collect::<std::collections::BTreeMap<_,_>>(),"truncated":truncated,"freeze":s.freeze,"auto_filters":s.auto_filters,"hyperlinks":wb.hyperlinks(id)?.into_iter().filter(|l|hit(l.range)).collect::<Vec<_>>(),"sheet_protection":wb.sheet_protection(&s.name)?,"workbook_protection":wb.workbook_protection()}),
                );
            }
            "list-comments" => {
                // comments() already checks is_threaded_placeholder against the original UID.
                let persons = wb.persons()?;
                for note in wb.comments(id)? {
                    if hit(CellRange::single(note.coord)) {
                        items.push(json!({"sheet":s.name,"address":note.coord.to_a1(),"note":note}))
                    }
                }
                for t in wb.threaded_comments(id)? {
                    if hit(CellRange::single(t.coord)) {
                        items.push(json!({"sheet":s.name,"address":t.coord.to_a1(),"thread":t,"person":persons.iter().find(|p|p.id==t.person_id)}))
                    }
                }
            }
            "list-charts" => {
                for c in wb.charts(id)? {
                    items.push(json!({"sheet":s.name,"chart":c}))
                }
                for g in wb.sparklines(id)? {
                    items.push(json!({"sheet":s.name,"sparkline":g}))
                }
            }
            "list-rules" => {
                for r in wb.conditional_formats(id)? {
                    if r.ranges.iter().any(|x| hit(*x)) {
                        items.push(json!({"conditional_format":r}))
                    }
                }
                for r in wb.data_validations(id)? {
                    if r.ranges.iter().any(|x| hit(*x)) {
                        items.push(json!({"validation":r}))
                    }
                }
            }
            _ => {}
        }
    }
    list(empty, name.strip_prefix("list-").unwrap_or(name), items)
}
