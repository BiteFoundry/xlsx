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
use bitefoundry_xlsx::{CellCoord, CellValue};
use clap::Parser;
use http_body_util::BodyExt;
use ratatui::{
    backend::TestBackend,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    Terminal,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xlsx_cli::{
    cli::{Cli, Command},
    mcp::{self, XlsxMcp},
    ops,
    ops::PathScope,
    serve,
    studio::geom::{EditMode, ModalView},
    tui::StudioApp,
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
fn studio_launch_forms() {
    use clap::CommandFactory;
    use xlsx_cli::cli::{
        resolve_launch, InteractiveLaunch::*, LaunchPlan::*, ProtocolArg, UiFlags,
    };
    Cli::command().debug_assert();
    let plan = |args: &[&str]| resolve_launch(&parse(args).unwrap()).unwrap();
    let ui = UiFlags::default();
    let text = UiFlags {
        text_ui: true,
        ..ui
    };
    let path = PathBuf::from("foo.xlsx");
    for args in [&[][..], &["new"]] {
        assert_eq!(
            plan(args),
            Interactive(Blank {
                open_files_drawer: false,
                ui
            })
        );
    }
    assert_eq!(
        plan(&["open"]),
        Interactive(Blank {
            open_files_drawer: true,
            ui
        })
    );
    assert_eq!(
        plan(&["--text-ui"]),
        Interactive(Blank {
            open_files_drawer: false,
            ui: text
        })
    );
    assert_eq!(
        plan(&["--protocol", "kitty"]),
        Interactive(Blank {
            open_files_drawer: false,
            ui: UiFlags {
                protocol: ProtocolArg::Kitty,
                ..ui
            }
        })
    );
    assert_eq!(
        plan(&["foo.xlsx"]),
        Interactive(OpenFile {
            path: path.clone(),
            ui
        })
    );
    for args in [
        &["--text-ui", "foo.xlsx"][..],
        &["open", "foo.xlsx", "--text-ui"],
    ] {
        assert_eq!(
            plan(args),
            Interactive(OpenFile {
                path: path.clone(),
                ui: text
            })
        );
    }
    assert_eq!(
        plan(&["new", "foo.xlsx", "--ko"]),
        Interactive(CreateAndOpen {
            path: path.clone(),
            ui: UiFlags { ko: true, ..ui }
        })
    );
    assert_eq!(
        plan(&["new", "foo.xlsx", "--no-open", "--json"]),
        Create { path, json: true }
    );
}

#[test]
fn interactive_tty_required_before_creation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.xlsx");
    let file = path.to_str().unwrap();
    for args in [&[][..], &["open"], &["new", file], &[file]] {
        let out = xlsx(args);
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8(out.stderr).unwrap();
        for hint in [
            "TTY",
            "info",
            "list-sheets",
            "get",
            "set",
            "edit",
            "new --no-open",
            "mcp",
            "serve",
        ] {
            assert!(err.contains(hint), "{err}");
        }
    }
    assert!(!path.exists());
    for flag in ["--no-open", "--json"] {
        let out = xlsx(&["new", flag]);
        assert_eq!(out.status.code(), Some(1));
        let msg = if flag == "--json" {
            stdout_json(&out).to_string()
        } else {
            String::from_utf8(out.stderr).unwrap()
        };
        assert!(msg.contains("FILE is required with --no-open or --json"));
    }
    let out = xlsx(&["new", file, "--json"]);
    assert!(out.status.success() && path.is_file());
    assert!(stdout_json(&out)["output"]
        .as_str()
        .unwrap()
        .ends_with("new.xlsx"));
    assert!(!xlsx(&["new", file, "--no-open"]).status.success());
    let plain = dir.path().join("plain.xlsx");
    let out = xlsx(&["new", plain.to_str().unwrap(), "--no-open"]);
    assert!(out.status.success() && plain.is_file());
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .starts_with("created "));
}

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

    assert!(parse(&[]).is_ok());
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
async fn mcp_preserves_legacy_contract_and_hides_all_three_writes() {
    let handler = XlsxMcp::new(PathScope::default());
    let names: Vec<&str> = handler.tools().iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        &names[..4],
        ["xlsx_info", "xlsx_list_sheets", "xlsx_get", "xlsx_set"]
    );
    assert_eq!(&names[4..], ["xlsx_new", "xlsx_edit"]);
    let path = json!({"type":"string","description":"Path to a .xlsx or .xlsm workbook"});
    let address = json!({"type":"string","description":"Cell or range: \"/예산/A1:C11\", \"예산!B2\", \"'My Sheet'!A1\", or \"B11\" (first sheet)"});
    let schema = |properties: Value, required: Value| {
        json!({
            "type":"object","properties":properties,"required":required,"additionalProperties":false
        })
    };
    let path_only = schema(json!({"path":path}), json!(["path"]));
    let legacy = [
        path_only.clone(),
        path_only,
        schema(
            json!({"path":path,"address":address,"mode":{"type":"string","enum":["values","formulas"],"default":"values"}}),
            json!(["path", "address"]),
        ),
        schema(
            json!({"path":path,"address":address,"value":{"type":["string","number","boolean"]},"output_path":{"type":"string","description":"Save the edited workbook here instead of overwriting path"}}),
            json!(["path", "address", "value"]),
        ),
    ];
    for (tool, expected) in handler.tools().iter().zip(legacy) {
        assert_eq!(tool.input_schema, expected);
    }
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
    assert_eq!(tool_names(&rw), names);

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
    let new_path = book.with_file_name("blank.xlsx");
    for (tool, args) in [
        ("xlsx_new", json!({"output_path":new_path})),
        ("xlsx_edit", json!({"path":book,"edits":[number("B2",1)]})),
    ] {
        let reply = mcp_call(&handler, true, tool, args).await;
        assert!(
            tool_failed(&reply) && reply.to_string().contains("read-only"),
            "{reply}"
        );
    }
    assert!(!new_path.exists());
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
    assert_eq!(
        tool_names(&body),
        [
            "xlsx_info",
            "xlsx_list_sheets",
            "xlsx_get",
            "xlsx_set",
            "xlsx_new",
            "xlsx_edit"
        ]
    );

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

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}
fn type_in(app: &mut StudioApp, s: &str) {
    for c in s.chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
}
fn enter(app: &mut StudioApp, s: &str) {
    type_in(app, s);
    app.handle_key(key(KeyCode::Enter));
}
fn go(app: &mut StudioApp, address: &str) {
    app.handle_key(ctrl(KeyCode::Char('g')));
    enter(app, address);
}
fn submit(app: &mut StudioApp, path: &Path) {
    assert!(matches!(app.ui.modal, Some(ModalView::PathInput(_))));
    app.handle_event(Event::Paste(path.to_str().unwrap().into()));
    app.handle_key(key(KeyCode::Enter));
}
fn studio_screen(app: &mut StudioApp) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    screen(&terminal)
}
fn cell(app: &StudioApp, row: u32, col: u32) -> &bitefoundry_xlsx::CellData {
    &app.session
        .active_grid(app.session.position.active_sheet_id)
        .unwrap()
        .cells[&(row, col)]
}

#[test]
fn tui_edits_cell_with_live_recalc_and_switches_sheets() {
    use KeyCode::*;
    let (_dir, book) = workbook();
    let mut app = StudioApp::open(&book, SemanticStyles::new(editorial_dark())).unwrap();
    let text = studio_screen(&mut app).replace(' ', "");
    assert!(text.contains("A1[×][✓]fx항목"), "{text}");
    assert!(text.contains("예산") && text.contains("요약"), "{text}");
    go(&mut app, "B2");
    app.handle_key(key(F(2)));
    assert!(app.is_editing());
    assert_eq!(app.ui.draft, "1000");
    app.handle_key(key(Enter));
    assert!(app.session.undo_label().is_none() && !app.session.is_dirty());
    app.handle_key(key(Up));
    app.handle_key(key(F(2)));
    for _ in 0..4 {
        app.handle_key(key(Backspace));
    }
    enter(&mut app, "1500");
    assert!(!app.is_editing(), "{:?}", app.toasts.current());
    assert_eq!(app.ui.view.selection.active, CellCoord { row: 3, col: 2 });
    assert_eq!(cell(&app, 11, 2).value, CellValue::Number(4500.0));
    app.handle_key(key(F(2)));
    app.handle_key(key(Tab));
    assert_eq!(app.ui.view.selection.active, CellCoord { row: 3, col: 3 });
    app.handle_key(ctrl(Char('`')));
    assert!(app.ui.show_formulas);
    app.handle_key(ctrl(PageDown));
    assert_eq!(app.sheet_name(), "요약");
    assert!(app.ui.show_formulas);
    go(&mut app, "B2");
    assert_eq!(app.sheet_name(), "요약");
    assert_eq!(app.ui.view.selection.active, CellCoord { row: 2, col: 2 });
    app.handle_key(ctrl(PageUp));
    assert_eq!(app.sheet_name(), "예산");

    app.handle_key(key(F(1)));
    type_in(&mut app, "w?");
    assert!(matches!(app.ui.modal, Some(ModalView::Help(_))));
    assert!(studio_screen(&mut app).contains("Keyboard Shortcuts"));
    app.handle_key(key(Esc));
    assert!(app.ui.modal.is_none() && !app.quit);
    for c in ['q', 'f', '?', 'ㅂ'] {
        app.handle_key(key(Char(c)));
        assert!(matches!(app.ui.mode, EditMode::Enter { .. }));
        assert_eq!(app.ui.draft, c.to_string());
        app.handle_key(key(Esc));
    }
    app.handle_key(ctrl(Char('q')));
    assert!(!app.quit && matches!(app.ui.modal, Some(ModalView::Confirm(_))));
    app.handle_key(key(Char('d')));
    assert!(app.quit);
    assert_eq!(
        ops::open(&book).unwrap().read_sheet("예산").unwrap().cells[&(2, 2)].value,
        CellValue::Number(1000.)
    );
}

#[test]
fn u1_scenario_a_blank_recalc_history_and_save_as() {
    use KeyCode::*;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sum.xlsx");
    let mut app = StudioApp::blank().unwrap();
    assert!(app.session.is_untitled());
    assert_eq!(app.sheet_name(), "Sheet1");
    for s in ["10", "20", "=SUM(A1:A2)"] {
        enter(&mut app, s);
    }
    assert_eq!(cell(&app, 3, 1).value, CellValue::Number(30.));
    app.handle_key(key(Up));
    app.handle_key(key(F(2)));
    assert_eq!(app.ui.draft, "=SUM(A1:A2)");
    enter(&mut app, "+1");
    assert_eq!(cell(&app, 3, 1).value, CellValue::Number(31.));
    app.handle_key(ctrl(Char('z')));
    assert_eq!(cell(&app, 3, 1).formula.as_deref(), Some("SUM(A1:A2)"));
    app.handle_key(ctrl(Char('y')));
    assert_eq!(cell(&app, 3, 1).value, CellValue::Number(31.));
    app.handle_key(ctrl(Char('z')));
    assert_eq!(cell(&app, 3, 1).value, CellValue::Number(30.));
    app.handle_key(ctrl(Char('s')));
    submit(&mut app, &path);
    assert!(!app.session.is_dirty());
    let sheet = ops::open(&path).unwrap().read_sheet("Sheet1").unwrap();
    assert_eq!(sheet.cells[&(3, 1)].formula.as_deref(), Some("SUM(A1:A2)"));
    assert_eq!(sheet.cells[&(3, 1)].value, CellValue::Number(30.));
}

#[test]
fn u2_bounded_history_dirty_marker_and_save_on_quit() {
    use KeyCode::*;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.xlsx");
    let mut app = StudioApp::blank().unwrap();
    enter(&mut app, "1");
    app.handle_key(ctrl(Char('s')));
    submit(&mut app, &path);
    enter(&mut app, "2");
    assert!(studio_screen(&mut app)
        .lines()
        .next()
        .unwrap()
        .contains('*'));
    app.handle_key(ctrl(Char('z')));
    assert!(!app.session.is_dirty());
    assert!(!studio_screen(&mut app)
        .lines()
        .next()
        .unwrap()
        .contains('*'));
    app.handle_key(ctrl(Char('y')));
    app.handle_key(ctrl(Char('s')));
    app.handle_key(ctrl(Char('z')));
    enter(&mut app, "3");
    assert!(app.session.is_dirty() && app.session.redo_label().is_none());
    assert!(studio_screen(&mut app)
        .lines()
        .next()
        .unwrap()
        .contains('*'));
    for _ in 0..ops::MAX_UNDO_STEPS {
        enter(&mut app, "4");
    }
    let mut n = 0;
    while app.session.undo_label().is_some() {
        app.handle_key(ctrl(Char('z')));
        n += 1;
        assert!(n <= 200);
    }
    assert_eq!(n, 200);
    app.handle_key(ctrl(Char('q')));
    assert!(!app.quit);
    app.handle_key(key(Enter));
    assert!(app.quit && !app.session.is_dirty());
    assert_eq!(
        ops::open(&path)
            .unwrap()
            .read_sheet("Sheet1")
            .unwrap()
            .cells[&(2, 1)]
            .value,
        CellValue::Number(3.)
    );
}

#[test]
fn u3_draft_mode_ime_and_external_paste() {
    use KeyCode::*;
    let mut app = StudioApp::blank().unwrap();
    enter(&mut app, "10");
    app.handle_key(key(F(8)));
    type_in(&mut app, "ㅎㅏㄴ");
    assert_eq!(app.ui.draft, "한");
    app.handle_key(key(F(6)));
    assert!(app.text_ui && app.session.is_dirty());
    assert!(studio_screen(&mut app).contains("한"));
    app.handle_key(KeyEvent::new(Enter, KeyModifiers::ALT));
    assert_eq!(app.ui.draft, "한\n");
    app.handle_key(ctrl(Char('z')));
    assert_eq!(app.ui.draft, "한");
    app.handle_key(ctrl(Char('y')));
    app.handle_key(key(F(6)));
    assert!(!app.text_ui && app.is_editing());
    assert_eq!(app.ui.draft, "한\n");
    app.handle_key(key(Esc));
    app.handle_key(ctrl(Char('z')));
    assert!(!app.session.is_dirty());
    app.handle_key(key(F(8)));
    app.handle_event(Event::Paste("=1+2".into()));
    app.handle_key(key(Enter));
    assert_eq!(cell(&app, 1, 1).value, CellValue::Text("=1+2".into()));
    assert!(cell(&app, 1, 1).formula.is_none());
    for k in [
        Char('='),
        Char('1'),
        Char('+'),
        Char('2'),
        Tab,
        Char('b'),
        Enter,
        Char('c'),
    ] {
        app.handle_event(Event::Key(key(k)));
        app.handle_event(Event::Key(KeyEvent {
            kind: KeyEventKind::Release,
            ..key(k)
        }));
    }
    app.tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    assert_eq!(app.ui.draft, "=1+2\tb\nc");
    app.handle_event(Event::Key(key(Tab)));
    app.handle_event(Event::FocusGained);
    assert_eq!(cell(&app, 2, 1).value, CellValue::Text("=1+2\tb\nc".into()));
    assert_eq!(app.ui.view.selection.active, CellCoord { row: 2, col: 2 });
    enter(&mut app, "'=1+2");
    assert_eq!(cell(&app, 2, 2).value, CellValue::Text("=1+2".into()));
    // 2-key rollover (`=` + `S` within 16ms) must still commit as a formula, not literal paste.
    app.handle_event(Event::Key(key(Char('='))));
    app.handle_event(Event::Key(key(Char('1'))));
    app.tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    enter(&mut app, "+2");
    assert_eq!(cell(&app, 3, 2).formula.as_deref(), Some("1+2"));
    assert_eq!(cell(&app, 3, 2).value, CellValue::Number(3.));
    // 3+ char single-line unframed ConPTY burst (`=1+2`) stays literal text.
    for ch in ['=', '1', '+', '2'] {
        app.handle_event(Event::Key(key(Char(ch))));
    }
    app.tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    app.handle_key(key(Enter));
    assert_eq!(cell(&app, 4, 2).value, CellValue::Text("=1+2".into()));
    assert!(cell(&app, 4, 2).formula.is_none());
}

#[test]
fn scenario_b_external_change_save_as_rescue_and_reload() {
    use KeyCode::*;
    let (dir, book) = workbook();
    let copy = dir.path().join("rescue.xlsx");
    let mut app = StudioApp::open(&book, SemanticStyles::new(editorial_dark())).unwrap();
    assert_eq!(cell(&app, 11, 2).value, CellValue::Number(4000.));
    assert!(cell(&app, 11, 2).formula.as_ref().unwrap().contains("SUM"));
    go(&mut app, "B2");
    enter(&mut app, "1500");
    assert_eq!(cell(&app, 11, 2).value, CellValue::Number(4500.));
    app.handle_key(ctrl(PageDown));
    assert!(matches!(cell(&app,2,2).value,CellValue::Number(n) if (n-4950.).abs()<1e-6));
    assert!(xlsx(&["set", book.to_str().unwrap(), "예산!B2", "700"])
        .status
        .success());
    let external = fs::read(&book).unwrap();
    app.handle_event(Event::FocusGained);
    assert!(studio_screen(&mut app).contains("Modified"));
    app.handle_key(ctrl(Char('s')));
    assert!(matches!(app.ui.modal, Some(ModalView::List(_))));
    app.handle_key(key(Enter));
    submit(&mut app, &copy);
    assert_eq!(fs::read(&book).unwrap(), external);
    assert_eq!(
        ops::open(&copy).unwrap().read_sheet("예산").unwrap().cells[&(2, 2)].value,
        CellValue::Number(1500.)
    );
    app.handle_key(ctrl(PageUp));
    go(&mut app, "B2");
    enter(&mut app, "3000");
    app.handle_key(key(F(10)));
    assert!(matches!(app.ui.modal, Some(ModalView::Confirm(_))));
    app.handle_key(key(Char('d')));
    assert_eq!(cell(&app, 2, 2).value, CellValue::Number(1500.));
}

#[test]
fn u4_panic_teardown_child() {
    const CHILD: &str = "XLSX_STUDIO_PANIC_CHILD";
    if std::env::var_os(CHILD).is_some() {
        bitefoundry_tui_chrome::install_panic_hook();
        bitefoundry_tui_chrome::register_panic_cleanup(|| eprintln!("studio cleanup ran"));
        panic!("isolated studio panic");
    }
    let result = Process::new(std::env::current_exe().unwrap())
        .args(["--exact", "u4_panic_teardown_child", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let err = String::from_utf8_lossy(&result.stderr);
    assert!(
        err.contains("studio cleanup ran") && err.contains("isolated studio panic"),
        "{err}"
    );
    let out = String::from_utf8_lossy(&result.stdout);
    assert!(out.contains("\x1b[?1006l"), "{out:?}");
    for code in ["?25h", "?2004l", "?1049l", "?2026l"] {
        assert!(out.contains(code), "{out:?}");
    }
    let launch = xlsx(&["--text-ui"]);
    assert!(!launch.status.success() && String::from_utf8_lossy(&launch.stderr).contains("TTY"));
}

fn number(address: &str, value: i32) -> Value {
    json!({"op":"set","address":address,"value":{"type":"Number","value":value}})
}

fn batch() -> Value {
    json!([number("A1",1200), {"op":"set","address":"A2","value":{"type":"Formula","value":"=A1*2"}}])
}

#[test]
fn cli_creates_lists_edits_and_prints_sparse_grids() {
    use std::{io::Write, process::Stdio};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.xlsx");
    let file = path.to_str().unwrap();
    let new = ["new", file, "--no-open", "--json"];
    assert_eq!(stdout_json(&xlsx(&new))["output"], file);
    let conflict = xlsx(&new);
    assert_eq!(conflict.status.code(), Some(1));
    assert_eq!(stdout_json(&conflict)["ok"], false);
    let sheets = stdout_json(&xlsx(&["list-sheets", file, "--json"]));
    assert_eq!(sheets["sheets"], json!(["Sheet1"]));
    assert_eq!(
        String::from_utf8(xlsx(&["list-sheets", FIXTURE]).stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["예산", "요약"]
    );
    let edit = stdout_json(&xlsx(&["edit", file, &batch().to_string(), "--json"]));
    assert_eq!(edit["output"], file, "{edit}");
    let cells = stdout_json(&xlsx(&["get", file, "A1:A2", "--formulas", "--json"]));
    assert_eq!(cells["cells"][1]["value"]["value"], 2400.0, "{cells}");
    assert!(cells["cells"][1]["formula"]
        .as_str()
        .unwrap()
        .contains("A1*2"));
    let copy = dir.path().join("copy.xlsx");
    let copy = copy.to_str().unwrap();
    let mut child = Process::new(env!("CARGO_BIN_EXE_xlsx"))
        .args(["edit", file, "-", "-o", copy, "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let items = json!([{"op":"clear","address":"A2:B2","kind":"contents"},number("XFD65",9)]);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(items.to_string().as_bytes())
        .unwrap();
    let saved = stdout_json(&child.wait_with_output().unwrap());
    assert_eq!(saved["output"], copy, "{saved}");
    let range = "A1:XFD65";
    let text = xlsx(&["get", copy, range]);
    assert_eq!(
        String::from_utf8(text.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["A1\t1200", "XFD65\t9"]
    );
    let sparse = stdout_json(&xlsx(&["get", copy, range, "--json"]));
    assert_eq!(sparse["cells"][1]["address"], "XFD65");
    let original = stdout_json(&xlsx(&["get", file, "A2", "--json"]));
    assert_eq!(original["cells"][0]["value"]["value"], 2400.0);
    assert!(xlsx(&["set", file, "A1", "=1"]).status.success());
    let text = stdout_json(&xlsx(&["get", file, "A1", "--formulas", "--json"]));
    assert_eq!(
        text["cells"][0]["value"],
        json!({"type":"Text","value":"=1"})
    );
}

#[tokio::test]
async fn http_validates_the_entire_batch_before_saving() {
    let dir = tempfile::tempdir().unwrap();
    let (app, token) = hardened(dir.path(), false);
    let t = Some(token.as_str());
    let new = json!({"output_path":"demo.xlsx"});
    let edit = json!({"path":"demo.xlsx","edits":batch()});
    let (ro, ro_token) = hardened(dir.path(), true);
    for (uri, body) in [("/api/new", &new), ("/api/edit", &edit)] {
        assert_eq!(
            send(
                &ro,
                request("POST", uri, Some(&ro_token), Some(body.clone()))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
    for (uri, expected) in [
        ("/api/list-sheets?path=demo.xlsx", StatusCode::NOT_FOUND),
        ("/api/get?path=demo.xlsx", StatusCode::BAD_REQUEST),
        (
            "/api/get?path=demo.xlsx&address=A1&mode=raw",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, body) = send(&app, request("GET", uri, t, None)).await;
        assert_eq!(status, expected);
        assert_eq!(body["ok"], false, "{body}");
    }
    for expected in [StatusCode::OK, StatusCode::CONFLICT] {
        let (status, body) = send(&app, request("POST", "/api/new", t, Some(new.clone()))).await;
        assert_eq!(status, expected, "{body}");
    }
    let (status, body) = send(
        &app,
        request("GET", "/api/list-sheets?path=demo.xlsx", t, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"sheets":["Sheet1"]}));
    let original = fs::read(dir.path().join("demo.xlsx")).unwrap();
    let (status, body) = send(
        &app,
        request("GET", "/api/get?path=demo.xlsx&address=XFE1", t, None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");
    let bad = json!({"path":"demo.xlsx","edits":[number("A1",2),number("XFE1",3)]});
    let (status, body) = send(&app, request("POST", "/api/edit", t, Some(bad))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.to_string().contains("edit 2") && body.to_string().contains("XFE1"),
        "{body}"
    );
    let mut malformed = request("POST", "/api/edit", t, Some(json!({})));
    *malformed.body_mut() = Body::from("{");
    assert_eq!(send(&app, malformed).await.0, StatusCode::BAD_REQUEST);
    for invalid in [
        json!({"op":"set","address":"A1","value":{"type":"Number","value":true}}),
        json!({"op":"set","address":"A1","value":{"type":"Text","value":"x","extra":1}}),
        json!({"op":"set","address":"A1:B2","value":{"type":"Empty"}}),
        json!({"op":"clear","address":"A1","kind":"invalid"}),
        json!({"op":"clear","address":"A1","kind":"all","extra":1}),
        number("missing!A1", 9),
    ] {
        let bad = json!({"path":"demo.xlsx","edits":[invalid]});
        let (status, body) = send(&app, request("POST", "/api/edit", t, Some(bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {body}");
    }
    assert_eq!(fs::read(dir.path().join("demo.xlsx")).unwrap(), original);
    let (status, body) = send(&app, request("POST", "/api/edit", t, Some(edit))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = send(
        &app,
        request("GET", "/api/get?path=demo.xlsx&address=A2", t, None),
    )
    .await;
    assert_eq!(body["cells"][0]["value"]["value"], 2400.0);
}

#[tokio::test]
async fn mcp_creates_and_edits_a_copy_and_rejects_unknown_fields() {
    let dir = tempfile::tempdir().unwrap();
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());
    let create = json!({"output_path":"demo.xlsx"});
    let edit = json!({"path":"demo.xlsx","edits":batch(),"output_path":"edited.xlsx","strip_signatures":false,"force_unprotect":false});
    for (tool, mut args) in [("xlsx_new", create), ("xlsx_edit", edit)] {
        args["extra"] = json!(1);
        assert!(tool_failed(
            &mcp_call(&handler, false, tool, args.clone()).await
        ));
        args.as_object_mut().unwrap().remove("extra");
        let reply = mcp_call(&handler, false, tool, args).await;
        assert!(!tool_failed(&reply), "{reply}");
    }
    let get = mcp_call(
        &handler,
        false,
        "xlsx_get",
        json!({"path":"edited.xlsx","address":"A2"}),
    )
    .await;
    assert_eq!(
        get["result"]["structuredContent"]["cells"][0]["value"]["value"],
        2400.0
    );
}

#[tokio::test]
async fn s1_refuses_linked_or_out_of_scope_write_targets() {
    let (root, book) = workbook();
    let (app, token) = hardened(root.path(), false);
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("outside.xlsx");
    let t = Some(token.as_str());
    fs::hard_link(&book, root.path().join("alias.xlsx")).unwrap();
    fs::create_dir(root.path().join("sub")).unwrap();
    let mut targets = vec![
        "../outside.xlsx",
        "sub",
        "missing/out.xlsx",
        secret.to_str().unwrap(),
    ];
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&book, root.path().join("link.xlsx")).unwrap();
        symlink("absent.xlsx", root.path().join("dangling.xlsx")).unwrap();
        symlink("sub", root.path().join("linked_dir")).unwrap();
        targets.extend(["link.xlsx", "dangling.xlsx"]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_file;
        // Junctions exercise both live and dangling reparse points without Developer Mode.
        for (alias, destination) in [("linked_dir", "sub"), ("dangling", "missing")] {
            let result = Process::new("cmd.exe")
                .current_dir(root.path())
                .args(["/D", "/C", "mklink", "/J", alias, destination])
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        targets.push("dangling");
        match symlink_file(&book, root.path().join("link.xlsx")) {
            Ok(()) => {
                symlink_file("absent.xlsx", root.path().join("dangling.xlsx")).unwrap();
                targets.extend(["link.xlsx", "dangling.xlsx"]);
            }
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("File symlink creation unavailable ({e}), testing junctions")
            }
            Err(e) => panic!("{e}"),
        }
    }
    targets.push("linked_dir/child.xlsx");
    for path in targets {
        for (route, body) in [
            ("/api/new", json!({"output_path":path})),
            (
                "/api/set",
                json!({"path":"budget.xlsx","output_path":path,"address":"A1","value":4}),
            ),
            ("/api/edit", json!({"path":path,"edits":[number("A1",7)]})),
        ] {
            let (status, body) = send(&app, request("POST", route, t, Some(body))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} {route} {body}");
            assert!(!body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(secret.to_str().unwrap()));
        }
    }
    let alias = json!({"path":"budget.xlsx","output_path":"alias.xlsx","edits":[number("B2",3)]});
    assert_eq!(
        send(&app, request("POST", "/api/edit", t, Some(alias)))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(fs::read(&book).unwrap(), fs::read(FIXTURE).unwrap());
    assert!(!secret.exists() && !root.path().join("sub/child.xlsx").exists());
}

// Wait until the request has opened the original and started processing a batch.
// The lock is observed without acquiring it or delaying either request with sleeps.
async fn start_batch(
    app: &Router,
    token: &str,
    root: &Path,
    via_mcp: bool,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let scope = PathScope::new(Some(root)).unwrap();
    let lock = scope.resolve_write("budget.xlsx").unwrap().write_lock();
    let edits: Vec<_> = (1..=1024).map(|i| number(&format!("C{i}"), i)).collect();
    let body = json!({"path":"budget.xlsx","output_path":"budget.xlsx","edits":edits});
    let req = if via_mcp {
        request(
            "POST",
            "/mcp",
            Some(token),
            Some(json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"xlsx_edit","arguments":body}
            })),
        )
    } else {
        request("POST", "/api/edit", Some(token), Some(body))
    };
    let app = app.clone();
    let task = tokio::spawn(async move { send(&app, req).await });
    while std::sync::Arc::strong_count(&lock) == 1 {
        assert!(
            !task.is_finished(),
            "batch finished before acquiring the write lock"
        );
        tokio::task::yield_now().await;
    }
    task
}

#[tokio::test]
async fn s2_external_changes_and_deletion_return_conflict() {
    for change in ["overwrite", "same_stamp", "delete"] {
        let (root, book) = workbook();
        let (app, token) = hardened(root.path(), false);
        let mut replacement = fs::read(&book).unwrap();
        let modified = fs::metadata(&book).unwrap().modified().unwrap();
        let task = start_batch(&app, &token, root.path(), false).await;
        match change {
            "delete" => fs::remove_file(&book).unwrap(),
            "same_stamp" => {
                replacement[0] ^= 1;
                fs::write(&book, &replacement).unwrap();
                fs::File::options()
                    .write(true)
                    .open(&book)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                assert_eq!(fs::metadata(&book).unwrap().modified().unwrap(), modified);
            }
            _ => {
                replacement = b"external content".to_vec();
                fs::write(&book, &replacement).unwrap();
            }
        }
        let (status, body) = task.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{change} {body}");
        if change == "delete" {
            assert!(!book.exists());
        } else {
            assert_eq!(fs::read(&book).unwrap(), replacement);
        }
    }
}

#[tokio::test]
async fn s2_api_and_mcp_share_a_write_lock() {
    let (root, _book) = workbook();
    let (app, token) = hardened(root.path(), false);
    let t = Some(token.as_str());
    let mcp = start_batch(&app, &token, root.path(), true).await;
    let edits = json!({"path":"budget.xlsx","edits":[number("C1",77)]});
    let (status, body) = send(&app, request("POST", "/api/edit", t, Some(edits))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = mcp.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(!tool_failed(&body), "{body}");
    let (_, body) = send(
        &app,
        request("GET", "/api/get?path=budget.xlsx&address=C1", t, None),
    )
    .await;
    assert_eq!(body["cells"][0]["value"]["value"], 1.0, "{body}");
}

#[test]
fn studio_save_guards_overwrite_and_deferred_edits() {
    use KeyCode::*;
    let (dir, book) = workbook();
    let original = fs::read(&book).unwrap();
    let mut app = StudioApp::blank().unwrap();
    enter(&mut app, "=UNKNOWN_CUSTOM_FUNC(B2)");
    assert!(matches!(app.ui.modal, Some(ModalView::Confirm(_))));
    app.handle_key(key(Esc));
    assert!(!app.session.is_dirty() && app.is_editing());
    app.handle_key(key(Enter));
    app.handle_key(key(Char('y')));
    assert!(app.session.deferred_recalc() && !app.is_editing());
    for k in [
        ctrl(Char('n')),
        ctrl(Char('o')),
        ctrl(Char('q')),
        key(F(10)),
    ] {
        app.handle_key(k);
        assert!(matches!(app.ui.modal, Some(ModalView::Confirm(_))));
        app.handle_key(key(Esc));
        assert!(app.session.is_dirty() && !app.quit);
    }
    app.handle_key(ctrl(Char('q')));
    app.handle_key(key(Enter));
    submit(&mut app, &book);
    assert!(matches!(app.ui.modal, Some(ModalView::Confirm(_))));
    app.handle_key(key(Esc));
    assert_eq!(fs::read(&book).unwrap(), original);
    app.handle_key(key(F(12)));
    submit(&mut app, &book);
    app.handle_key(key(Enter));
    assert!(!app.quit && !app.session.is_dirty());
    assert_ne!(fs::read(&book).unwrap(), original);
    let target = dir.path().join("blank.xlsx");
    app.handle_key(ctrl(Char('n')));
    enter(&mut app, "7");
    app.handle_key(ctrl(Char('q')));
    app.handle_key(key(Enter));
    assert!(!app.quit);
    submit(&mut app, &target);
    assert!(app.quit && target.exists());
}

fn mouse(
    app: &mut StudioApp,
    x: u16,
    y: u16,
    kind: ratatui::crossterm::event::MouseEventKind,
    modifiers: KeyModifiers,
) {
    app.handle_event(Event::Mouse(ratatui::crossterm::event::MouseEvent {
        column: x,
        row: y,
        kind,
        modifiers,
    }));
}

#[test]
fn studio_mouse_selection_batch_delete_scroll_and_menu() {
    use ratatui::crossterm::event::{MouseButton::*, MouseEventKind::*};
    use xlsx_cli::studio::geom::StudioHit;
    let (_dir, book) = workbook();
    let mut app = StudioApp::open(&book, SemanticStyles::new(editorial_dark())).unwrap();
    studio_screen(&mut app);
    let pos = |r, c| {
        app.hits
            .find_rect(|h| *h == StudioHit::Cell(CellCoord { row: r, col: c }))
            .unwrap()
    };
    let (b2, b3, b4) = (pos(2, 2), pos(3, 2), pos(4, 2));
    let none = KeyModifiers::NONE;
    mouse(&mut app, b2.x, b2.y, Down(Left), none);
    mouse(&mut app, b3.x, b3.y, Drag(Left), none);
    mouse(&mut app, b3.x, b3.y, Up(Left), none);
    mouse(&mut app, b4.x, b4.y, Down(Left), KeyModifiers::CONTROL);
    assert_eq!(app.ui.view.selection.additional[0].cell_count(), 2);
    let prev = cell(&app, 4, 2).value.clone();
    app.handle_key(key(KeyCode::Delete));
    let grid = app
        .session
        .active_grid(app.session.position.active_sheet_id)
        .unwrap();
    for row in [2, 3, 4] {
        assert!(grid
            .cells
            .get(&(row, 2))
            .is_none_or(|c| c.value == CellValue::Empty));
    }
    app.handle_key(ctrl(KeyCode::Char('z')));
    assert_eq!(cell(&app, 4, 2).value, prev);
    assert!(!app.session.is_dirty());
    let active = app.ui.view.selection.active;
    mouse(&mut app, b2.x, b2.y, ScrollDown, none);
    assert_eq!(app.ui.view.top_row, 4);
    assert_eq!(app.ui.view.selection.active, active);
    studio_screen(&mut app);
    let bar = app.geom.vertical.unwrap();
    mouse(&mut app, bar.track.x, bar.thumb_top, Down(Left), none);
    mouse(
        &mut app,
        bar.track.x,
        bar.track.bottom() - 1,
        Drag(Left),
        none,
    );
    mouse(
        &mut app,
        bar.track.x,
        bar.track.bottom() - 1,
        Up(Left),
        none,
    );
    assert!(app.ui.view.top_row > 4);
    assert_eq!(app.ui.view.selection.active, active);
    app.handle_key(ctrl(KeyCode::Home));
    studio_screen(&mut app);
    mouse(&mut app, b2.x, b2.y, Down(Right), none);
    assert!(matches!(app.ui.modal, Some(ModalView::ContextMenu(_))));
    studio_screen(&mut app);
    mouse(&mut app, 0, 0, Down(Left), none);
    assert!(app.ui.modal.is_none());
    app.handle_key(ctrl(KeyCode::Char(' ')));
    assert_eq!(app.ui.view.selection.range.cell_count(), 1048576);
    app.handle_key(key(KeyCode::Right));
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT));
    assert_eq!(app.ui.view.selection.range.cell_count(), 16384);
    app.handle_key(ctrl(KeyCode::Char('a')));
    assert_eq!(app.ui.view.selection.range.cell_count(), 17179869184);
}

#[test]
fn studio_files_cached_until_focus_and_nested_open() {
    use ratatui::crossterm::event::{MouseButton::Left, MouseEventKind::Down};
    use xlsx_cli::studio::{actions::ActionId::*, geom::StudioHit};
    let (dir, book) = workbook();
    let folder = dir.path().join("books");
    fs::create_dir(&folder).unwrap();
    fs::write(dir.path().join("skip.txt"), "skip").unwrap();
    let mut app = StudioApp::blank().unwrap();
    app.ui.files_dir = dir.path().to_owned();
    app.execute(ViewToggleFilesDrawer);
    assert_eq!(app.ui.file_entries.len(), 3);
    let click = |app: &mut StudioApp, i| {
        studio_screen(app);
        let r = app
            .hits
            .find_rect(|&h| h == StudioHit::DrawerItem(i))
            .unwrap();
        mouse(app, r.x, r.y, Down(Left), KeyModifiers::NONE);
    };
    click(&mut app, 1);
    assert_eq!(app.ui.file_entries, vec![PathBuf::from("..")]);
    fs::copy(&book, folder.join("example.XLSX")).unwrap();
    assert!(!studio_screen(&mut app).contains("example.XLSX"));
    app.handle_event(Event::FocusGained);
    assert!(studio_screen(&mut app).contains("example.XLSX"));
    click(&mut app, 0);
    assert_eq!(app.ui.file_entries.len(), 3);
    click(&mut app, 1);
    click(&mut app, 1);
    assert_eq!(app.sheet_name(), "예산");
    app.execute(ViewToggleSheetsDrawer);
    click(&mut app, 1);
    assert_eq!(app.sheet_name(), "요약");
    app.handle_key(KeyEvent::new(
        KeyCode::Char('P'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    app.handle_event(Event::Paste("Show formulas".into()));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.ui.show_formulas);
}
