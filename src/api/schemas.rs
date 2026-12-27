use bitefoundry_mcp::McpToolDef;
use serde_json::{json, Value};

pub(super) fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn legacy() -> Vec<McpToolDef> {
    let path = json!({ "type": "string", "description": "Path to a .xlsx or .xlsm workbook" });
    let address = json!({
        "type": "string",
        "description": "Cell or range: \"/예산/A1:C11\", \"예산!B2\", \"'My Sheet'!A1\", or \"B11\" (first sheet)"
    });
    vec![
            McpToolDef::read_only(
                "xlsx_info",
                "Summarize an ISO/IEC 29500 workbook (.xlsx or .xlsm). Returns sheet dimensions, cell and formula counts, date1904 and signature flags. Use xlsx_list_sheets for tab order or xlsx_inspect for range layout.",
                schema(json!({ "path": path }), &["path"]),
            ),
            McpToolDef::read_only(
                "xlsx_list_sheets",
                "List tabs in order. Use xlsx_info for dimensions and counts.",
                schema(json!({ "path": path }), &["path"]),
            ),
            McpToolDef::read_only(
                "xlsx_get",
                "Read a cell or range. Returns each populated cell's address, typed value and formatted display; mode \"formulas\" also returns formulas",
                schema(
                    json!({
                        "path": path,
                        "address": address,
                        "mode": { "type": "string", "enum": ["values", "formulas"], "default": "values" }
                    }),
                    &["path", "address"],
                ),
            ),
            McpToolDef::destructive(
                "xlsx_set",
                "Set one cell in place or to output_path. Use formula:true with a string for formulas. Otherwise =... stays text and numeric or TRUE/FALSE strings become numbers or booleans. Returns edited and recalculated cells.",
                schema(
                    json!({
                        "path": path,
                        "address": address,
                        "value": { "type": ["string", "number", "boolean"] },
                        "formula": { "type": "boolean" },
                        "output_path": { "type": "string", "description": "Save the edited workbook here instead of overwriting path" },
                        "defer": { "type": "boolean", "description": "Skip recalculation: clear dependent results and recalculate on open" }
                    }),
                    &["path", "address", "value"],
                ),
            ).with_requires_confirm(false),
    ]
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Method {
    Get,
    Read,
    Write,
}
use Method::*;

// CLI spelling, HTTP method/access, description, fields. A trailing ? means optional.
// Workbook edits share path, output_path and the two engine options.
pub(crate) type Spec = (&'static str, Method, &'static str, &'static str);
pub(crate) const SPECS: &[Spec] = &[
    ("info", Get, "", "path"),
    ("list-sheets", Get, "", "path"),
    ("get", Get, "", "path address mode?"),
    ("set", Write, "", "path address value output_path?"),
    (
        "find",
        Read,
        "Find literal text in values (default) or formulas across one workbook, sheet or range. Returns cell addresses and byte spans. Use xlsx_search across indexed files or xlsx_replace to edit matches.",
        "path query scope? mode? case_sensitive? whole_cell? offset?",
    ),
    (
        "inspect",
        Get,
        "Inspect a range without changing it. Returns the top-left cell's style, merges, row heights, column widths, links, frozen panes, filters and protection. Use xlsx_get for cell values.",
        "path address",
    ),
    (
        "list-names",
        Get,
        "List defined names with their references and scopes. A sheet filter keeps global names and that tab's local names. Use xlsx_name to change a definition.",
        "path sheet? offset?",
    ),
    (
        "list-comments",
        Get,
        "List notes and threads by cell or range. Edit with xlsx_comment.",
        "path address? offset?",
    ),
    (
        "list-charts",
        Get,
        "List charts and sparkline groups across the workbook or on one named sheet. Use the returned chart IDs with xlsx_chart and cell addresses with xlsx_sparkline.",
        "path sheet? offset?",
    ),
    (
        "list-rules",
        Get,
        "Find conditional formatting and validation rules intersecting a cell or range. Use the returned IDs with xlsx_conditional_format or xlsx_validation. For fixed styles use xlsx_inspect.",
        "path address offset?",
    ),
    (
        "trace",
        Read,
        "Trace direct formula references for a cell or range. Choose precedents for inputs or dependents for formulas that use the selection. Returns sheet names and addresses, skipping hidden formulas.",
        "path address direction",
    ),
    (
        "errors",
        Get,
        "Locate cell errors and circular references across a workbook or on one sheet. Returns addresses, errors and available formula details. Use xlsx_trace to follow inputs or xlsx_recalc to refresh results.",
        "path sheet? offset?",
    ),
    (
        "functions",
        Read,
        "Look up function signatures and summaries by prefix, or supply path, address, draft and a character cursor for formula completion. Completion also returns the active argument and replacement start. Use one mode at a time.",
        "prefix? path? address? draft? cursor? offset?",
    ),
    (
        "page-preview",
        Read,
        "Preview print layout for a sheet, range or workbook before xlsx_print or xlsx_export. Returns page count, dimensions, headers, footers and layout warnings for a 1-based page (default 1).",
        "path scope? page?",
    ),
    (
        "search",
        Get,
        "Search the FTS5 index across workbooks for paths, cells and snippets. Use xlsx_find for one file.",
        "query dir? offset?",
    ),
    (
        "new",
        Write,
        "Create a blank workbook and return its path. Refuses overwrite.",
        "output_path",
    ),
    (
        "edit",
        Write,
        "Apply an atomic batch and return changes. Use op for the tool, action for its subcommand. For one cell use xlsx_set.",
        "edits confirm?",
    ),
    (
        "clear",
        Write,
        "Clear contents, formats or both from a range and return cell changes. Cells stay in place. To delete entire rows or columns use xlsx_rows or xlsx_columns.",
        "address kind",
    ),
    (
        "format",
        Write,
        "Apply a style patch to a range. Null clears a field and omitted fields stay unchanged. Returns cell count. Use xlsx_conditional_format for rule-based styles.",
        "address patch",
    ),
    (
        "copy",
        Write,
        "Overwrite a destination with a source range, even across sheets. Move and transpose each require mode all and cannot be combined. Returns the destination. Use xlsx_fill for series.",
        "address destination mode? transpose? move?",
    ),
    (
        "fill",
        Write,
        "Extend a series or repeat cells or formats along one axis on the same sheet. A numeric step needs a numeric seed. Returns the destination. Use xlsx_copy across sheets.",
        "address destination mode? step?",
    ),
    (
        "rows",
        Write,
        "Insert, delete, autofit, hide, show or group the rows spanned by a range. Use op=size with pt for height in points. Returns the address and changes. For column widths use xlsx_columns.",
        "address op pt?",
    ),
    (
        "columns",
        Write,
        "Insert, delete, autofit, hide, show or group the columns spanned by a range. Use op=size with width to resize. Returns the address and changes. For row heights use xlsx_rows.",
        "address op width?",
    ),
    (
        "merge",
        Write,
        "Merge a range, optionally centering its contents, or unmerge it. Returns the top-left anchor. Set confirm=true to allow losing data outside the anchor.",
        "address op confirm?",
    ),
    (
        "freeze",
        Write,
        "Keep rows above a cell, columns to its left or both visible while scrolling. Use mode none to unfreeze. Returns frozen row and column counts.",
        "address mode",
    ),
    (
        "sheet",
        Write,
        "Add, rename, duplicate, move, hide, show, color or delete a tab. Deleting a nonempty tab requires confirm=true. Returns sheet names. Use xlsx_clear to keep the tab.",
        "op sheet? name? index? color? confirm?",
    ),
    (
        "name",
        Write,
        "Define or replace a named reference with ref, or delete it by name. Scope defaults to workbook or can name an existing sheet. Returns the name. Check scope with xlsx_list_names.",
        "op name scope? ref?",
    ),
    (
        "sort",
        Write,
        "Reorder rows by 1-based column keys within a range. Set header=true to keep headings. Tables sort whole rows. Returns the address and changes. Use xlsx_filter to hide rows instead.",
        "address keys header? case_sensitive? owner?",
    ),
    (
        "filter",
        Write,
        "Enable, apply, reapply, clear or remove sheet or table filters. Apply requires columns with criteria. Returns the visible row count. Use xlsx_sort to reorder rows.",
        "address op columns? owner?",
    ),
    (
        "replace",
        Write,
        "Replace the first literal match in values or formulas, or set all=true for every match. Preview with xlsx_find. Returns edited cell count and skipped coordinates.",
        "query replacement scope? mode? case_sensitive? whole_cell? all?",
    ),
    (
        "conditional-format",
        Write,
        "Upsert a formatting rule for a range, delete by id or reorder by ids from xlsx_list_rules. Returns the rule on upsert. For fixed styles use xlsx_format.",
        "address op rule? id? priority? ids?",
    ),
    (
        "validation",
        Write,
        "Set input constraints and messages for a range. Upsert requires kind. Delete requires an id from xlsx_list_rules. Returns the address and changes. Use xlsx_conditional_format for visual cues.",
        "address op id? kind? operator? formula1? formula2? allow_blank? show_dropdown? show_input_message? prompt_title? prompt? show_error_message? error_style? error_title? error?",
    ),
    (
        "comment",
        Write,
        "Write a cell note or start, reply to, edit, resolve, reopen or delete a thread. Supply text for new messages and get thread IDs from xlsx_list_comments. Returns the address and changes.",
        "address op id? author? text? date_time?",
    ),
    (
        "hyperlink",
        Write,
        "Add or update a link on a range using a target or internal location, or delete the link. Returns the address without opening the link. Check links with xlsx_inspect.",
        "address op target? location? label? tooltip?",
    ),
    (
        "chart",
        Write,
        "Add a chart with series and an anchor, or update, move or delete by ID from xlsx_list_charts. Updates reject missing charts. Returns the output path and changes. Use xlsx_sparkline for in-cell charts.",
        "op sheet? id? type? series? anchor? options?",
    ),
    (
        "sparkline",
        Write,
        "Create or update in-cell charts from a source range, or delete by cell. Multiple destinations must match the source row or column count. Returns the address and changes. Use xlsx_chart for floating charts.",
        "address op source? type? options?",
    ),
    (
        "page-setup",
        Write,
        "Set or clear print area, margins, scaling, headers and page breaks on an existing sheet. Returns updated print settings. Check pagination with xlsx_page_preview.",
        "sheet area? titles? paper? margins? orientation? fit? breaks? scale? page_order? horizontal_centered? vertical_centered? grid_lines? headings? header? footer? clear?",
    ),
    (
        "protection",
        Write,
        "Set or clear protection for the workbook or a named sheet. New workbook protection locks structure by default. Returns the resulting permissions. Check locks with xlsx_inspect.",
        "scope op permissions?",
    ),
    (
        "recalc",
        Write,
        "Recalculate all formulas now, clear the pending recalculation flag and save in place or to output_path. Returns changed results. Use after edits with defer=true, then check xlsx_errors for formula failures.",
        "",
    ),
    (
        "import-csv",
        Write,
        "Import delimited text at a destination cell, overwriting cells, or use new:Sheet to add a tab. Accepts comma, semicolon or tab delimiters. Returns row and column counts.",
        "source_path destination? delimiter? columns?",
    ),
    (
        "export",
        Write,
        "Write one range or sheet as CSV, TSV or Markdown, or render pages as PDF or PNG. Requires a new output_path and refuses overwrite. Returns output and row or page count. Check layout with xlsx_page_preview.",
        "path format scope? output_path dpi? escape_formulas? values? include_hidden? first_row_header?",
    ),
    (
        "print",
        Write,
        "Submit one print job for a sheet, range or workbook. Requires confirm=true and consecutive 1-based pages if specified. Returns submission status and page count. Check page numbers with xlsx_page_preview first.",
        "path scope? pages? confirm",
    ),
    (
        "index",
        Write,
        "Refresh a directory's FTS5 index for xlsx_search. Returns file and error counts.",
        "dir",
    ),
];

pub(crate) fn is_edit(name: &str) -> bool {
    !matches!(name, "new" | "export" | "print" | "index" | "set")
}

// Build the short nested wire schemas.
fn fields(keys: &str, kind: &str) -> Value {
    let mut props = json!({});
    for k in keys.split_whitespace() {
        props[k] = if kind.is_empty() {
            json!({})
        } else {
            json!({"type":kind})
        };
    }
    schema(props, &[])
}

fn batch_items() -> Value {
    // Each edit is validated against its operation at runtime.
    let mut names = vec![];
    let mut props = json!({});
    for &(name, method, _, params) in SPECS {
        if method != Write || !batch_allowed(name) {
            continue;
        }
        names.push(name);
        for field in params.split_whitespace() {
            let k = field.trim_end_matches('?');
            if matches!(k, "path" | "output_path") {
                continue;
            }
            let key = if k == "op" { "action" } else { k };
            props[key] = if k == "value" {
                let scalar = |tags: &[&str], kind: &str| {
                    schema(
                        json!({"type":{"enum":tags},"value":{"type":kind}}),
                        &["type", "value"],
                    )
                };
                json!({"oneOf":[scalar(&["Text","Formula"],"string"),scalar(&["Number"],"number"),scalar(&["Bool"],"boolean"),schema(json!({"type":{"const":"Empty"}}), &["type"])]})
            } else {
                json!({})
            };
        }
    }
    props["op"] = json!({"type":"string","enum":names});
    schema(props, &["op"])
}

pub(crate) fn batch_allowed(name: &str) -> bool {
    name == "set" || is_edit(name) && !matches!(name, "edit" | "import-csv" | "recalc")
}

pub(super) fn property(name: &str, k: &str) -> Value {
    let choices = match (name, k) {
        ("find" | "replace", "mode") => "values formulas",
        ("trace", "direction") => "precedents dependents",
        ("clear", "kind") => "contents formats all",
        ("copy", "mode") => "all values formulas formats",
        ("fill", "mode") => "copy series formats without_formats",
        ("rows" | "columns", "op") => {
            "insert delete size autofit hide show group ungroup collapse expand"
        }
        ("merge", "op") => "merge center unmerge",
        ("freeze", "mode") => "row column cell none",
        ("sheet", "op") => "add rename delete duplicate move hide show color",
        ("filter", "op") => "enable apply reapply clear remove",
        ("conditional-format", "op") => "upsert delete reorder",
        ("comment", "op") => "note start reply edit resolve reopen delete",
        ("chart", "op") => "add update move delete",
        ("protection", "op") => "set clear",
        (_, "op") => "upsert delete",
        ("export", "format") => "pdf png csv tsv md",
        ("export", "values") => "display raw formulas",
        (_, "owner") => "worksheet table",
        (_, "error_style") => "stop warning information",
        (_, "page_order") => "down_then_over over_then_down",
        _ => "",
    };
    if !choices.is_empty() {
        return json!({"enum":choices.split_whitespace().collect::<Vec<_>>()});
    }
    let kind = match k {
        "color" | "header" | "footer" if name != "sort" => {
            return json!({"type":["string","null"]})
        }
        "offset" | "cursor" | "page" | "priority" | "index" | "paper" | "scale" => "integer",
        "dpi" | "pt" | "width" | "step" => "number",
        "strip_signatures" | "force_unprotect" | "case_sensitive" | "whole_cell" | "confirm"
        | "move" | "transpose" | "header" | "all" | "allow_blank" | "escape_formulas" | "defer"
        | "show_dropdown" | "show_input_message" | "show_error_message" | "horizontal_centered"
        | "vertical_centered" | "grid_lines" | "headings" | "clear" | "include_hidden"
        | "first_row_header" => "boolean",
        "keys" => {
            return json!({"type":"array","items":schema(json!({"column":{"type":"integer","minimum":1},"order":{"enum":["asc","desc"]}}),&["column","order"])})
        }
        "pages" => return json!({"type":"array","items":{"type":"integer"}}),
        "ids" => return json!({"type":"array","items":{"type":"string"}}),
        "columns" if name == "import-csv" => {
            return json!({"type":"array","items":{"enum":["auto","text","number","date"]}})
        }
        "edits"=>return json!({"type":"array","items":batch_items()}),
        "columns"=>return json!({"type":"array","items":fields("column rule values include_blank","")}),
        "series"=>return json!({"type":"array","items":fields("name name_formula categories_formula values_formula categories values color","")}),
        "patch"=>return fields("num_fmt font_name font_size_pt bold italic underline strike font_color fill_color border_left border_right border_top border_bottom border_outline border_inner horizontal vertical wrap_text indent text_rotation locked hidden",""),
        "rule"=>return fields("id priority stop_if_true kind operator formulas dxf_id dxf thresholds colors show_value",""),
        "anchor"=>return fields("from_col from_row from_col_off from_row_off to_col to_row to_col_off to_row_off","integer"),
        "options" if name=="chart"=>return fields("title legend grouping category_axis_title value_axis_title empty_cells",""),
        "options"=>return fields("colors line_weight empty_cells markers high low first last negative display_axis display_hidden right_to_left",""),
        "permissions"=>return fields("lock_structure lock_windows select_locked_cells select_unlocked_cells format_cells format_columns format_rows insert_columns delete_columns objects scenarios insert_rows delete_rows sort auto_filter","boolean"),
        "titles"|"breaks"=>return fields("rows columns","array"),
        "fit"=>{
            let mut fit = fields("width height","integer");
            fit["type"] = json!(["object","null"]);
            return fit
        }
        "margins"=>return fields("left right top bottom header footer","number"),
        _ => "string",
    };
    let mut prop = json!({"type":kind});
    let desc = match (name, k) {
        (_, "force_unprotect") => "Remove protection",
        (_, "strip_signatures") => "Drop signatures",
        ("new" | "export", "output_path") => "New file",
        (_, "output_path") => "Omit to overwrite",
        (_, "defer") => "Recalc on open",
        ("merge", "confirm") => "Allow data loss",
        ("sheet", "confirm") => "Delete nonempty tab",
        ("edit", "confirm") => "Allow lossy merges and tab deletion",
        ("print", "confirm") => "Send to printer",
        _ => return prop,
    };
    prop["description"] = json!(desc);
    prop
}

pub(crate) fn tools() -> Vec<McpToolDef> {
    let mut tools = legacy();
    for &(name, method, desc, fields) in &SPECS[4..] {
        let mut desc = desc.to_owned();
        let fields = if method == Write && is_edit(name) {
            if !matches!(name, "edit" | "recalc") {
                desc.push_str(
                    " Saves in place or to output_path. Set defer=true to recalculate on open.",
                );
            }
            let defer = if name == "recalc" { "" } else { " defer?" };
            format!("path {fields} output_path? strip_signatures? force_unprotect?{defer}")
        } else {
            fields.into()
        };
        let mut props = json!({});
        let mut required = vec![];
        for field in fields.split_whitespace() {
            let k = field.trim_end_matches('?');
            if k == field {
                required.push(k)
            }
            props[k] = property(name, k);
        }
        let id = format!("xlsx_{}", name.replace('-', "_"));
        let mut schema = schema(props, &required);
        if name == "functions" {
            schema["oneOf"] =
                json!([{"required":["prefix"]},{"required":["path","address","draft","cursor"]}])
        }
        tools.push(match method {
            Write if is_edit(name) || name == "print" => {
                McpToolDef::destructive(id, desc, schema).with_requires_confirm(name == "print")
            }
            Write => McpToolDef::write(id, desc, schema),
            Get | Read => McpToolDef::read_only(id, desc, schema),
        });
    }
    tools
}
