//! Page images over MCP, fonts from `--font-dir`, and `xlsx audit`.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use bitefoundry_mcp::handle_json_line;
use bitefoundry_media::{ContactSheetLayout, ContactSheetOptions, GridCols};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    fs,
    io::{Cursor, Write},
    path::Path,
    process::{Command, Output, Stdio},
};
use tower::ServiceExt;
use xlsx_cli::{
    mcp::{self, XlsxMcp},
    ops::PathScope,
    serve,
};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/budget_kr.xlsx");

fn xlsx(args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xlsx"));
    command.args(args).envs(env.iter().copied());
    command.output().unwrap()
}

fn call(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})
}

/// One reply of `xlsx mcp --root dir`.
fn stdio(dir: &Path, flags: &[&str], env: &[(&str, &Path)], name: &str, args: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_xlsx"))
        .arg("mcp")
        .arg("--root")
        .arg(dir)
        .args(flags)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", call(name, args)).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn http(dir: &Path, read_only: bool, name: &str, args: Value) -> Value {
    let app = serve::router(PathScope::new(Some(dir)).unwrap(), read_only);
    let request = axum::http::Request::post("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(axum::body::Body::from(call(name, args).to_string()))
        .unwrap();
    run(async {
        let reply = app.oneshot(request).await.unwrap();
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    })
}

fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(future)
}

/// One reply of the handler in this process.
fn tool(dir: &Path, name: &str, args: Value) -> Value {
    let handler = XlsxMcp::new(PathScope::new(Some(dir)).unwrap());
    let line = call(name, args).to_string();
    let reply = run(handle_json_line(&line, &mcp::config(false), &handler));
    serde_json::from_str(&reply.unwrap()).unwrap()
}

fn preview(params: Value) -> Value {
    json!({"op":"page_preview","path":"book.xlsx","params":params})
}

fn export(output: &str, extra: Value) -> Value {
    let mut args =
        json!({"path":"book.xlsx","format":"png","scope":"workbook","output_path":output});
    let map = args.as_object_mut().unwrap();
    map.extend(extra.as_object().unwrap().clone());
    args
}

fn failed(reply: &Value) -> bool {
    reply["result"]["isError"] == true
}

fn body(reply: &Value) -> &Value {
    assert!(!failed(reply), "{reply}");
    &reply["result"]["structuredContent"]
}

fn message(reply: &Value) -> &str {
    assert!(failed(reply), "{reply}");
    let error = &reply["result"]["structuredContent"]["error"];
    error["message"].as_str().unwrap()
}

/// The PNG blocks of a reply, which starts with one text block.
fn images(reply: &Value) -> Vec<Vec<u8>> {
    let blocks = reply["result"]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "text");
    let image = |b: &Value| {
        assert_eq!(
            (&b["type"], &b["mimeType"]),
            (&json!("image"), &json!("image/png"))
        );
        STANDARD.decode(b["data"].as_str().unwrap()).unwrap()
    };
    blocks[1..].iter().map(image).collect()
}

fn reader(png: &[u8]) -> png::Reader<Cursor<&[u8]>> {
    png::Decoder::new(Cursor::new(png)).read_info().unwrap()
}

fn size(png: &[u8]) -> (u32, u32) {
    let reader = reader(png);
    (reader.info().width, reader.info().height)
}

/// Checks every pixel row of each page against its tile, and that both images end together.
fn assert_tiles(sheet: &[u8], pages: &[&[u8]], cols: usize) {
    let (w, h) = size(pages[0]);
    let options = ContactSheetOptions::default();
    let grid = GridCols::from_usize(cols).unwrap();
    let layout = ContactSheetLayout::new(pages.len(), w, h, grid, &options).unwrap();
    assert_eq!(size(sheet), (layout.sheet_w, layout.sheet_h));
    let mut sheet = reader(sheet);
    let mut tiles: Vec<_> = pages.iter().map(|png| reader(png)).collect();
    let mut inked = 0;
    for y in 0..layout.sheet_h {
        let row = sheet.next_row().unwrap().unwrap();
        for (i, tile) in tiles.iter_mut().enumerate() {
            let (col, row_of) = ((i % cols) as u32, (i / cols) as u32);
            let left = options.padding_px + col * (w + options.gap_px);
            let top = options.padding_px + row_of * (h + options.label_height_px + options.gap_px);
            if (top..top + h).contains(&y) {
                let expected = tile.next_row().unwrap().unwrap();
                let from = left as usize * 4;
                assert!(
                    row.data()[from..from + w as usize * 4] == *expected.data(),
                    "{i} {y}"
                );
                inked += usize::from(expected.data().iter().any(|&b| b < 128));
            }
        }
    }
    assert!(sheet.next_row().unwrap().is_none() && inked > 100);
}

fn files(dir: &Path) -> Vec<String> {
    let names = fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = names
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// `book.xlsx` in a fresh directory, after `ops`.
fn book(ops: Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    body(&tool(
        dir.path(),
        "xlsx_new",
        json!({"output_path":"book.xlsx"}),
    ));
    body(&tool(
        dir.path(),
        "xlsx_edit",
        json!({"path":"book.xlsx","ops":ops}),
    ));
    dir
}

fn set(address: &str, value: impl Into<Value>) -> Value {
    json!({"op":"set","params":{"address":address,"value":value.into()}})
}

fn formula(address: &str, value: &str) -> Value {
    json!({"op":"set","params":{"address":address,"value":value,"formula":true}})
}

fn format(address: &str, patch: Value) -> Value {
    json!({"op":"format","params":{"address":address,"patch":patch}})
}

/// Three full pages of text on A4 paper.
fn long_book() -> tempfile::TempDir {
    book(
        (1..=120)
            .map(|i| set(&format!("A{i}"), format!("Row {i} text")))
            .collect(),
    )
}

#[test]
fn preview_images_follow_the_request_on_both_transports() {
    let dir = long_book();
    let temp = tempfile::tempdir().unwrap();
    let env = [("TMPDIR", temp.path())];
    let over_stdio = |params| {
        let args = preview(params);
        stdio(dir.path(), &["--read-only"], &env, "xlsx_inspect", args)
    };
    let over_http = |params| http(dir.path(), true, "xlsx_inspect", preview(params));
    for call in [&over_stdio as &dyn Fn(Value) -> Value, &over_http] {
        let plain = call(json!({"page":2}));
        assert_eq!(
            (&body(&plain)["page"], &body(&plain)["page_count"]),
            (&json!(2), &json!(3))
        );
        assert!(images(&plain).is_empty());

        let page = |n: u32| {
            let reply = call(json!({"scope":"Sheet1","page":n,"inline_image":true}));
            assert_eq!(body(&reply)["page"], n);
            images(&reply).remove(0)
        };
        let (first, third) = (page(1), page(3));
        // A4 at the default 150 DPI.
        assert_eq!(size(&first), (1241, 1754));

        let reply = call(json!({"scope":"Sheet1","pages":[3,1],"inline_image":true}));
        assert!(images(&reply) == [third.clone(), first.clone()]);
        let pages = body(&reply)["pages"].as_array().unwrap();
        assert_eq!(pages.iter().map(|p| &p["page"]).collect::<Vec<_>>(), [3, 1]);

        // A grid alone returns one image: of the pages asked for, or of all.
        let reply = call(json!({"scope":"A1:B120","pages":[3,1],"grid":2}));
        let sheets = images(&reply);
        assert_eq!(sheets.len(), 1);
        assert_tiles(&sheets[0], &[&third, &first], 2);
        let reply = call(json!({"grid":"auto","dpi":30}));
        assert_eq!(images(&reply).len(), 1);
        assert_eq!(body(&reply)["pages"].as_array().unwrap().len(), 3);

        for bad in [
            json!({"page":1,"pages":[1]}),
            json!({"pages":[]}),
            json!({"pages":[4],"inline_image":true}),
            json!({"page":0}),
            json!({"grid":0}),
            json!({"grid":"wide"}),
            json!({"dpi":601,"inline_image":true}),
        ] {
            assert!(failed(&call(bad.clone())), "{bad}");
        }
    }
    assert_eq!(files(dir.path()), ["book.xlsx"]);
    assert!(files(temp.path()).is_empty());
}

#[test]
fn a4_at_600_dpi_streams_single_pages_and_two_columns() {
    let dir = long_book();
    let args = |extra: Value| {
        let mut params = json!({"dpi":600,"pages":[1,2]});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        preview(params)
    };
    let single = stdio(
        dir.path(),
        &[],
        &[],
        "xlsx_inspect",
        args(json!({"inline_image":true})),
    );
    let pages = images(&single);
    assert_eq!(size(&pages[0]), (4961, 7016));
    let sheet = images(&http(
        dir.path(),
        true,
        "xlsx_inspect",
        args(json!({"grid":2})),
    ));
    assert_eq!(size(&sheet[0]), (9958, 7052));
    assert_tiles(&sheet[0], &[&pages[0], &pages[1]], 2);
}

#[test]
fn grid_export_saves_one_new_file() {
    let dir = long_book();
    let source = fs::read(dir.path().join("book.xlsx")).unwrap();
    let export = |output: &str, extra| tool(dir.path(), "xlsx_export", export(output, extra));
    let reply = export("grid.png", json!({"grid":2,"inline_image":true,"dpi":72}));
    assert_eq!(body(&reply)["files"].as_array().unwrap().len(), 1);
    let saved = fs::read(dir.path().join("grid.png")).unwrap();
    assert!(images(&reply) == [saved.clone()]);

    let reply = export("page.png", json!({"inline_image":true,"dpi":72}));
    let pages = images(&reply);
    let pages: Vec<_> = pages.iter().map(Vec::as_slice).collect();
    assert_eq!(pages.len(), 3);
    assert_tiles(&saved, &pages, 2);
    let names = files(dir.path());
    let expected = [
        "book.xlsx",
        "grid.png",
        "page-001.png",
        "page-002.png",
        "page-003.png",
    ];
    assert_eq!(names, expected);

    let grid = json!({"grid":"auto","dpi":72});
    assert!(message(&export("grid.png", grid.clone())).contains("already exists"));
    assert!(failed(&export("book.xlsx", grid.clone())));
    assert!(failed(&export("../out.png", grid.clone())));
    #[cfg(unix)]
    {
        let link = |name: &str, to: &str| {
            std::os::unix::fs::symlink(dir.path().join(to), dir.path().join(name)).unwrap()
        };
        link("link.png", "target.png");
        link("same.png", "book.xlsx");
        for name in ["link.png", "same.png"] {
            assert!(failed(&export(name, grid.clone())), "{name}");
            fs::remove_file(dir.path().join(name)).unwrap();
        }
        fs::hard_link(dir.path().join("book.xlsx"), dir.path().join("hard.png")).unwrap();
        assert!(failed(&export("hard.png", grid.clone())));
        fs::remove_file(dir.path().join("hard.png")).unwrap();
    }
    for bad in [
        json!({"grid":0}),
        json!({"grid":"2"}),
        json!({"inline_image":"yes"}),
    ] {
        assert!(failed(&export("bad.png", bad)));
    }
    let csv = json!({"path":"book.xlsx","format":"csv","output_path":"bad.csv","grid":2});
    assert!(message(&tool(dir.path(), "xlsx_export", csv)).contains("png"));
    assert_eq!(files(dir.path()), names);
    assert!(fs::read(dir.path().join("grid.png")).unwrap() == saved);
    assert!(fs::read(dir.path().join("book.xlsx")).unwrap() == source);
}

#[test]
fn grid_takes_only_auto_or_a_positive_whole_number() {
    let dir = long_book();
    for grid in [
        json!(null),
        json!(0),
        json!(-1),
        json!(1.5),
        json!("2"),
        json!(true),
    ] {
        let grid = json!({"grid":grid});
        for (name, args) in [
            ("xlsx_inspect", preview(grid.clone())),
            ("xlsx_export", export("bad.png", grid.clone())),
        ] {
            for reply in [
                tool(dir.path(), name, args.clone()),
                http(dir.path(), false, name, args),
            ] {
                let error = &reply["result"]["structuredContent"]["error"];
                assert_eq!(error["code"], "invalid_params", "{grid} {reply}");
            }
        }
    }
    assert_eq!(files(dir.path()), ["book.xlsx"]);
}

#[test]
fn missing_glyphs_name_the_font_of_turned_cells() {
    // A private use character that no font draws.
    let dir = book(json!([
        set("A1", "x \u{10FFFD}"),
        format("A1", json!({"font_name":"Old Face","text_rotation":45})),
    ]));
    for kind in ["pdf", "png"] {
        let args = json!({"format":kind});
        let reply = tool(
            dir.path(),
            "xlsx_export",
            export(&format!("a.{kind}"), args),
        );
        let warning = &body(&reply)["warnings"][0];
        assert_eq!(warning["count"], 1, "{kind}");
        assert_eq!(warning["requested_fonts"], json!(["Old Face"]), "{kind}");
    }
}

/// A usable installed font file without Hangul.
#[cfg(target_os = "linux")]
fn latin_font() -> Option<std::path::PathBuf> {
    use cosmic_text::fontdb::Source;
    use read_fonts::{FontRef, TableProvider};
    let fonts = cosmic_text::FontSystem::new();
    let db = fonts.db();
    let usable = |data: &[u8], index| {
        let font = FontRef::from_index(data, index).ok()?;
        let cmap = font.cmap().ok()?;
        let free = font.os2().ok()?.fs_type() == 0;
        Some(free && cmap.map_codepoint('A').is_some() && cmap.map_codepoint('가').is_none())
    };
    let found = db.faces().find_map(|face| {
        let Source::File(path) = &face.source else {
            return None;
        };
        (db.with_face_data(face.id, usable) == Some(Some(true))).then(|| path.clone())
    });
    found
}

/// Child processes see no installed font here, only those of `--font-dir`.
#[cfg(target_os = "linux")]
#[test]
fn font_dir_missing_glyphs_and_no_fonts() {
    let Some(font) = latin_font() else {
        eprintln!("skipped: no installed font without Hangul");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("fonts.conf");
    let empty = home.path().join("empty");
    let fonts = home.path().join("fonts");
    fs::create_dir(&empty).unwrap();
    fs::create_dir(&fonts).unwrap();
    fs::copy(&font, fonts.join(font.file_name().unwrap())).unwrap();
    let xml = format!("<fontconfig><dir>{}</dir></fontconfig>", empty.display());
    fs::write(&config, xml).unwrap();
    let env = [("FONTCONFIG_FILE", config.as_path()), ("HOME", &empty)];
    let with_env = [env[0], env[1], ("BITEFOUNDRY_FONT_DIR", &fonts)];
    let flag = ["--font-dir", fonts.to_str().unwrap()];

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.xlsx");
    fs::copy(FIXTURE, &path).unwrap();
    let path = path.to_str().unwrap();

    // Without a font only the metadata is available, and nothing is saved.
    let none = |name, args| stdio(dir.path(), &[], &env, name, args);
    body(&none("xlsx_inspect", preview(json!({}))));
    let audit = json!({"op":"audit","path":"book.xlsx"});
    for (name, args) in [
        ("xlsx_inspect", preview(json!({"inline_image":true}))),
        // An empty range draws no text, and fails all the same.
        (
            "xlsx_inspect",
            preview(json!({"scope":"R500:T505","inline_image":true})),
        ),
        (
            "xlsx_inspect",
            preview(json!({"scope":"R500:T505","grid":"auto"})),
        ),
        (
            "xlsx_export",
            export("none.pdf", json!({"scope":"R500:T505","format":"pdf"})),
        ),
        ("xlsx_inspect", audit.clone()),
        ("xlsx_export", export("none.png", json!({}))),
        ("xlsx_export", export("none.png", json!({"grid":2}))),
    ] {
        let reply = none(name, args);
        let text = message(&reply);
        assert!(
            text.contains("Install a font") && text.contains("--font-dir"),
            "{text}"
        );
    }
    assert_eq!(files(dir.path()), ["book.xlsx"]);

    // The flag and the variable load the same font, and each glyph counts once at any size.
    let mut seen = vec![];
    for (flags, env, dpi) in [
        (&flag[..], &env[..], 150),
        (&[], &with_env, 150),
        (&flag, &env, 600),
    ] {
        let args = preview(json!({"scope":"workbook","grid":2,"dpi":dpi}));
        let reply = stdio(dir.path(), flags, env, "xlsx_inspect", args);
        let warnings = body(&reply)["warnings"].as_array().unwrap().clone();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "missing_glyphs");
        assert_eq!(warnings[0]["scripts"], json!(["Hang"]));
        assert!(warnings[0]["count"].as_u64().unwrap() > 0);
        assert!(warnings[0]["sample_chars"].as_str().unwrap().contains('예'));
        assert!(warnings[0]["hint"].as_str().unwrap().contains("--font-dir"));
        assert!(warnings[0]["requested_fonts"].is_array());
        seen.push(warnings);
    }
    assert!(seen.iter().all(|w| *w == seen[0]), "{seen:?}");
    let reply = stdio(dir.path(), &flag, &env, "xlsx_inspect", audit);
    let findings = body(&reply)["findings"].as_array().unwrap();
    let missing = findings.iter().find(|f| f["check"] == "missing_glyphs");
    assert_eq!(missing.unwrap()["count"], seen[0][0]["count"]);

    // A preview cut to fit keeps its image, its warning and the mark that it was cut.
    let cut = [flag[0], flag[1], "--max-output-chars", "700"];
    for (params, count) in [
        (json!({"page":1,"inline_image":true}), 1),
        (json!({"pages":[1,1],"inline_image":true}), 2),
        (json!({"pages":[1,1],"grid":2}), 1),
    ] {
        let args = preview(params.clone());
        let whole = stdio(dir.path(), &flag, &env, "xlsx_inspect", args.clone());
        let reply = stdio(dir.path(), &cut, &env, "xlsx_inspect", args);
        assert!(body(&whole).to_string().chars().count() > 700, "{params}");
        assert!(body(&reply).to_string().chars().count() <= 700, "{params}");
        assert_eq!(body(&reply)["truncated"], true);
        assert_eq!(body(&reply)["page"], params["page"]);
        assert_eq!(body(&reply)["warnings"], body(&whole)["warnings"]);
        assert_eq!(body(&reply)["warnings"][0]["code"], "missing_glyphs");
        assert_eq!(images(&reply).len(), count);
        assert!(images(&reply) == images(&whole), "{params}");
    }

    // A result cut to fit keeps the warning once, and a saved file is never reported as failed.
    let save = |max: usize, output: &str| {
        let max = max.to_string();
        let flags = [flag[0], flag[1], "--max-output-chars", &max];
        stdio(
            dir.path(),
            &flags,
            &env,
            "xlsx_export",
            export(output, json!({"grid":2})),
        )
    };
    let full = save(32_000, "a.png");
    assert_eq!(body(&full)["warnings"], json!(seen[0]));
    let length = body(&full).to_string().chars().count();
    let cut = save(length - 1, "b.png");
    assert_eq!(body(&cut)["truncated"], true);
    assert_eq!(body(&cut)["warnings"], json!(seen[0]));
    assert_eq!(
        cut["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .matches("missing_glyphs")
            .count(),
        1
    );
    let tiny = save(60, "c.png");
    assert_eq!(body(&tiny)["saved"], true);
    assert_eq!(files(dir.path()), ["a.png", "b.png", "book.xlsx", "c.png"]);

    // The CLI takes the flag on every command and refuses a directory that is not there.
    let out = xlsx(&["errors", path, flag[0], flag[1]], &env);
    assert!(out.status.success(), "{out:?}");
    let out = xlsx(&["audit", path, "--font-dir", "/nope", "--json"], &env);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("font directory not found"));
}

#[test]
fn audit_reports_what_readers_see_without_calculating() {
    let long = "a long sentence that needs several lines in a narrow column";
    let series = |name: Value| {
        let mut s = json!({"values_formula":"Sheet1!$C$1:$C$2"});
        s.as_object_mut()
            .unwrap()
            .extend(name.as_object().unwrap().clone());
        s
    };
    let dir = book(json!([
        {"op":"sheet","action":"add","params":{"name":"Back"}},
        formula("A1", "1/0"),
        formula("A2", "1/0+98765"),
        set("B1", 123456789012u64),
        set("B2", 7),
        set("C1", 1.23456),
        set("C2", 2.5),
        set("C3", 45000),
        set("C4", 123456789012345u64),
        set("D1", long),
        set("D3", long),
        set("E1", "Dear {{name}},"),
        set("E2", "<todo>"),
        set("E3", "Finished {this}"),
        format("A2", json!({"hidden":true})),
        format("B1:C2", json!({"num_fmt":"0.00"})),
        format("C3", json!({"num_fmt":"yyyy-mm-dd"})),
        format("D1:D3", json!({"wrap_text":true})),
        {"op":"columns","action":"size","params":{"address":"B1","width":6}},
        {"op":"columns","action":"size","params":{"address":"C1","width":14}},
        {"op":"columns","action":"size","params":{"address":"D1","width":12}},
        {"op":"rows","action":"size","params":{"address":"A1","pt":15}},
        {"op":"rows","action":"size","params":{"address":"A3","pt":300}},
        formula("Back!A1", "1/0"),
        formula("Back!A2", "1/0+98765"),
        set("Back!A3", "Lorem ipsum dolor"),
        format("Back!A2", json!({"hidden":true})),
        {"op":"chart","action":"add","params":{"sheet":"Sheet1","type":"col","series":[
            series(json!({"name_formula":"Sheet1!$E$3"})),
            series(json!({})),
            series(json!({"name":"Costs"}))
        ]}},
        {"op":"page_setup","params":{"sheet":"Sheet1","area":"A1:A1","footer":"&LTODO &P"}},
        {"op":"sheet","action":"hide","params":{"sheet":"Back"}}
    ]));
    let protect = json!([
        {"op":"protection","action":"set","params":{"scope":"Sheet1"}},
        {"op":"protection","action":"set","params":{"scope":"Back"}}
    ]);
    let protect = json!({"path":"book.xlsx","ops":protect});
    body(&tool(dir.path(), "xlsx_edit", protect));
    let path = dir.path().join("book.xlsx");
    let before = fs::read(&path).unwrap();
    let reply = tool(
        dir.path(),
        "xlsx_inspect",
        json!({"op":"audit","path":"book.xlsx"}),
    );
    let report = body(&reply);
    let findings = report["findings"].as_array().unwrap();
    let text = |f: &Value, key: &str| f[key].as_str().unwrap_or_default().to_owned();
    let mut found: Vec<_> = findings
        .iter()
        .map(|f| {
            format!(
                "{} {} {}",
                text(f, "check"),
                text(f, "sheet"),
                text(f, "address")
            )
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "cell_error Back A1",
            "cell_error Back A2",
            "cell_error Sheet1 A1",
            "cell_error Sheet1 A2",
            "numeric_display_rounding Sheet1 C1",
            "numeric_display_rounding Sheet1 C4",
            "numeric_overflow Sheet1 B1",
            "unnamed_series Sheet1 ",
            "unresolved_placeholder Back A3",
            "unresolved_placeholder Sheet1 E1",
            "unresolved_placeholder Sheet1 E2",
            "wrapped_text_clipped Sheet1 D1",
        ],
        "{findings:#?}"
    );
    let series = findings.iter().find(|f| f["check"] == "unnamed_series");
    assert_eq!(series.unwrap()["series"], 2);
    for f in findings.iter().filter(|f| f["check"] == "cell_error") {
        assert_eq!(f["error"], "#DIV/0!");
        assert_eq!(f["formula"].is_null(), f["address"] == "A2", "{f}");
    }
    assert!(!reply.to_string().contains("98765"));
    assert_eq!(
        report["summary"],
        json!({"sheets":2,"warnings":10,"info":2})
    );

    // The command prints the same report.
    let file = path.to_str().unwrap();
    let out = xlsx(&["audit", file, "--json"], &[]);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        *report
    );
    let out = xlsx(&["audit", file], &[]);
    let lines = String::from_utf8(out.stdout).unwrap();
    assert!(lines.contains("numeric_overflow Sheet1 B1") && lines.contains("10 warnings, 2 info"));
    assert!(!lines.contains("98765"));

    // A small budget continues at the next offset.
    let (mut offset, mut paged) = (json!(0), vec![]);
    while !offset.is_null() {
        let args = json!({"op":"audit","path":"book.xlsx","params":{"offset":offset}});
        let reply = stdio(
            dir.path(),
            &["--max-output-chars", "1200"],
            &[],
            "xlsx_inspect",
            args,
        );
        let part = body(&reply);
        paged.extend(part["findings"].as_array().unwrap().clone());
        offset = part["next_offset"].clone();
    }
    assert_eq!(paged, *findings);
    assert!(fs::read(&path).unwrap() == before);

    // HTTP keeps its routes.
    let app = serve::router(PathScope::new(Some(dir.path())).unwrap(), false);
    let request = axum::http::Request::get("/api/audit?path=book.xlsx");
    let request = request.body(axum::body::Body::empty()).unwrap();
    assert_eq!(run(app.oneshot(request)).unwrap().status(), 404);
}

#[test]
fn audit_skips_numbers_hidden_by_a_data_bar() {
    let bar = |address: &str, show: bool, priority: u32| {
        let rule = json!({"kind":"DataBar","thresholds":[{"kind":"Min"},{"kind":"Max"}],
            "colors":[{"Rgb":"FF4A91DC"}],"show_value":show});
        json!({"op":"conditional_format","action":"upsert","params":{"address":address,"rule":rule,"priority":priority}})
    };
    let mut ops = vec![
        format("A1:C2", json!({"num_fmt":"0.00"})),
        json!({"op":"columns","action":"size","params":{"address":"A1:C1","width":6}}),
    ];
    for column in ["A", "B", "C"] {
        ops.push(set(&format!("{column}1"), 123456789012u64));
        ops.push(set(&format!("{column}2"), 1.23456));
    }
    // The first rule over a cell decides.
    ops.extend([
        bar("A1:A2", false, 1),
        bar("B1:B2", true, 2),
        bar("A1:B2", false, 3),
    ]);
    let dir = book(json!(ops));
    let args = json!({"op":"audit","path":"book.xlsx"});
    let reply = tool(dir.path(), "xlsx_inspect", args);
    let findings = body(&reply)["findings"].as_array().unwrap();
    let mut found: Vec<_> = findings
        .iter()
        .map(|f| format!("{} {}", f["address"], f["check"]).replace('"', ""))
        .collect();
    found.sort();
    let expected = [
        "B1 numeric_overflow",
        "B2 numeric_display_rounding",
        "C1 numeric_overflow",
        "C2 numeric_display_rounding",
    ];
    assert_eq!(found, expected);
}

#[test]
fn audit_follows_a_rule_that_stops_a_data_bar() {
    let rule = |address: &str, priority: u32, rule: Value| json!({"op":"conditional_format","action":"upsert","params":{"address":address,"rule":rule,"priority":priority}});
    let stop = |bound: &str| json!({"kind":"CellIs","operator":"GreaterThan","formulas":[bound],"stop_if_true":true});
    let bar = |low: Value| {
        json!({"kind":"DataBar","thresholds":[low,{"kind":"Max"}],
            "colors":[{"Rgb":"FF4A91DC"}],"show_value":false})
    };
    let cells = [
        format("A1:B3", json!({"num_fmt":"0.00"})),
        format("A4", json!({"num_fmt":"0.0000000"})),
        json!({"op":"columns","action":"size","params":{"address":"A1:B1","width":6}}),
        set("A1", 123456789012u64),
        set("A2", -123456789012i64),
        set("A3", 1.23456),
        set("A4", 50),
        set("B1", 123456789012u64),
        set("B3", 1.23456),
        set("D1", 100),
    ];
    let min = || json!({"kind":"Min"});
    // Only A1 is over 100 in A, and B is under the bar alone. The last two books also hold rules
    // that need the engine, which the audit leaves uncalculated: the bar still hides B1 there,
    // though TRUE would stop it.
    for rules in [
        vec![rule("A1:A4", 1, stop("100")), rule("A1:B4", 2, bar(min()))],
        vec![
            rule("A1:A4", 1, stop("$D$1")),
            rule("A1:B4", 2, bar(min())),
            rule(
                "B1:B3",
                1,
                json!({"kind":"Expression","formulas":["TRUE"],"stop_if_true":true}),
            ),
        ],
        vec![
            rule("A1:A4", 1, stop("100")),
            rule(
                "A1:B4",
                2,
                bar(json!({"kind":"Formula","value":"$D$1-100"})),
            ),
            json!({"op":"protection","action":"set","params":{"scope":"Sheet1"}}),
        ],
    ] {
        let dir = book(json!([&cells[..], &rules[..]].concat()));
        let before = fs::read(dir.path().join("book.xlsx")).unwrap();
        let args = json!({"op":"audit","path":"book.xlsx"});
        let reply = tool(dir.path(), "xlsx_inspect", args);
        let findings = body(&reply)["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{rules:?} {findings:?}");
        assert_eq!(findings[0]["check"], "numeric_overflow");
        assert_eq!(findings[0]["address"], "A1");
        assert!(fs::read(dir.path().join("book.xlsx")).unwrap() == before);
    }
}

#[test]
fn audit_reads_rounding_past_digits_of_the_format() {
    let dir = book(json!([
        set("A1", 2.4),
        set("A2", 2),
        format("A1:A2", json!({"num_fmt":"\"Q1 \"0"})),
    ]));
    let args = json!({"op":"audit","path":"book.xlsx"});
    let reply = tool(dir.path(), "xlsx_inspect", args);
    let findings = body(&reply)["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["check"], "numeric_display_rounding");
    assert_eq!(
        (&findings[0]["address"], &findings[0]["shown"]),
        (&json!("A1"), &json!("Q1 2"))
    );
}

#[test]
fn audit_does_not_recalculate_a_pending_workbook() {
    let dir = book(json!([set("A1", 1)]));
    let args = json!({"path":"book.xlsx","defer":true,"ops":[formula("A1", "1/0")]});
    body(&tool(dir.path(), "xlsx_edit", args));
    let audit = || {
        tool(
            dir.path(),
            "xlsx_inspect",
            json!({"op":"audit","path":"book.xlsx"}),
        )
    };
    assert_eq!(body(&audit())["findings"], json!([]));
    let args = json!({"path":"book.xlsx","ops":[{"op":"recalc"}]});
    body(&tool(dir.path(), "xlsx_edit", args));
    assert_eq!(body(&audit())["findings"][0]["error"], "#DIV/0!");
}
