use super::{
    blame::Blame,
    read::{intersects, locate, query, sheet},
    session, BatchEditItem, OpsError, PathScope, SessionError, WorkbookSession,
};
use crate::{
    api::{bad, decode, flag, string, validate, Result},
    export::{page_plan::*, pdf_png, scene::ChartScene, text_export::*},
    fonts::GlyphWarning,
    studio::{
        autofill, charts_render, clipboard,
        geom::{AutoFillOption, CellSelection},
        popovers,
        rules_ui::ValidationEditor,
    },
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bitefoundry_media::GridCols;
use bitefoundry_xlsx::{XlsxEdit as E, *};
use serde_json::{json, Value};
use std::{borrow::Cow, collections::HashMap, fs, path::Path};

pub(crate) fn run(scope: &PathScope, name: &str, a: &Value) -> Result<Value> {
    if name == "index" {
        let dir = scope.resolve_dir(string(a, "dir")?)?;
        return Ok(json!(crate::index::XlsxIndex::open_default()
            .map_err(bad)?
            .index_dir(scope, &dir, None)
            .map_err(bad)?));
    }
    let output = a["output_path"].as_str();
    if name == "new" {
        return Ok(json!(super::new_workbook(
            &scope.resolve_write(output.unwrap())?
        )?));
    }
    let path = string(a, "path")?;
    if matches!(name, "export" | "print") {
        return Ok(pages(scope, name, a, &scope.resolve(path)?)?.0);
    }
    let path = Path::new(path);
    let output = output.map(Path::new);
    let defer = flag(a, "defer");
    if name == "set" {
        let value = if flag(a, "formula") {
            let s = string(a, "value")?;
            EditValue::Formula(s.strip_prefix('=').unwrap_or(s).into())
        } else {
            super::edit_value(&a["value"])?
        };
        return Ok(json!(scope.set_with_defer(
            path,
            string(a, "address")?,
            value,
            output,
            defer
        )?));
    }
    let opts = options(a);
    let mut result = json!({});
    if name == "edit"
        && a["edits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| matches!(v["op"].as_str(), Some("set" | "clear")))
    {
        let items = a["edits"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, v)| {
                serde_json::from_value(v.clone()).map_err(|e| bad(format!("edit {}: {e}", i + 1)))
            })
            .collect::<Result<_>>()?;
        return Ok(json!(super::edit_with_defer(
            scope, path, items, output, opts, defer
        )?));
    }
    let (output, outcome, warnings) = scope.update(path, output, |wb| {
        if name == "recalc" {
            return Ok(recalculate(wb, opts)?);
        }
        let edits = plan_edits(scope, wb, name, a, &mut result, None)?;
        let (bytes, outcome) = if defer {
            wb.apply_edits_deferred_bytes(&edits, opts)?
        } else {
            wb.apply_edits_bytes(&edits, opts)?
        };
        describe(name, &bytes, a, &mut result)?;
        Ok((bytes, outcome))
    })?;
    Ok(finish(result, output, outcome, warnings))
}

/// An explicit recalculation, which also clears fullCalcOnLoad.
fn recalculate(
    wb: &XlsxWorkbook,
    opts: EditOptions,
) -> std::result::Result<(Vec<u8>, EditOutcome), XlsxError> {
    let mut copy = wb.duplicate()?;
    let diff = calc::CalcSession::open(&copy)?.recalculate_all(&copy)?;
    let outcome = copy.apply_in_memory_recalc(&diff, opts)?.outcome;
    Ok((copy.serialize_working_copy(opts)?, outcome))
}

/// One atomic MCP save: `a["edits"]` for `edit`, or `import-csv` or `recalc` on its own. A
/// failure comes with the 0-based position of the op that caused it, or none when the request or
/// the save as a whole failed. Messages never quote a formula of the file.
pub(crate) fn run_ops(
    scope: &PathScope,
    name: &str,
    a: &Value,
) -> std::result::Result<Value, (Option<usize>, OpsError)> {
    let mut blame = Blame::default();
    let mut result = json!({});
    let saved = string(a, "path").and_then(|path| {
        let (path, opts) = (Path::new(path), options(a));
        scope.update(path, a["output_path"].as_str().map(Path::new), |wb| {
            if name == "recalc" {
                // It writes no formula, so a failure is always about the file.
                return recalculate(wb, opts).map_err(|e| SessionError::from(e).into());
            }
            let edits = plan_edits(scope, wb, name, a, &mut result, Some(&mut blame))?;
            let mut copy = wb.duplicate()?;
            let mut trace = EditTrace::default();
            let applied =
                session::apply_traced(&mut copy, &edits, opts, flag(a, "defer"), &mut trace);
            let outcome = blame.settle(wb, &edits, trace, applied)?;
            let bytes = copy.serialize_working_copy(opts)?;
            if let Some([item]) = a["edits"].as_array().map(Vec::as_slice) {
                let (op, body) = operation(item)?;
                describe(op, &bytes, &body, &mut result)?;
            }
            Ok((bytes, outcome))
        })
    });
    match saved {
        Ok((output, outcome, warnings)) => Ok(finish(result, output, outcome, warnings)),
        Err(e) => Err((blame.op, e)),
    }
}

fn options(a: &Value) -> EditOptions {
    EditOptions {
        strip_signatures: flag(a, "strip_signatures"),
        force_unprotect: flag(a, "force_unprotect"),
    }
}

fn finish(mut result: Value, output: String, outcome: EditOutcome, warnings: Vec<String>) -> Value {
    result["output"] = json!(output);
    result
        .as_object_mut()
        .unwrap()
        .extend(json!(outcome).as_object().unwrap().clone());
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings)
    }
    result
}

/// Adds the state after a sheet, filter, protection or page setup edit.
fn describe(name: &str, bytes: &[u8], a: &Value, result: &mut Value) -> Result<()> {
    if matches!(name, "sheet" | "filter" | "protection" | "page-setup") {
        let after = XlsxWorkbook::from_bytes(bytes.to_vec(), Default::default())?;
        result["sheets"] = json!(after.sheet_names());
        if name == "filter" {
            let (id, r) = locate(&after, string(a, "address")?)?;
            let hidden = after
                .view_meta()
                .sheets
                .into_iter()
                .find(|s| s.sheet_id == id)
                .unwrap()
                .hidden_rows;
            result["visible_rows"] = json!((r.start.row..=r.end.row)
                .filter(|i| !hidden.contains(i))
                .count())
        }
        if name == "protection" {
            result["protection"] = if a["scope"] == "workbook" {
                json!(after.workbook_protection())
            } else {
                json!(after.sheet_protection(string(a, "scope")?)?)
            }
        }
        if name == "page-setup" {
            result["setup"] = json!(after.page_setup(sheet(&after, string(a, "sheet")?)?.sheet_id)?)
        }
    }
    Ok(())
}

/// The operation of a batch item, and its body in the single-operation form.
fn operation(item: &Value) -> Result<(&str, Value)> {
    let mut body = item.clone();
    let map = body.as_object_mut().unwrap();
    map.remove("op");
    if let Some(action) = map.remove("action") {
        map.insert("op".into(), action);
    }
    Ok((string(item, "op")?, body))
}

/// Ops only the MCP catalog has, which also validates them.
const MCP_OPS: [&str; 5] = ["raw-set", "add-part", "set-range", "table", "shift-cells"];

/// The workbook after `edits` for planning alone: values are not validated where they are now.
fn staged(
    wb: &XlsxWorkbook,
    edits: &[XlsxEdit],
    defer: bool,
    opts: EditOptions,
    blame: Option<&mut Blame>,
) -> Result<XlsxWorkbook> {
    let error = match wb.staged_view(edits, defer, opts) {
        Ok(view) => return Ok(view),
        Err(e) => SessionError::from(e),
    };
    // Applying the batch fails at the same edit.
    check(wb, edits, defer, opts, blame)?;
    Err(error.into())
}

/// Applies `edits` to a copy for the error of the op that makes them fail.
fn check(
    wb: &XlsxWorkbook,
    edits: &[XlsxEdit],
    defer: bool,
    opts: EditOptions,
    blame: Option<&mut Blame>,
) -> Result<()> {
    let mut trace = EditTrace::default();
    let done = session::apply_traced(&mut wb.duplicate()?, edits, opts, defer, &mut trace);
    match blame {
        Some(blame) => blame.settle(wb, edits, trace, done)?,
        None => done?,
    };
    Ok(())
}

// Keep consecutive set/clear items on the fast path. Advance a private session only
// at structural or snapshot-dependent boundaries. The original is saved once.
pub(super) fn plan_edits(
    scope: &PathScope,
    wb: &XlsxWorkbook,
    name: &str,
    a: &Value,
    result: &mut Value,
    mut blame: Option<&mut Blame>,
) -> Result<Vec<XlsxEdit>> {
    let opts = options(a);
    let defer = flag(a, "defer");
    let mut session: Option<WorkbookSession> = None;
    // Whether `session` is a staged view, which later edits cannot be applied to.
    let mut viewing = false;
    let mut applied = 0;
    let mut edits = vec![];
    // The position of the first edit of each op.
    let mut starts = vec![];
    let mut structural = false;
    let batch = name == "edit";
    let items = if batch {
        a["edits"].as_array().unwrap().as_slice()
    } else {
        std::slice::from_ref(a)
    };
    for (i, item) in items.iter().enumerate() {
        starts.push(edits.len());
        let mut step = || -> Result<()> {
            let op = if batch { string(item, "op")? } else { name };
            let simple = batch && matches!(op, "set" | "clear");
            if !simple || structural {
                // A later sort can still move the inputs, so plan up to it without validating
                // them. Only these ops read results, which a view does not have.
                let reads_results =
                    matches!(op, "copy" | "fill" | "replace") || item["action"] == "autofit";
                let view = !reads_results && items[i..].iter().any(|v| v["op"] == "sort");
                // Raw edits name an added part by its position in the whole batch.
                let whole = edits.iter().any(|e| matches!(e, E::AddPart(_)));
                if session.is_none() || viewing && !view || whole && applied < edits.len() {
                    session = Some(WorkbookSession::load(wb.duplicate()?, None, None)?);
                    viewing = false;
                    applied = 0;
                }
                if view && applied < edits.len() {
                    let view = staged(wb, &edits, defer, opts, blame.as_deref_mut())?;
                    session = Some(WorkbookSession::load(view, None, None)?);
                    viewing = true;
                    applied = edits.len();
                }
                if applied < edits.len() {
                    let book = session.as_mut().unwrap();
                    let at = book.position.clone();
                    let done = if defer {
                        book.apply_edits_deferred(&edits[applied..], opts, at)
                    } else {
                        book.apply_edits(&edits[applied..], opts, at)
                    };
                    if done.is_err() {
                        // A later op can still move an input to where it is valid, or add the
                        // table a formula names. Only the whole batch is held to that.
                        let view = staged(wb, &edits, defer, opts, blame.as_deref_mut())?;
                        if reads_results {
                            book.apply_for_results(view, &edits[applied..], defer, opts)?;
                        } else {
                            *book = WorkbookSession::load(view, None, None)?;
                        }
                        viewing = true;
                    }
                    applied = edits.len()
                }
                structural = false;
            }
            if simple {
                let live = session.as_ref().map_or(wb, WorkbookSession::workbook);
                edits.push(
                    serde_json::from_value::<BatchEditItem>(item.clone())
                        .map_err(bad)?
                        .resolve(live)?,
                );
            } else {
                let body = if batch {
                    let body = operation(item)?.1;
                    if blame.is_none() || !MCP_OPS.contains(&op) {
                        validate(op, &body, true)?;
                    }
                    body
                } else {
                    item.clone()
                };
                let book = session.as_mut().unwrap();
                // MCP takes consent from the op itself only.
                let confirmed = flag(&body, "confirm") || blame.is_none() && flag(a, "confirm");
                let planned = plan(scope, book, op, &body, confirmed, result);
                if viewing && !defer {
                    if let Err(OpsError::BadRequest(e)) = &planned {
                        if e == NOT_CALCULATED {
                            // Name the formula that cannot be calculated, not its reader.
                            check(wb, &edits, defer, opts, blame.as_deref_mut())?;
                        }
                    }
                }
                let mut planned = planned?;
                for edit in &mut planned {
                    if let E::RawSet(RawSet {
                        attr_value_from_op: Some(from),
                        ..
                    }) = edit
                    {
                        if *from >= i || items[*from]["op"] != "add-part" {
                            return Err(bad("attr_value_from_op must name an earlier add_part op"));
                        }
                        *from = starts[*from];
                    }
                }
                if let Some(blame) = &mut blame {
                    blame.record_copies(book.workbook(), edits.len(), &mut planned)?;
                }
                edits.extend(planned);
                structural = true;
            }
            Ok(())
        };
        let done = step();
        if let Some(blame) = &mut blame {
            done.map_err(|e| blame.planning(i, e))?;
            blame.origins.resize(edits.len(), i);
        } else if batch {
            done.map_err(|e| bad(format!("edit {}: {e}", i + 1)))?
        } else {
            done?
        }
    }
    Ok(edits)
}

/// A style patch in the engine's form: null clears a field and a plain value sets it.
fn style_patch(patch: &Value) -> Result<Value> {
    let mut patch = patch.clone();
    for (k, v) in patch.as_object_mut().unwrap() {
        if v.is_null() {
            *v = json!("Clear")
        } else if v.get("Set").is_none() && *v != "Keep" && *v != "Clear" {
            *v = json!({"Set":v})
        }
        if let (Some(c), "font_color" | "fill_color") = (v.get_mut("Set"), k.as_str()) {
            *c = json!(argb(c)?)
        }
    }
    Ok(patch)
}

/// The range in `a[key]`, on the sheet it names or else on `a["sheet"]`.
fn place(wb: &XlsxWorkbook, a: &Value, key: &str) -> Result<(u32, CellRange)> {
    let address = string(a, key)?;
    let Some(name) = a["sheet"].as_str() else {
        return locate(wb, address);
    };
    let t = SheetTarget::parse(address, Some(name))?;
    if t.sheet != name {
        return Err(bad(format!("{key} is not on sheet {name}")));
    }
    Ok((sheet(wb, name)?.sheet_id, t.range))
}

fn table(wb: &XlsxWorkbook, a: &Value) -> Result<TableEdit> {
    let (op, name) = (string(a, "op")?, string(a, "name")?);
    let mut fields = picked(
        a,
        "name new_name columns has_header auto_filter totals_row totals_functions style",
    );
    let mut a = a.clone();
    if op != "add" {
        let found = (wb.tables().into_iter())
            .find(|t| t.name.to_lowercase() == name.to_lowercase())
            .ok_or_else(|| bad(format!("no table is named {name}")))?;
        if a["sheet"].as_str().is_some_and(|s| s != found.sheet) {
            return Err(bad(format!("table {name} is on sheet {}", found.sheet)));
        }
        a["sheet"] = json!(found.sheet);
    }
    if matches!(op, "add" | "resize") {
        let (sheet_id, range) = place(wb, &a, "range")?;
        fields["range"] = json!(range);
        if op == "add" {
            fields["sheet_id"] = json!(sheet_id);
        }
    }
    let kind = variant(op);
    decode(&json!({ kind.as_str().unwrap(): fields }))
}

fn one_based(v: &Value) -> Result<u32> {
    decode::<u32>(v)?
        .checked_sub(1)
        .ok_or_else(|| bad("expected a 1-based index"))
}
fn overlay<T: serde::Serialize + serde::de::DeserializeOwned>(base: T, patch: &Value) -> Result<T> {
    let mut v = json!(base);
    if !patch.is_null() {
        v.as_object_mut().unwrap().extend(
            patch
                .as_object()
                .ok_or_else(|| bad("expected object"))?
                .clone(),
        )
    }
    decode(&v)
}

fn plan(
    scope: &PathScope,
    book: &mut WorkbookSession,
    name: &str,
    a: &Value,
    confirm: bool,
    result: &mut Value,
) -> Result<Vec<XlsxEdit>> {
    let wb = book.workbook();
    let op = a["op"].as_str().unwrap_or_default();
    let view = wb.view_meta();
    let mut tab = view.sheets.first().ok_or_else(|| bad("no worksheets"))?;
    let mut range = CellRange::single(CellCoord { row: 1, col: 1 });
    if let Some(addr) = a["address"].as_str() {
        let t = super::target(wb, addr)?;
        tab = view
            .sheets
            .iter()
            .find(|s| s.name == t.sheet)
            .ok_or_else(|| bad("sheet not found"))?;
        range = t.range;
        result["address"] = json!(addr);
    } else if let Some(s) = a["sheet"].as_str() {
        tab = view
            .sheets
            .iter()
            .find(|t| t.name == s)
            .ok_or_else(|| bad("sheet not found"))?;
    }
    let sheet_id = tab.sheet_id;
    let coord = range.start;
    let edit = match name {
        "clear" => E::Clear {
            sheet_id,
            range,
            kind: decode(&a["kind"])?,
        },
        "format" => {
            let patch = style_patch(&a["patch"])?;
            result["patch"] = patch.clone();
            result["count"] = json!(range.cell_count());
            E::Format {
                sheet_id,
                range,
                patch: decode(&patch)?,
            }
        }
        "set-range" => {
            let (sheet_id, range) = locate(wb, string(a, "start")?)?;
            if !range.is_single() {
                return Err(bad("start must be a single cell"));
            }
            E::SetRange {
                sheet_id,
                start: range.start,
                rows: decode(&a["rows"])?,
                parse_formulas: flag(a, "parse_formulas"),
                style_patch: (a.get("style_patch"))
                    .map(|p| decode(&style_patch(p)?))
                    .transpose()?,
            }
        }
        "shift-cells" => {
            let (sheet_id, address) = place(wb, a, "address")?;
            E::ShiftCells {
                sheet_id,
                address,
                direction: decode(&a["direction"])?,
            }
        }
        "table" => E::Table(table(wb, a)?),
        "add-part" => {
            let text = |k| string(a, k).map(str::to_owned);
            E::AddPart(AddPart {
                parent_part: text("parent_part")?,
                part_path: text("part_path")?,
                content_type: text("content_type")?,
                rel_type: text("rel_type")?,
                bytes: STANDARD
                    .decode(string(a, "bytes_base64")?)
                    .map_err(|e| bad(format!("bytes_base64 is not valid base64: {e}")))?,
            })
        }
        "raw-set" => {
            let mut set = picked(
                a,
                "part_path xpath xml_fragment attr_name attr_value attr_value_from_op",
            );
            set["action"] = json!(op);
            E::RawSet(decode(&set)?)
        }
        "copy" | "fill" => return transfer(book, tab, range, name, a, result),
        "rows" | "columns" => return axis(book, sheet_id, range, name, a),
        "merge" => {
            result["anchor"] = json!(coord.to_a1());
            let merge = E::Merge(if op == "unmerge" {
                MergeEdit::Unmerge { sheet_id, range }
            } else {
                MergeEdit::Merge {
                    sheet_id,
                    range,
                    allow_data_loss: confirm,
                }
            });
            if op == "center" {
                return Ok(vec![
                    merge,
                    E::Format {
                        sheet_id,
                        range,
                        patch: StylePatch {
                            horizontal: PatchField::Set(HorizontalAlign::Center),
                            ..Default::default()
                        },
                    },
                ]);
            }
            merge
        }
        "freeze" => {
            let mode = string(a, "mode")?;
            let rows = if matches!(mode, "row" | "cell") {
                coord.row - 1
            } else {
                0
            };
            let cols = if matches!(mode, "column" | "cell") {
                coord.col - 1
            } else {
                0
            };
            result["freeze"] = json!({"rows":rows,"cols":cols});
            E::Freeze(PaneEdit::Freeze {
                sheet_id,
                rows,
                cols,
            })
        }
        "sheet" => {
            let new_name = || string(a, "name").map(str::to_owned);
            let index = || one_based(&a["index"]).map(|i| i as usize);
            if matches!(op, "add" | "duplicate") && a.get("index").is_some() {
                let id = wb.next_sheet_id();
                let added = if op == "add" {
                    SheetEdit::Add {
                        name: new_name()?,
                        after_sheet_id: None,
                        sheet_id: Some(id),
                    }
                } else {
                    SheetEdit::Duplicate {
                        source_sheet_id: sheet_id,
                        new_name: new_name()?,
                        sheet_id: Some(id),
                    }
                };
                return Ok(vec![
                    E::Sheet(added),
                    E::Sheet(SheetEdit::Reorder {
                        sheet_id: id,
                        to_index: index()?,
                    }),
                ]);
            }
            E::Sheet(match op {
                "add" => SheetEdit::Add {
                    name: new_name()?,
                    after_sheet_id: None,
                    sheet_id: None,
                },
                "duplicate" => SheetEdit::Duplicate {
                    source_sheet_id: sheet_id,
                    new_name: new_name()?,
                    sheet_id: None,
                },
                "rename" => SheetEdit::Rename {
                    sheet_id,
                    new_name: new_name()?,
                },
                "delete" => {
                    if !confirm
                        && (wb.read_sheet(&tab.name)?.cells.values().any(|c| {
                            c.value != CellValue::Empty || c.formula.is_some() || c.formula_hidden
                        }) || !wb.comments(sheet_id)?.is_empty()
                            || !wb.threaded_comments(sheet_id)?.is_empty()
                            || !wb.charts(sheet_id)?.is_empty()
                            || !wb.sparklines(sheet_id)?.is_empty())
                    {
                        return Err(bad("deleting nonempty sheet requires confirm: true"));
                    }
                    SheetEdit::Delete { sheet_id }
                }
                "move" => SheetEdit::Reorder {
                    sheet_id,
                    to_index: index()?,
                },
                "color" => SheetEdit::SetTabColor {
                    sheet_id,
                    color: match a.get("color") {
                        None => return Err(bad("color is required; null clears it")),
                        Some(Value::Null) => None,
                        Some(c) => Some(argb(c)?),
                    },
                },
                _ => SheetEdit::SetVisibility {
                    sheet_id,
                    visibility: if op == "show" {
                        SheetVisibility::Visible
                    } else {
                        SheetVisibility::Hidden
                    },
                },
            })
        }
        "name" => {
            let name = string(a, "name")?.to_owned();
            let local_sheet_id = match a["scope"].as_str() {
                None | Some("workbook") => None,
                Some(s) => Some(sheet(wb, s)?.workbook_tab_index as u32),
            };
            result["name"] = json!(name);
            result["ref"] = a["ref"].clone();
            E::Name(if op == "delete" {
                NameEdit::Delete {
                    name,
                    local_sheet_id,
                }
            } else {
                NameEdit::Set {
                    name,
                    local_sheet_id,
                    formula: string(a, "ref")?.into(),
                    hidden: false,
                }
            })
        }
        "sort" | "filter" | "replace" => return data(wb, tab, range, name, a, result),
        "import-csv" => {
            let bytes =
                read_csv_bounded(&scope.resolve(string(a, "source_path")?)?).map_err(bad)?;
            let delimiter = match a["delimiter"].as_str() {
                None => None,
                Some(",") => Some(b','),
                Some(";") => Some(b';'),
                Some("\t") => Some(b'\t'),
                _ => return Err(bad("expected comma, semicolon or tab")),
            };
            let mut columns = vec![];
            for c in a["columns"].as_array().into_iter().flatten() {
                columns.push(match c.as_str() {
                    Some("auto") => ColumnType::Auto,
                    Some("text") => ColumnType::Text,
                    Some("date") => ColumnType::Date,
                    Some("number") => ColumnType::Number,
                    _ => return Err(bad("invalid column type")),
                })
            }
            let mut new_sheet = None;
            if let Some(dest) = a["destination"].as_str() {
                if let Some(s) = dest.strip_prefix("new:") {
                    new_sheet = Some(s.into())
                } else {
                    let (id, r) = locate(wb, dest)?;
                    book.position.active_sheet_id = id;
                    book.position.selection = CellSelection::single(r.start);
                }
            } else {
                book.position.selection = CellSelection::default()
            }
            let edits = import_edits(
                book,
                &bytes,
                &ImportOptions { delimiter, columns },
                new_sheet,
            )
            .map_err(bad)?;
            let cells: Vec<_> = edits
                .iter()
                .filter_map(|e| {
                    if let E::Set { coord, .. } = e {
                        Some(coord)
                    } else {
                        None
                    }
                })
                .collect();
            result["rows"] = json!(cells
                .iter()
                .map(|c| c.row)
                .collect::<std::collections::BTreeSet<_>>()
                .len());
            result["columns"] = json!(cells
                .iter()
                .map(|c| c.col)
                .collect::<std::collections::BTreeSet<_>>()
                .len());
            return Ok(edits);
        }

        "conditional-format" | "validation" | "comment" | "hyperlink" => {
            return annotation(book, sheet_id, range, name, a, result)
        }
        "chart" | "sparkline" => return visual(wb, tab, range, name, a),
        "page-setup" if flag(a, "clear") => E::PageSetup(PageEdit::Clear { sheet_id }),
        "page-setup" => {
            let mut setup = overlay(
                wb.page_setup(sheet_id)?,
                &picked(
                    a,
                    "scale horizontal_centered vertical_centered grid_lines headings",
                ),
            )?;
            if let Some(s) = a["area"].as_str() {
                setup.print_area = (s.split(',').map(|r| CellRange::parse(r.trim())))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("invalid print area"))?
            }
            if let Some(s) = a["page_order"].as_str() {
                setup.page_order = if s == "over_then_down" {
                    PageOrder::OverThenDown
                } else {
                    PageOrder::DownThenOver
                }
            }
            let hf = &mut setup.header_footer;
            for (k, text) in [
                ("header", &mut hf.odd_header),
                ("footer", &mut hf.odd_footer),
            ] {
                if let Some(v) = a.get(k) {
                    *text = decode(v)?
                }
            }
            if let Some(s) = a["orientation"].as_str() {
                setup.orientation = decode(&variant(s))?
            }
            if let Some(v) = a.get("paper") {
                setup.paper_size = decode(v)?
            }
            if let Some(v) = a.get("margins") {
                setup.margins = decode(v)?
            }
            if let Some(v) = a.get("fit") {
                // null turns fitting off and keeps the stored page counts.
                setup.fit_to_page = !v.is_null();
                if !v.is_null() {
                    setup.fit_to_width = decode(&v["width"])?;
                    setup.fit_to_height = decode(&v["height"])?
                }
            }
            if let Some(v) = a.get("titles") {
                setup.repeat_rows = decode(&v["rows"])?;
                setup.repeat_cols = decode(&v["columns"])?
            }
            if let Some(v) = a.get("breaks") {
                if let Some(rows) = v.get("rows") {
                    setup.row_breaks = decode(rows)?
                }
                if let Some(cols) = v.get("columns") {
                    setup.col_breaks = decode(cols)?
                }
            }
            E::PageSetup(PageEdit::Set {
                sheet_id,
                setup: Box::new(setup),
            })
        }
        "protection" => {
            let s = string(a, "scope")?;
            let clear = op == "clear";
            E::Protection(if s == "workbook" {
                if clear {
                    ProtectionEdit::ClearWorkbook
                } else {
                    let cur = wb.workbook_protection();
                    // Keep current locks; a first protection locks the structure by default.
                    let base = if cur.lock_structure || cur.lock_windows {
                        cur
                    } else {
                        WorkbookProtection {
                            lock_structure: true,
                            ..Default::default()
                        }
                    };
                    ProtectionEdit::SetWorkbook {
                        protection: overlay(base, &a["permissions"])?,
                    }
                }
            } else {
                let sheet_id = sheet(wb, s)?.sheet_id;
                if clear {
                    ProtectionEdit::ClearSheet { sheet_id }
                } else {
                    let mut protection = overlay(wb.sheet_protection(s)?, &a["permissions"])?;
                    protection.protected = true;
                    ProtectionEdit::SetSheet {
                        sheet_id,
                        protection,
                    }
                }
            })
        }
        _ => return Err(bad("invalid operation")),
    };
    Ok(vec![edit])
}

/// The listed keys `a` has, including explicit nulls.
pub(super) fn picked(a: &Value, keys: &str) -> Value {
    let mut out = json!({});
    for k in keys.split_whitespace() {
        if let Some(v) = a.get(k) {
            out[k] = v.clone()
        }
    }
    out
}

/// `RRGGBB` or `AARRGGBB`, with an optional `#`, or an engine color object.
fn argb(v: &Value) -> Result<StyleColor> {
    let c = match v.as_str() {
        Some(s) => StyleColor::Rgb(s.into()),
        None => decode(v)?,
    };
    Ok(match c {
        StyleColor::Rgb(s) => StyleColor::Rgb(normalize_argb(&s).map_err(bad)?),
        c => c,
    })
}

fn variant(s: &str) -> Value {
    let mut s = s.to_owned();
    if let Some(c) = s.get_mut(..1) {
        c.make_ascii_uppercase()
    }
    json!(s)
}
/// Owning sheet and display settings of each visible chart, by part path.
pub(crate) type ChartDisplays = HashMap<String, (u32, bitefoundry_xlsx::charts::ChartDisplay)>;
pub(crate) fn chart_displays(book: &WorkbookSession) -> Result<ChartDisplays> {
    let mut charts = HashMap::new();
    for tab in book.visible_sheets() {
        for c in book.charts(tab.sheet_id)? {
            let display = book.chart_display(tab.sheet_id, &c.id)?;
            charts.insert(c.part_path, (tab.sheet_id, display));
        }
    }
    Ok(charts)
}
pub(crate) fn chart_scene(
    book: &WorkbookSession,
    charts: &ChartDisplays,
    c: &ChartInfo,
    w: f32,
    h: f32,
) -> ChartScene {
    let Some((id, display)) = charts.get(&c.part_path) else {
        return Default::default();
    };
    charts_render::build_chart_scene(book.workbook(), *id, c, display, w, h)
}

/// Lays out, exports or prints pages. The PNG images are what an MCP call asked to see with
/// `inline_image` or `grid`, which CLI and HTTP requests never carry.
pub(crate) fn pages(
    scope: &PathScope,
    name: &str,
    a: &Value,
    path: &Path,
) -> Result<(Value, Vec<Vec<u8>>)> {
    if name == "print" && !flag(a, "confirm") {
        return Err(bad("print requires confirm: true"));
    }
    let mut book = WorkbookSession::open(path)?;
    let wb = book.workbook();
    let target = match a["scope"].as_str() {
        None | Some("current") => PrintScope::CurrentSheet,
        Some("workbook") => PrintScope::EntireWorkbook,
        Some(s) if wb.sheet_names().contains(&s) => {
            book.position.active_sheet_id = sheet(wb, s)?.sheet_id;
            PrintScope::CurrentSheet
        }
        Some(s) => {
            let (id, r) = locate(wb, s)?;
            book.position.active_sheet_id = id;
            PrintScope::Selection(r)
        }
    };
    let output = a["output_path"].as_str().unwrap_or_default();
    let format = a["format"].as_str().unwrap_or_default();
    let grid = match a.get("grid") {
        None => None,
        Some(Value::String(s)) if s == "auto" => Some(GridCols::Auto),
        Some(n) => match n.as_u64() {
            Some(n @ 1..) => Some(GridCols::from_usize(n as usize).map_err(bad)?),
            _ => return Err(bad("grid must be \"auto\" or a column count of at least 1")),
        },
    };
    let inline = flag(a, "inline_image");
    if name == "export" {
        if format != "png" && (inline || grid.is_some()) {
            return Err(bad("grid and inline_image require format png"));
        }
        let dst = scope.resolve_write(output)?;
        dst.check_not_same_file(path)?;
        if dst.raw_path.exists() {
            return Err(super::OpsError::Conflict("output already exists".into()));
        }
        if matches!(format, "csv" | "tsv" | "md") {
            let id = book.position.active_sheet_id;
            let grid = book.active_grid(id).ok_or_else(|| bad("missing sheet"))?;
            let range = match target {
                PrintScope::Selection(r) => r,
                PrintScope::CurrentSheet => CellRange::new(
                    CellCoord { row: 1, col: 1 },
                    CellCoord {
                        row: grid.max_row.max(1),
                        col: grid.max_col.max(1),
                    },
                ),
                _ => return Err(bad("select one sheet or range")),
            };
            let opts = TextOptions {
                values: match a["values"].as_str() {
                    Some("raw") => Values::RawValues,
                    Some("formulas") => Values::Formulas,
                    _ => Values::ValuesDisplay,
                },
                include_hidden: flag(a, "include_hidden"),
                delimiter: if format == "tsv" { b'\t' } else { b',' },
                escape_formulas: a["escape_formulas"] != false,
                first_row_header: flag(a, "first_row_header"),
            };
            let text = render_text(&book, id, range, opts, format == "md").map_err(bad)?;
            export_text(scope, &book, output, false, &text).map_err(bad)?;
            let rows = range.end.row - range.start.row + 1;
            return Ok((json!({"output":output,"rows":rows}), vec![]));
        }
    }
    let charts = chart_displays(&book)?;
    let build = |c: &ChartInfo, w, h| chart_scene(&book, &charts, c, w, h);
    let plan = PagePlan::new(&book, target, None, Some(&build)).map_err(bad)?;
    let count = plan.page_count();
    if name == "page-preview" {
        return preview(&book, &plan, a, inline, grid);
    }
    if name == "print" {
        let range = if let Some(v) = a.get("pages") {
            let pages = decode::<Vec<usize>>(v)?;
            let &first = pages.first().ok_or_else(|| bad("empty pages"))?;
            if first == 0 || !pages.iter().copied().eq((first..=count).take(pages.len())) {
                return Err(bad("expected consecutive 1-based page numbers"));
            }
            first - 1..first - 1 + pages.len()
        } else {
            0..count
        };
        for entry in fs::read_dir(std::env::temp_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let file = entry.file_name();
            let s = file.to_string_lossy();
            if s.starts_with("xlsx-print-")
                && s.ends_with(".pdf")
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 3600))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        let pages = range.len();
        let (file, warning) =
            pdf_png::with_glyph_warning(|| pdf_png::print_pdf(&plan, range)).map_err(bad)?;
        file.keep().map_err(bad)?;
        return Ok((
            warned(json!({"submitted":true,"pages":pages}), warning),
            vec![],
        ));
    }
    let dpi = a["dpi"].as_f64().unwrap_or(144.);
    let mut images = vec![];
    if inline && grid.is_none() {
        // Rendered before the files are saved, so a failure here leaves nothing behind.
        for i in 0..count {
            images.push(pdf_png::page_png(&plan.page(i).map_err(bad)?, dpi).map_err(bad)?);
        }
    }
    let (files, warning) = pdf_png::with_glyph_warning(|| match (format, grid) {
        ("png", Some(cols)) => {
            let png = pdf_png::grid_png(&plan, &(0..count).collect::<Vec<_>>(), dpi, cols)?;
            pdf_png::save_new(&plan, scope, output, &png)?;
            images.extend(inline.then_some(png));
            Ok(vec![output.into()])
        }
        ("png", None) => pdf_png::export_png(&plan, 0..count, scope, output, dpi, false),
        _ => {
            pdf_png::export_pdf(&plan, 0..count, scope, output, false)?;
            Ok(vec![output.into()])
        }
    })
    .map_err(bad)?;
    let unprintable = plan.unprintable_objects();
    let result =
        json!({"output":output,"files":files,"pages":count,"unprintable_objects":unprintable});
    Ok((warned(result, warning), images))
}

fn warned(mut result: Value, warning: Option<GlyphWarning>) -> Value {
    if let Some(warning) = warning {
        result["warnings"] = json!([warning]);
    }
    result
}

/// The metadata of one page, or of each of `pages`, with the images asked for.
fn preview(
    book: &WorkbookSession,
    plan: &PagePlan<'_>,
    a: &Value,
    inline: bool,
    grid: Option<GridCols>,
) -> Result<(Value, Vec<Vec<u8>>)> {
    let count = plan.page_count();
    let chosen = match (a.get("page"), a.get("pages")) {
        (Some(_), Some(_)) => return Err(bad("use page or pages, not both")),
        (page, None) => match page.map(one_based).transpose()? {
            None if grid.is_some() => (0..count).collect(),
            page => vec![page.unwrap_or(0) as usize],
        },
        (None, Some(pages)) => {
            let pages = pages.as_array().into_iter().flatten().map(one_based);
            pages.map(|n| Ok(n? as usize)).collect::<Result<Vec<_>>>()?
        }
    };
    if chosen.is_empty() {
        return Err(bad("empty pages"));
    }
    let mut result = json!({"page_count":count,"fit_conflict":plan.fit_conflict});
    let mut metadata = vec![];
    for &i in &chosen {
        let p = plan.page(i).map_err(bad)?;
        metadata.push(json!({"page":i+1,"sheet":p.sheet,"width_pt":p.width_pt,"height_pt":p.height_pt,"header":p.header,"footer":p.footer,"charts":p.charts.len(),"unprintable_objects":p.unprintable_objects}));
    }
    if a.get("pages").is_some() || (a.get("page").is_none() && grid.is_some()) {
        result["pages"] = json!(metadata);
    } else {
        let id = sheet(book.workbook(), string(&metadata[0], "sheet")?)?.sheet_id;
        result["setup"] = json!(book.page_setup(id).map_err(bad)?);
        let page = metadata.remove(0);
        let fields = page.as_object().into_iter().flatten();
        for (k, v) in fields {
            result[k] = v.clone();
        }
    }
    let dpi = a["dpi"].as_f64().unwrap_or(150.);
    let (images, warning) = pdf_png::with_glyph_warning(|| match grid {
        Some(cols) => Ok(vec![pdf_png::grid_png(plan, &chosen, dpi, cols)?]),
        None if inline => (chosen.iter())
            .map(|&i| pdf_png::page_png(&plan.page(i)?, dpi))
            .collect(),
        None => Ok(vec![]),
    })
    .map_err(bad)?;
    Ok((warned(result, warning), images))
}

fn transfer(
    book: &mut WorkbookSession,
    tab: &SheetViewMeta,
    range: CellRange,
    name: &str,
    a: &Value,
    result: &mut Value,
) -> Result<Vec<XlsxEdit>> {
    let wb = book.workbook();
    let sheet_id = tab.sheet_id;
    let coord = range.start;
    let edit = {
        let d = SheetTarget::parse(string(a, "destination")?, Some(&tab.name))?;
        let dest = sheet(wb, &d.sheet)?.sheet_id;
        if d.range.cell_count().max(range.cell_count()) > 1_000_000 {
            return Err(bad("limit copy/fill to 1,000,000 cells"));
        }
        let mode = a["mode"].as_str().unwrap_or_default();
        result["destination"] = a["destination"].clone();
        if name == "fill" {
            if dest != sheet_id {
                return Err(bad("fill must stay on one sheet"));
            }
            let option = match mode {
                "copy" => AutoFillOption::CopyCells,
                "formats" => AutoFillOption::FormatsOnly,
                "without_formats" => AutoFillOption::WithoutFormats,
                _ => AutoFillOption::FillSeries,
            };
            let mut edits = autofill::plan_autofill(book, sheet_id, range, d.range, option)
                .map_err(bad)?
                .edits;
            let vertical = d.range.start.col == range.start.col && d.range.end.col == range.end.col;
            let grid = readable(book, tab)?;
            for edit in &mut edits {
                if let E::Set {
                    coord: c, value, ..
                } = edit
                {
                    if let Some(step) = a["step"].as_f64() {
                        let (seed, n) = if vertical {
                            (
                                CellCoord {
                                    row: coord.row,
                                    col: c.col,
                                },
                                c.row as i64 - coord.row as i64,
                            )
                        } else {
                            (
                                CellCoord {
                                    row: c.row,
                                    col: coord.col,
                                },
                                c.col as i64 - coord.col as i64,
                            )
                        };
                        calculated(book, tab, &grid, CellRange::single(seed))?;
                        let CellValue::Number(x) = book.workbook().get_cell(&tab.name, seed)?.value
                        else {
                            return Err(bad("step requires numeric seed"));
                        };
                        *value = EditValue::Number(x + step * n as f64);
                    }
                    result["end_value"] = json!(value);
                }
            }
            return Ok(edits);
        }
        if flag(a, "move") {
            if flag(a, "transpose") || !matches!(mode, "" | "all") {
                return Err(bad("move requires all without transpose"));
            }
            E::MoveRange {
                src_sheet_id: sheet_id,
                src_range: range,
                dst_sheet_id: dest,
                dst_origin: d.range.start,
            }
        } else {
            use clipboard::PasteSpecial::*;
            if flag(a, "transpose") && !matches!(mode, "" | "all") {
                return Err(bad("transpose requires mode all"));
            }
            if mode == "values" {
                calculated(book, tab, &*readable(book, tab)?, range)?;
            }
            let mode = match mode {
                "values" => Values,
                "formulas" => Formulas,
                "formats" => Formats,
                _ if flag(a, "transpose") => Transpose,
                _ => All,
            };
            let selection = |r: CellRange| CellSelection {
                range: r,
                ..CellSelection::single(r.start)
            };
            let clip = clipboard::InternalClip::capture(book, sheet_id, &selection(range), false)
                .map_err(bad)?;
            book.position.active_sheet_id = dest;
            book.position.selection = selection(d.range);
            return clipboard::plan(book, &clip.table, Some(&clip), mode).map_err(bad);
        }
    };
    Ok(vec![edit])
}

const NOT_CALCULATED: &str =
    "formula results are not calculated yet; recalculate before copying values";

/// The cells of a sheet with the formulas its protection hides, which only planning may see.
fn readable<'a>(book: &'a WorkbookSession, tab: &SheetViewMeta) -> Result<Cow<'a, SheetGridData>> {
    let grid = match book.active_grid(tab.sheet_id) {
        Some(grid) => Cow::Borrowed(grid),
        None => Cow::Owned(book.workbook().read_sheet(&tab.name)?),
    };
    if !grid.cells.values().any(|c| c.formula_hidden) {
        return Ok(grid);
    }
    let open = session::unprotected(book.workbook())?;
    Ok(Cow::Owned(open.read_sheet(&tab.name)?))
}

/// Formula results that are not computed yet, all of them in a deferred workbook and else those
/// left empty, are refused as values. So are cells such a formula can still spill into.
fn calculated(
    book: &WorkbookSession,
    tab: &SheetViewMeta,
    grid: &SheetGridData,
    range: CellRange,
) -> Result<()> {
    let is_formula = |c: &CellData| c.formula.is_some();
    let unknown =
        |c: &CellData| is_formula(c) && (book.deferred_recalc() || c.value == CellValue::Empty);
    let any = |r: CellRange, test: &dyn Fn(&CellData) -> bool| {
        (grid.cells.range((r.start.row, 0)..=(r.end.row, u32::MAX)))
            .any(|(&(_, col), c)| (r.start.col..=r.end.col).contains(&col) && test(c))
    };
    let filled = |c: &CellData| is_formula(c) || c.value != CellValue::Empty;
    let array = |&(at, r, dynamic): &(CellCoord, CellRange, bool)| {
        // A spill that covers any cell of the range covers the nearest one, if nothing blocks it.
        let near = CellCoord {
            row: at.row.max(range.start.row),
            col: at.col.max(range.start.col),
        };
        let reaches = dynamic
            && near.row <= range.end.row
            && near.col <= range.end.col
            && !any(CellRange::new(at, near), &|c| c.coord != at && filled(c));
        any(CellRange::single(at), &unknown) && (intersects(r, range) || reaches)
    };
    if any(range, &unknown) || book.array_ranges(tab.sheet_id).iter().any(array) {
        return Err(bad(NOT_CALCULATED));
    }
    Ok(())
}

fn axis(
    book: &WorkbookSession,
    sheet_id: u32,
    range: CellRange,
    name: &str,
    a: &Value,
) -> Result<Vec<XlsxEdit>> {
    let coord = range.start;
    let op = string(a, "op")?;
    let edit = {
        let cols = name == "columns";
        let (start, end, axis) = if cols {
            (coord.col, range.end.col, E::Columns as fn(AxisEdit) -> E)
        } else {
            (coord.row, range.end.row, E::Rows as fn(AxisEdit) -> E)
        };
        let count = end - start + 1;
        axis(match op {
            "insert" => AxisEdit::Insert {
                sheet_id,
                at: start,
                count,
            },
            "delete" => AxisEdit::Delete {
                sheet_id,
                at: start,
                count,
            },
            "size" => AxisEdit::Resize {
                sheet_id,
                start,
                end,
                size: decode(&a[if cols { "width" } else { "pt" }])?,
            },
            "autofit" => {
                let mut fonts = crate::fonts::system();
                crate::fonts::ensure_usable(&fonts).map_err(bad)?;
                return Ok((start..=end)
                    .map(|i| {
                        let size = if cols {
                            popovers::autofit_column_width(book, &mut fonts, sheet_id, i)
                        } else {
                            popovers::autofit_row_height(
                                book,
                                &mut fonts,
                                sheet_id,
                                i,
                                &Default::default(),
                            )
                        };
                        axis(AxisEdit::Resize {
                            sheet_id,
                            start: i,
                            end: i,
                            size,
                        })
                    })
                    .collect());
            }
            "hide" | "show" => AxisEdit::SetHidden {
                sheet_id,
                start,
                end,
                hidden: op == "hide",
            },
            "group" | "ungroup" => AxisEdit::SetOutline {
                sheet_id,
                start,
                end,
                level: u8::from(op == "group"),
            },
            _ => AxisEdit::SetCollapsed {
                sheet_id,
                index: start,
                collapsed: op == "collapse",
            },
        })
    };
    Ok(vec![edit])
}

fn data(
    wb: &XlsxWorkbook,
    tab: &SheetViewMeta,
    range: CellRange,
    name: &str,
    a: &Value,
    result: &mut Value,
) -> Result<Vec<XlsxEdit>> {
    let sheet_id = tab.sheet_id;
    let op = a["op"].as_str().unwrap_or_default();
    // The table the range lies in, even one without a filter, else the worksheet.
    let owned = || -> Result<(FilterOwner, CellRange)> {
        let (owner, base) = wb.filter_owner(sheet_id, range)?;
        let kind = if owner == FilterOwner::Worksheet {
            "worksheet"
        } else {
            "table"
        };
        match a["owner"].as_str() {
            Some(want) if want != kind => Err(bad(format!("address is in a {kind}"))),
            _ => Ok((owner, base)),
        }
    };
    // API columns count from the requested range, engine offsets from the owner's range.
    let offset = |base: CellRange, v: &Value| -> Result<u32> {
        let col = range.start.col + one_based(v)?;
        if col > range.end.col || col < base.start.col || col > base.end.col {
            return Err(bad("column is outside the filter or sort range"));
        }
        Ok(col - base.start.col)
    };
    let edit = match name {
        "sort" => {
            let (owner, base) = owned()?;
            // A table sorts its whole rows, and knows whether it has a header.
            let (range, has_header) = match &owner {
                FilterOwner::Worksheet => (range, false),
                FilterOwner::Table { rel_id } => {
                    let tables = wb.tables();
                    let mut own = tables.iter().filter(|t| t.sheet_id == sheet_id);
                    let table = own.find(|t| t.rel_id == *rel_id);
                    (base, table.is_some_and(|t| t.header_rows > 0))
                }
            };
            let has_header = a["header"].as_bool().unwrap_or(has_header);
            let mut keys = vec![];
            for k in a["keys"].as_array().unwrap() {
                keys.push(SortKey {
                    col_offset: offset(range, &k["column"])?,
                    descending: match string(k, "order")? {
                        "asc" => false,
                        "desc" => true,
                        _ => return Err(bad("expected asc or desc")),
                    },
                })
            }
            E::Sort(SortEdit {
                sheet_id,
                owner,
                range,
                keys,
                has_header,
                case_sensitive: flag(a, "case_sensitive"),
            })
        }
        "filter" => {
            let (owner, toggled) = owned()?;
            let existing = tab.auto_filters.iter().find(|f| f.owner == owner);
            let enabled = existing.is_some();
            let base = existing.map_or(toggled, |f| f.range);
            let toggle = E::Filter(FilterEdit::Toggle {
                sheet_id,
                owner: owner.clone(),
                range: toggled,
            });
            match op {
                "enable" | "remove" => {
                    return Ok(if enabled == (op == "enable") {
                        vec![]
                    } else {
                        vec![toggle]
                    })
                }
                "clear" => E::Filter(FilterEdit::ClearAllColumns { sheet_id, owner }),
                "reapply" => E::Filter(FilterEdit::Reapply { sheet_id, owner }),
                _ => {
                    let mut edits = if enabled { vec![] } else { vec![toggle] };
                    for c in a["columns"]
                        .as_array()
                        .ok_or_else(|| bad("missing columns"))?
                    {
                        let rule = if let Some(r) = c.get("rule") {
                            decode(r)?
                        } else {
                            FilterColumnRule::Values {
                                values: decode(&c["values"])?,
                                include_blank: c
                                    .get("include_blank")
                                    .map(decode)
                                    .transpose()?
                                    .unwrap_or_default(),
                            }
                        };
                        edits.push(E::Filter(FilterEdit::SetColumn {
                            sheet_id,
                            owner: owner.clone(),
                            col_offset: offset(base, &c["column"])?,
                            rule,
                        }))
                    }
                    return Ok(edits);
                }
            }
        }
        "replace" => {
            let q = query(wb, a)?;
            let replacement = string(a, "replacement")?;
            let mut p = wb.plan_replace(&q, replacement)?;
            if !flag(a, "all") {
                p.edits.truncate(1);
                if let Some(E::Set {
                    sheet_id,
                    coord,
                    value,
                }) = p.edits.first_mut()
                {
                    let m = p
                        .matches
                        .iter()
                        .find(|m| m.coord == *coord && m.sheet_id == *sheet_id)
                        .unwrap();
                    let mut text = m.text.clone();
                    text.replace_range(m.match_start..m.match_end, replacement);
                    *value = if q.mode == FindMode::Formulas {
                        EditValue::Formula(text)
                    } else {
                        EditValue::parse_user_input(&text)
                    };
                }
            }
            result["count"] = json!(p.edits.len());
            result["skipped_coords"] = json!(p.skipped_coords);
            return Ok(p.edits);
        }
        _ => return Err(bad("invalid operation")),
    };
    Ok(vec![edit])
}

fn annotation(
    book: &WorkbookSession,
    sheet_id: u32,
    range: CellRange,
    name: &str,
    a: &Value,
    result: &mut Value,
) -> Result<Vec<XlsxEdit>> {
    let coord = range.start;
    let op = string(a, "op")?;
    let id = || string(a, "id").map(str::to_owned);
    let edit = match name {
        "conditional-format" => E::ConditionalFormat(match op {
            "delete" => RuleEdit::Delete {
                sheet_id,
                id: id()?,
            },
            "reorder" => RuleEdit::Reorder {
                sheet_id,
                ids: decode(&a["ids"])?,
            },
            _ => {
                let mut rule: ConditionalFormatRule = overlay(
                    ConditionalFormatRule {
                        id: String::new(),
                        ranges: vec![range],
                        priority: 1,
                        stop_if_true: false,
                        kind: CfRuleKind::Expression,
                        operator: None,
                        formulas: vec![],
                        dxf_id: None,
                        dxf: None,
                        thresholds: vec![],
                        colors: vec![],
                        show_value: true,
                    },
                    &a["rule"],
                )?;
                rule.ranges = vec![range];
                if a.get("priority").is_some() {
                    rule.priority = decode(&a["priority"])?
                }
                if a.get("id").is_some() {
                    rule.id = id()?
                }
                result["rule"] = json!(rule);
                RuleEdit::Upsert { sheet_id, rule }
            }
        }),
        "validation" => {
            if op == "delete" {
                E::Validation(ValidationEdit::Delete {
                    sheet_id,
                    id: id()?,
                })
            } else {
                let mut editor = ValidationEditor::open(book, sheet_id, range).map_err(bad)?;
                let r = &mut editor.rule;
                r.ranges = vec![range];
                if a.get("id").is_some() {
                    r.id = id()?
                }
                r.kind = decode(&variant(string(a, "kind")?))?;
                r.operator = a["operator"]
                    .as_str()
                    .map(|s| decode(&variant(s)))
                    .transpose()?;
                r.formula1 = decode(&a["formula1"])?;
                r.formula2 = decode(&a["formula2"])?;
                let mut fields = picked(a, "allow_blank show_dropdown show_input_message prompt_title prompt show_error_message error_title error");
                if let Some(s) = a["error_style"].as_str() {
                    fields["error_style"] = variant(s)
                }
                editor.rule = overlay(editor.rule.clone(), &fields)?;
                editor.save()
            }
        }
        "comment" => {
            let text = || string(a, "text").map(str::to_owned);
            let author = a["author"].as_str().unwrap_or("Local").to_owned();
            let person = PersonEntry {
                id: String::new(),
                display_name: author.clone(),
                user_id: None,
                provider_id: None,
            };
            let date_time = a["date_time"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let t = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let date =
                        format_excel_date((t / 86400 + 25569) as f64, false).unwrap_or_default();
                    format!(
                        "{date}T{:02}:{:02}:{:02}Z",
                        t / 3600 % 24,
                        t / 60 % 60,
                        t % 60
                    )
                });
            E::Comment(match op {
                "note" => CommentEdit::SetNote {
                    sheet_id,
                    note: LegacyComment {
                        coord,
                        author,
                        text: text()?,
                        visible: false,
                    },
                },
                "start" => CommentEdit::StartThread {
                    sheet_id,
                    coord,
                    person,
                    text: text()?,
                    date_time,
                },
                "reply" => CommentEdit::ReplyThread {
                    sheet_id,
                    parent_id: id()?,
                    person,
                    text: text()?,
                    date_time,
                },
                "edit" => CommentEdit::EditThread {
                    sheet_id,
                    id: id()?,
                    text: text()?,
                },
                "delete" if a["id"].is_null() => CommentEdit::DeleteNote { sheet_id, coord },
                "delete" => CommentEdit::DeleteThread {
                    sheet_id,
                    id: id()?,
                },
                _ => CommentEdit::SetThreadResolved {
                    sheet_id,
                    id: id()?,
                    resolved: op == "resolve",
                },
            })
        }
        "hyperlink" => E::Hyperlink(if op == "delete" {
            LinkEdit::Delete { sheet_id, range }
        } else {
            result["target"] = a["target"].clone();
            LinkEdit::Upsert {
                sheet_id,
                link: HyperlinkInfo {
                    range,
                    rel_id: None,
                    target: decode(&a["target"])?,
                    location: decode(&a["location"])?,
                    display: decode(&a["label"])?,
                    tooltip: decode(&a["tooltip"])?,
                },
            }
        }),
        _ => return Err(bad("invalid operation")),
    };
    Ok(vec![edit])
}

fn visual(
    wb: &XlsxWorkbook,
    tab: &SheetViewMeta,
    range: CellRange,
    name: &str,
    a: &Value,
) -> Result<Vec<XlsxEdit>> {
    let sheet_id = tab.sheet_id;
    let coord = range.start;
    let op = string(a, "op")?;
    let id = || string(a, "id").map(str::to_owned);
    let edit = match name {
        "chart" => {
            let anchor = || overlay(TwoCellAnchor::default(), &a["anchor"]);
            E::Chart(match op {
                "delete" => ChartEdit::Delete {
                    sheet_id,
                    id: id()?,
                },
                "move" => ChartEdit::Move {
                    sheet_id,
                    id: id()?,
                    anchor: anchor()?,
                },
                _ => {
                    let mut chart = if op == "update" {
                        let id = id()?;
                        wb.charts(sheet_id)?
                            .into_iter()
                            .find(|c| c.id == id)
                            .ok_or_else(|| bad("chart not found"))?
                    } else {
                        ChartInfo {
                            id: String::new(),
                            part_path: String::new(),
                            anchor: TwoCellAnchor {
                                to_col: 8,
                                to_row: 15,
                                ..Default::default()
                            },
                            kind: ChartKind::Col,
                            grouping: ChartGrouping::Clustered,
                            title: None,
                            legend: None,
                            category_axis_title: None,
                            value_axis_title: None,
                            empty_cells: EmptyCellsMode::Gap,
                            series: vec![],
                            is_3d_unsupported: false,
                            unsupported_plot: None,
                            external_source: None,
                        }
                    };
                    if let Some(t) = a["type"].as_str() {
                        chart.kind = decode(&variant(t))?
                    }
                    if a.get("anchor").is_some() {
                        chart.anchor = anchor()?
                    }
                    if let Some(series) = a["series"].as_array() {
                        chart.series = series
                            .iter()
                            .map(|s| overlay(ChartSeries::default(), s))
                            .collect::<Result<_>>()?
                    }
                    if let Some(opts) = a.get("options") {
                        chart = overlay(chart, opts)?
                    }
                    if op == "add" {
                        ChartEdit::Add { sheet_id, chart }
                    } else {
                        ChartEdit::Update { sheet_id, chart }
                    }
                }
            })
        }
        "sparkline" => {
            if op == "delete" {
                E::Sparkline(SparklineEdit::Delete { sheet_id, coord })
            } else {
                let src = SheetTarget::parse(string(a, "source")?, Some(&tab.name))?;
                let r = src.range;
                let n = range.cell_count();
                let by_row = n == u64::from(r.end.row - r.start.row + 1);
                if n > 1 && !by_row && n != u64::from(r.end.col - r.start.col + 1) {
                    return Err(bad("source count must match destination"));
                }
                let mut items = vec![];
                for row in range.start.row..=range.end.row {
                    for col in range.start.col..=range.end.col {
                        let mut sub = r;
                        if n > 1 {
                            if by_row {
                                sub.start.row += items.len() as u32;
                                sub.end.row = sub.start.row
                            } else {
                                sub.start.col += items.len() as u32;
                                sub.end.col = sub.start.col
                            }
                        }
                        let formula = format!(
                            "'{}'!{}",
                            src.sheet.replace('\'', "''"),
                            super::range_a1(sub)
                        );
                        items.push(SparklineItem {
                            coord: CellCoord { row, col },
                            formula,
                        });
                    }
                }
                let group = SparklineGroupInfo {
                    id: String::new(),
                    kind: decode(&variant(a["type"].as_str().unwrap_or("Line")))?,
                    items,
                    colors: Default::default(),
                    line_weight: 1.,
                    empty_cells: EmptyCellsMode::Gap,
                    markers: false,
                    high: false,
                    low: false,
                    first: false,
                    last: false,
                    negative: false,
                    display_axis: false,
                    display_hidden: false,
                    right_to_left: false,
                };
                E::Sparkline(SparklineEdit::Upsert {
                    sheet_id,
                    group: Box::new(overlay(group, &a["options"])?),
                })
            }
        }
        _ => return Err(bad("invalid operation")),
    };
    Ok(vec![edit])
}
