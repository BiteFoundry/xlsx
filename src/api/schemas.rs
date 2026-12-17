use bitefoundry_mcp::McpToolDef;
use serde_json::{json, Value};

fn schema(properties: Value, required: &[&str]) -> Value {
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
                "Workbook summary: sheets with dimensions, cell and formula counts, date1904 and digital-signature flags",
                schema(json!({ "path": path }), &["path"]),
            ),
            McpToolDef::read_only(
                "xlsx_list_sheets",
                "Worksheet names in tab order",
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
            McpToolDef::write(
                "xlsx_set",
                "Set one existing cell, recalculate dependent formulas, and save in place or to output_path. Strings that look like numbers or TRUE/FALSE are stored as numbers/booleans. Returns the edited cell and every recalculated cell (before/after)",
                schema(
                    json!({
                        "path": path,
                        "address": address,
                        "value": { "type": ["string", "number", "boolean"] },
                        "output_path": { "type": "string", "description": "Save the edited workbook here instead of overwriting path" },
                        "defer": { "type": "boolean", "description": "Skip recalculation: clear dependent results and recalculate on open" }
                    }),
                    &["path", "address", "value"],
                ),
            ),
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
        "Find matching text and byte spans.",
        "path query scope? mode? case_sensitive? whole_cell? offset?",
    ),
    (
        "inspect",
        Get,
        "Inspect styling, layout, links and protection.",
        "path address",
    ),
    (
        "list-names",
        Get,
        "List global or local defined names.",
        "path sheet? offset?",
    ),
    (
        "list-comments",
        Get,
        "List notes and threaded comments.",
        "path address? offset?",
    ),
    (
        "list-charts",
        Get,
        "List charts and sparklines.",
        "path sheet? offset?",
    ),
    (
        "list-rules",
        Get,
        "List intersecting formatting and validation rules.",
        "path address offset?",
    ),
    (
        "trace",
        Read,
        "Trace direct formula references.",
        "path address direction",
    ),
    (
        "errors",
        Get,
        "Inspect errors and circular references.",
        "path sheet? offset?",
    ),
    (
        "functions",
        Read,
        "Complete prefix or path/address/draft/character cursor.",
        "prefix? path? address? draft? cursor? offset?",
    ),
    (
        "page-preview",
        Read,
        "Preview one printed page without writing.",
        "path scope? page?",
    ),
    (
        "search",
        Get,
        "Search indexed workbooks.",
        "query dir? offset?",
    ),
    (
        "new",
        Write,
        "Create a blank workbook exclusively.",
        "output_path",
    ),
    (
        "edit",
        Write,
        "Apply atomic edits. Use op for tool, action for sub-operation.",
        "edits confirm?",
    ),
    (
        "clear",
        Write,
        "Clear contents, formats or both.",
        "address kind",
    ),
    ("format", Write, "Patch cell styles.", "address patch"),
    (
        "copy",
        Write,
        "Copy or move within this workbook.",
        "address destination mode? transpose? move?",
    ),
    (
        "fill",
        Write,
        "Extend a range along one axis.",
        "address destination mode? step?",
    ),
    ("rows", Write, "Edit worksheet rows.", "address op pt?"),
    (
        "columns",
        Write,
        "Edit worksheet columns.",
        "address op width?",
    ),
    (
        "merge",
        Write,
        "Merge or unmerge. Confirm data loss.",
        "address op confirm?",
    ),
    (
        "freeze",
        Write,
        "Freeze above or left of a cell.",
        "address mode",
    ),
    (
        "sheet",
        Write,
        "Manage sheets. Confirm nonempty deletion.",
        "op sheet? name? index? color? confirm?",
    ),
    (
        "name",
        Write,
        "Define or delete a named reference.",
        "op name scope? ref?",
    ),
    (
        "sort",
        Write,
        "Sort by one-based columns.",
        "address keys header? case_sensitive? owner?",
    ),
    (
        "filter",
        Write,
        "Manage worksheet filters.",
        "address op columns? owner?",
    ),
    (
        "replace",
        Write,
        "Replace the first or all matches.",
        "query replacement scope? mode? case_sensitive? whole_cell? all?",
    ),
    (
        "conditional-format",
        Write,
        "Manage formatting rules.",
        "address op rule? id? priority? ids?",
    ),
    (
        "validation",
        Write,
        "Manage validation rules.",
        "address op id? kind? operator? formula1? formula2? allow_blank? show_dropdown? show_input_message? prompt_title? prompt? show_error_message? error_style? error_title? error?",
    ),
    (
        "comment",
        Write,
        "Manage notes or threads.",
        "address op id? author? text? date_time?",
    ),
    (
        "hyperlink",
        Write,
        "Edit a link without opening it.",
        "address op target? location? label? tooltip?",
    ),
    (
        "chart",
        Write,
        "Manage a chart.",
        "op sheet? id? type? series? anchor? options?",
    ),
    (
        "sparkline",
        Write,
        "Manage miniature charts.",
        "address op source? type? options?",
    ),
    (
        "page-setup",
        Write,
        "Configure printed pages.",
        "sheet area? titles? paper? margins? orientation? fit? breaks? scale? page_order? horizontal_centered? vertical_centered? grid_lines? headings? header? footer? clear?",
    ),
    (
        "protection",
        Write,
        "Set or explicitly clear protection.",
        "scope op permissions?",
    ),
    ("recalc", Write, "Recalculate all formulas.", ""),
    (
        "import-csv",
        Write,
        "Import delimited text.",
        "source_path destination? delimiter? columns?",
    ),
    (
        "export",
        Write,
        "Export workbook data or pages.",
        "path format scope? output_path dpi? escape_formulas? values? include_hidden? first_row_header?",
    ),
    (
        "print",
        Write,
        "Submit one confirmed print job.",
        "path scope? pages? confirm",
    ),
    ("index", Write, "Index a directory.", "dir"),
];

pub(crate) fn is_edit(name: &str) -> bool {
    !matches!(name, "new" | "export" | "print" | "index" | "set")
}

// Build the short nested wire schemas once, also used by the batch catalog.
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
    let mut variants = vec![];
    for &(name, method, _, params) in SPECS {
        if method != Write || !batch_allowed(name) {
            continue;
        }
        let mut props = json!({"op":{"const":name}});
        let mut required = vec!["op"];
        for field in params.split_whitespace() {
            let k = field.trim_end_matches('?');
            if matches!(k, "path" | "output_path") {
                continue;
            }
            let key = if k == "op" { "action" } else { k };
            if k == field {
                required.push(key)
            }
            props[key] = if k == "value" {
                let scalar = |tags: &[&str], kind: &str| {
                    schema(
                        json!({"type":{"enum":tags},"value":{"type":kind}}),
                        &["type", "value"],
                    )
                };
                json!({"oneOf":[scalar(&["Text","Formula"],"string"),scalar(&["Number"],"number"),scalar(&["Bool"],"boolean"),schema(json!({"type":{"const":"Empty"}}), &["type"])]})
            } else {
                property(name, k)
            };
        }
        variants.push(schema(props, &required))
    }
    json!({"oneOf":variants})
}

pub(crate) fn batch_allowed(name: &str) -> bool {
    name == "set" || is_edit(name) && !matches!(name, "edit" | "import-csv" | "recalc")
}

fn property(name: &str, k: &str) -> Value {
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
    json!({"type":kind})
}

pub(crate) fn tools() -> Vec<McpToolDef> {
    let mut tools = legacy();
    for &(name, method, desc, fields) in &SPECS[4..] {
        let fields = if method == Write && is_edit(name) {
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
        tools.push(if method == Write {
            McpToolDef::write(id, desc, schema).with_requires_confirm(name == "print")
        } else {
            McpToolDef::read_only(id, desc, schema)
        });
    }
    tools
}
