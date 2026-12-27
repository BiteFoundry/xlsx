//! Raw XML, validation, queries, ranges, tables and cell shifts, through the MCP tools.

use axum::{body::Body, http::Request};
use bitefoundry_mcp::{handle_json_line, tool_catalog, McpHandler};
use bitefoundry_xlsx::{
    CellCoord, CellRange, CellValue, ClearKind, EditValue, InputValue, XlsxEdit, XlsxWorkbook,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};
use tempfile::TempDir;
use tower::ServiceExt;
use xlsx_cli::{
    mcp::{self, XlsxMcp},
    ops::{OverwritePolicy, PathScope, WorkbookSession},
    serve,
};

const SHEET1: &str = "xl/worksheets/sheet1.xml";
const IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const CHART: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart";
const DRAWING: &str = "xl/drawings/drawing1.xml";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

struct Book {
    dir: TempDir,
}

impl Book {
    fn new() -> Self {
        let book = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        book.call("xlsx_new", json!({"output_path":"b.xlsx"}))
            .unwrap();
        book
    }
    fn with(ops: Value) -> Self {
        let book = Self::new();
        book.edit(ops, false);
        book
    }
    fn path(&self) -> PathBuf {
        self.dir.path().join("b.xlsx")
    }
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path()).unwrap()
    }
    fn sized(&self, max: usize, tool: &str, args: Value) -> Result<Value, Value> {
        let scope = PathScope::new(Some(self.dir.path())).unwrap();
        let handler = XlsxMcp::new(scope).with_max_output_chars(max);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let reply = runtime.block_on(handler.call_tool(tool, args)).unwrap();
        assert!(reply.is_error || reply.text.chars().count() <= max);
        let content = reply.structured_content.unwrap();
        if reply.is_error {
            return Err(content["error"].clone());
        }
        Ok(content)
    }
    fn call(&self, tool: &str, args: Value) -> Result<Value, Value> {
        self.sized(32_000, tool, args)
    }
    fn try_edit(&self, ops: Value, defer: bool) -> Result<Value, Value> {
        let mut args = json!({"path":"b.xlsx","ops":ops});
        if defer {
            args["defer"] = json!(true);
        }
        let before = self.bytes();
        let reply = self.call("xlsx_edit", args);
        assert!(
            reply.is_ok() || self.bytes() == before,
            "a failed batch wrote"
        );
        reply
    }
    #[track_caller]
    fn edit(&self, ops: Value, defer: bool) -> Value {
        self.try_edit(ops, defer).unwrap_or_else(|e| panic!("{e}"))
    }
    /// The message of a batch that fails at `at`.
    #[track_caller]
    fn fails(&self, ops: Value, defer: bool, at: usize) -> String {
        let e = self.try_edit(ops, defer).expect_err("has to fail");
        assert_eq!(e["op_index"], at, "defer {defer}: {e}");
        e["message"].as_str().unwrap().into()
    }
    fn inspect(&self, op: &str, params: Value) -> Result<Value, Value> {
        let args = json!({"op":op,"path":"b.xlsx","params":params});
        self.call("xlsx_inspect", args)
    }
    fn raw(&self, part: &str, xpath: &str) -> String {
        let raw = self.inspect("raw", json!({"part_path":part,"xpath":xpath}));
        raw.unwrap()["xml"].as_str().unwrap().into()
    }
    fn tables(&self) -> Value {
        let args = json!({"op":"table","action":"list","path":"b.xlsx"});
        self.call("xlsx_inspect", args).unwrap()["tables"].clone()
    }
    fn open(&self) -> XlsxWorkbook {
        let bytes = self.bytes();
        let report = bitefoundry_xlsx::validate(&bytes);
        assert!(report.valid, "{:?}", report.errors);
        XlsxWorkbook::from_bytes(bytes, Default::default()).unwrap()
    }
    /// The displayed values of Sheet1 cells, separated by `|`.
    fn shown(&self, cells: &str) -> String {
        shown(&self.open(), cells)
    }
    fn formula(&self, a1: &str) -> String {
        let cell = self.open().get_cell("Sheet1", at(a1)).unwrap();
        cell.formula.unwrap_or_default()
    }
    fn hidden_rows(&self) -> Vec<u32> {
        let sheet = self.open().view_meta().sheets.remove(0);
        sheet.hidden_rows.into_iter().collect()
    }
}

fn at(a1: &str) -> CellCoord {
    CellCoord::from_a1(a1).unwrap()
}
fn area(a1: &str) -> CellRange {
    CellRange::parse(a1).unwrap()
}
fn shown(wb: &XlsxWorkbook, cells: &str) -> String {
    let cells = cells.split(' ');
    let texts = cells.map(|a| wb.get_cell("Sheet1", at(a)).unwrap().display);
    texts.collect::<Vec<_>>().join("|")
}
fn op(op: &str, params: Value) -> Value {
    json!({"op":op,"params":params})
}
fn act(op: &str, action: &str, params: Value) -> Value {
    json!({"op":op,"action":action,"params":params})
}
fn set(a: &str, value: impl Into<Value>) -> Value {
    op("set", json!({"address":a,"value":value.into()}))
}
fn formula(a: &str, f: &str) -> Value {
    op("set", json!({"address":a,"value":f,"formula":true}))
}
fn range(start: &str, rows: Value) -> Value {
    op("set_range", json!({"start":start,"rows":rows}))
}
fn sort(address: &str, order: &str) -> Value {
    let keys = json!([{"column":1,"order":order}]);
    op("sort", json!({"address":address,"keys":keys}))
}
fn positive(address: &str) -> Value {
    let rule = json!({"address":address,"kind":"whole","operator":"greaterThan","formula1":"0"});
    act("validation", "upsert", rule)
}
fn raw_set(part: &str, xpath: &str, action: &str, more: Value) -> Value {
    let mut params = json!({"part_path":part,"xpath":xpath,"action":action});
    let more = more.as_object().unwrap().clone();
    params.as_object_mut().unwrap().extend(more);
    op("raw_set", params)
}
fn add_part(parent: &str, part: &str, kind: &str, rel: &str, base64: &str) -> Value {
    op(
        "add_part",
        json!({"parent_part":parent,"part_path":part,"content_type":kind,"rel_type":rel,"bytes_base64":base64}),
    )
}
fn background() -> [Value; 3] {
    [
        add_part(SHEET1, "xl/media/bg.png", "image/png", IMAGE, PNG),
        raw_set(
            SHEET1,
            "/x:worksheet",
            "append",
            json!({"xml_fragment":"<picture/>"}),
        ),
        raw_set(
            SHEET1,
            "/x:worksheet/x:picture",
            "set_attr",
            json!({"attr_name":"r:id","attr_value_from_op":0}),
        ),
    ]
}
/// Sheet1 with one hidden formula in A1, protected.
fn secret() -> Book {
    let book = Book::with(json!([
        formula("A1", "40+2"),
        formula("B1", "1+1"),
        op("format", json!({"address":"A1","patch":{"hidden":true}})),
    ]));
    book.edit(
        json!([act("protection", "set", json!({"scope":"Sheet1"}))]),
        false,
    );
    book
}

#[test]
fn raw_reads_parts_in_pages_and_never_a_hidden_formula() {
    let book = Book::with(json!([range("A1", json!([["a", "b"], ["c", "d"]]))]));
    let whole = book
        .inspect("raw", json!({"part_path":"xl/workbook.xml"}))
        .unwrap();
    let text = whole["xml"].as_str().unwrap();
    assert!(text.contains("Sheet1") && whole["next_offset"].is_null());

    // A small budget cuts the text, and next_offset leads through the rest.
    let (mut joined, mut offset, mut pages) = (String::new(), json!(0), 0);
    while !offset.is_null() {
        let params = json!({"part_path":"/xl/workbook.xml","offset":offset});
        let args = json!({"op":"raw","path":"b.xlsx","params":params});
        let page = book.sized(200, "xlsx_inspect", args).unwrap();
        joined += page["xml"].as_str().unwrap();
        offset = page["next_offset"].clone();
        pages += 1;
    }
    assert!(joined == text && pages > 1, "{pages}");
    let one = json!({"part_path":"xl/workbook.xml","offset":1,"limit":3});
    let one = book.inspect("raw", one).unwrap();
    assert_eq!(one["xml"], text[1..4]);
    assert_eq!(one["next_offset"], 4);
    assert!(book
        .inspect("raw", json!({"part_path":"xl/none.xml"}))
        .is_err());

    let book = secret();
    for xpath in [None, Some("//x:c[@r='A1']"), Some("//x:c[@r='A1']/x:f")] {
        let mut params = json!({"part_path":SHEET1,"limit":5});
        if let Some(xpath) = xpath {
            params["xpath"] = json!(xpath);
        }
        let e = book.inspect("raw", params).unwrap_err();
        assert!(!e.to_string().contains("40+2"), "{e}");
    }
    assert!(book.raw(SHEET1, "//x:c[@r='B1']").contains("1+1"));
}

#[test]
fn an_empty_raw_page_has_no_next_page() {
    let book = Book::new();
    let params = json!({"part_path":"xl/workbook.xml","offset":5,"limit":0});
    let page = book.inspect("raw", params.clone()).unwrap();
    assert!(page["xml"] == "" && page["next_offset"].is_null(), "{page}");
    assert!(page["total_chars"].as_u64().unwrap() > 5);
    // The smallest budget that holds the page is enough, and a smaller one is named.
    let fit = page.to_string().chars().count();
    let args = json!({"op":"raw","path":"b.xlsx","params":params});
    assert_eq!(book.sized(fit, "xlsx_inspect", args.clone()).unwrap(), page);
    let e = book.sized(fit - 1, "xlsx_inspect", args).unwrap_err();
    assert!(e.to_string().contains(&format!("min {fit} chars")), "{e}");
}

#[test]
fn stdout_of_the_stdio_server_is_only_json_rpc() {
    let book = Book::new();
    let mut server = Command::new(env!("CARGO_BIN_EXE_xlsx"))
        .args(["mcp", "--root"])
        .arg(book.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let write = |rows: Value, defer: bool| {
        let params = json!({"start":"A1","rows":rows,"parse_formulas":true});
        json!({"path":"b.xlsx","defer":defer,"ops":[op("set_range", params)]})
    };
    let calls = [
        ("xlsx_edit", write(json!([[2, "=A1*3"]]), true)),
        ("xlsx_edit", write(json!([[7]]), false)),
        ("xlsx_get", json!({"path":"b.xlsx","address":"B1"})),
    ];
    let mut stdin = server.stdin.take().unwrap();
    for (id, (tool, args)) in calls.iter().enumerate() {
        let params = json!({"name":tool,"arguments":args});
        let call = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params});
        writeln!(stdin, "{call}").unwrap();
    }
    drop(stdin);
    let out = server.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), calls.len(), "{text}");
    for (id, line) in lines.iter().enumerate() {
        let reply: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert!(reply["jsonrpc"] == "2.0" && reply["id"] == id, "{line}");
        assert!(reply["result"]["isError"] != true, "{line}");
    }
    assert_eq!(book.shown("A1 B1"), "7|21");
    assert_eq!(book.formula("B1"), "A1*3");
}

#[test]
fn validate_reports_what_does_not_open() {
    let book = Book::new();
    let validate = || book.inspect("validate", json!({})).unwrap();
    assert_eq!(validate(), json!({"valid":true,"errors":[]}));

    let good = book.bytes();
    fs::write(book.path(), &good[..good.len() / 2]).unwrap();
    let broken = validate();
    assert_eq!(broken["valid"], false);
    assert_eq!(broken["errors"][0]["code"], "invalid_zip", "{broken}");
    assert!(broken.get("warnings").is_none());
    assert!(book.inspect("info", json!({})).is_err());

    fs::write(book.path(), &good).unwrap();
    let drawing = json!({"xml_fragment":"<drawing r:id=\"rId99\"/>"});
    book.edit(
        json!([raw_set(SHEET1, "/x:worksheet", "append", drawing)]),
        true,
    );
    let broken = validate();
    assert_eq!(broken["errors"][0]["part"], SHEET1, "{broken}");
    assert!(broken["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("rId99"));

    for op in ["raw", "validate", "query"] {
        let params = match op {
            "raw" => json!({"part_path":SHEET1}),
            "query" => json!({"query":"cell[value>0]"}),
            _ => json!({}),
        };
        let args = json!({"op":op,"path":"../b.xlsx","params":params});
        let e = book.call("xlsx_inspect", args).unwrap_err();
        assert!(
            e["message"].as_str().unwrap().contains("outside --root"),
            "{e}"
        );
    }
}

#[test]
fn query_pages_in_tab_row_and_column_order() {
    let staff = json!([
        ["Name", "Salary", "Dept"],
        ["Kim", 6000, "Eng"],
        ["Lee", 4000, "Eng"],
        ["Park", 9000, "Ops"],
        ["Choi", 7000, "Eng"]
    ]);
    let book = Book::with(json!([
        range("A1", staff),
        act("sheet", "add", json!({"name":"Zed"})),
        act("sheet", "add", json!({"name":"Alpha"})),
        act("sheet", "move", json!({"sheet":"Zed","index":1})),
        range("Zed!B2", json!([[5, 6], [7, 8]])),
        range("Alpha!A1", json!([[9]])),
    ]));
    let query = |params: Value| book.inspect("query", params).unwrap();
    let places = |found: &Value| -> Vec<String> {
        let list = found["matches"].as_array().unwrap().iter();
        let place = |m: &Value| {
            format!(
                "{}!{}",
                m["sheet"].as_str().unwrap(),
                m["address"].as_str().unwrap()
            )
        };
        list.map(place).collect()
    };
    let eng = json!({"query":"Sheet1!row[Salary > 5000 and Dept = \"Eng\"]"});
    let eng = query(eng);
    assert_eq!(places(&eng), ["Sheet1!A2:C2", "Sheet1!A5:C5"]);
    assert_eq!(eng["matches"][0]["cells"][1]["display"], "6000");
    let small = json!({"query":"cell[value<10]","limit":2});
    let first = query(small.clone());
    assert_eq!(places(&first), ["Zed!B2", "Zed!C2"]);
    assert_eq!(
        (first["next_offset"].clone(), first["total"].clone()),
        (json!(2), json!(5))
    );
    let mut next = small.clone();
    next["offset"] = json!(4);
    let last = query(next);
    assert_eq!(places(&last), ["Alpha!A1"]);
    assert!(last["next_offset"].is_null());
    for (key, value) in [("limit", 0), ("offset", 99)] {
        let mut none = small.clone();
        none[key] = json!(value);
        let none = query(none);
        assert!(none["matches"] == json!([]) && none["next_offset"].is_null());
    }
    let one = query(json!({"query":"cell[value>0]","sheet":"Alpha"}));
    assert_eq!(places(&one), ["Alpha!A1"]);
    // The output budget pages by what it returned.
    let args = json!({"op":"query","path":"b.xlsx","params":{"query":"cell[value>0]"}});
    let cut = book.sized(400, "xlsx_inspect", args).unwrap();
    let count = cut["matches"].as_array().unwrap().len();
    assert!(count > 0 && cut["next_offset"] == count, "{cut}");

    let book = secret();
    let found = book
        .inspect("query", json!({"query":"cell[has=formula]"}))
        .unwrap();
    assert_eq!(places(&found), ["Sheet1!B1"]);
    let found = book
        .inspect("query", json!({"query":"cell[value=42]"}))
        .unwrap();
    assert_eq!(places(&found), ["Sheet1!A1"]);
    assert!(!found.to_string().contains("40+2"));
}

#[test]
fn an_added_part_is_linked_by_the_op_that_added_it() {
    for defer in [false, true] {
        let book = Book::with(json!([set("A1", 1)]));
        let [add, append, link] = background();
        // Ops around it that expand to no edit, or to several, do not shift the reference.
        let mut late = link.clone();
        late["params"]["attr_value_from_op"] = json!(2);
        let done = book.edit(
            json!([
                act("merge", "center", json!({"address":"C1:D1"})),
                act("filter", "remove", json!({"address":"A1:B2"})),
                add,
                append,
                op(
                    "copy",
                    json!({"address":"A1","destination":"A2","mode":"values"})
                ),
                late,
                op(
                    "copy",
                    json!({"address":"A2","destination":"A3","mode":"values"})
                ),
            ]),
            defer,
        );
        let part = &done["added_parts"][0];
        assert_eq!(part["part_path"], "xl/media/bg.png", "{done}");
        let id = part["rel_id"].as_str().unwrap();
        assert!(book.raw(SHEET1, "//x:picture").contains(id));
        assert_eq!(book.shown("A2 A3"), "1|1");
    }

    let book = Book::with(json!([set("A1", 1)]));
    let [add, append, link] = background();
    let broken = |mut add: Value, key: &str, value: &str| {
        add["params"][key] = json!(value);
        add
    };
    let base64 = broken(add.clone(), "bytes_base64", "not base64!");
    assert!(book
        .fails(json!([set("A1", 2), base64]), false, 1)
        .contains("base64"));
    // "<a><b></a>"
    let xml = broken(add.clone(), "content_type", "application/xml");
    let xml = broken(xml, "bytes_base64", "PGE+PGI+PC9hPg==");
    book.fails(json!([set("A1", 2), xml]), false, 1);
    let mut early = link.clone();
    early["params"]["attr_value_from_op"] = json!(1);
    for ops in [
        json!([append, link]),
        json!([add, append, early]),
        json!([add, append, link, set("Missing!A1", 1)]),
    ] {
        let last = ops.as_array().unwrap().len() - 1;
        book.fails(ops, false, last);
    }
    assert!(book.try_edit(json!([add, append, link]), false).is_ok());

    // Protection covers the parts of the sheet.
    let locked = secret();
    locked.fails(json!([append]), false, 0);
    locked.fails(json!([add]), false, 0);
}

#[test]
fn a_recreated_chart_does_not_revive_a_deleted_part() {
    let chart = act(
        "chart",
        "add",
        json!({"type":"col","series":[{"values_formula":"Sheet1!$A$1:$A$3"}]}),
    );
    let book = Book::with(json!([range("A1", json!([[1], [2], [3]])), chart, chart]));
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let raw = |part: &str, xpath: Option<&str>| {
        let wb = book.open();
        wb.raw_xml(part, xpath, None, None).unwrap().xml
    };
    let part = STANDARD.encode(raw("xl/charts/chart1.xml", None));
    let anchor = raw(DRAWING, Some("/xdr:wsDr/xdr:twoCellAnchor[1]"));
    let kind = "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";
    let link = raw_set(
        DRAWING,
        "(//c:chart)[3]",
        "set_attr",
        json!({"attr_name":"r:id","attr_value_from_op":0}),
    );
    let mut ops = vec![
        add_part(DRAWING, "xl/charts/chart3.xml", kind, CHART, &part),
        raw_set(
            DRAWING,
            "/xdr:wsDr",
            "append",
            json!({"xml_fragment":anchor}),
        ),
        link.clone(),
    ];
    let before = book.bytes();
    book.edit(json!(ops), false);
    let charts = book.open().charts(1).unwrap();
    let third = charts
        .iter()
        .find(|c| c.part_path.ends_with("chart3.xml"))
        .unwrap();
    ops.push(act("chart", "delete", json!({"id":third.id})));
    ops.push(chart);
    ops.push(link);
    fs::write(book.path(), before).unwrap();
    let message = book.fails(json!(ops), false, 5);
    assert!(message.contains("deleted"), "{message}");
}

#[test]
fn set_range_keeps_strings_unless_asked() {
    for defer in [false, true] {
        let rows = json!([["0012", "+12", "TRUE", "=1+1", 5, true, null]]);
        let book = Book::with(json!([set("G1", "gone")]));
        book.edit(
            json!([op(
                "set_range",
                json!({"start":"Sheet1!A1","rows":rows,"style_patch":{"bold":true,"fill_color":"DDEBF7"}})
            )]),
            defer,
        );
        let wb = book.open();
        let values: Vec<_> = "A1 B1 C1 D1 E1 F1 G1"
            .split(' ')
            .map(|a| wb.get_cell("Sheet1", at(a)).unwrap().value)
            .collect();
        let text = |s: &str| CellValue::Text(s.into());
        assert_eq!(
            values,
            [
                text("0012"),
                text("+12"),
                text("TRUE"),
                text("=1+1"),
                CellValue::Number(5.),
                CellValue::Bool(true),
                CellValue::Empty
            ]
        );
        assert!(wb.cell_style("Sheet1", at("D1")).unwrap().font.bold);
        let rows = json!([[2, "=A2*10"], ["=text", "x"]]);
        let write = op(
            "set_range",
            json!({"start":"A2","rows":rows,"parse_formulas":true}),
        );
        book.edit(json!([write]), defer);
        assert_eq!(book.formula("B2"), "A2*10");
        assert_eq!(book.shown("B2"), if defer { "" } else { "20" });
    }
    let book = Book::new();
    let bad = json!([set("A1", 1), range("A1", json!([[{"a":1}]]))]);
    assert_eq!(book.try_edit(bad, false).unwrap_err()["op_index"], 1);
    assert!(book
        .fails(json!([range("A1:B2", json!([[1]]))]), false, 0)
        .contains("single cell"));
    // The op is named by its own position, not by the cells it writes.
    let locked = secret();
    let rows = json!([[1, 2], [3, 4]]);
    let ops = json!([
        op("set_range", json!({"start":"A1","rows":rows})),
        sort("A1:B2", "asc")
    ]);
    for defer in [false, true] {
        locked.fails(ops.clone(), defer, 0);
    }
}

#[test]
fn a_sort_moves_inputs_to_where_they_are_validated() {
    for defer in [false, true] {
        let book = Book::with(json!([positive("A1:A2")]));
        for (order, cell) in [("desc", "A2"), ("asc", "A1")] {
            let write = range("A1", json!([[1], [-1]]));
            // Ops planned between the two do not validate the inputs early either.
            for middle in [
                vec![],
                vec![
                    set("C9", 1),
                    act("rows", "size", json!({"address":"A9","pt":20})),
                ],
            ] {
                let ops = [vec![write.clone()], middle, vec![sort("A1:A2", order)]].concat();
                let message = book.fails(json!(ops), defer, 0);
                assert!(message.contains(&format!("Sheet1!{cell}")), "{message}");
            }
        }
        for middle in [
            vec![],
            vec![act("rows", "size", json!({"address":"A9","pt":20}))],
        ] {
            let book = Book::with(json!([positive("A2:A3")]));
            let write = range("A1", json!([[1], [-1], [2]]));
            let last = op("format", json!({"address":"A1","patch":{"bold":true}}));
            let ops = [vec![write], middle, vec![sort("A1:A3", "asc"), last]].concat();
            book.edit(json!(ops), defer);
            assert_eq!(book.shown("A1 A2 A3"), "-1|1|2");
        }
    }
}

fn copy(from: &str, to: &str) -> Value {
    op(
        "copy",
        json!({"address":from,"destination":to,"mode":"values"}),
    )
}
/// `set_range` of formulas.
fn formulas(start: &str, rows: Value) -> Value {
    op(
        "set_range",
        json!({"start":start,"rows":rows,"parse_formulas":true}),
    )
}

#[test]
fn ops_that_read_results_do_not_validate_inputs_before_a_sort() {
    let readers = [
        (copy("F5", "G5"), "42|42"),
        (
            op(
                "replace",
                json!({"query":"42","replacement":"43","all":true}),
            ),
            "43|",
        ),
        (
            act("columns", "autofit", json!({"address":"Sheet1!F1"})),
            "42|",
        ),
        (
            op(
                "fill",
                json!({"address":"F5","destination":"F5:G5","mode":"copy"}),
            ),
            "42|42",
        ),
    ];
    for defer in [false, true] {
        for (reader, cells) in &readers {
            let book = Book::with(json!([positive("A2:A3"), set("F5", 42)]));
            let write = range("A1", json!([[1], [-1], [2]]));
            book.edit(json!([write, reader, sort("A1:A3", "asc")]), defer);
            assert_eq!(book.shown("A1 A2 A3"), "-1|1|2", "{defer} {reader}");
            assert_eq!(book.shown("F5 G5"), *cells, "{defer} {reader}");
            // The rule still holds where the sort leaves the inputs.
            let message = book.fails(
                json!([set("C1", 1), write, reader, sort("A1:A3", "desc")]),
                defer,
                1,
            );
            assert!(message.contains("Sheet1!A3"), "{message}");
            book.fails(json!([set("C1", 1), write, reader]), defer, 1);
        }
    }
    // The results it reads are those of the batch so far.
    let book = Book::with(json!([
        positive("A2:A3"),
        set("F5", 42),
        formula("F6", "F5*2")
    ]));
    let write = range("A1", json!([[1], [-1], [2]]));
    let ops = json!([set("F5", 50), write, copy("F6", "G6"), sort("A1:A3", "asc")]);
    let message = book.fails(ops.clone(), true, 2);
    assert!(message.contains("not calculated yet"), "{message}");
    book.edit(ops, false);
    assert_eq!(book.shown("A1 A2 A3 F6 G6"), "-1|1|2|100|100");
    assert_eq!(book.formula("G6"), "");
}

#[test]
fn a_formula_may_name_a_table_a_later_op_adds() {
    let base = || {
        Book::with(json!([
            range("A1", json!([["Item", "Price"], ["a", 4], ["b", 6]])),
            set("F5", 42)
        ]))
    };
    let total = formulas("D1", json!([["=SUM(Sales[Price])"]]));
    let add = act("table", "add", json!({"name":"Sales","range":"A1:B3"}));
    for middle in [vec![], vec![copy("F5", "G5")]] {
        let book = base();
        let ops = [vec![total.clone()], middle, vec![add.clone()]].concat();
        book.edit(json!(ops), false);
        assert_eq!(book.shown("D1"), "10");
        assert!(!book.open().full_calc_on_load());
    }
    // Without the table, or when read before it, the formula is what fails.
    let book = base();
    let size = act("rows", "size", json!({"address":"A9","pt":20}));
    book.fails(json!([set("F1", 1), total, size]), false, 1);
    book.fails(
        json!([set("F1", 1), total, copy("D1", "E1"), add]),
        false,
        1,
    );
}

#[test]
fn a_copy_before_a_sort_reads_the_spills_of_the_batch() {
    let write = |f: &str| {
        let rows = json!([[1, null, null, f], [-1], [2]]);
        formulas("A1", rows)
    };
    for f in ["=SEQUENCE(1,2,10)", "={10,11}"] {
        for protected in [false, true] {
            let base = || {
                let book = Book::with(json!([
                    positive("A2:A3"),
                    set("F5", 42),
                    set("G5", 99),
                    op(
                        "format",
                        json!({"address":"A1:G5","patch":{"locked":false}})
                    )
                ]));
                if protected {
                    let set = json!({"scope":"Sheet1","permissions":{"sort":false}});
                    book.edit(json!([act("protection", "set", set)]), false);
                }
                book
            };
            for (from, defer, value) in
                [("E1", false, "11"), ("F5", false, "42"), ("F5", true, "42")]
            {
                let label = format!("{f} {protected} {from} {defer}");
                let book = base();
                let ops = json!([write(f), copy(from, "G5"), sort("A1:A3", "asc")]);
                book.edit(ops, defer);
                assert_eq!(book.shown("A1 A2 A3"), "-1|1|2", "{label}");
                assert_eq!(book.shown("G5"), value, "{label}");
                if !defer {
                    assert_eq!(book.shown("D1 E1"), "10|11", "{label}");
                }
            }
            // How far it spills is not known before it is calculated.
            let ops = json!([write(f), copy("E1", "G5"), sort("A1:A3", "asc")]);
            let message = base().fails(ops, true, 1);
            assert!(message.contains("not calculated yet"), "{message}");
        }
    }
}

#[test]
fn a_copy_reads_results_a_formula_without_its_table_does_not_reach() {
    let base = || {
        Book::with(json!([
            range("A1", json!([["Price"], [4], [6]])),
            set("B5", 1),
            formula("F5", "2*21"),
            formula("F6", "B5*2"),
            formula("F7", "IFERROR(D1,0)"),
            formula("F8", "F7+1"),
            formula("F9", "INDIRECT(\"D\"&1)")
        ]))
    };
    let total = formulas("D1", json!([["=SUM(Sales[Price])"]]));
    let add = act("table", "add", json!({"name":"Sales","range":"A1:A3"}));
    let book = base();
    book.edit(json!([total, copy("F5", "G5"), add]), false);
    assert_eq!(book.shown("D1 F5 G5 F8"), "10|42|42|11");
    assert_eq!(book.formula("G5"), "");
    assert!(!book.open().full_calc_on_load());
    // What reads the formula, even through another one, is not known yet.
    for from in ["D1", "F7", "F8", "F9", "F5:F8"] {
        let message = base().fails(json!([total, copy(from, "H1"), add]), false, 0);
        assert!(message.contains("Sheet1!D1"), "{from}: {message}");
    }
    // An input written before it is calculated; the result of one written after is not copied stale.
    let book = base();
    book.edit(json!([set("B5", 7), total, copy("F6", "G6"), add]), false);
    assert_eq!(book.shown("F6 G6"), "14|14");
    let ops = json!([total, set("B5", 7), copy("F6", "G6"), add]);
    base().fails(ops, false, 0);
    // Nor is a cell that a formula next to it can still spill into.
    let spill = formulas("D1", json!([["=SEQUENCE(1,2,10)"], ["=SUM(Sales[Price])"]]));
    base().fails(json!([spill, copy("E1", "G5"), add]), false, 0);
    let book = base();
    book.edit(json!([spill, copy("F5", "G5"), add]), false);
    assert_eq!(book.shown("D1 E1 D2 G5"), "10|11|10|42");
}

#[test]
fn a_spill_is_not_copied_blank_after_a_sort_by_a_formula() {
    let base = || {
        Book::with(json!([
            range("A1", json!([["Price"], [4], [6]])),
            formula("B2", "A2*2"),
            formula("B3", "A3*2"),
            range("F5", json!([[42, 99]]))
        ]))
    };
    let first = formulas("D1", json!([["=SUM(Sales[Price])"], ["=SEQUENCE(1,2,10)"]]));
    let mut by_result = sort("A2:B3", "asc");
    by_result["params"]["keys"][0]["column"] = json!(2);
    let add = act("table", "add", json!({"name":"Sales","range":"A1:A3"}));
    let ops = |from| json!([first, set("A2", 9), by_result, copy(from, "G5"), add]);
    base().fails(ops("E2"), false, 0);
    let book = base();
    book.edit(ops("F5"), false);
    assert_eq!(book.shown("A2 A3 D1 E2 G5"), "6|9|15|11|42");
}

/// Protects Sheet1, but for sorting, with A1:G6 unlocked and the formulas of `hidden` hidden.
fn hide(book: &Book, hidden: &str) {
    let format = |a: &str, patch: Value| op("format", json!({"address":a,"patch":patch}));
    let set = json!({"scope":"Sheet1","permissions":{"sort":false}});
    book.edit(
        json!([
            format("A1:G6", json!({"locked":false})),
            format(hidden, json!({"hidden":true})),
            act("protection", "set", set)
        ]),
        false,
    );
}

/// A2:B3 sorted by the formulas in B, after A2 changes and between formulas that need a table
/// and the op that adds it. `from` is copied to G5 after the sort.
fn sorted_by_result(first: Value, from: &str) -> Value {
    let mut by_result = sort("A2:B3", "asc");
    by_result["params"]["keys"][0]["column"] = json!(2);
    let add = act("table", "add", json!({"name":"Sales","range":"A1:A3"}));
    json!([first, set("A2", 9), by_result, copy(from, "G5"), add])
}

#[test]
fn a_blank_cell_formatted_hidden_holds_no_formula() {
    // It does not stop a spill that is still to be calculated.
    for f in ["=SEQUENCE(1,3,10)", "={10,11,12}"] {
        let book = Book::with(json!([set("G5", 99)]));
        hide(&book, "E1");
        let ops = json!([formulas("D1", json!([[f]])), copy("F1", "G5")]);
        let message = book.fails(ops, true, 1);
        assert!(message.contains("not calculated yet"), "{message}");
    }
    // Nor does it wait for a result, unlike a hidden formula without one.
    for first in [set("F5", 42), formula("F5", "2*21")] {
        let base = || {
            let prices = range("A1", json!([["Price"], [4], [6]]));
            let old = range("G5", json!([[99], [98]]));
            let book = Book::with(json!([prices, first, old]));
            hide(&book, "F5:F6");
            book
        };
        let book = base();
        book.edit(json!([copy("F5:F6", "G5")]), false);
        assert_eq!(book.shown("F5 G5 G6"), "42|42|");
        let total = formulas("F6", json!([["=SUM(Sales[Price])"]]));
        let add = act("table", "add", json!({"name":"Sales","range":"A1:A3"}));
        let message = base().fails(json!([total, copy("F5:F6", "G5"), add]), false, 0);
        assert!(message.contains("Sheet1!F6"), "{message}");
    }
}

#[test]
fn a_hidden_spill_is_not_copied_blank_after_a_sort_by_a_formula() {
    for f in ["=SEQUENCE(1,2,10)", "={10,11}"] {
        let base = || {
            let book = Book::with(json!([
                range("A1", json!([["Price"], [4], [6]])),
                formula("B2", "A2*2"),
                formula("B3", "A3*2"),
                range("F5", json!([[42, 99]]))
            ]));
            hide(&book, "D2");
            book
        };
        let first = formulas("D1", json!([["=SUM(Sales[Price])"], [f]]));
        let message = base().fails(sorted_by_result(first.clone(), "E2"), false, 0);
        assert!(message.contains("Sheet1!D1"), "{message}");
        let book = base();
        book.edit(sorted_by_result(first, "F5"), false);
        assert_eq!(book.shown("A2 A3 D1 E2 G5"), "6|9|15|11|42");
        let d2 = book.open().get_cell("Sheet1", at("D2")).unwrap();
        assert!(d2.formula_hidden && d2.formula.is_none());
    }
}

#[test]
fn a_sort_by_a_formula_leaves_only_what_the_edits_reach_unknown() {
    let base = |protected: bool| {
        let book = Book::with(json!([
            range("A1", json!([["Price"], [4], [6]])),
            formula("B2", "A2*2"),
            formula("B3", "A3*2"),
            formula("F5", "2*21"),
            set("G5", 99),
            formula("H1", "A2*10"),
            formula("H2", "A3*10"),
            formula("H3", "H1+1"),
            formula("H4", "INDIRECT(\"A\"&2)"),
            formula("H5", "SUM(A2:A3)"),
            formula("H6", "SEQUENCE(1,2,A3)")
        ]));
        if protected {
            hide(&book, "F5:H6");
        }
        book
    };
    let total = formulas("D1", json!([["=SUM(Sales[Price])"]]));
    for protected in [false, true] {
        let book = base(protected);
        book.edit(sorted_by_result(total.clone(), "F5"), false);
        assert_eq!(book.shown("A2 A3 D1 G5 H1"), "6|9|15|42|60");
        assert!(!book.open().full_calc_on_load());
        // Reached by the edit of A2, by the sort alone or through another formula.
        for from in ["H1", "H2", "H3", "H4", "H5", "I6", "B2", "D1"] {
            let ops = sorted_by_result(total.clone(), from);
            let message = base(protected).fails(ops, false, 0);
            assert!(message.contains("Sheet1!D1"), "{from}: {message}");
        }
    }
}

#[test]
fn extension_rules_wait_for_the_sort_too() {
    let rule = "<extLst><ext uri=\"{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}\" \
        xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\">\
        <x14:dataValidations count=\"1\" \
        xmlns:xm=\"http://schemas.microsoft.com/office/excel/2006/main\">\
        <x14:dataValidation type=\"whole\" operator=\"greaterThan\" showErrorMessage=\"1\">\
        <x14:formula1><xm:f>0</xm:f></x14:formula1><xm:sqref>A2:A3</xm:sqref>\
        </x14:dataValidation></x14:dataValidations></ext></extLst>";
    let add = raw_set(
        SHEET1,
        "/x:worksheet",
        "append",
        json!({"xml_fragment":rule}),
    );
    let book = Book::with(json!([formula("F5", "\"\""), add]));
    let write = formulas("A1", json!([[1, null, null, "={10,11}"], [-1], [2]]));
    let copies = [copy("E1", "G5"), copy("F5", "G6")];
    book.fails(json!([write, copies[0]]), false, 0);
    book.edit(
        json!([write, copies[0], copies[1], sort("A1:A3", "asc")]),
        false,
    );
    assert_eq!(book.shown("A1 A2 A3 G5 G6"), "-1|1|2|11|");
}

#[test]
fn planning_without_rules_keeps_hidden_formulas_hidden() {
    let format = |a: &str, patch: Value| op("format", json!({"address":a,"patch":patch}));
    let book = Book::with(json!([
        positive("A2:A3"),
        formula("F5", "A1*42"),
        format("F5", json!({"hidden":true})),
        format("A1:A3", json!({"locked":false})),
        act("sheet", "add", json!({"name":"Out"})),
    ]));
    let set = json!({"scope":"Sheet1","permissions":{"sort":false}});
    book.edit(json!([act("protection", "set", set)]), false);
    let write = range("A1", json!([[1], [-1], [2]]));
    let copy = |mode: &str| {
        let params = json!({"address":"Sheet1!F5","destination":"Out!A1","mode":mode});
        op("copy", params)
    };
    let sort = sort("Sheet1!A1:A3", "asc");
    let ops = |mode| json!([write, copy(mode), sort]);
    let out = || book.open().get_cell("Out", at("A1")).unwrap();
    for (mode, value) in [("formulas", ""), ("all", "42"), ("values", "42")] {
        book.edit(
            json!([op("clear", json!({"address":"Out!A1","kind":"all"}))]),
            false,
        );
        book.edit(ops(mode), false);
        assert_eq!((out().display.as_str(), out().formula), (value, None));
    }
    book.edit(ops("formulas"), true);
    assert_eq!(out().formula, None);
    let message = book.fails(ops("values"), true, 1);
    assert!(message.contains("not calculated yet"), "{message}");
}

#[test]
fn a_raw_edit_is_named_for_the_formulas_it_writes() {
    let first = formulas("A1", json!([["=7+3"]]));
    let raw =
        |xpath: &str, xml: &str| raw_set(SHEET1, xpath, "replace", json!({"xml_fragment":xml}));
    let f = "<f>SHEETS(B1)</f>";
    let cell = format!("<c r=\"A1\">{f}</c>");
    let row = format!("<row r=\"1\">{cell}</row>");
    let data = format!("<sheetData>{row}</sheetData>");
    for (xpath, xml) in [
        ("//x:c[@r='A1']/x:f", f),
        ("//x:c[@r='A1']", &cell),
        ("//x:row[@r='1']", &row),
        ("//x:sheetData", &data),
    ] {
        let book = Book::new();
        let message = book.fails(json!([first, raw(xpath, xml)]), false, 1);
        assert!(message.contains("Sheet1!A1"), "{message}");
        // A later op owns the cell it writes, and a sort takes the raw formula along.
        let bad = formulas("A1", json!([["=SHEETS(C1)"]]));
        book.fails(json!([first, raw(xpath, xml), bad]), false, 2);
        let shift = op("shift_cells", json!({"address":"A1","direction":"down"}));
        let message = book.fails(json!([first, raw(xpath, xml), shift]), false, 1);
        assert!(message.contains("Sheet1!A2"), "{message}");
        // A formula the raw edit leaves as it was keeps its writer.
        let same = formulas("A1", json!([["=SHEETS(B1)"]]));
        book.fails(json!([set("C5", 1), same, raw(xpath, xml)]), false, 1);
    }
    // One it moves out of the way is no longer the writer's.
    let book = Book::new();
    let both = "<row r=\"1\"><c r=\"B1\"><f>SHEETS(C1)</f></c></row>";
    let ops = json!([first, raw("//x:row[@r='1']", both)]);
    assert!(book.fails(ops, false, 1).contains("Sheet1!B1"));

    // Lifting the protection of a sheet does not make its hidden formulas the raw edit's.
    let book = secret();
    let ops = json!([
        formulas("C1", json!([["=SHEETS(B1)"]])),
        raw("//x:c[@r='B1']/x:f", "<f>2+2</f>")
    ]);
    let args = json!({"path":"b.xlsx","force_unprotect":true,"ops":ops});
    let e = book.call("xlsx_edit", args).unwrap_err();
    assert_eq!(e["op_index"], 0, "{e}");
}

#[test]
fn a_table_sort_follows_the_header_of_the_table() {
    let owned = |address: &str, header: Option<bool>| {
        let mut sort = sort(address, "asc");
        sort["params"]["owner"] = json!("table");
        if let Some(header) = header {
            sort["params"]["header"] = json!(header);
        }
        sort
    };
    for defer in [false, true] {
        for (has_header, top, address, header, sorted) in [
            (false, json!(3), "A2", None, "1|2|3"),
            (false, json!(3), "A1", None, "1|2|3"),
            (false, json!(3), "A2", Some(false), "1|2|3"),
            (false, json!(3), "A2", Some(true), "3|1|2"),
            (true, json!("N"), "A1", None, "N|1|2"),
            (true, json!("N"), "A2", None, "N|1|2"),
            (true, json!("N"), "A2", Some(false), "N|1|2"),
        ] {
            let add = json!({"name":"T","range":"A1:A3","has_header":has_header});
            let ops = json!([
                range("A1", json!([[top], [2], [1]])),
                act("table", "add", add)
            ]);
            let book = Book::with(ops);
            book.edit(json!([owned(address, header)]), defer);
            let label = format!("{defer} {has_header} {address} {header:?}");
            assert_eq!(book.shown("A1 A2 A3"), sorted, "{label}");
        }
    }
}

#[test]
fn a_sorted_filter_is_calculated_and_copies_as_values() {
    let book = Book::with(json!([
        range("A1", json!([["N", "Key"], [1], [2]])),
        formula("B2", "A2*10+ROW()"),
        formula("B3", "A3*10+ROW()"),
        act(
            "filter",
            "apply",
            json!({"address":"A1:B3","columns":[{"column":2,"values":["12"]}]})
        ),
    ]));
    book.edit(
        json!([range("A2", json!([[2], [1]])), sort("A2:B3", "asc")]),
        false,
    );
    assert_eq!(book.shown("A2 A3 B2 B3"), "1|2|12|23");
    assert_eq!(book.hidden_rows(), [3]);
    assert!(!book.open().full_calc_on_load());
    book.edit(
        json!([op(
            "copy",
            json!({"address":"Sheet1!B2","destination":"D2","mode":"values"})
        )]),
        false,
    );
    assert_eq!(
        (book.shown("D2"), book.formula("D2")),
        ("12".into(), "".into())
    );
}

#[test]
fn values_are_calculated_for_a_copy_before_a_sort() {
    // The first ops are planned on a view without results; the copy needs them.
    let book = Book::with(json!([set("A1", 1), formula("B1", "A1*2")]));
    book.edit(
        json!([
            set("A1", 5),
            act("filter", "remove", json!({"address":"E1:F2"})),
            act("rows", "size", json!({"address":"A9","pt":20})),
            op(
                "copy",
                json!({"address":"B1","destination":"C1","mode":"values"})
            ),
            range("D1", json!([[2], [1]])),
            sort("D1:D2", "asc"),
        ]),
        false,
    );
    assert_eq!(book.shown("B1 C1 D1 D2"), "10|10|1|2");
}

#[test]
fn tables_are_added_sorted_changed_and_deleted() {
    for defer in [false, true] {
        let book = Book::new();
        let mut order = sort("A1:A3", "asc");
        order["params"]["owner"] = json!("table");
        book.edit(
            json!([
                range("A1", json!([["Price"], [2], [1]])),
                act("table", "add", json!({"name":"Prices","range":"A1:A3"})),
                order
            ]),
            defer,
        );
        assert_eq!(book.shown("A1 A2 A3"), "Price|1|2");
        let tables = book.tables();
        assert_eq!(
            (&tables[0]["name"], &tables[0]["range"]),
            (&json!("Prices"), &json!("A1:A3"))
        );
    }

    let book = Book::with(json!([
        range("A1", json!([["Region", "Rev"], ["KR", 4], ["US", 6]])),
        act("sheet", "add", json!({"name":"Other"})),
        act(
            "table",
            "add",
            json!({"name":"Sales","sheet":"Sheet1","range":"A1:B3"})
        ),
    ]));
    // Without evaluation, which writes a new formula with plain ranges.
    book.edit(json!([formula("D1", "SUM(Sales[Rev])")]), true);
    book.edit(json!([op("recalc", json!({}))]), false);
    let table = |action: &str, params: Value| json!([act("table", action, params)]);
    assert_eq!(book.shown("D1"), "10");
    // One name in the whole workbook.
    book.fails(
        table("add", json!({"name":"sales","range":"Other!A1:B2"})),
        false,
        0,
    );
    let wrong = json!({"name":"Sales","sheet":"Other"});
    assert!(book
        .fails(table("delete", wrong), false, 0)
        .contains("on sheet Sheet1"));
    book.fails(
        table("resize", json!({"name":"Sales","range":"Other!A1:B4"})),
        false,
        0,
    );
    book.fails(table("delete", json!({"name":"Nope"})), false, 0);
    let totals = json!({"name":"Sales","new_name":"Income","totals_row":true,"totals_functions":{"Rev":"sum"}});
    book.edit(table("update", totals), false);
    assert_eq!(book.formula("D1"), "SUM(Income[Rev])");
    assert_eq!(book.shown("B4 D1"), "10|10");
    book.edit(
        table("update", json!({"name":"Income","totals_row":false})),
        false,
    );
    book.edit(json!([range("A4", json!([["JP", 5]]))]), false);
    book.edit(
        table("resize", json!({"name":"Income","range":"A1:B4"})),
        false,
    );
    assert_eq!(book.tables()[0]["range"], "A1:B4");
    assert_eq!(book.shown("D1"), "15");

    let sound = book.bytes();
    book.edit(json!([formula("D9", "Income[[#This Row],[Rev]]")]), true);
    let message = book.fails(table("delete", json!({"name":"Income"})), true, 0);
    assert!(message.contains("D9"), "{message}");
    fs::write(book.path(), sound).unwrap();
    book.edit(table("delete", json!({"name":"Income"})), false);
    assert_eq!(book.tables(), json!([]));
    assert_eq!(book.formula("D1"), "SUM(Sheet1!B2:B4)");
    assert_eq!(book.shown("A1 B4 D1"), "Region|5|15");

    // Each tool names the other one.
    let list = book.try_edit(table("list", json!({})), false).unwrap_err();
    assert!(
        list["message"]
            .as_str()
            .unwrap()
            .contains("call xlsx_inspect"),
        "{list}"
    );
    let args = json!({"op":"table","action":"delete","path":"b.xlsx","params":{"name":"x"}});
    let delete = book.call("xlsx_inspect", args).unwrap_err();
    assert!(
        delete["message"]
            .as_str()
            .unwrap()
            .contains("call xlsx_edit"),
        "{delete}"
    );
}

#[test]
fn cells_shift_in_four_directions_and_arrays_stay_whole() {
    let shift = |address: &str, direction: &str| {
        json!([op(
            "shift_cells",
            json!({"address":address,"direction":direction})
        )])
    };
    for (direction, cells, reference) in [
        ("right", "1||2|3|4|5|6", "C1"),
        ("down", "1||3||4|2|6", "B2"),
        ("left", "1|3|||4|5|6", "#REF!"),
        ("up", "1|5|3||4||6", "#REF!"),
    ] {
        for defer in [false, true] {
            let book = Book::with(json!([
                range("A1", json!([[1, 2, 3], [4, 5, 6]])),
                formula("F9", "B1")
            ]));
            book.edit(shift("Sheet1!B1", direction), defer);
            assert_eq!(book.shown("A1 B1 C1 D1 A2 B2 C2"), cells);
            assert_eq!(book.formula("F9"), reference, "{direction}");
        }
    }
    let book = Book::with(json!([
        act("sheet", "add", json!({"name":"Other"})),
        set("Other!A1", 7)
    ]));
    let on = |address: &str| {
        json!([op(
            "shift_cells",
            json!({"address":address,"sheet":"Other","direction":"down"})
        )])
    };
    assert!(book
        .fails(on("Sheet1!A1"), false, 0)
        .contains("not on sheet Other"));
    book.edit(on("A1"), false);
    let wb = book.open();
    assert_eq!(wb.get_cell("Other", at("A2")).unwrap().display, "7");

    let book = Book::with(json!([formula("B2", "SEQUENCE(2,2,11)")]));
    assert_eq!(book.shown("B2 C2 B3 C3"), "11|12|13|14");
    for (address, direction) in [("B2", "right"), ("B2", "down"), ("C3", "up")] {
        let message = book.fails(shift(address, direction), false, 0);
        assert!(
            message.contains("overlaps array formula B2:C3"),
            "{message}"
        );
    }
    book.edit(shift("B2:C2", "down"), false);
    assert_eq!(book.shown("B2 B3 C3 B4 C4"), "|11|12|13|14");

    // A formula the engine cannot calculate is traced to its op after it moved.
    let book = Book::with(json!([act("sheet", "add", json!({"name":"Two"}))]));
    let late = json!({"start":"A1","rows":[["=IF(C1=7,SHEETS(B2),1)"]],"parse_formulas":true});
    for (direction, cell) in [("down", "A2"), ("right", "B1")] {
        let moved = json!([
            set("D9", 1),
            op("set_range", late.clone()),
            shift("A1:A1", direction)[0],
            set(if direction == "down" { "C1" } else { "D1" }, 7)
        ]);
        let message = book.fails(moved.clone(), false, 1);
        assert!(message.contains(&format!("Sheet1!{cell}")), "{message}");
        book.edit(moved, true);
        book.edit(
            json!([op("clear", json!({"address":"A1:F9","kind":"all"}))]),
            true,
        );
    }
}

/// A2:E3 spills 11..20 from G2 = 5. Sheet1 is protected but for E2, F2, G2 and H5, whose
/// conditional format may be cleared.
fn spill(protected: bool) -> Book {
    let rule = json!({"address":"H5","rule":{"kind":"Expression","formulas":["H5>1"],"dxf":{"font":{"bold":true}}}});
    let link = |sheet: &str| {
        let at = format!("{sheet}!H5");
        act(
            "hyperlink",
            "upsert",
            json!({"address":at,"location":"Sheet1!A1"}),
        )
    };
    let open = |a: &str| op("format", json!({"address":a,"patch":{"locked":false}}));
    let book = Book::with(json!([
        set("G2", 5),
        formula("A2", "SEQUENCE(2,G2,11)"),
        act("conditional_format", "upsert", rule),
        act("sheet", "add", json!({"name":"Links"})),
        link("Links"),
        open("E2:G2"),
        open("H5"),
    ]));
    if protected {
        let permissions = json!({"scope":"Sheet1","permissions":{"format_cells":false}});
        book.edit(json!([act("protection", "set", permissions)]), false);
    }
    assert_eq!(book.shown("A2 E2 A3 E3"), "11|15|16|20");
    book
}

#[test]
fn a_session_keeps_the_rest_of_an_overwritten_spill() {
    let write = |a: &str, value: EditValue| XlsxEdit::Set {
        sheet_id: 1,
        coord: at(a),
        value,
    };
    let clear = |sheet_id, a: &str, kind| XlsxEdit::Clear {
        sheet_id,
        range: area(a),
        kind,
    };
    let number = |n| InputValue::Number(n);
    let narrow = XlsxEdit::SetRange {
        sheet_id: 1,
        start: at("E2"),
        rows: vec![vec![number(99.), number(88.), number(2.)]],
        parse_formulas: false,
        style_patch: None,
    };
    let cases = [
        (vec![narrow], "A2:B3", "11|12||99|88|13|14||"),
        (
            vec![
                write("E2", EditValue::Number(99.)),
                write("F2", EditValue::Number(88.)),
                write("G2", EditValue::Number(2.)),
            ],
            "A2:B3",
            "11|12||99|88|13|14||",
        ),
        (
            vec![
                write("E2", EditValue::Formula("50+49".into())),
                write("G2", EditValue::Number(3.)),
            ],
            "A2:C3",
            "11|12|13|99||14|15|16|",
        ),
        (
            vec![
                write("E2", EditValue::Number(99.)),
                clear(1, "E2", ClearKind::Contents),
            ],
            "A2:E3",
            "11|12|13|15||16|17|18|20",
        ),
    ];
    for protected in [false, true] {
        for (edits, stored, values) in &cases {
            for extra in [None, Some(1), Some(2)] {
                let book = spill(protected);
                let mut edits = edits.clone();
                edits.extend(extra.map(|id| clear(id, "H5", ClearKind::All)));
                let mut session = WorkbookSession::open(&book.path()).unwrap();
                let position = session.position.clone();
                session
                    .apply_edits(&edits, Default::default(), position)
                    .unwrap_or_else(|e| panic!("{protected} {edits:?}: {e}"));
                let grid = session.active_grid(1).unwrap();
                let cached = grid.cells.get(&(2, 5)).map(|c| c.display.clone());
                assert_eq!(cached.as_deref(), values.split('|').nth(3));
                let out = book.dir.path().join("out.xlsx");
                session.save_as(&out, OverwritePolicy::Ask).unwrap();
                fs::copy(&out, book.path()).unwrap();
                let wb = book.open();
                let label = format!("{protected} {edits:?}");
                let arrays = wb.array_ranges(1);
                assert_eq!(arrays, [(at("A2"), area(stored), true)], "{label}");
                assert_eq!(shown(&wb, "A2 B2 C2 E2 F2 A3 B3 C3 E3"), *values, "{label}");
                assert!(!wb.full_calc_on_load(), "{label}");
                assert_eq!(
                    wb.conditional_formats(1).unwrap().is_empty(),
                    extra == Some(1)
                );
                assert_eq!(wb.hyperlinks(2).unwrap().is_empty(), extra == Some(2));
                // The engine cannot write the inverse of plain cell edits over locked cells.
                if !protected || extra.is_some() {
                    assert!(session.undo().unwrap());
                    let back = session.workbook();
                    assert_eq!(shown(back, "A2 E2 F2 E3"), "11|15||20", "{label}");
                }
            }
        }
    }
}

#[test]
fn the_same_overwrite_through_mcp_and_a_locked_link() {
    for protected in [false, true] {
        let book = spill(protected);
        let clear = op("clear", json!({"address":"H5","kind":"all"}));
        book.edit(json!([range("E2", json!([[99, 88, 2]])), clear]), false);
        assert_eq!(book.shown("A2 B2 C2 E2 F2 A3 B3"), "11|12||99|88|13|14");
        assert!(!book.open().full_calc_on_load());
    }
    // Links of a protected sheet stay, and the op that would delete one is named.
    let book = spill(false);
    let link = json!({"address":"H5","location":"Sheet1!A1"});
    let permissions = json!({"scope":"Sheet1","permissions":{"format_cells":false}});
    book.edit(
        json!([
            act("hyperlink", "upsert", link),
            op("format", json!({"address":"H5","patch":{"locked":false}})),
            act("protection", "set", permissions)
        ]),
        false,
    );
    let clear = op("clear", json!({"address":"H5","kind":"all"}));
    for defer in [false, true] {
        let write = range("E2", json!([[99, 88, 2]]));
        book.fails(json!([write, clear]), defer, 1);
        book.fails(json!([set("E2", 1), set("F2", 1), clear]), defer, 2);
    }
}

#[tokio::test]
async fn the_catalog_stays_small_and_the_same_on_both_transports() {
    let dir = tempfile::tempdir().unwrap();
    let scope = PathScope::new(Some(dir.path())).unwrap();
    let handler = XlsxMcp::new(scope.clone());
    for (read_only, count) in [(false, 7), (true, 3)] {
        let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}).to_string();
        let config = mcp::config(read_only);
        let stdio = handle_json_line(&line, &config, &handler).await.unwrap();
        let request = Request::post("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(line))
            .unwrap();
        let router = serve::router(scope.clone(), read_only);
        let body = router.oneshot(request).await.unwrap().into_body();
        let http = body.collect().await.unwrap().to_bytes();
        assert_eq!(stdio.trim_end().as_bytes(), &http[..]);

        let tools = tool_catalog(handler.tools(), read_only);
        let size = json!({"tools":tools}).to_string().chars().count();
        println!("read_only {read_only}: {} tools, {size} chars", tools.len());
        assert!(tools.len() == count && size <= 5_900, "{size}");
    }
    // Read-only servers have the inspect ops and none of the edits.
    let call = |tool: &str, args: Value| {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}})
            .to_string()
    };
    let path = dir.path().join("b.xlsx");
    let new = call("xlsx_new", json!({"output_path":"b.xlsx"}));
    handle_json_line(&new, &mcp::config(false), &handler).await;
    let before = fs::read(&path).unwrap();
    for (op, action, params, ok) in [
        ("raw", None, json!({"part_path":"xl/workbook.xml"}), true),
        ("validate", None, json!({}), true),
        ("table", Some("list"), json!({}), true),
        ("query", None, json!({"query":"cell[value>0]"}), true),
        ("set_range", None, json!({"start":"A1","rows":[[1]]}), false),
        (
            "shift_cells",
            None,
            json!({"address":"A1","direction":"up"}),
            false,
        ),
        ("table", Some("delete"), json!({"name":"x"}), false),
    ] {
        let mut item = json!({"op":op,"params":params});
        if let Some(action) = action {
            item["action"] = json!(action);
        }
        let mut read = item.clone();
        read["path"] = json!("b.xlsx");
        let edit = call("xlsx_edit", json!({"path":"b.xlsx","ops":[item]}));
        let config = mcp::config(true);
        let reply = handle_json_line(&edit, &config, &handler).await.unwrap();
        assert!(reply.contains("read-only"), "{reply}");
        let reply = handle_json_line(&call("xlsx_inspect", read), &config, &handler).await;
        let reply: Value = serde_json::from_str(&reply.unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"] != true, ok, "{op}: {reply}");
    }
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn the_raw_example_of_xlsx_help_runs() {
    let book = Book::new();
    let help = book.call("xlsx_help", json!({"op":"raw_set"})).unwrap();
    let mut example = help["specs"][0]["full_request_example"].clone();
    example["path"] = json!("b.xlsx");
    book.call("xlsx_edit", example).unwrap();
    book.open();
}
