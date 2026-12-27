//! `xlsx_edit` batches: what is saved, and which op a failure names.

use bitefoundry_mcp::McpHandler;
use bitefoundry_xlsx::{CellValue, XlsxWorkbook};
use serde_json::{json, Value};
use std::{fs, slice};
use xlsx_cli::{mcp::XlsxMcp, ops::PathScope};

const WHOLE: &str = r#"type="whole" operator="greaterThan""#;
const CUSTOM: &str = r#"type="custom""#;

/// `data.csv`, next to every workbook.
const CSV: &str = "1\n";

/// A stored (uncompressed) ZIP.
fn zip(parts: &[(&str, String)]) -> Vec<u8> {
    let crc = |data: &[u8]| {
        !data.iter().fold(!0u32, |crc, b| {
            (0..8).fold(crc ^ u32::from(*b), |c, _| {
                (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
            })
        })
    };
    let (mut out, mut directory) = (vec![], vec![]);
    for (name, body) in parts {
        let at = out.len() as u32;
        let mut entry = vec![20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0];
        entry.extend(crc(body.as_bytes()).to_le_bytes());
        entry.extend((body.len() as u32).to_le_bytes());
        entry.extend((body.len() as u32).to_le_bytes());
        entry.extend((name.len() as u16).to_le_bytes());
        entry.extend([0, 0]);
        out.extend(b"PK\x03\x04");
        out.extend(&entry);
        out.extend(name.as_bytes());
        out.extend(body.as_bytes());
        directory.extend(b"PK\x01\x02\x14\0");
        directory.extend(&entry);
        directory.extend([0; 10]);
        directory.extend(at.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let (start, count) = (out.len() as u32, parts.len() as u16);
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend((directory.len() as u32).to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0, 0]);
    out
}

/// Sheet1 with `rows` and the worksheet children `after` them. Style 1 is unlocked and hides
/// its formula.
fn parts(rows: &str, after: &str) -> Vec<(&'static str, String)> {
    let head = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
    let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let office = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let rels = "http://schemas.openxmlformats.org/package/2006/relationships";
    let kind = "application/vnd.openxmlformats-officedocument.spreadsheetml";
    vec![
        (
            "[Content_Types].xml",
            format!(
                r#"{head}<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="{kind}.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="{kind}.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="{kind}.styles+xml"/></Types>"#
            ),
        ),
        (
            "_rels/.rels",
            format!(
                r#"{head}<Relationships xmlns="{rels}"><Relationship Id="rId1" Type="{office}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/workbook.xml",
            format!(
                r#"{head}<workbook xmlns="{main}" xmlns:r="{office}"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                r#"{head}<Relationships xmlns="{rels}"><Relationship Id="rId1" Type="{office}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{office}/styles" Target="styles.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/styles.xml",
            format!(
                r#"{head}<styleSheet xmlns="{main}"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf/></cellStyleXfs><cellXfs count="2"><xf xfId="0"/><xf xfId="0" applyProtection="1"><protection locked="0" hidden="1"/></xf></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!(
                r#"{head}<worksheet xmlns="{main}" xmlns:r="{office}"><sheetData>{rows}</sheetData>{after}</worksheet>"#
            ),
        ),
    ]
}

fn book(rows: &str, after: &str) -> Vec<u8> {
    zip(&parts(rows, after))
}

fn dv(sqref: &str, attrs: &str, formula: &str) -> String {
    let body = match formula.replace('<', "&lt;").replace('>', "&gt;") {
        f if f.is_empty() => f,
        f => format!("<formula1>{f}</formula1>"),
    };
    format!(r#"<dataValidation sqref="{sqref}" {attrs}>{body}</dataValidation>"#)
}

fn dvs(items: &[String]) -> String {
    format!(
        r#"<dataValidations count="{}">{}</dataValidations>"#,
        items.len(),
        items.concat()
    )
}

/// The outcome of one batch: the saved file, or the error object.
type Outcome = Result<Vec<u8>, Value>;

fn request(file: &[u8], names: (&str, Option<&str>), ops: &[Value], root: Value) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names.0);
    fs::write(&path, file).unwrap();
    fs::write(dir.path().join("data.csv"), CSV).unwrap();
    let mut args = json!({"path":names.0,"ops":ops});
    let output = names.1.map(|name| {
        args["output_path"] = json!(name);
        dir.path().join(name)
    });
    args.as_object_mut()
        .unwrap()
        .extend(root.as_object().unwrap().clone());
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());
    let reply = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(handler.call_tool("xlsx_edit", args))
        .unwrap();
    if reply.is_error {
        assert_eq!(fs::read(&path).unwrap(), file, "a failed batch wrote");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        return Err(reply.structured_content.unwrap()["error"].clone());
    }
    Ok(fs::read(output.unwrap_or(path)).unwrap())
}

fn run(file: &[u8], ops: &[Value], defer: bool) -> Outcome {
    request(file, ("book.xlsx", None), ops, json!({"defer":defer}))
}

#[track_caller]
fn saves(file: &[u8], ops: &[Value], defer: bool) {
    if let Err(e) = run(file, ops, defer) {
        panic!("defer {defer}: {e}\n{}", json!(ops));
    }
}

/// Fails with this `op_index`; returns the message.
#[track_caller]
fn fails(file: &[u8], ops: &[Value], defer: bool, at: Option<usize>) -> String {
    let e = run(file, ops, defer).expect_err(&json!(ops).to_string());
    assert_eq!(e["code"], "op_failed", "{e}");
    assert_eq!(
        e.get("op_index").and_then(Value::as_u64),
        at.map(|n| n as u64),
        "defer {defer}: {e}\n{}",
        json!(ops)
    );
    if let Some(at) = at {
        assert_eq!(
            (&e["op"], &e["action"]),
            (&ops[at]["op"], &ops[at]["action"])
        );
    }
    e["message"].as_str().unwrap().into()
}

fn cell(file: Vec<u8>, a1: &str) -> CellValue {
    let wb = XlsxWorkbook::from_bytes(file, Default::default()).unwrap();
    wb.get_cell("Sheet1", bitefoundry_xlsx::CellCoord::from_a1(a1).unwrap())
        .unwrap()
        .value
}

fn op(op: &str, action: &str, params: Value) -> Value {
    json!({"op":op,"action":action,"params":params})
}
fn set(a: &str, value: impl Into<Value>) -> Value {
    json!({"op":"set","params":{"address":a,"value":value.into()}})
}
fn formula(a: &str, f: &str) -> Value {
    json!({"op":"set","params":{"address":a,"value":f,"formula":true}})
}
fn clear(a: &str) -> Value {
    json!({"op":"clear","params":{"address":a,"kind":"all"}})
}
fn bold(a: &str) -> Value {
    json!({"op":"format","params":{"address":a,"patch":{"bold":true}}})
}
fn center(confirm: bool) -> Value {
    op(
        "merge",
        "center",
        json!({"address":"A1:B1","confirm":confirm}),
    )
}
fn import(destination: &str) -> Value {
    json!({"op":"import_csv","params":{"source_path":"data.csv","destination":destination}})
}
fn recalc() -> Value {
    json!({"op":"recalc"})
}
fn duplicate() -> Value {
    op(
        "sheet",
        "duplicate",
        json!({"sheet":"Sheet1","name":"Copy"}),
    )
}
fn above(a: &str, f: &str) -> Value {
    op(
        "validation",
        "upsert",
        json!({"address":a,"kind":"whole","operator":"greaterThan","formula1":f}),
    )
}
fn custom(a: &str, f: Option<&str>) -> Value {
    let mut params = json!({"address":a,"kind":"custom"});
    if let Some(f) = f {
        params["formula1"] = json!(f);
    }
    op("validation", "upsert", params)
}

/// The batch as it is, and with `last` appended so that the rest is an earlier chunk.
fn tails(ops: &[Value], last: Value) -> [Vec<Value>; 2] {
    [ops.to_vec(), [ops, &[last]].concat()]
}
fn swapped(ops: &[Value]) -> Vec<Value> {
    let mut ops = ops.to_vec();
    ops.swap(0, 1);
    ops
}

#[test]
fn protected_cells_and_links() {
    let link = r#"<sheetProtection sheet="1" formatCells="0"/><hyperlinks><hyperlink ref="B1" location="Sheet1!A1"/></hyperlinks>"#;
    let row = |b1: &str| format!(r#"<row r="1"><c r="A1" s="1"/><c r="B1"{b1}/></row>"#);
    let locked = book(&row(""), link);
    let linked = book(&row(r#" s="1""#), link);
    for defer in [false, true] {
        for (file, hit) in [
            (&locked, set("B1", 2)),
            (&locked, clear("B1")),
            (&linked, clear("B1")),
        ] {
            let ops = [set("A1", 1), hit];
            fails(file, &ops, defer, Some(1));
            fails(file, &swapped(&ops), defer, Some(0));
        }
        // Unlocked cells need no force_unprotect, locked ones do.
        saves(&linked, &[set("A1", 1), set("B1", 2)], defer);
        let root = json!({"defer":defer,"force_unprotect":true});
        let forced = request(&locked, ("book.xlsx", None), &[set("B1", 2)], root).unwrap();
        assert_eq!(cell(forced, "B1"), CellValue::Number(2.));
    }
}

#[test]
fn lossy_merges_and_sheet_deletes_need_confirm() {
    let blank = book("", "");
    for defer in [false, true] {
        for ops in [
            vec![set("B1", 1), center(false)],
            vec![set("B1", 1), center(false), set("D1", 1)],
        ] {
            let message = fails(&blank, &ops, defer, Some(1));
            assert!(message.contains("confirm: true"), "{message}");
        }
        saves(&blank, &[set("B1", 1), center(true), set("D1", 1)], defer);

        let delete = |confirm| {
            op(
                "sheet",
                "delete",
                json!({"sheet":"Sheet1","confirm":confirm}),
            )
        };
        let add = op("sheet", "add", json!({"name":"Other"}));
        fails(
            &blank,
            &[set("A1", 1), add.clone(), delete(false)],
            defer,
            Some(2),
        );
        saves(&blank, &[set("A1", 1), add.clone(), delete(true)], defer);

        // Consent for the whole request does not exist, so it cannot override an op.
        let root = json!({"defer":defer,"confirm":true});
        for ops in [
            vec![set("B1", 1), center(false)],
            vec![set("A1", 1), add, delete(false)],
        ] {
            let e = request(&blank, ("book.xlsx", None), &ops, root.clone()).unwrap_err();
            assert_eq!(e["code"], "invalid_params", "{e}");
            assert!(e["message"].as_str().unwrap().contains("confirm"), "{e}");
        }
    }
}

#[test]
fn array_formula_overlaps() {
    let array = book(
        r#"<row r="1"><c r="C1"><f t="array" ref="C1:C2">B1:B2+1</f><v>1</v></c></row><row r="2"><c r="C2"><v>1</v></c></row>"#,
        "",
    );
    let ops = [set("D1", 7), clear("B2:D2")];
    let partial = [set("D1", 7), clear("C1"), set("C2", 7)];
    for defer in [false, true] {
        for ops in [tails(&ops, bold("F1")), tails(&swapped(&ops), bold("F1"))].concat() {
            let at = ops.iter().position(|op| op["op"] == "clear");
            fails(&array, &ops, defer, at);
        }
    }
    for ops in [
        tails(&partial, bold("F1")),
        tails(&swapped(&partial), bold("F1")),
    ]
    .concat()
    {
        let at = ops.iter().position(|op| op["op"] == "clear");
        fails(&array, &ops, false, at);
    }
    saves(&array, &partial, true);
    saves(&array, &swapped(&partial), true);
}

#[test]
fn formulas_the_engine_cannot_calculate() {
    let blank = book("", "");
    let sheets = [set("B1", 1), formula("A1", "SHEETS(B2)")];
    let late = [
        set("D1", 7),
        formula("A1", "IF(B1=7,SHEETS(B2),1)"),
        bold("F1"),
        set("B1", 7),
    ];
    let spill = [
        set("D1", 7),
        formula("A1", "IF(SEQUENCE(2)=2,SHEETS(B2),1)"),
    ];
    let late_spill = [
        set("D1", 7),
        formula("A1", "IF(SEQUENCE(2)=B1,SHEETS(B2),1)"),
        bold("F1"),
        set("B1", 2),
    ];
    let char = |n: u32| {
        [
            set("D1", 7),
            formula("A1", &format!("IF(SEQUENCE(2)=2,CHAR({n}),1)")),
        ]
    };
    for (ops, shown) in [
        (&sheets[..], "Sheet1!A1"),
        (&late, "Sheet1!A1"),
        (&spill, "Sheet1!A2"),
        (&late_spill, "Sheet1!A2"),
        (&char(31), "A2"),
    ] {
        for (ops, at) in [(ops.to_vec(), 1), (swapped(ops), 0)] {
            for ops in tails(&ops, bold("G1")) {
                let message = fails(&blank, &ops, false, Some(at));
                assert!(message.contains(shown), "{message}");
                saves(&blank, &ops, true);
            }
        }
    }
    saves(&blank, &char(10), false);

    // The document's own formula: no op to name, and a hidden one stays hidden.
    let old = book(
        r#"<row r="1"><c r="A1" s="1"><f>IF(B1=7,SHEETS(B2),1)</f><v>1</v></c></row>"#,
        "",
    );
    for ops in tails(&[set("D1", 7), set("B1", 7)], bold("G1")) {
        let message = fails(&old, &ops, false, None);
        assert!(!message.contains("SHEETS"), "{message}");
        saves(&old, &ops, true);
    }

    let live = run(&blank, &[set("B1", 7), formula("A1", "B1+1")], false).unwrap();
    assert_eq!(cell(live, "A1"), CellValue::Number(8.));
}

#[test]
fn formulas_that_moved() {
    let blank = book("", "");
    let bad = "IF($D$1=7,SHEETS($D$2),1)";
    let sort = op(
        "sort",
        "",
        json!({"address":"A1:B2","keys":[{"column":1,"order":"asc"}],"header":false}),
    );
    let mut sort = sort;
    sort.as_object_mut().unwrap().remove("action");
    let mut ops = vec![
        set("A1", 2),
        set("A2", 1),
        formula("B1", bad),
        formula("B2", "1+1"),
        sort,
        set("D1", 7),
    ];
    for at in [2, 3] {
        for ops in tails(&ops, bold("G1")) {
            let message = fails(&blank, &ops, false, Some(at));
            assert!(message.contains("Sheet1!B2"), "{message}");
            saves(&blank, &ops, true);
        }
        ops.swap(2, 3);
    }

    for (moves, to) in [
        (op("rows", "insert", json!({"address":"A1"})), "Sheet1!B2"),
        (
            op("columns", "delete", json!({"address":"A1"})),
            "Sheet1!A1",
        ),
        (
            json!({"op":"copy","params":{"address":"B1","destination":"B5","move":true}}),
            "Sheet1!B5",
        ),
    ] {
        let ops = [
            formula("B1", "IF($H$9=7,SHEETS($H$8),1)"),
            moves,
            set("H9", 7),
            set("G9", 7),
            set("H10", 7),
        ];
        let message = fails(&blank, &ops, false, Some(0));
        assert!(message.contains(to), "{message}");
    }

    // The copy's formula belongs to the duplicate op, the original's to its set.
    let source = formula("A1", "IF(B1=7,SHEETS(B2),1)");
    for (sheet, at) in [("Copy", 1), ("Sheet1", 0)] {
        let ops = [source.clone(), duplicate(), set(&format!("{sheet}!B1"), 7)];
        for ops in tails(&ops, bold("G1")) {
            let message = fails(&blank, &ops, false, Some(at));
            assert!(message.contains(&format!("{sheet}!A1")), "{message}");
            saves(&blank, &ops, true);
        }
    }
}

#[test]
fn rules_written_by_the_batch() {
    let blank = book("", "");
    let input = set("C3", 1);
    for defer in [false, true] {
        let check = |rule: Value, at: Option<usize>| {
            for (order, rule_at) in [
                ([set("D1", 7), rule.clone(), input.clone()], 1),
                ([rule.clone(), set("D1", 7), input.clone()], 0),
            ] {
                for ops in tails(&order, bold("G1")) {
                    match at {
                        // A rule that says no is about the input.
                        Some(2) => fails(&blank, &ops, defer, Some(2)),
                        Some(_) => fails(&blank, &ops, defer, Some(rule_at)),
                        None => {
                            saves(&blank, &ops, defer);
                            continue;
                        }
                    };
                }
            }
        };
        for bad in ["SHEETS(B2)", "1/B2"] {
            check(above("C3", bad), Some(1));
        }
        check(above("C3", "9"), Some(2));
        check(above("C3", "SUM(B1:B2)"), None);
        check(above("C3", "1/(B2+2)"), None);
        for bad in ["SHEETS(B2)>0", "1/B2>0", "C3>"] {
            check(custom("C3", Some(bad)), Some(1));
        }
        check(custom("C3", None), Some(1));
        check(custom("C3", Some("C3<0")), Some(2));
        check(custom("C3", Some("C3>0")), None);

        // The first rule goes away, so the second takes its id.
        let rules = [above("A1", "0"), above("C3", "SHEETS(B2)")];
        // A calculated chunk before the last one removes the rule just once.
        let calculated = [formula("E1", "1+1"), clear("A1"), bold("G1"), input.clone()];
        fails(&blank, &[&rules[..], &calculated].concat(), defer, Some(1));
        for (gone, target) in [
            (clear("A1"), "C3"),
            (op("rows", "delete", json!({"address":"A1"})), "C2"),
            (op("columns", "delete", json!({"address":"A1"})), "B3"),
        ] {
            let ops = [&rules[..], &[gone, set(target, 1)]].concat();
            for ops in tails(&ops, bold("G1")) {
                fails(&blank, &ops, defer, Some(1));
            }
        }
    }
}

#[test]
fn rules_already_in_the_file() {
    let input = set("C3", 1);
    let hidden = r#"<row r="3"><c r="C3" s="1"/></row>"#;
    let file = |attrs, f| {
        let rules = dvs(&[dv("A1", WHOLE, "0"), dv("C3", attrs, f)]);
        book(hidden, &format!(r#"<sheetProtection sheet="1"/>{rules}"#))
    };
    let ext = r#"<extLst><ext uri="{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:dataValidations count="1" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:dataValidation type="whole" operator="greaterThan"><x14:formula1><xm:f>SHEETS(B2)</xm:f></x14:formula1><xm:sqref>C3</xm:sqref></x14:dataValidation></x14:dataValidations></ext></extLst>"#;
    let extended = book("", &(dvs(&[dv("A1", WHOLE, "0")]) + ext));
    let two = book(
        "",
        &dvs(&[dv("A1", WHOLE, "0"), dv("C3", WHOLE, "SHEETS(B2)")]),
    );
    for defer in [false, true] {
        for (attrs, f) in [
            (WHOLE, "SHEETS(B2)"),
            (WHOLE, "1/B2"),
            (CUSTOM, "SHEETS(B2)>0"),
            (CUSTOM, "1/B2>0"),
            (CUSTOM, "C3>"),
            (CUSTOM, ""),
        ] {
            let message = fails(&file(attrs, f), slice::from_ref(&input), defer, None);
            assert!(f.is_empty() || !message.contains(f), "{message}");
        }
        fails(
            &file(CUSTOM, "C3<0"),
            slice::from_ref(&input),
            defer,
            Some(0),
        );
        saves(&file(CUSTOM, "C3>0"), slice::from_ref(&input), defer);

        // Replacing and then deleting the first rule does not claim the second.
        let mut replace = above("A1", "5");
        replace["params"]["id"] = json!("dv:1");
        let delete = op("validation", "delete", json!({"address":"A1","id":"dv:1"}));
        for ops in tails(&[replace, delete, input.clone()], bold("G1")) {
            fails(&two, &ops, defer, None);
        }
        // Read-only extension rules have their own numbering.
        let mut replace = above("A1", "-1");
        replace["params"]["id"] = json!("dv:1");
        for first in [above("A1", "-1"), replace] {
            for ops in tails(&[first, input.clone()], bold("G1")) {
                fails(&extended, &ops, defer, None);
            }
        }
        let ops = [duplicate(), above("Copy!A1", "-1"), set("Copy!C3", 1)];
        for ops in tails(&ops, bold("G1")) {
            fails(&extended, &ops, defer, Some(0));
        }
    }

    // Editing a rule of the file does not hide which op wrote a failing formula.
    let mut replace = above("A1", "5");
    replace["params"]["id"] = json!("dv:1");
    let delete = op("validation", "delete", json!({"address":"A1","id":"dv:1"}));
    for rule in [replace, delete] {
        for ops in tails(&[rule, formula("D1", "SHEETS(B2)")], bold("G1")) {
            let message = fails(&two, &ops, false, Some(1));
            assert!(message.contains("Sheet1!D1"), "{message}");
            saves(&two, &ops, true);
        }
    }
}

#[test]
fn standalone_ops_blame_themselves_only_for_their_own_faults() {
    let rule = |f| {
        let rows = r#"<row r="3"><c r="C3" s="1"/></row>"#;
        let rules = dvs(&[dv("C3", CUSTOM, f)]);
        book(rows, &format!(r#"<sheetProtection sheet="1"/>{rules}"#))
    };
    let hidden = |f: &str| {
        let row = format!(r#"<row r="1"><c r="A1" s="1"><f>{f}</f><v>1</v></c></row>"#);
        parts(&row, r#"<sheetProtection sheet="1"/>"#)
    };
    // The stale result makes recalc save something. Its cells are locked, so CSV data goes to a new tab.
    let mut signed = hidden("1+1");
    signed.push(("_xmlsignatures/sig1.xml", "<Signature/>".into()));
    let signed = zip(&signed);
    let whole = |file: &[u8], item: Value, defer| {
        let message = fails(file, slice::from_ref(&item), defer, None);
        let e = run(file, slice::from_ref(&item), defer).unwrap_err();
        assert_eq!(e["op"], item["op"], "{e}");
        message
    };
    for defer in [false, true] {
        let message = whole(&rule("C3>"), import("C3"), defer);
        assert!(!message.contains("C3>"), "{message}");
        whole(&signed, import("new:Data"), defer);

        // The rule works and the CSV value breaks it.
        fails(&rule("C3<0"), &[import("C3")], defer, Some(0));
        fails(&book("", ""), &[import("Nope!A1")], defer, Some(0));
        let saved = run(&rule("C3>0"), &[import("C3")], defer).unwrap();
        assert_eq!(cell(saved, "C3"), CellValue::Number(1.));
    }
    // The input makes a formula of the file fail.
    let unlocked = book(
        r#"<row r="1"><c r="A1" s="1"><f>IF(C3=1,SHEETS(B2),1)</f><v>1</v></c></row>"#,
        "",
    );
    let message = whole(&unlocked, import("C3"), false);
    assert!(!message.contains("SHEETS"), "{message}");

    let recalculate = |file: &[u8]| {
        let e = request(file, ("book.xlsx", None), &[recalc()], json!({})).unwrap_err();
        assert_eq!(
            (&e["code"], &e["op"]),
            (&json!("op_failed"), &json!("recalc"))
        );
        assert_eq!(e.get("op_index"), None, "{e}");
        e["message"].as_str().unwrap().to_owned()
    };
    let message = recalculate(&zip(&hidden("SHEETS(B2)")));
    assert!(
        message.contains("Sheet1!A1") && !message.contains("SHEETS"),
        "{message}"
    );
    recalculate(&signed);
}

#[test]
fn values_keep_their_type() {
    let tagged = |a, value| set(a, value);
    for defer in [false, true] {
        let ops = [
            set("A1", "42"),
            set("A2", "=1+1"),
            set("A3", true),
            set("A4", 2.5),
            tagged("A5", json!({"type":"Text","value":"=x"})),
            tagged("A6", json!({"type":"Bool","value":false})),
            tagged("A7", json!({"type":"Empty"})),
            bold("A8"),
            tagged("B1", json!({"type":"Formula","value":"A4*2"})),
            formula("B2", "=A4*4"),
        ];
        let file = run(&book("", ""), &ops, defer).unwrap();
        for (a, value) in [
            ("A1", CellValue::Text("42".into())),
            ("A2", CellValue::Text("=1+1".into())),
            ("A3", CellValue::Bool(true)),
            ("A4", CellValue::Number(2.5)),
            ("A5", CellValue::Text("=x".into())),
            ("A6", CellValue::Bool(false)),
            ("A7", CellValue::Empty),
        ] {
            assert_eq!(cell(file.clone(), a), value, "{a}");
        }
        if !defer {
            assert_eq!(cell(file.clone(), "B1"), CellValue::Number(5.));
            assert_eq!(cell(file, "B2"), CellValue::Number(10.));
        }
    }
    for value in [
        json!({"type":"Text"}),
        json!({"type":"Text","value":1}),
        json!({"type":"Formula","value":1}),
        json!({"type":"Number","value":"1"}),
        json!({"type":"Bool","value":"TRUE"}),
        json!({"type":"Empty","value":1}),
    ] {
        let e = run(&book("", ""), &[set("B1", 1), set("A1", value)], false).unwrap_err();
        assert_eq!(
            (&e["code"], &e["op_index"]),
            (&json!("invalid_params"), &json!(1)),
            "{e}"
        );
    }
    let mut number = formula("A1", "");
    number["params"]["value"] = json!(5);
    let e = run(&book("", ""), &[set("B1", 1), number], false).unwrap_err();
    assert_eq!(
        (&e["code"], &e["op_index"]),
        (&json!("invalid_params"), &json!(1))
    );
}

#[test]
fn signatures_and_macros_need_consent() {
    let mut signed = parts("", "");
    signed.push(("_xmlsignatures/sig1.xml", "<Signature/>".into()));
    let signed = zip(&signed);
    let ops = [set("A1", 1)];
    for defer in [false, true] {
        // The save as a whole is refused, not one op of it.
        for ops in [ops.to_vec(), vec![bold("A1"), set("B1", 1)]] {
            fails(&signed, &ops, defer, None);
        }
        let root = json!({"defer":defer,"strip_signatures":true});
        let saved = request(&signed, ("book.xlsx", None), &ops, root).unwrap();
        let wb = XlsxWorkbook::from_bytes(saved, Default::default()).unwrap();
        assert!(!wb.info().digitally_signed);
    }

    let mut macros = parts("", "");
    macros[0].1 = macros[0].1.replace(
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
    );
    let macros = zip(&macros);
    let recalc = [recalc()];
    for ops in [&ops[..], &recalc] {
        let to = |output, root| request(&macros, ("book.xlsm", Some(output)), ops, root);
        let e = to("out.xlsx", json!({})).unwrap_err();
        assert_eq!(e.get("op_index"), None, "{e}");
        assert!(
            e["hint"].as_str().unwrap().contains("allow_macro_loss"),
            "{e}"
        );
        to("out.xlsx", json!({"allow_macro_loss":true})).unwrap();
        to("out.xlsm", json!({})).unwrap();
    }
}

#[test]
fn standalone_ops_do_not_mix() {
    let ops = [set("A1", 1), recalc()];
    let e = run(&book("", ""), &ops, false).unwrap_err();
    assert_eq!(e["code"], "invalid_params", "{e}");
}
