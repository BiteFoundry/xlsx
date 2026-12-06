use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command as Process, Output},
};

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use bitefoundry_mcp::{handle_json_line, validate_schema_additional_properties, McpHandler};
use bitefoundry_serve::{harden_router, HardenedServeConfig, ServeOptions};
use bitefoundry_theme::{editorial_dark, SemanticStyles};
use bitefoundry_xlsx::CellCoord;
use clap::Parser;
use http_body_util::BodyExt;
use ratatui::{
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    Terminal,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xlsx_cli::{
    cli::{Cli, Command},
    mcp::{self, XlsxMcp},
    ops::PathScope,
    serve,
    tui::App,
};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/budget_kr.xlsx");

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("xlsx").chain(args.iter().copied()))
}

fn xlsx(args: &[&str]) -> Output {
    Process::new(env!("CARGO_BIN_EXE_xlsx"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// Copies the fixture into a fresh directory and returns (dir guard, workbook path).
fn workbook() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.xlsx");
    fs::copy(FIXTURE, &path).unwrap();
    (dir, path)
}

fn rpc(id: u32, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

async fn mcp_call(handler: &XlsxMcp, read_only: bool, name: &str, args: Value) -> Value {
    let line = rpc(1, "tools/call", json!({ "name": name, "arguments": args }));
    let reply = handle_json_line(&line, &mcp::config(read_only), handler)
        .await
        .unwrap();
    serde_json::from_str(&reply).unwrap()
}

fn tool_names(list: &Value) -> Vec<&str> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect()
}

fn tool_failed(reply: &Value) -> bool {
    reply["error"].is_object() || reply["result"]["isError"] == true
}

// ---------------------------------------------------------------- CLI parsing

#[test]
fn cli_parses_the_v010_command_set() {
    let bare = parse(&["budget.xlsx"]).unwrap();
    assert_eq!(bare.file.as_deref(), Some(Path::new("budget.xlsx")));
    assert!(bare.command.is_none());

    assert!(matches!(
        parse(&["open", "budget.xlsx"]).unwrap().command,
        Some(Command::Open { .. })
    ));

    let info = parse(&["info", "budget.xlsx", "--json"]).unwrap();
    assert!(info.wants_json());
    assert!(matches!(
        info.command,
        Some(Command::Info { json: true, .. })
    ));

    match parse(&["get", "budget.xlsx", "예산!B2", "--formulas", "--json"])
        .unwrap()
        .command
    {
        Some(Command::Get {
            address,
            formulas: true,
            json: true,
            ..
        }) => assert_eq!(address, "예산!B2"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(parse(&["get", "b.xlsx", "A1", "--values", "--formulas"]).is_err());

    match parse(&["set", "b.xlsx", "B2", "-1500", "-o", "out.xlsx"])
        .unwrap()
        .command
    {
        Some(Command::Set { value, output, .. }) => {
            assert_eq!(value, "-1500");
            assert_eq!(output.as_deref(), Some(Path::new("out.xlsx")));
        }
        other => panic!("unexpected {other:?}"),
    }

    match parse(&["mcp", "--read-only", "--root", "books"])
        .unwrap()
        .command
    {
        Some(Command::Mcp { read_only, root }) => {
            assert!(read_only);
            assert_eq!(root.as_deref(), Some(Path::new("books")));
        }
        other => panic!("unexpected {other:?}"),
    }

    match parse(&["serve"]).unwrap().command {
        Some(Command::Serve {
            host,
            port,
            read_only,
            root,
        }) => {
            assert_eq!((host.as_str(), port, read_only), ("127.0.0.1", 0, false));
            assert!(root.is_none());
        }
        other => panic!("unexpected {other:?}"),
    }

    assert!(parse(&[]).is_err());
    assert!(parse(&["patch", "b.xlsx", "A1"]).is_err());
    assert!(parse(&["get", "b.xlsx", "A1", "--dry-run"]).is_err());
}

#[test]
fn cli_reports_json_error_envelope_and_exit_code_1() {
    let out = xlsx(&["info", "does-not-exist.xlsx", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stdout_json(&out);
    assert_eq!(err["ok"], false);
    assert_eq!(err["error"]["code"], "command_error");

    let usage = xlsx(&["get", "b.xlsx"]);
    assert_eq!(usage.status.code(), Some(1));
}

// ---------------------------------------------------------------- --root containment

#[test]
fn path_scope_keeps_paths_inside_root() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(root.path().join("book.xlsx"), b"x").unwrap();
    fs::create_dir(root.path().join("sub")).unwrap();
    fs::write(outside.path().join("other.xlsx"), b"x").unwrap();
    let canon_root = fs::canonicalize(root.path()).unwrap();

    let scope = PathScope::new(Some(root.path())).unwrap();
    assert!(scope.resolve("book.xlsx").unwrap().starts_with(&canon_root));
    assert!(scope
        .resolve("sub/new.xlsx")
        .unwrap()
        .starts_with(&canon_root));
    let absolute_inside = root.path().join("book.xlsx");
    assert!(scope.resolve(absolute_inside.to_str().unwrap()).is_ok());

    for escape in [
        "../book.xlsx".to_string(),
        "sub/../../book.xlsx".to_string(),
        "missing/../../x.xlsx".to_string(),
        outside.path().join("other.xlsx").display().to_string(),
    ] {
        let err = scope.resolve(&escape).unwrap_err();
        assert!(err.to_string().contains("outside --root"), "{escape}");
    }

    let open = PathScope::new(None).unwrap();
    assert_eq!(
        open.resolve("../x.xlsx").unwrap(),
        PathBuf::from("../x.xlsx")
    );
    assert!(PathScope::new(Some(&root.path().join("nope"))).is_err());
}

// ---------------------------------------------------------------- MCP

#[tokio::test]
async fn mcp_exposes_four_tools_and_read_only_hides_set() {
    let handler = XlsxMcp::new(PathScope::default());
    let names: Vec<&str> = handler.tools().iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["xlsx_info", "xlsx_list_sheets", "xlsx_get", "xlsx_set"]
    );
    for tool in handler.tools() {
        validate_schema_additional_properties(&tool.input_schema).unwrap();
    }

    let list = rpc(1, "tools/list", json!({}));
    let rw: Value = serde_json::from_str(
        &handle_json_line(&list, &mcp::config(false), &handler)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tool_names(&rw).len(), 4);

    let ro: Value = serde_json::from_str(
        &handle_json_line(&list, &mcp::config(true), &handler)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        tool_names(&ro),
        ["xlsx_info", "xlsx_list_sheets", "xlsx_get"]
    );

    let (_dir, book) = workbook();
    let blocked = mcp_call(
        &handler,
        true,
        "xlsx_set",
        json!({ "path": book, "address": "B2", "value": 1 }),
    )
    .await;
    assert!(tool_failed(&blocked), "{blocked}");
    assert_eq!(fs::read(&book).unwrap(), fs::read(FIXTURE).unwrap());
}

#[tokio::test]
async fn mcp_rejects_paths_outside_root_and_bad_arguments() {
    let root = tempfile::tempdir().unwrap();
    let handler = XlsxMcp::new(PathScope::new(Some(root.path())).unwrap());

    let escaped = mcp_call(&handler, false, "xlsx_info", json!({ "path": "../x.xlsx" })).await;
    assert!(tool_failed(&escaped));
    assert!(escaped.to_string().contains("outside --root"), "{escaped}");

    let escaped_output = mcp_call(
        &handler,
        false,
        "xlsx_set",
        json!({ "path": "in.xlsx", "address": "B2", "value": 1, "output_path": "../out.xlsx" }),
    )
    .await;
    assert!(escaped_output.to_string().contains("outside --root"));

    let bad_mode = mcp_call(
        &handler,
        false,
        "xlsx_get",
        json!({ "path": "in.xlsx", "address": "B2", "mode": "raw" }),
    )
    .await;
    assert!(bad_mode.to_string().contains("mode must be"), "{bad_mode}");

    let unknown_arg = mcp_call(
        &handler,
        false,
        "xlsx_info",
        json!({ "path": "in.xlsx", "dry_run": true }),
    )
    .await;
    assert!(tool_failed(&unknown_arg));
}

// ---------------------------------------------------------------- HTTP

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn request(method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8788");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    }
    .unwrap()
}

fn hardened(root: &Path, read_only: bool) -> (Router, String) {
    let (_addr, config) = HardenedServeConfig::from_options(&ServeOptions::loopback(8788)).unwrap();
    let token = config.auth.auth.token().unwrap().to_string();
    let scope = PathScope::new(Some(root)).unwrap();
    (
        harden_router(serve::router(scope, read_only), &config),
        token,
    )
}

#[tokio::test]
async fn http_routes_enforce_auth_root_and_read_only() {
    let root = tempfile::tempdir().unwrap();
    let (app, token) = hardened(root.path(), true);
    let t = Some(token.as_str());

    let (status, _) = send(&app, request("GET", "/api/info?path=b.xlsx", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(&app, request("GET", "/api/info?path=..%2Fb.xlsx", t, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, _) = send(
        &app,
        request("GET", "/api/get?path=..%2Fb.xlsx&address=A1", t, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let set = json!({ "path": "b.xlsx", "address": "B2", "value": 1 });
    let (status, body) = send(&app, request("POST", "/api/set", t, Some(set))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.to_string().contains("--read-only"), "{body}");

    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (status, body) = send(&app, request("POST", "/mcp", t, Some(list.clone()))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        tool_names(&body),
        ["xlsx_info", "xlsx_list_sheets", "xlsx_get"]
    );

    let (writable, token) = hardened(root.path(), false);
    let (_, body) = send(&writable, request("POST", "/mcp", Some(&token), Some(list))).await;
    assert_eq!(tool_names(&body).len(), 4);

    let (status, _) = send(&writable, request("GET", "/api/query", Some(&token), None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- end to end (budget_kr.xlsx)

#[test]
fn budget_kr_cli_info_get_set_with_recalc() {
    let (dir, book) = workbook();
    let book_s = book.to_str().unwrap();

    let info = stdout_json(&xlsx(&["info", book_s, "--json"]));
    let names: Vec<&str> = info["sheets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["예산", "요약"]);
    assert_eq!(info["date1904"], false);
    assert_eq!(info["sheets"][0]["formula_count"], 1);

    let b11 = stdout_json(&xlsx(&["get", book_s, "예산!B11", "--formulas", "--json"]));
    assert_eq!(b11["cells"][0]["address"], "B11");
    assert!(b11["cells"][0]["formula"]
        .as_str()
        .unwrap()
        .contains("SUM(B2:B10)"));
    assert_eq!(b11["cells"][0]["value"]["value"], 4000.0);

    let values = xlsx(&["get", book_s, "/예산/A1:B2"]);
    assert!(values.status.success());
    let text = String::from_utf8(values.stdout).unwrap();
    assert_eq!(text.lines().next(), Some("항목\t금액"));

    let first_sheet = xlsx(&["get", book_s, "B11"]);
    assert_eq!(String::from_utf8_lossy(&first_sheet.stdout).trim(), "4000");

    let out = dir.path().join("out.xlsx");
    let set = xlsx(&[
        "set",
        book_s,
        "예산!B2",
        "1500",
        "-o",
        out.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let set = stdout_json(&set);
    assert_eq!(set["edited"]["after"]["value"], 1500.0);
    let recalculated = set["recalculated"].as_array().unwrap();
    let after = |sheet: &str, row: u64, col: u64| {
        recalculated
            .iter()
            .find(|c| c["sheet"] == sheet && c["coord"]["row"] == row && c["coord"]["col"] == col)
            .map(|c| c["after"]["value"].as_f64().unwrap())
    };
    assert_eq!(after("예산", 11, 2), Some(4500.0));
    let summary = after("요약", 2, 2).unwrap();
    assert!((summary - 4950.0).abs() < 1e-6, "{summary}");

    // -o leaves the source untouched.
    let original = xlsx(&["get", book_s, "예산!B11"]);
    assert_eq!(String::from_utf8_lossy(&original.stdout).trim(), "4000");

    let range_set = xlsx(&["set", book_s, "A1:B2", "5"]);
    assert_eq!(range_set.status.code(), Some(1));
}

#[tokio::test]
async fn budget_kr_mcp_get_and_set_in_place() {
    let (dir, _book) = workbook();
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());

    let sheets = mcp_call(
        &handler,
        false,
        "xlsx_list_sheets",
        json!({ "path": "budget.xlsx" }),
    )
    .await;
    assert_eq!(
        sheets["result"]["structuredContent"]["sheets"],
        json!(["예산", "요약"])
    );

    let set = mcp_call(
        &handler,
        false,
        "xlsx_set",
        json!({ "path": "budget.xlsx", "address": "/예산/B3", "value": 3000 }),
    )
    .await;
    assert!(!tool_failed(&set), "{set}");

    let get = mcp_call(
        &handler,
        false,
        "xlsx_get",
        json!({ "path": "budget.xlsx", "address": "예산!B11", "mode": "formulas" }),
    )
    .await;
    let cell = &get["result"]["structuredContent"]["cells"][0];
    assert_eq!(cell["value"]["value"], 4500.0, "{get}");
    assert!(cell["formula"].as_str().unwrap().contains("SUM"));
}

#[tokio::test]
async fn budget_kr_http_get_and_set_to_output() {
    let (dir, _book) = workbook();
    let (app, token) = hardened(dir.path(), false);
    let t = Some(token.as_str());
    let b11 = |path: &str| format!("/api/get?path={path}&address=B11");

    let (status, body) = send(&app, request("GET", "/api/info?path=budget.xlsx", t, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sheets"][0]["name"], "예산");

    let set =
        json!({ "path": "budget.xlsx", "address": "B2", "value": 1500, "output_path": "out.xlsx" });
    let (status, body) = send(&app, request("POST", "/api/set", t, Some(set))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let output = body["output"].as_str().unwrap();
    assert!(
        output.ends_with("out.xlsx") && !output.starts_with(r"\\?\"),
        "{output}"
    );

    let (_, body) = send(&app, request("GET", &b11("out.xlsx"), t, None)).await;
    assert_eq!(body["cells"][0]["value"]["value"], 4500.0, "{body}");
    let (_, body) = send(&app, request("GET", &b11("budget.xlsx"), t, None)).await;
    assert_eq!(body["cells"][0]["value"]["value"], 4000.0, "{body}");
}

// ---------------------------------------------------------------- TUI

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn screen(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn tui_edits_cell_with_live_recalc_and_switches_sheets() {
    let (_dir, book) = workbook();
    let mut app = App::open(&book, SemanticStyles::new(editorial_dark())).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    // Wide Hangul glyphs leave a blank trailing cell in the test buffer.
    let text = screen(&terminal).replace(' ', "");
    assert!(text.contains("A1fx항목"), "{text}");
    assert!(text.contains("예산") && text.contains("요약"), "{text}");

    app.state.cursor = CellCoord { row: 2, col: 2 };
    app.handle_key(key(KeyCode::Enter));
    assert!(app.is_editing());
    for _ in 0..4 {
        app.handle_key(key(KeyCode::Backspace));
    }
    for ch in "1500".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.is_editing(), "{:?}", app.toasts.current());
    let b11 = &app.grid.cells[&(11, 2)];
    assert_eq!(b11.value, bitefoundry_xlsx::CellValue::Number(4500.0));

    app.handle_key(key(KeyCode::Char('f')));
    assert!(app.state.show_formulas);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.sheet_name(), "요약");
    assert!(app.state.show_formulas);
    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(app.sheet_name(), "예산");

    app.handle_key(key(KeyCode::Char('?')));
    assert!(app.help);
    terminal.draw(|f| app.draw(f)).unwrap();
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.help && !app.quit);

    // Korean 2-beolsik: ㅂ is the q key.
    app.handle_key(key(KeyCode::Char('ㅂ')));
    assert!(app.quit);
}
