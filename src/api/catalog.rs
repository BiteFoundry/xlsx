//! The MCP surface: seven tools, with every other operation in one catalog that drives request
//! validation and `xlsx_help`. CLI and HTTP `/api/*` keep using [`super::schemas`].

use super::{
    schemas::{property, schema},
    TOOLS,
};
use bitefoundry_mcp::{McpToolDef, OpCatalog, OpMode, OpSpec, ToolAnnotations};
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

pub(crate) static MCP_TOOLS: LazyLock<Vec<McpToolDef>> = LazyLock::new(tools);
pub(crate) static CATALOG: LazyLock<OpCatalog> =
    LazyLock::new(|| OpCatalog::new("xlsx", specs().collect()));

pub(crate) const INSTRUCTIONS: &str = "Work with .xlsx/.xlsm workbooks. Read cells with xlsx_get, \
look up anything else with xlsx_inspect, and change a workbook with one atomic xlsx_edit batch. \
Inspect op selection reads what the user has selected in an open Studio, and edit op goto shows \
them a range there. \
Call xlsx_help for the list of ops and xlsx_help {op, action} for a schema and a callable example. \
A failed edit leaves the file unchanged and reports the 0-based op_index at fault.";

// `@mode category` starts a section. Each row is: op, actions | params (? is optional) |
// summary ($ is the action) | example params, or a whole ops list. Actions listed together share
// the row.
const OPS: &str = r##"
@read workbook
info | | Sheet dimensions, cell and formula counts, date system and signature | {}
list_sheets | | Tab names in order | {}
list_names | sheet? offset? | Defined names; a sheet keeps global names and its own | {}
list_charts | sheet? offset? | Charts and sparkline groups with their ids | {}
page_preview | scope? page? pages? dpi? inline_image? grid? | Page count, size, header, footer and layout warnings before export or print; inline_image or grid shows the pages as PNG without writing a file | {"scope":"Budget","page":1,"inline_image":true}
selection | | What the user has selected in an open Studio, with its displayed values; coordinates are of the screen while dirty | {}
table list | offset? | $ tables with their ranges, columns and settings | {}
validate | | Check ZIP, XML, content types, relationships, sheets and merges, also of a file that does not open | {}
raw | part_path xpath? offset? limit? | XML of a package part, or of the elements an XPath selects | {"part_path":"xl/workbook.xml","xpath":"/x:workbook/x:sheets/x:sheet[1]"}
search | query offset? | Full-text search across the workbooks that the index op indexed | {"query":"revenue"}
@read cells
find | query scope? mode? case_sensitive? whole_cell? offset? | Find literal text in values or formulas | {"query":"Total","scope":"Budget"}
query | query sheet? header_row? limit? offset? | Rows or cells that meet a condition, by tab, row and column | {"query":"Budget!row[Amount > 1000 and Dept = \"Eng\"]"}
inspect | address | Top-left style, merges, sizes, links, panes, filters and protection of a range | {"address":"Budget!A1:C10"}
list_comments | address? offset? | Notes and threads with their ids | {}
list_rules | address offset? | Conditional formats and validation rules on a range, with their ids | {"address":"B2:B10"}
trace | address direction | Direct precedents or dependents of a range | {"address":"B11","direction":"precedents"}
errors | sheet? offset? | Cell errors and circular references | {}
audit | offset? | Errors, numbers shown as # or rounded, cut-off wrapped text, leftover placeholders, unnamed chart series and characters without a font | {}
functions | prefix? address? draft? cursor? offset? | Function signatures by prefix without path, or completion of a formula draft with path | {"prefix":"SUM"}
@batch cells
set | address value formula? | Write one cell | {"address":"Budget!B2","value":1500}
set_range | start rows parse_formulas? style_patch? | Write rows of values from a cell; strings stay text unless parse_formulas | {"start":"Budget!A1","rows":[["Region","Revenue","Margin"],["KR",1200,"=(B2-450)/B2"]],"parse_formulas":true,"style_patch":{"wrap_text":true}}
clear | address kind | Clear contents, formats or both; cells stay in place | {"address":"B2:B10","kind":"contents"}
replace | query replacement scope? mode? case_sensitive? whole_cell? all? | Replace the first literal match, or every match with all | {"query":"2025","replacement":"2026","all":true}
copy | address destination mode? transpose? move? | Copy or move a range, also across sheets | {"address":"A1:B2","destination":"Summary!A1","mode":"values"}
fill | address destination mode? step? | Extend a series or repeat cells along one axis | {"address":"A2","destination":"A3:A12","step":1}
sort | address keys header? case_sensitive? owner? | Sort rows by columns counted from 1 within the range | {"address":"A1:C10","keys":[{"column":2,"order":"desc"}],"header":true}
filter apply | address columns owner? | $ criteria, enabling the filter | {"address":"A1:C10","columns":[{"column":1,"values":["Rent"]}]}
filter enable,reapply,clear,remove | address owner? | $ filter | {"address":"A1:C10"}
hyperlink upsert | address target? location? label? tooltip? | $ a link to a target URL or an internal location | {"address":"A1","target":"https://example.com"}
hyperlink delete | address | $ links | {"address":"A1"}
comment note | address text author? | Write a plain $ | {"address":"B2","text":"Check this"}
comment start | address text author? date_time? | $ a thread | {"address":"B2","text":"Is this final?"}
comment reply | address id text author? date_time? | $ to a thread | {"address":"B2","id":"{THREAD-ID}","text":"Yes"}
comment edit | address id text | $ a message | {"address":"B2","id":"{THREAD-ID}","text":"Yes, final"}
comment resolve,reopen | address id | $ a thread | {"address":"B2","id":"{THREAD-ID}"}
comment delete | address id? | $ a thread by id, or the note without id | {"address":"B2"}
@batch layout
format | address patch | Apply a style patch | {"address":"A1:C1","patch":{"bold":true,"fill_color":"DDEBF7"}}
rows insert,delete,autofit,hide,show,group,ungroup,collapse,expand | address | $ rows | {"address":"A3:A4"}
rows size | address pt | $ rows in points | {"address":"A1","pt":24}
columns insert,delete,autofit,hide,show,group,ungroup,collapse,expand | address | $ columns | {"address":"C1:D1"}
columns size | address width | $ columns in characters | {"address":"B1","width":18}
merge merge,center | address confirm? | $ a range | {"address":"A1:C1"}
merge unmerge | address | $ a range | {"address":"A1:C1"}
freeze | address mode | Freeze rows above, columns left of, or both at a cell | {"address":"B2","mode":"cell"}
conditional_format upsert | address rule id? priority? | $ a rule | {"address":"B2:B10","rule":{"kind":"Expression","formulas":["B2>1000"],"dxf":{"font":{"bold":true}}}}
conditional_format delete | address id | $ a rule | {"address":"B2","id":"cf:1"}
conditional_format reorder | address ids | $ all rules of the sheet | {"address":"B2","ids":["cf:2","cf:1"]}
page_setup | sheet area? titles? paper? margins? orientation? fit? breaks? scale? page_order? horizontal_centered? vertical_centered? grid_lines? headings? header? footer? clear? | Print area, scaling, margins, headers and breaks | {"sheet":"Budget","orientation":"landscape","fit":{"width":1,"height":0}}
@batch structure
table add | name range sheet? columns? has_header? auto_filter? totals_row? totals_functions? style? | $ a table over a range | {"name":"Sales","range":"Budget!A1:B11","totals_row":true,"totals_functions":{"Revenue":"sum"},"style":"TableStyleMedium2"}
table update | name sheet? new_name? columns? has_header? auto_filter? totals_row? totals_functions? style? | $ a table; omitted fields stay | {"name":"Sales","new_name":"Sales2026","auto_filter":false}
table resize | name range sheet? | $ a table | {"name":"Sales","range":"A1:B20"}
table delete | name sheet? | $ a table; its cells stay and references to it become ranges | {"name":"Sales"}
shift_cells | address direction sheet? | Insert blank cells (right, down) or delete cells (left, up) and move the ones after them | {"address":"Budget!B2:B4","direction":"down"}
sheet add | name index? | $ a tab | {"name":"Q2"}
sheet rename | sheet? name | $ a tab | {"sheet":"Sheet1","name":"Budget"}
sheet duplicate | sheet? name index? | $ a tab | {"sheet":"Budget","name":"Copy"}
sheet delete | sheet? confirm? | $ a tab | {"sheet":"Old","confirm":true}
sheet move | sheet? index | $ a tab to a position counted from 1 | {"sheet":"Budget","index":1}
sheet hide,show | sheet? | $ a tab | {"sheet":"Budget"}
sheet color | sheet? color | Set the tab $; null clears it | {"sheet":"Budget","color":"00B050"}
name upsert | name ref scope? | $ a defined name | {"name":"Total","ref":"Budget!$B$11"}
name delete | name scope? | $ a defined name | {"name":"Total"}
validation upsert | address kind id? operator? formula1? formula2? allow_blank? show_dropdown? show_input_message? prompt_title? prompt? show_error_message? error_style? error_title? error? | $ an input rule | {"address":"B2:B10","kind":"whole","operator":"between","formula1":"1","formula2":"100"}
validation delete | address id | $ a rule | {"address":"B2","id":"dv:1"}
protection set | scope permissions? | $ protection of a sheet or the workbook | {"scope":"Budget"}
protection clear | scope | $ protection with force_unprotect | {"scope":"workbook"}
chart add | sheet? type? series? anchor? options? | $ a chart | {"sheet":"Budget","type":"col","series":[{"values_formula":"Budget!$B$2:$B$10"}]}
chart update | sheet? id type? series? anchor? options? | $ a chart | {"id":"CHART-ID","type":"line"}
chart move | sheet? id anchor | $ a chart | {"id":"CHART-ID","anchor":{"from_col":4,"from_row":1,"to_col":10,"to_row":16}}
chart delete | sheet? id | $ a chart | {"id":"CHART-ID"}
sparkline upsert | address source type? options? | $ in-cell charts | {"address":"E2","source":"B2:D2"}
sparkline delete | address | $ the sparkline of a cell | {"address":"E2"}
@batch package
add_part | parent_part part_path content_type rel_type bytes_base64 | Add a part and the relationship to it, whose rel_id is returned in added_parts | {"parent_part":"xl/worksheets/sheet1.xml","part_path":"xl/media/background1.png","content_type":"image/png","rel_type":"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image","bytes_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}
raw_set | part_path xpath action xml_fragment? attr_name? attr_value? attr_value_from_op? | Change the one element an XPath selects; the example gives a sheet a background image | [{"op":"add_part","params":{"parent_part":"xl/worksheets/sheet1.xml","part_path":"xl/media/background1.png","content_type":"image/png","rel_type":"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image","bytes_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}},{"op":"raw_set","params":{"part_path":"xl/worksheets/sheet1.xml","xpath":"/x:worksheet","action":"append","xml_fragment":"<picture/>"}},{"op":"raw_set","params":{"part_path":"xl/worksheets/sheet1.xml","xpath":"/x:worksheet/x:picture","action":"set_attr","attr_name":"r:id","attr_value_from_op":0}}]
@standalone files
import_csv | source_path destination? delimiter? columns? | Import delimited text at a cell, or into a new tab with new:Name | {"source_path":"data.csv","destination":"new:Import"}
recalc | | Recalculate every formula and clear the pending flag | {}
index | | Index the workbooks of dir for search | {}
goto | address | Show a range in the user's open Studio; the file is not touched | {"address":"'Q1 Sales'!B2:C3"}
"##;

const SAVE: &str = "path output_path? strip_signatures? force_unprotect? allow_macro_loss?";

/// The CLI and HTTP spelling of an op.
pub(crate) fn legacy_name(op: &str) -> String {
    op.replace('_', "-")
}

fn specs() -> impl Iterator<Item = OpSpec> {
    let mut mode = OpMode::ReadOnly;
    let mut category = "";
    OPS.trim().lines().flat_map(move |line| {
        if let Some((kind, name)) = line.strip_prefix('@').and_then(|s| s.split_once(' ')) {
            category = name;
            mode = match kind {
                "read" => OpMode::ReadOnly,
                "batch" => OpMode::BatchEdit,
                _ => OpMode::StandaloneEdit,
            };
            return vec![];
        }
        let cols: Vec<_> = line.splitn(4, '|').map(str::trim).collect();
        let [head, fields, summary, example] = cols[..] else {
            panic!("bad op row: {line}")
        };
        let example: Value = serde_json::from_str(example).expect("example params");
        let (op, actions) = head.split_once(' ').unwrap_or((head, ""));
        (actions.split(','))
            .map(|action| {
                let summary = summary.replace('$', action);
                let spec = OpSpec::new(
                    op,
                    category,
                    summary,
                    mode,
                    root(op, mode),
                    params(op, fields),
                    request(op, action, mode, &example),
                );
                match action {
                    "" => spec,
                    _ => spec.with_action(action),
                }
            })
            .collect()
    })
}

fn request(op: &str, action: &str, mode: OpMode, params: &Value) -> Value {
    if params.is_array() {
        return json!({ "path": "budget.xlsx", "ops": params });
    }
    let mut item = json!({ "op": op });
    if !action.is_empty() {
        item["action"] = json!(action);
    }
    if params != &json!({}) {
        item["params"] = params.clone();
    }
    match (op, mode) {
        ("search" | "functions", _) => item,
        ("index", _) => json!({ "dir": "workbooks", "ops": [item] }),
        ("protection", _) if action == "clear" => {
            json!({ "path": "budget.xlsx", "force_unprotect": true, "ops": [item] })
        }
        (_, OpMode::ReadOnly) => {
            item["path"] = json!("budget.xlsx");
            item
        }
        _ => json!({ "path": "budget.xlsx", "ops": [item] }),
    }
}

fn root(op: &str, mode: OpMode) -> Value {
    if op == "functions" {
        // `path` belongs to completion only, so the two modes exclude each other.
        return json!({
            "type": "object",
            "properties": { "path": described("", "path"), "params": { "type": "object" } },
            "additionalProperties": false,
            "required": ["params"],
            "oneOf": [
                {
                    "properties": { "params": { "required": ["prefix"] } },
                    "not": { "required": ["path"] }
                },
                {
                    "required": ["path"],
                    "properties": { "params": {
                        "required": ["address", "draft", "cursor"],
                        "not": { "required": ["prefix"] }
                    } }
                }
            ]
        });
    }
    let fields = match (op, mode) {
        ("search", _) => "dir?".into(),
        ("index", _) => "dir".into(),
        (_, OpMode::ReadOnly) => "path".into(),
        ("goto", _) => "path".into(),
        ("recalc", _) => SAVE.into(),
        _ => format!("{SAVE} defer?"),
    };
    object("edit", &fields)
}

fn params(op: &str, fields: &str) -> Value {
    let mut params = object(&legacy_name(op), fields);
    if op == "page_preview" {
        params["not"] = json!({ "required": ["page", "pages"] });
    }
    params
}

fn object(name: &str, fields: &str) -> Value {
    let mut props = Map::new();
    let mut required = vec![];
    for field in fields.split_whitespace() {
        let k = field.trim_end_matches('?');
        if k == field {
            required.push(k);
        }
        props.insert(k.into(), described(name, k));
    }
    schema(Value::Object(props), &required)
}

/// The object form of a `set` value for `types`, whose `value` has this type, or is absent.
fn tagged(types: &[&str], value: Option<&str>) -> Value {
    let mut props = Map::new();
    props.insert("type".into(), json!({ "enum": types }));
    let mut required = vec!["type"];
    if let Some(value) = value {
        props.insert("value".into(), json!({ "type": value }));
        required.push("value");
    }
    schema(Value::Object(props), &required)
}

/// The CLI schema of a field in portable form, with the notes an agent needs.
fn described(name: &str, k: &str) -> Value {
    let mut prop = match (name, k) {
        ("set", "value") => json!({ "anyOf": [
            { "type": "string" },
            { "type": "number" },
            { "type": "boolean" },
            tagged(&["Text", "Formula"], Some("string")),
            tagged(&["Number"], Some("number")),
            tagged(&["Bool"], Some("boolean")),
            tagged(&["Empty"], None)
        ] }),
        ("set", "formula") | (_, "allow_macro_loss" | "inline_image") => {
            json!({ "type": "boolean" })
        }
        (_, "grid") => json!({ "anyOf": [
            { "type": "string", "enum": ["auto"] },
            { "type": "integer", "minimum": 1 }
        ] }),
        ("raw" | "query", "offset" | "limit") | ("raw-set", "attr_value_from_op") => {
            json!({ "type": "integer", "minimum": 0 })
        }
        ("query", "header_row") => json!({ "type": "integer", "minimum": 1 }),
        ("raw-set", "action") => json!({ "enum": [
            "append", "prepend", "insert_before", "insert_after", "replace", "remove", "set_attr"
        ] }),
        ("shift-cells", "direction") => json!({ "enum": ["left", "up", "right", "down"] }),
        ("set-range", "rows") => json!({ "type": "array", "items": {
            "type": "array",
            "items": { "anyOf": [
                { "type": "string" },
                { "type": "number" },
                { "type": "boolean" },
                { "type": "null" }
            ] }
        } }),
        ("set-range", "style_patch") => property("format", "patch"),
        ("table", "columns") => json!({ "type": "array", "items": { "type": "string" } }),
        ("table", "totals_functions") => json!({ "type": "object" }),
        ("set-range", "parse_formulas")
        | ("table", "has_header" | "auto_filter" | "totals_row") => json!({ "type": "boolean" }),
        _ => property(name, k),
    };
    let note = match (name, k) {
        ("raw" | "raw-set", "xpath") => {
            "A path such as /x:worksheet/x:sheetData/x:row[2] or //x:c[@r='B2']; x is the \
             spreadsheet namespace. raw_set needs exactly one match"
        }
        ("raw", "offset" | "limit") => "In characters; continue from next_offset",
        ("raw-set", "attr_value_from_op") => {
            "Instead of attr_value: the 0-based index in ops of an earlier add_part, whose rel_id \
             is written"
        }
        ("raw-set", "xml_fragment") => "Needed by all actions but remove and set_attr",
        ("add-part", "parent_part") => "The part that gets the relationship",
        ("add-part", "part_path") => "Name in the package, not relative to parent_part",
        ("query", "query") => {
            "row[...] by column names or cell[...] by value, type, has, formula or bold, after an \
             optional Sheet1!. Operators: = != > >= < <= ~= (contains), and, or, parentheses"
        }
        ("query", "header_row") => "Row with the column names, found by itself when omitted",
        ("set-range", "start") => "Top-left cell such as Budget!A1",
        ("set-range", "rows") => "null empties a cell",
        ("set-range", "parse_formulas") => "Write strings that start with = as formulas",
        ("table", "range") => "With the header and totals rows",
        ("table", "columns") => "Names, taken from the header cells when omitted",
        ("table", "totals_functions") => "Column name to sum, average, count, min or max",
        ("table", "sheet") => "Tab of the table or of a range without a name",
        ("shift-cells", "sheet") => "Tab of an address without a name",
        ("set", "value") => {
            "A number, a boolean, or a string that is stored as text: \"42\" and \"=A1\" stay \
             text. An object states the type, such as {\"type\":\"Formula\",\"value\":\"A1*2\"}; \
             {\"type\":\"Empty\"} takes no value"
        }
        ("set", "formula") => "true writes the string value as a formula; a leading = is optional",
        ("format", "patch") => "null clears a field; omitted fields stay. Colors are RRGGBB",
        ("filter", "columns") => {
            "column counts from 1 within address; values lists the displayed texts to keep"
        }
        ("conditional-format", "rule") => {
            "kind: Expression, CellIs, DuplicateValues, UniqueValues, ColorScale or DataBar"
        }
        ("validation", "kind") => {
            "any, whole, decimal, list, date, time, textLength or custom (formula1 is the test)"
        }
        ("validation", "operator") => {
            "between, notBetween, equal, notEqual, lessThan, lessThanOrEqual, greaterThan or \
             greaterThanOrEqual"
        }
        ("chart", "type") => "col, bar, line, area, pie, doughnut or scatter",
        ("chart", "series") => "Formulas are references such as Budget!$B$2:$B$10",
        ("chart", "anchor") => "Drawing cells counted from 0",
        ("sparkline", "type") => "line, column or stacked",
        ("sheet", "name") => "New tab name",
        ("sheet" | "chart", "sheet") => "Tab name, the first tab when omitted",
        ("protection", "scope") => "workbook or a tab name",
        ("name", "scope") => "workbook (default) or a tab name",
        ("find" | "replace" | "page-preview", "scope") => {
            "A tab name or a range; the whole workbook when omitted for find and replace"
        }
        ("goto", "address") => {
            "Cell or range such as 'My Sheet'!A1; the tab on screen without a name"
        }
        ("sparkline", "address") | (_, "address") => {
            "Cell or range such as Budget!A1:C11 or 'My Sheet'!A1; the first tab without a name"
        }
        (_, "path") => "Path to a .xlsx or .xlsm workbook",
        (_, "dir") => "Directory of workbooks",
        (_, "allow_macro_loss") => "Allow saving .xlsm as .xlsx",
        ("page-preview", "pages") => "1-based pages in the order to show; not together with page",
        ("page-preview", "dpi") => "Image resolution, 150 by default",
        ("page-preview", "inline_image") => "Return each page as a PNG image",
        ("page-preview", "grid") => {
            "Return one contact sheet with this many columns; all pages unless page or pages is set"
        }
        _ => "",
    };
    if !note.is_empty() {
        prop["description"] = json!(note);
    }
    portable(prop)
}

/// Some clients reject an array-valued `type` or an `enum` without one.
fn portable(v: Value) -> Value {
    let map = match v {
        Value::Object(map) => map,
        Value::Array(items) => return items.into_iter().map(portable).collect(),
        _ => return v,
    };
    let mut map: Map<_, _> = map.into_iter().map(|(k, v)| (k, portable(v))).collect();
    if map.get("enum").is_some_and(Value::is_array) {
        map.entry("type").or_insert(json!("string"));
    }
    match map.remove("type") {
        Some(Value::Array(types)) => {
            let branch = |t: Value| {
                let mut b = if t == "object" {
                    map.clone()
                } else {
                    Map::new()
                };
                b.insert("type".into(), t);
                b
            };
            json!({ "anyOf": types.into_iter().map(branch).collect::<Vec<_>>() })
        }
        Some(t) => {
            map.insert("type".into(), t);
            Value::Object(map)
        }
        None => Value::Object(map),
    }
}

fn tools() -> Vec<McpToolDef> {
    let write = || ToolAnnotations::write().with_idempotent(false);
    let single = |name: &str| {
        let tool = TOOLS.iter().find(|t| t.name == name).expect("known tool");
        portable(tool.input_schema.clone())
    };
    let text = json!({ "type": "string" });
    let name = |mode: &[OpMode]| {
        let mut ops: Vec<&str> = vec![];
        for spec in CATALOG.specs().iter().filter(|s| mode.contains(&s.mode)) {
            if !ops.contains(&spec.op.as_str()) {
                ops.push(&spec.op);
            }
        }
        json!({ "type": "string", "enum": ops })
    };
    let mut inspect = object("", "path? dir?");
    inspect["properties"]["op"] = name(&[OpMode::ReadOnly]);
    inspect["properties"]["action"] = text.clone();
    inspect["properties"]["params"] = json!({ "type": "object" });
    inspect["required"] = json!(["op"]);
    let mut export = single("xlsx_export");
    for k in ["inline_image", "grid"] {
        export["properties"][k] = described("export", k);
    }
    let mut edit = object(
        "edit",
        &format!("dir? {} defer?", SAVE.replacen("path", "path?", 1)),
    );
    edit["properties"]["ops"] = json!({ "type": "array", "items": schema(
        json!({
            "op": name(&[OpMode::BatchEdit, OpMode::StandaloneEdit]),
            "action": text,
            "params": { "type": "object" }
        }),
        &["op"],
    ) });
    edit["required"] = json!(["ops"]);
    vec![
        McpToolDef::read_only(
            "xlsx_help",
            "List the ops of xlsx_inspect and xlsx_edit, or get the schema and a callable example of one op.",
            schema(json!({ "op": text, "action": text }), &[]),
        ),
        McpToolDef::read_only(
            "xlsx_get",
            "Read a cell or range: address, typed value and formatted display of each populated cell; mode formulas adds formulas. Continue a truncated read from next_address.",
            single("xlsx_get"),
        ),
        McpToolDef::read_only(
            "xlsx_inspect",
            "Look up anything but cell values without changing a file, e.g. {\"op\":\"find\",\"path\":\"budget.xlsx\",\"params\":{\"query\":\"Total\"}}. search takes dir instead of path. Get params from xlsx_help.",
            inspect,
        ),
        McpToolDef::write(
            "xlsx_new",
            "Create a blank workbook. Refuses to overwrite.",
            single("xlsx_new"),
        )
        .with_annotations(write()),
        McpToolDef::destructive(
            "xlsx_edit",
            "Change one workbook, in place or to output_path. All ops are saved together or not at all, e.g. {\"path\":\"budget.xlsx\",\"ops\":[{\"op\":\"set\",\"params\":{\"address\":\"B2\",\"value\":\"A1*2\",\"formula\":true}},{\"op\":\"rows\",\"action\":\"insert\",\"params\":{\"address\":\"A3\"}}]}. import_csv, recalc, goto and index (with dir, no path) must be the only op. Get actions and params from xlsx_help.",
            edit,
        )
        .with_requires_confirm(false),
        McpToolDef::write(
            "xlsx_export",
            "Write a range or sheet as CSV, TSV or Markdown, or render pages as PDF or PNG. grid saves one PNG contact sheet; inline_image also returns the PNG. Refuses to overwrite.",
            export,
        )
        .with_annotations(write()),
        McpToolDef::destructive(
            "xlsx_print",
            "Send one job to the default printer. Check pages first with xlsx_inspect op page_preview.",
            single("xlsx_print"),
        ),
    ]
}
