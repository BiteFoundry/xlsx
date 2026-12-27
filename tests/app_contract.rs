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
use bitefoundry_mcp::{handle_json_line, McpHandler};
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

/// The seven-tool request for an operation in its CLI / HTTP form.
fn request_for(name: &str, args: Value) -> (&'static str, Value) {
    match name {
        "get" => return ("xlsx_get", args),
        "new" => return ("xlsx_new", args),
        "export" => return ("xlsx_export", args),
        "print" => return ("xlsx_print", args),
        _ => {}
    }
    let Value::Object(mut params) = args else {
        panic!("{args}")
    };
    let mut root = serde_json::Map::new();
    for key in "path dir output_path defer strip_signatures force_unprotect allow_macro_loss"
        .split_whitespace()
    {
        if let Some(value) = params.remove(key) {
            root.insert(key.into(), value);
        }
    }
    if READS.contains(&name) {
        root.insert("op".into(), json!(name));
        root.insert("params".into(), Value::Object(params));
        return ("xlsx_inspect", Value::Object(root));
    }
    let item = |op: Value, action: Option<Value>, params| {
        let op = op.as_str().unwrap().replace('-', "_");
        let mut item = json!({"op":op,"params":Value::Object(params)});
        if let Some(action) = action {
            item["action"] = action;
        }
        item
    };
    let ops: Vec<_> = if name == "edit" {
        let edits = params.remove("edits").unwrap();
        // MCP takes consent per op.
        let confirm = params.remove("confirm");
        root.extend(params);
        (edits.as_array().unwrap().iter())
            .map(|edit| {
                let mut params = edit.as_object().unwrap().clone();
                let op = params.remove("op").unwrap();
                let action = params.remove("action");
                if let Some(confirm) = &confirm {
                    params.insert("confirm".into(), confirm.clone());
                }
                item(op, action, params)
            })
            .collect()
    } else {
        let action = params.remove("op");
        vec![item(json!(name), action, params)]
    };
    root.insert("ops".into(), json!(ops));
    ("xlsx_edit", Value::Object(root))
}

async fn mcp_op(handler: &XlsxMcp, read_only: bool, name: &str, args: Value) -> Value {
    let (tool, args) = request_for(name, args);
    mcp_call(handler, read_only, tool, args).await
}
async fn http_op(app: &Router, name: &str, args: Value) -> Value {
    let (tool, args) = request_for(name, args);
    http_rpc(app, tool, args).await
}
fn stdio_op(root: &Path, ro: bool, max: usize, name: &str, args: Value) -> Value {
    let (tool, args) = request_for(name, args);
    stdio(root, ro, max, tool, args)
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
        Some(Command::Mcp {
            read_only,
            root,
            max_output_chars,
        }) => {
            assert_eq!(max_output_chars, 32_000);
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
            max_output_chars,
        }) => {
            assert_eq!(max_output_chars, 32_000);
            assert_eq!((host.as_str(), port, read_only), ("127.0.0.1", 0, false));
            assert!(root.is_none());
        }
        other => panic!("unexpected {other:?}"),
    }

    assert!(parse(&[]).is_ok());
    for command in ["mcp", "serve"] {
        assert!(matches!(
            parse(&[command, "--max-output-chars", "245"])
                .unwrap()
                .command,
            Some(
                Command::Mcp {
                    max_output_chars: 245,
                    ..
                } | Command::Serve {
                    max_output_chars: 245,
                    ..
                }
            )
        ));
    }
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
async fn mcp_exposes_seven_tools_and_hides_all_writes() {
    let handler = XlsxMcp::new(PathScope::default());
    let list = rpc(1, "tools/list", json!({}));
    for (read_only, expected) in [(false, &TOOLS[..]), (true, &TOOLS[..3])] {
        let reply = handle_json_line(&list, &mcp::config(read_only), &handler).await;
        let reply: Value = serde_json::from_str(&reply.unwrap()).unwrap();
        assert_eq!(tool_names(&reply), expected);
    }
    let init = rpc(1, "initialize", json!({}));
    let reply = handle_json_line(&init, &mcp::config(true), &handler).await;
    assert!(reply.unwrap().contains("xlsx_help"));

    let (_dir, book) = workbook();
    let new_path = book.with_file_name("blank.xlsx");
    for (tool, args) in [
        ("set", json!({"path":book,"address":"B2","value":1})),
        ("new", json!({"output_path":new_path})),
        ("edit", json!({"path":book,"edits":[number("B2",1)]})),
        ("index", json!({"dir":book.parent()})),
    ] {
        let reply = mcp_op(&handler, true, tool, args).await;
        assert!(
            tool_failed(&reply) && reply.to_string().contains("read-only"),
            "{reply}"
        );
    }
    // An edit op cannot slip in through the read-only tool.
    let slip = json!({"op":"set","path":book,"params":{"address":"B2","value":1}});
    let reply = mcp_call(&handler, true, "xlsx_inspect", slip).await;
    assert!(tool_failed(&reply) && reply.to_string().contains("call xlsx_edit"));
    assert!(!new_path.exists());
    assert_eq!(fs::read(&book).unwrap(), fs::read(FIXTURE).unwrap());
}

#[tokio::test]
async fn mcp_rejects_paths_outside_root_and_bad_arguments() {
    let root = tempfile::tempdir().unwrap();
    let handler = XlsxMcp::new(PathScope::new(Some(root.path())).unwrap());

    let escaped = mcp_op(&handler, false, "info", json!({ "path": "../x.xlsx" })).await;
    assert!(tool_failed(&escaped));
    assert!(escaped.to_string().contains("outside --root"), "{escaped}");

    let escaped_output = mcp_op(
        &handler,
        false,
        "set",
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

    let unknown_arg = mcp_op(
        &handler,
        false,
        "info",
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
    assert_eq!(tool_names(&body), TOOLS[..3]);
    let handler = XlsxMcp::new(PathScope::default());
    assert_eq!(
        body["result"]["tools"],
        json!(bitefoundry_mcp::tool_catalog(handler.tools(), true))
    );

    let (writable, token) = hardened(root.path(), false);
    let (_, body) = send(&writable, request("POST", "/mcp", Some(&token), Some(list))).await;
    assert_eq!(
        tool_names(&body),
        XlsxMcp::new(PathScope::default())
            .tools()
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
    );

    assert_eq!(
        body["result"]["tools"],
        json!(bitefoundry_mcp::tool_catalog(handler.tools(), false))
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

    let sheets = mcp_op(
        &handler,
        false,
        "list_sheets",
        json!({ "path": "budget.xlsx" }),
    )
    .await;
    assert_eq!(
        sheets["result"]["structuredContent"]["sheets"],
        json!(["예산", "요약"])
    );

    let set = mcp_op(
        &handler,
        false,
        "set",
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
    let burst = |app: &mut StudioApp| {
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
    };
    burst(&mut app);
    assert!(!app.is_editing(), "{:?}", app.toasts.current());
    for (row, col, t) in [(2, 1, "=1+2"), (2, 2, "b"), (3, 1, "c")] {
        assert_eq!(cell(&app, row, col).value, CellValue::Text(t.into()));
    }
    assert!(cell(&app, 2, 1).formula.is_none());
    app.handle_key(ctrl(Char('z')));
    assert!(app
        .session
        .active_grid(1)
        .unwrap()
        .cells
        .keys()
        .all(|&(r, _)| r < 2));
    app.handle_key(key(F(2)));
    burst(&mut app);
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
    for (tool, mut args) in [("new", create), ("edit", edit)] {
        args["extra"] = json!(1);
        assert!(tool_failed(
            &mcp_op(&handler, false, tool, args.clone()).await
        ));
        args.as_object_mut().unwrap().remove("extra");
        let reply = mcp_op(&handler, false, tool, args).await;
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
        let (name, body) = request_for("edit", body);
        request(
            "POST",
            "/mcp",
            Some(token),
            Some(json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":body}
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
        if k == ctrl(Char('o')) {
            assert!(app.ui.modal.is_none() && app.ui.file_query.is_some());
            app.handle_key(key(F(4)));
            submit(&mut app, &book);
        }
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

mod wave3 {
    use super::*;
    use bitefoundry_xlsx::{AxisEdit, CellRange, FilterOwner, XlsxEdit};
    use ratatui::crossterm::event::{KeyCode::*, MouseButton as B, MouseEventKind as M};
    use xlsx_cli::studio::{
        actions::ActionId as A,
        clipboard::{MemoryClipboard, PasteSpecial},
        geom::{AutoFillOption, FormatPainterMode, StudioHit as H},
    };
    fn at(s: &str) -> CellCoord {
        CellCoord::from_a1(s).unwrap()
    }
    fn app() -> StudioApp {
        let mut a = StudioApp::blank().unwrap();
        a.clipboard = Box::<MemoryClipboard>::default();
        a
    }
    fn press(a: &mut StudioApp, k: KeyCode) {
        a.handle_key(key(k))
    }
    fn hit(a: &StudioApp, h: H) -> ratatui::layout::Rect {
        a.hits
            .find_rect(|t| *t == h)
            .unwrap_or_else(|| panic!("missing {h:?} {:?}", a.toasts.current()))
    }
    fn pointer(a: &mut StudioApp, h: H, k: M) {
        let r = hit(a, h);
        assert_eq!(a.hits.hit(r.x, r.y), Some(h));
        mouse(a, r.x, r.y, k, KeyModifiers::NONE)
    }
    fn click(a: &mut StudioApp, h: H) {
        studio_screen(a);
        pointer(a, h, M::Down(B::Left));
        pointer(a, h, M::Up(B::Left));
    }
    fn drag(a: &mut StudioApp, from: H, to: H) {
        studio_screen(a);
        pointer(a, from, M::Down(B::Left));
        pointer(a, to, M::Drag(B::Left));
        pointer(a, to, M::Up(B::Left));
    }
    fn tip(a: &mut StudioApp, keys: &str) {
        press(a, F(1));
        type_in(a, keys);
        assert!(a.ui.keytips.is_none());
    }
    fn style(a: &StudioApp, s: &str) -> bitefoundry_xlsx::ResolvedStyle {
        a.session
            .cell_style(a.session.position.active_sheet_id, at(s))
            .unwrap()
    }

    #[test]
    fn u5_format_painter_and_resize() {
        let mut a = app();
        a.handle_key(ctrl(Char('1')));
        assert!(matches!(a.ui.modal, Some(ModalView::FormatInspector(_))));
        assert!(studio_screen(&mut a).contains("Format cells"));
        for code in [Tab, Tab, Down, Down, Char(' '), Enter] {
            press(&mut a, code)
        }
        assert!(style(&a, "A1").font.bold);
        for key in ['i', 'u'] {
            a.handle_key(ctrl(Char(key)))
        }
        assert!(style(&a, "A1").font.italic && style(&a, "A1").font.underline);
        tip(&mut a, "hh");
        assert!(matches!(a.ui.modal, Some(ModalView::QuickPopover(..))));
        press(&mut a, Down);
        press(&mut a, Enter);
        assert!(style(&a, "A1").fill.fg_color.is_some());
        a.execute(A::FormatPainter);
        assert_eq!(a.ui.format_painter.unwrap().mode, FormatPainterMode::Once);
        click(&mut a, H::Cell(at("B2")));
        assert!(style(&a, "B2").font.bold && a.ui.format_painter.is_none());
        a.execute(A::FormatPainter);
        a.execute(A::FormatPainter);
        assert_eq!(a.ui.format_painter.unwrap().mode, FormatPainterMode::Locked);
        for c in ["C2", "C3"] {
            click(&mut a, H::Cell(at(c)));
            assert!(style(&a, c).font.bold);
        }
        press(&mut a, Esc);
        assert!(a.ui.format_painter.is_none());
        go(&mut a, "A1");
        enter(&mut a, "a fairly long column value here");
        click(&mut a, H::ColumnResize(1));
        click(&mut a, H::ColumnResize(1));
        let w = a.ui.view.col_widths[&1];
        assert!(w > 10.);
        a.execute(A::EditUndo);
        assert!(a.ui.view.col_widths.is_empty());
        a.execute(A::AutoFitColumn);
        assert_eq!(a.ui.view.col_widths[&1], w);
        a.execute(A::AutoFitRow);
        assert!(a.ui.view.row_heights.contains_key(&2));
        studio_screen(&mut a);
        pointer(&mut a, H::RowResize(2), M::Down(B::Left));
        pointer(&mut a, H::RowHeader(5), M::Drag(B::Left));
        let before = a.ui.view.row_heights[&2];
        studio_screen(&mut a);
        assert_eq!(a.ui.view.row_heights[&2], before);
        mouse(&mut a, 10, 10, M::Up(B::Left), KeyModifiers::NONE);
        assert!(a.ui.view.row_heights[&2] > before);
        a.execute(A::EditUndo);
        assert_eq!(a.ui.view.row_heights[&2], before);
    }
    #[test]
    fn u5_freeze_and_merge_across_all_quadrants() {
        let mut a = app();
        a.paste("a\tb\nc\td");
        go(&mut a, "B2");
        tip(&mut a, "w3");
        let f = a.ui.view.freeze.unwrap();
        assert_eq!((f.rows, f.cols), (1, 1));
        studio_screen(&mut a);
        for k in [M::ScrollDown, M::ScrollRight] {
            pointer(&mut a, H::Cell(at("B2")), k);
        }
        studio_screen(&mut a);
        for address in ["A1", "E1", "A5", "E5"] {
            let c = H::Cell(at(address));
            let r = hit(&a, c);
            assert_eq!(a.geom.hit_test(r.x, r.y), Some(c));
        }
        go(&mut a, "A1:B2");
        a.execute(A::MergeCenter);
        let Some(ModalView::Confirm(c)) = &a.ui.modal else {
            panic!("{:?}", a.toasts.current())
        };
        for addr in ["B1", "A2", "B2"] {
            assert!(c.summary.contains(addr));
        }
        press(&mut a, Esc);
        assert_eq!(cell(&a, 2, 2).value, CellValue::Text("d".into()));
        a.execute(A::MergeCenter);
        press(&mut a, Enter);
        assert_eq!(a.ui.view.merges.len(), 1, "{:?}", a.toasts.current());
        a.ui.view.top_row = 2;
        a.ui.view.left_col = 2;
        studio_screen(&mut a);
        let r = hit(&a, H::Cell(at("A1")));
        assert_eq!(r.height, 2);
        for x in [r.x, r.right() - 2] {
            for y in [r.y, r.bottom() - 1] {
                assert_eq!(a.geom.hit_test(x, y), Some(H::Cell(at("A1"))));
            }
        }
        press(&mut a, Right);
        assert_eq!(a.ui.view.selection.active, at("C1"));
        a.execute(A::EditUndo);
        assert_eq!(cell(&a, 2, 2).value, CellValue::Text("d".into()));
        a.execute(A::EditRedo);
        assert_eq!(a.ui.view.merges.len(), 1);
        a.execute(A::Unmerge);
        assert!(a.ui.view.merges.is_empty());
        a.execute(A::UnfreezePanes);
        assert!(a.ui.view.freeze.is_none());
    }
    #[test]
    fn u5_sheet_actions_and_tab_drag() {
        let mut a = app();
        click(&mut a, H::SheetAdd);
        assert_eq!(a.sheet_name(), "Sheet2");
        a.execute(A::EditUndo);
        assert_eq!(a.ui.visible_sheets.len(), 1);
        a.execute(A::EditRedo);
        studio_screen(&mut a);
        pointer(&mut a, H::SheetTab(2), M::Down(B::Right));
        assert!(studio_screen(&mut a).contains("Rename sheet"));
        press(&mut a, Esc);
        a.execute(A::SheetRename);
        enter(&mut a, "Data");
        assert_eq!(a.sheet_name(), "Data");
        a.execute(A::SheetDuplicate);
        assert_eq!(a.ui.visible_sheets.len(), 3);
        a.execute(A::SheetTabColor);
        press(&mut a, Down);
        press(&mut a, Enter);
        assert!(a.ui.view.tab_color.is_some());
        drag(&mut a, H::SheetTab(3), H::SheetTab(1));
        assert_eq!(
            a.ui.visible_sheets[0].sheet_id,
            3,
            "{:?}",
            a.toasts.current()
        );
        a.execute(A::SheetHide);
        assert_eq!(a.ui.visible_sheets.len(), 2);
        a.execute(A::SheetUnhide);
        press(&mut a, Enter);
        assert_eq!(a.ui.visible_sheets.len(), 3);
        a.execute(A::SheetDelete);
        press(&mut a, Enter);
        assert_eq!(a.ui.visible_sheets.len(), 2);
        a.execute(A::EditUndo);
        assert_eq!(a.ui.visible_sheets.len(), 3);
    }
    #[test]
    fn u6_scenario_a_point_mouse_and_cross_sheet_keyboard() {
        for keyboard in [false, true] {
            let mut a = app();
            if keyboard {
                a.execute(A::SheetAdd);
            }
            enter(&mut a, "10");
            enter(&mut a, "20");
            if keyboard {
                go(&mut a, "A1");
                click(&mut a, H::SheetTab(1));
            }
            go(&mut a, "E2");
            type_in(&mut a, "=SU");
            assert!(studio_screen(&mut a).contains("SUM("));
            press(&mut a, Down);
            press(&mut a, Up);
            press(&mut a, Tab);
            assert_eq!(a.ui.draft, "=SUM(");
            assert!(a
                .ui
                .autocomplete
                .as_ref()
                .unwrap()
                .active_signature()
                .is_some());
            if keyboard {
                press(&mut a, Left);
                assert_eq!(a.ui.draft, "=SUM(D2");
                click(&mut a, H::SheetTab(2));
                a.handle_key(KeyEvent::new(Down, KeyModifiers::SHIFT));
                assert_eq!(a.ui.draft, "=SUM('Sheet2'!A1:A2");
            } else {
                drag(&mut a, H::Cell(at("A1")), H::Cell(at("A2")));
                assert_eq!(a.ui.draft, "=SUM(A1:A2");
            }
            let draft = a.ui.draft.clone();
            press(&mut a, F(4));
            assert!(a.ui.draft.contains('$'), "{}", a.ui.draft);
            for _ in 0..3 {
                press(&mut a, F(4))
            }
            assert_eq!(draft, a.ui.draft);
            enter(&mut a, ")");
            assert_eq!(a.sheet_name(), "Sheet1");
            assert_eq!(
                a.ui.view.selection.active,
                at("E3"),
                "{:?}",
                a.toasts.current()
            );
            assert_eq!(cell(&a, 2, 5).value, CellValue::Number(30.));
            press(&mut a, Up);
            tip(&mut a, "mp");
            assert_eq!(
                a.ui.trace.as_ref().unwrap().precedents[0].1,
                CellRange::parse("A1:A2").unwrap()
            );
            if keyboard {
                click(&mut a, H::SheetTab(2));
            }
            go(&mut a, "A1");
            a.execute(A::TraceDependents);
            assert_eq!(a.ui.trace.as_ref().unwrap().dependents[0].1.start, at("E2"));
            a.execute(A::RemoveArrows);
            assert!(a.ui.trace.is_none());
        }
    }
    #[test]
    fn u6_point_enter_and_ime_flush() {
        let mut a = app();
        enter(&mut a, "5");
        go(&mut a, "E2");
        type_in(&mut a, "=SU");
        press(&mut a, Tab);
        click(&mut a, H::Cell(at("A1")));
        press(&mut a, Enter);
        assert_eq!(
            a.ui.view.selection.active,
            at("E3"),
            "{:?}",
            a.toasts.current()
        );
        assert_eq!(cell(&a, 2, 5).value, CellValue::Number(5.));
        press(&mut a, F(8));
        type_in(&mut a, "ㅎㅏ");
        press(&mut a, Esc);
        assert!(a.is_editing());
        press(&mut a, Esc);
        assert!(!a.is_editing());
        press(&mut a, F(8));
        type_in(&mut a, "=A1");
        press(&mut a, F(4));
        assert_eq!(a.ui.draft, "=$A$1");
        a.execute(A::EditUndo);
        assert_eq!(a.ui.draft, "=A1");
    }
    #[test]
    fn u6_layered_escape_and_completion_tail() {
        let mut a = app();
        a.execute(A::Copy);
        a.execute(A::FormatPainter);
        type_in(&mut a, "=SU");
        press(&mut a, Esc);
        assert_eq!(a.ui.draft, "=SU");
        assert!(a.ui.autocomplete.is_none());
        type_in(&mut a, "M(");
        press(&mut a, Down);
        assert_eq!(a.ui.draft, "=SUM(A2");
        press(&mut a, Esc);
        assert_eq!(a.ui.draft, "=SUM(");
        press(&mut a, Esc);
        assert!(!a.is_editing());
        press(&mut a, Esc);
        assert!(a.ui.format_painter.is_none() && a.ui.clipboard_marker.is_some());
        press(&mut a, Esc);
        assert!(a.ui.clipboard_marker.is_none());
        type_in(&mut a, "=SU+42");
        for _ in 0..3 {
            press(&mut a, Left)
        }
        press(&mut a, Enter);
        assert_eq!(a.ui.draft, "=SUM(+42");
    }

    #[test]
    fn u7_fill_series_formula_save_swap() {
        let mut a = app();
        enter(&mut a, "1");
        enter(&mut a, "2");
        go(&mut a, "B1");
        enter(&mut a, "=A1*3");
        enter(&mut a, "=A2*3");
        go(&mut a, "A1:B2");
        studio_screen(&mut a);
        pointer(&mut a, H::AutoFillHandle, M::Down(B::Left));
        pointer(&mut a, H::Cell(at("B5")), M::Drag(B::Left));
        assert_eq!(a.ui.autofill_preview.as_ref().unwrap().target.end, at("B5"));
        pointer(&mut a, H::Cell(at("B5")), M::Up(B::Left));
        assert_eq!(
            a.ui.autofill_option,
            Some(AutoFillOption::FillSeries),
            "{:?}",
            a.toasts.current()
        );
        assert_eq!(cell(&a, 5, 1).value, CellValue::Number(5.));
        assert_eq!(cell(&a, 5, 2).formula.as_deref(), Some("A5*3"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("filled.xlsx");
        a.execute(A::FileSave);
        submit(&mut a, &path);
        assert!(!a.session.is_dirty());
        click(&mut a, H::PopoverItem(0));
        assert!(a.session.is_dirty(), "{:?}", a.toasts.current());
        assert_eq!(cell(&a, 5, 1).value, CellValue::Number(1.));
        a.execute(A::FileSave);
        assert!(!a.session.is_dirty());
        a.execute(A::EditUndo);
        assert!(a.ui.autofill_option.is_none());
        assert!(!a
            .session
            .active_grid(1)
            .unwrap()
            .cells
            .contains_key(&(5, 1)));
        a.execute(A::EditRedo);
        assert!(!a.session.is_dirty());
        assert_eq!(
            ops::open(&path)
                .unwrap()
                .read_sheet("Sheet1")
                .unwrap()
                .cells[&(5, 2)]
                .value,
            CellValue::Number(3.)
        );
        go(&mut a, "A2:C2");
        a.handle_key(ctrl(Char('r')));
        assert_eq!(cell(&a, 2, 3).value, CellValue::Number(2.));
        go(&mut a, "C2:C5");
        a.handle_key(ctrl(Char('d')));
        assert_eq!(cell(&a, 5, 3).value, CellValue::Number(2.));
    }
    #[test]
    fn u7_clipboard_safety_stats_and_osc52() {
        let mut a = app();
        a.handle_event(Event::Paste("1\t2\n3\t4".into()));
        go(&mut a, "A1:B2");
        a.handle_key(ctrl(Char('c')));
        assert!(!a.ui.clipboard_marker.unwrap().is_cut);
        go(&mut a, "E1");
        a.handle_key(KeyEvent::new(
            Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert!(studio_screen(&mut a).contains("Paste special"));
        press(&mut a, Up);
        assert!(matches!(
            a.ui.modal,
            Some(ModalView::PasteSpecial(PasteSpecial::Transpose))
        ));
        press(&mut a, Enter);
        assert_eq!(cell(&a, 1, 6).value, cell(&a, 2, 1).value);
        go(&mut a, "B1");
        a.handle_key(ctrl(Char('x')));
        assert!(a.ui.clipboard_marker.unwrap().is_cut);
        go(&mut a, "H1");
        enter(&mut a, "10");
        assert!(a.ui.clipboard_marker.unwrap().is_cut);
        go(&mut a, "D5");
        a.handle_key(ctrl(Char('v')));
        assert_eq!(cell(&a, 5, 4).value, CellValue::Text("2".into()));
        assert!(a
            .session
            .active_grid(1)
            .unwrap()
            .cells
            .get(&(1, 2))
            .is_none_or(|c| c.value == CellValue::Empty));
        assert!(a.ui.clipboard_marker.is_none());
        go(&mut a, "A1");
        a.execute(A::Cut);
        enter(&mut a, "55");
        assert!(a.ui.clipboard_marker.is_none());
        go(&mut a, "D6");
        a.execute(A::Paste);
        assert_eq!(cell(&a, 1, 1).value, CellValue::Number(55.));
        go(&mut a, "A1");
        a.execute(A::Cut);
        a.clipboard = Box::new(MemoryClipboard {
            text: Some("55".into()),
            ..Default::default()
        });
        go(&mut a, "E7");
        a.execute(A::Paste);
        assert_eq!(cell(&a, 1, 1).value, CellValue::Number(55.));
        go(&mut a, "A1");
        click(&mut a, H::StatusStatsCopy);
        assert_eq!(a.clipboard.read_text().unwrap(), "55\t55\t1\t55\t55");
        let mut out = tempfile::tempfile().unwrap();
        a.osc52 = Box::new(out.try_clone().unwrap());
        a.clipboard = Box::new(MemoryClipboard {
            headless: true,
            ..Default::default()
        });
        a.execute(A::Copy);
        use std::io::{Read, Seek};
        out.rewind().unwrap();
        let mut s = String::new();
        out.read_to_string(&mut s).unwrap();
        assert!(s.contains("]52;"), "{s:?}");
    }
    #[test]
    fn u8_sort_filter_manual_rows_and_skip_filtered_fill() {
        let mut a = app();
        a.paste("Group\tValue\nalpha\t1\nbeta\t2\nalpha\t3\nother\t4");
        go(&mut a, "A1:B5");
        tip(&mut a, "as");
        assert!(studio_screen(&mut a).contains("Sort A1:B5"));
        press(&mut a, Char('h'));
        press(&mut a, Char(' '));
        press(&mut a, Enter);
        assert_eq!(cell(&a, 2, 1).value, CellValue::Text("other".into()));
        a.execute(A::EditUndo);
        let hide = XlsxEdit::Rows(AxisEdit::SetHidden {
            sheet_id: 1,
            start: 5,
            end: 5,
            hidden: true,
        });
        a.session
            .apply_edits(&[hide], Default::default(), a.session.position.clone())
            .unwrap();
        a.handle_key(KeyEvent::new(
            Char('l'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(a.ui.view.auto_filters.len(), 1, "{:?}", a.toasts.current());
        click(
            &mut a,
            H::FilterArrow {
                owner_idx: 0,
                col_id: 0,
            },
        );
        type_in(&mut a, "ph");
        press(&mut a, Char(' '));
        if let Some(ModalView::AutoFilterPopover(f)) = &a.ui.modal {
            assert_eq!(f.owner, FilterOwner::Worksheet);
            assert_eq!(f.options[0], ("alpha".into(), 2, false));
            assert!(f.options[1].2);
        } else {
            panic!()
        }
        press(&mut a, Enter);
        let reasons = a.session.hidden_row_reasons(1);
        assert_eq!(reasons.filter, [2, 4].into());
        assert!(reasons.manual.contains(&5));
        go(&mut a, "B1");
        a.handle_key(KeyEvent::new(Down, KeyModifiers::ALT));
        if let Some(ModalView::AutoFilterPopover(f)) = &a.ui.modal {
            assert_eq!(f.options.len(), 2)
        } else {
            panic!()
        }
        press(&mut a, Esc);
        a.execute(A::EditUndo);
        assert_eq!(a.ui.view.hidden_rows, [5].into());
        a.execute(A::EditRedo);
        assert_eq!(a.ui.view.hidden_rows, [2, 4, 5].into());
        go(&mut a, "C1");
        enter(&mut a, "7");
        go(&mut a, "C1:C6");
        a.handle_key(ctrl(Char('d')));
        assert_eq!(cell(&a, 3, 3).value, CellValue::Number(7.));
        assert!(!a
            .session
            .active_grid(1)
            .unwrap()
            .cells
            .contains_key(&(4, 3)));
        go(&mut a, "A1");
        a.execute(A::ClearFilters);
        assert_eq!(a.ui.view.hidden_rows, [5].into());
    }
    #[test]
    fn u8_find_replace_and_name_manager() {
        let mut a = app();
        enter(&mut a, "hello");
        enter(&mut a, "hello");
        go(&mut a, "E4");
        a.handle_key(ctrl(Char('f')));
        type_in(&mut a, "hellx");
        a.handle_key(ctrl(Char('h')));
        type_in(&mut a, "o");
        assert_eq!(a.ui.find_state.query, "hello");
        assert!(studio_screen(&mut a).contains("Replace"));
        press(&mut a, F(3));
        assert_eq!(a.ui.view.selection.active, at("A2"));
        a.handle_key(KeyEvent::new(F(3), KeyModifiers::SHIFT));
        assert_eq!(a.ui.view.selection.active, at("A1"));
        press(&mut a, Tab);
        a.paste("New\r\ntext");
        press(&mut a, Enter);
        assert!(studio_screen(&mut a).contains("Replace all"));
        press(&mut a, Enter);
        assert_eq!(cell(&a, 2, 1).value, CellValue::Text("New text".into()));
        press(&mut a, Esc);
        assert_eq!(a.ui.view.selection.active, at("E4"));
        a.handle_key(ctrl(F(3)));
        press(&mut a, Insert);
        enter(&mut a, "Report=Sheet1!A1");
        assert!(
            studio_screen(&mut a).contains("Report"),
            "{:?}",
            a.toasts.current()
        );
        press(&mut a, Enter);
        assert_eq!(a.ui.view.selection.active, at("A1"));
        a.handle_key(ctrl(F(3)));
        press(&mut a, F(2));
        press(&mut a, Backspace);
        enter(&mut a, "2");
        press(&mut a, Esc);
        go(&mut a, "Report");
        assert_eq!(a.ui.view.selection.active, at("A2"));
        a.handle_key(ctrl(F(3)));
        press(&mut a, Delete);
        press(&mut a, Enter);
        assert!(a.session.defined_names().is_empty());
        press(&mut a, Esc);
        a.execute(A::SheetAdd);
        enter(&mut a, "secret");
        a.execute(A::SheetHide);
        a.handle_key(ctrl(Char('f')));
        for _ in 0..5 {
            press(&mut a, Backspace)
        }
        type_in(&mut a, "secret");
        press(&mut a, F(3));
        assert!(
            matches!(a.ui.modal, Some(ModalView::Confirm(_))),
            "{:?}",
            a.ui.find_state
        );
        press(&mut a, Enter);
        assert_eq!(a.sheet_name(), "Sheet2");
        press(&mut a, Esc);
        assert_eq!(a.sheet_name(), "Sheet1");
    }

    #[test]
    fn wave2a_find_commit_name_box_formula_rows_and_dialog_ime() {
        let mut a = app();
        go(&mut a, "C3");
        enter(&mut a, "needle");
        go(&mut a, "E4");
        // A chosen match stays chosen when the drawer closes; its label names the sheet.
        a.handle_key(ctrl(Char('f')));
        type_in(&mut a, "needle");
        press(&mut a, Enter);
        assert_eq!(a.ui.view.selection.active, at("C3"));
        assert!(studio_screen(&mut a).contains("Sheet1!C3"));
        press(&mut a, Esc);
        assert_eq!(a.ui.view.selection.active, at("C3"));
        // An empty name box steps back to the grid without an error.
        a.toasts.clear();
        a.handle_key(ctrl(Char('g')));
        press(&mut a, Enter);
        assert!(!a.is_editing() && a.toasts.current().is_none());
        // An expanded formula bar keeps the value's line breaks.
        go(&mut a, "A5");
        type_in(&mut a, "top");
        a.handle_key(KeyEvent::new(Enter, KeyModifiers::ALT));
        enter(&mut a, "bottom");
        go(&mut a, "A5");
        assert!(a.ui.formula_expanded, "Alt+Enter opens the bar");
        let screen = studio_screen(&mut a);
        let bar = screen.lines().find(|l| l.contains(" fx ")).unwrap();
        assert!(bar.contains("top") && !bar.contains("bottom"), "{screen}");
        // F8 Hangul composes typed keys in the find field and in dialogs too.
        a.handle_key(ctrl(Char('f')));
        press(&mut a, F(8));
        for _ in 0.."needle".len() {
            press(&mut a, Backspace);
        }
        type_in(&mut a, "gks");
        assert_eq!(a.ui.find_state.query, "한");
        press(&mut a, Esc);
        a.execute(A::SheetRename);
        type_in(&mut a, "gks");
        press(&mut a, Enter);
        assert_eq!(a.sheet_name(), "한");
    }

    #[test]
    fn u8_table_filter_and_u6_protected_error_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("table.xlsx");
        let bytes: Vec<_> = (0..TABLE_BOOK.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&TABLE_BOOK[i..i + 2], 16).unwrap())
            .collect();
        fs::write(&path, bytes).unwrap();
        let mut a = StudioApp::open(&path, SemanticStyles::new(editorial_dark())).unwrap();
        click(
            &mut a,
            H::FilterArrow {
                owner_idx: 0,
                col_id: 1,
            },
        );
        let Some(ModalView::AutoFilterPopover(f)) = &a.ui.modal else {
            panic!("{:?}", a.toasts.current())
        };
        assert!(matches!(f.owner, FilterOwner::Table { .. }));
        assert_eq!(f.options.len(), 2);
        type_in(&mut a, "red");
        press(&mut a, Char(' '));
        press(&mut a, Enter);
        assert!(
            a.ui.view.hidden_rows.contains(&2),
            "{:?}",
            a.toasts.current()
        );
        a.execute(A::EditUndo);
        assert!(a.ui.view.hidden_rows.is_empty());
        click(&mut a, H::SheetTab(2));
        assert!(cell(&a, 1, 1).formula_hidden);
        a.execute(A::ErrorChecking);
        let Some(ModalView::ErrorInspector(e)) = &a.ui.modal else {
            panic!()
        };
        assert!(e
            .errors
            .iter()
            .any(|e| e.coord == at("A1") && e.formula.is_none() && e.related.is_empty()));
        let screen = studio_screen(&mut a);
        assert!(screen.contains("Error checking") && !screen.contains("12345"));
    }

    #[test]
    fn wave4_modifier_exact_editor_and_drawer_priority() {
        let mut a = app();
        a.handle_key(KeyEvent::new(F(1), KeyModifiers::SHIFT));
        assert!(a.ui.keytips.is_none() && a.ui.modal.is_none());
        a.handle_key(KeyEvent::new(
            Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(matches!(a.ui.modal, Some(ModalView::Palette(_))));
        press(&mut a, Esc);
        press(&mut a, F(2));
        assert!(a.is_editing());
        type_in(&mut a, "unchanged");
        for mods in [
            KeyModifiers::SHIFT,
            KeyModifiers::SHIFT | KeyModifiers::CONTROL,
        ] {
            a.handle_key(KeyEvent::new(F(2), mods));
            assert!(a.ui.modal.is_none() && a.ui.draft == "unchanged");
        }
        press(&mut a, Esc);
        a.execute(A::NameManager);
        press(&mut a, F(2));
        assert!(matches!(
            a.ui.modal,
            Some(ModalView::Input(A::NameManager, _))
        ));
        press(&mut a, Esc);
        press(&mut a, Esc);
        tip(&mut a, "H1");
        assert!(matches!(a.ui.modal, Some(ModalView::FormatInspector(_))));
        press(&mut a, Esc);
        tip(&mut a, "WN");
        assert_eq!(a.ui.view_mode, xlsx_cli::studio::geom::ViewMode::Normal);
    }

    #[test]
    fn wave4_u9_validation_batch_and_filter_priority() {
        let mut a = app();
        go(&mut a, "A1:B3");
        a.execute(A::AutoFilter);
        tip(&mut a, "AD");
        assert!(studio_screen(&mut a).contains("Validation List"));
        enter(&mut a, "Red,Blue");
        assert_eq!(
            a.session.data_validations(1).unwrap().len(),
            1,
            "{:?}",
            a.toasts.current()
        );
        let dropdown = KeyEvent::new(Down, KeyModifiers::ALT);
        a.handle_key(dropdown);
        assert!(matches!(a.ui.modal, Some(ModalView::AutoFilterPopover(_))));
        press(&mut a, Esc);
        go(&mut a, "B2");
        a.handle_key(dropdown);
        assert!(studio_screen(&mut a).contains("Validation list"));
        press(&mut a, Down);
        press(&mut a, Enter);
        assert_eq!(cell(&a, 2, 2).display, "Blue");
        enter(&mut a, "bad");
        assert!(a.is_editing() && a.ui.draft == "bad");
        assert_eq!(cell(&a, 2, 2).display, "Blue");
        press(&mut a, Esc);
        go(&mut a, "A2");
        a.toasts.clear();
        a.paste("Blue\tRed\nBlue\tbad");
        assert!(a.toasts.current().unwrap().message.contains("B3"));
        assert_eq!(a.session.active_grid(1).unwrap().cells.len(), 1);
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("bad.csv");
        fs::write(&csv, "Red,Blue\nRed,bad").unwrap();
        a.execute(A::ImportCsv);
        enter(&mut a, csv.to_str().unwrap());
        press(&mut a, Enter);
        assert_eq!(a.session.active_grid(1).unwrap().cells.len(), 1);
        // A rejected import keeps its dialog and what was chosen in it.
        assert!(matches!(a.ui.modal, Some(ModalView::CsvImportDialog(_))));
        press(&mut a, Esc);
        a.execute(A::DataValidation);
        press(&mut a, Tab);
        press(&mut a, Enter);
        enter(&mut a, "bad");
        assert!(matches!(a.ui.modal, Some(ModalView::Confirm(_))));
        press(&mut a, Esc);
        assert!(a.is_editing() && a.ui.draft == "bad");
        press(&mut a, Esc);
        for confirm in [Esc, Enter] {
            a.paste("bad\tbad\nbad\tRed");
            assert!(
                matches!(a.ui.modal, Some(ModalView::Confirm(_))),
                "{:?}",
                a.toasts.current()
            );
            press(&mut a, confirm);
            assert!(a.ui.modal.is_none());
            assert_eq!(
                a.session.active_grid(1).unwrap().cells.len(),
                if confirm == Esc { 1 } else { 4 }
            );
        }
        a.execute(A::EditUndo);
        assert_eq!(cell(&a, 2, 2).display, "Blue");
        a.execute(A::DataValidation);
        press(&mut a, Tab);
        press(&mut a, Enter);
        a.toasts.clear();
        enter(&mut a, "info");
        assert!(a.ui.modal.is_none() && a.toasts.current().is_some());
        assert_eq!(cell(&a, 2, 1).display, "info");
    }

    #[test]
    fn wave4_u9_review_links_protection_and_rules() {
        let mut a = app();
        enter(&mut a, "-10");
        enter(&mut a, "20");
        go(&mut a, "A1:A2");
        tip(&mut a, "HK");
        for k in [Char('+'), Char('c'), Char(' '), Right] {
            press(&mut a, k);
        }
        let Some(ModalView::CfRulesManager(d)) = &a.ui.modal else {
            panic!("{:?}", a.toasts.current())
        };
        assert_eq!(d.rules.len(), 2);
        assert!(d.rules[1].stop_if_true);
        assert_eq!(d.rules[1].kind, bitefoundry_xlsx::CfRuleKind::DataBar);
        press(&mut a, Esc);
        go(&mut a, "B1");
        a.handle_key(KeyEvent::new(F(2), KeyModifiers::SHIFT));
        assert!(studio_screen(&mut a).contains("Note"));
        enter(&mut a, "memo");
        assert_eq!(a.session.comments(1).unwrap()[0].text, "memo");
        go(&mut a, "B2");
        for msg in ["thread", "reply"] {
            a.handle_key(KeyEvent::new(
                F(2),
                KeyModifiers::SHIFT | KeyModifiers::CONTROL,
            ));
            enter(&mut a, msg);
        }
        assert_eq!(a.session.threaded_comments(1).unwrap().len(), 2);
        a.execute(A::EditUndo);
        assert_eq!(a.session.threaded_comments(1).unwrap().len(), 1);
        a.execute(A::EditRedo);
        a.execute(A::ReviewDrawer);
        let screen = studio_screen(&mut a);
        assert!(
            screen.contains("Thread +1") && screen.contains("memo"),
            "{screen}"
        );
        press(&mut a, Esc);
        go(&mut a, "C1");
        a.handle_key(ctrl(Char('k')));
        enter(&mut a, "#Sheet1!D5");
        assert_eq!(a.session.hyperlinks(1).unwrap().len(), 1);
        drag(&mut a, H::LinkCell(at("C1")), H::Cell(at("C2")));
        assert_ne!(a.ui.view.selection.active, at("D5"));
        click(&mut a, H::LinkCell(at("C1")));
        assert_eq!(a.ui.view.selection.active, at("D5"));
        for id in [A::ProtectSheet, A::ProtectWorkbook] {
            a.execute(id);
            assert!(studio_screen(&mut a).contains("Protection"));
            press(&mut a, Enter);
            if id == A::ProtectSheet {
                assert!(a.session.sheet_protection(1).unwrap().protected)
            } else {
                assert!(a.session.workbook_protection().lock_structure)
            }
            a.execute(id);
            press(&mut a, Enter);
            assert!(
                !a.session.sheet_protection(1).unwrap().protected
                    && !a.session.workbook_protection().lock_structure
            );
        }
    }

    #[test]
    fn wave4_quick_open_preserves_draft_and_indexes_save() {
        let mut a = app();
        let dir = tempfile::tempdir().unwrap();
        a.index_path = dir.path().join("test.db");
        a.ui.files_dir = dir.path().to_owned();
        enter(&mut a, "needle1");
        a.execute(A::FileSaveAs);
        let file = dir.path().join("budget.xlsx");
        submit(&mut a, &file);
        enter(&mut a, "needle2");
        a.execute(A::FileSave);
        enter(&mut a, "unsaved");
        type_in(&mut a, "draft");
        a.handle_key(ctrl(Char('o')));
        assert_eq!(a.ui.file_entries[0].file_name().unwrap(), "budget.xlsx");
        press(&mut a, Esc);
        assert!(a.ui.draft == "draft" && a.session.is_dirty());
        press(&mut a, Esc);
        a.handle_key(ctrl(Char('o')));
        type_in(&mut a, "needle2");
        assert_eq!(a.ui.file_entries.len(), 1);
        press(&mut a, Enter);
        assert!(matches!(a.ui.modal, Some(ModalView::Confirm(_))));
        press(&mut a, Char('d'));
        assert_eq!(cell(&a, 2, 1).display, "needle2");
        assert_eq!(a.ui.view.selection.active, at("A2"));
        assert!(!a.session.is_dirty());
        a.ui.files_dir = dir.path().to_owned();
        a.handle_key(ctrl(Char('o')));
        click(&mut a, H::Action(A::ClearRecent));
        let db = xlsx_cli::index::XlsxIndex::open(&a.index_path).unwrap();
        assert!(db
            .recent_files(&PathScope::default(), 10)
            .unwrap()
            .is_empty());
        press(&mut a, F(9));
        type_in(&mut a, "needle2");
        assert!(a.ui.file_entries.is_empty());
        press(&mut a, F(5));
        assert_eq!(a.ui.file_entries.len(), 1);
    }

    #[test]
    fn wave4_u11_export_import_and_manual_break() {
        let mut a = app();
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("in.csv");
        fs::write(&csv, "한글,hide,price\n0012,b,=1+2\nOne,b,3\nTwo,b,4").unwrap();
        a.execute(A::DataImportCsv);
        enter(&mut a, csv.to_str().unwrap());
        assert!(studio_screen(&mut a).contains("Import CSV"));
        press(&mut a, Enter);
        assert_eq!(cell(&a, 2, 1).value, CellValue::Text("0012".into()));
        assert_eq!(cell(&a, 2, 3).value, CellValue::Text("=1+2".into()));
        go(&mut a, "A1:C4");
        a.execute(A::SetPrintArea);
        let export = |a: &mut StudioApp, n, name: &str| {
            let out = dir.path().join(name);
            a.execute(A::Export);
            for _ in 0..n {
                press(a, Tab)
            }
            enter(a, out.to_str().unwrap());
            assert!(a.session.is_dirty(), "{:?}", a.toasts.current());
            out
        };
        assert!(fs::read_to_string(export(&mut a, 2, "out.csv"))
            .unwrap()
            .contains("'=1+2"));
        assert!(fs::read_to_string(export(&mut a, 4, "out.md"))
            .unwrap()
            .contains('|'));
        let hide = XlsxEdit::Columns(AxisEdit::SetHidden {
            sheet_id: 1,
            start: 2,
            end: 2,
            hidden: true,
        });
        a.session
            .apply_edits(&[hide], Default::default(), a.session.position.clone())
            .unwrap();
        go(&mut a, "A1");
        a.execute(A::SetPrintTitles);
        go(&mut a, "A2");
        a.execute(A::InsertPageBreak);
        tip(&mut a, "WB");
        studio_screen(&mut a);
        let b = hit(
            &a,
            H::PageBreakLine {
                is_row: true,
                index: 2,
            },
        );
        for (k, y) in [
            (M::Down(B::Left), b.y),
            (M::Drag(B::Left), b.y + 1),
            (M::Up(B::Left), b.y + 1),
        ] {
            mouse(&mut a, b.x + 8, y, k, KeyModifiers::NONE);
        }
        assert_eq!(a.session.page_setup(1).unwrap().row_breaks[0].id, 3);
        let before = a.ui.view.selection.clone();
        a.handle_key(ctrl(Char('p')));
        press(&mut a, Right);
        let text = studio_screen(&mut a);
        assert!(
            text.contains("2/2")
                && text.contains("Rows 1..4 (2)")
                && text.contains("Cols 1..3 (2)"),
            "{text}"
        );
        press(&mut a, Esc);
        assert_eq!(a.ui.view.selection, before);
        let pdf = export(&mut a, 0, "out.pdf");
        let data = fs::read(&pdf).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&data).matches("/MediaBox").count(),
            2
        );
        if let Ok(output) = Process::new("pdftotext")
            .args(["-enc", "UTF-8"])
            .arg(&pdf)
            .arg("-")
            .output()
        {
            let text = String::from_utf8(output.stdout).unwrap();
            assert_eq!(text.matches("한글").count(), 2, "{text}");
        }
        export(&mut a, 1, "out.png");
        for n in [1, 2] {
            assert!(dir.path().join(format!("out-{n:03}.png")).exists())
        }
    }

    #[test]
    fn u5_styled_cells_text_backend_and_real_chords() {
        use ratatui::style::{Color, Modifier};
        use xlsx_cli::studio::actions::WAVE4_ACTIONS;
        let mut a = app();
        let mut chords = std::collections::HashSet::new();
        let isolated = tempfile::tempdir().unwrap();
        for action in WAVE4_ACTIONS {
            a.index_path = isolated.path().join("index.db");
            a.ui.files_dir = isolated.path().to_owned();
            let pair = (action.leader.unwrap(), action.chord.unwrap());
            assert!(chords.insert(pair));
            press(&mut a, F(1));
            press(&mut a, Char(pair.0));
            assert_eq!(a.ui.keytips.unwrap().leader, Some(pair.0));
            press(&mut a, Char(pair.1));
            assert!(a.ui.keytips.is_none());
            match action.id {
                A::Sort => assert!(matches!(a.ui.modal, Some(ModalView::SortModal(_)))),
                A::FormatCells => {
                    assert!(matches!(a.ui.modal, Some(ModalView::FormatInspector(_))))
                }
                A::PasteSpecial => assert!(matches!(a.ui.modal, Some(ModalView::PasteSpecial(_)))),
                A::SheetAdd => assert_eq!(a.sheet_name(), "Sheet2"),
                A::FileQuit => assert!(a.quit),
                _ => {}
            }
            a = app();
        }
        enter(&mut a, "-12");
        go(&mut a, "A1:B1");
        let patch = bitefoundry_xlsx::StylePatch {
            num_fmt: bitefoundry_xlsx::PatchField::Set("0;[Red]0".into()),
            fill_color: bitefoundry_xlsx::PatchField::Set(bitefoundry_xlsx::StyleColor::Rgb(
                "FF12A2CD".into(),
            )),
            ..Default::default()
        };
        let edit = XlsxEdit::Format {
            sheet_id: 1,
            range: a.ui.view.selection.range,
            patch,
        };
        a.session
            .apply_edits(&[edit], Default::default(), a.session.position.clone())
            .unwrap();
        a.handle_key(ctrl(Char('b')));
        a.handle_key(ctrl(Char('i')));
        a.handle_key(ctrl(Char('u')));
        go(&mut a, "C3");
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| a.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        let b = hit(&a, H::Cell(at("B1")));
        assert_eq!(buf[(b.x, b.y)].bg, Color::Rgb(0x12, 0xa2, 0xcd));
        let p = &buf[(b.x - 2, b.y)];
        assert_eq!(p.fg, Color::Rgb(255, 0, 0));
        assert!(p
            .modifier
            .contains(Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED));
    }
    // Opaque XlsxWriter 3.3.6 fixture with a two-column table and protected error formula.
    pub(super) const TABLE_BOOK:&str="\
504b03041400000008000000210076978a435d01000097050000130000005b436f6e74656e745f54797065735d2e786d6cc594cf6e022110\
87ef7d8a0dd76617f5d0348dab87fe39b626b50f8030ba44600833daf5ed9bdd55d334566b34e9853930fcbe0f020cc7b577d91a12590ca5\
e8173d9141d0686c5894e263fa92df8b8c5805a31c0628c506488c4737c3e9260265b577814a5131c707294957e015151821d4decd3179c5\
54605ac8a8f4522d400e7abd3ba9313004ceb9c910a3e113ccd5ca71f65c33844e248123913d768d0dab142a4667b5628b41ae83f941c9b7\
8422816b7ba8b2916e6bef843c4868667e076cd7bdad21256b209ba8c4afca4329a4413d491849aa188be3290734713eb71a0cea9587c005\
3442064c1e1346486c61ef7c94ad31c1f9f0dd1935abff48ac9d24de38a08bb74a3181325401b07745177a82cc1578e8c6fec5fc36e604f0\
13d37286b8bcf6669b5a7865c31ff86d33c9b6f4af2cb2cf3fd363f04f1eac660ea82bd73e8b36f4d4d5af5402f3cec986c5d55fc0f7ec9d\
876cffd5d117504b030414000000080000002100f29f49dae90000004b0200000b0000005f72656c732f2e72656c73add2c14a03311006e0\
bb4f11e6decdb6828874b717117a13591f604c6677c3269990899abebd2088566ae9c1fbcf3fdf0cb3ddd5e0d51b65711c3b58372d288a86\
ad8b5307cfc3c3ea1694148c163d47eae04002bbfe6afb441e8be328b34ba26af0513a984b49775a8b9929a0349c28d6e047ce018b349c27\
9dd02c3891deb4ed8dce3f3ba03fea547bdb41dedb35a8e190e8926e1e4767e89ecd6ba0584e8cf8950035609ea87450bd7ee7bcbc302f4d\
0d1ef469cbe6724bfa734f1da8a0c582da70a655ca9c281747f2cdb16c1e3327f94c9c035dffe771a8168a96ec7912a6f425d2473fd07f00\
504b030414000000080000002100b4a3cb2ef0000000460300001a000000786c2f5f72656c732f776f726b626f6f6b2e786d6c2e72656c73\
bdd2cb6ac3301005d07dbf42cc3e96ed3e28257236a5906deb7e80b0c796881e46336dedbf2f24b47120982e4c5762ee62ee41cc76377a27\
3e31918d414191e5203034b1b5a157f05ebf6c1e4110ebd06a17032a98906057dd6c5fd169b63190b10389d1bb400a0cf3f024253506bda6\
2c0e1846efba98bc66ca62eae5a09b83ee519679fe20d37c0754173bc5be5590f66d01a29e06fccbeed875b6c1e7d87c780c7ca5427ec574\
2083c8206a9d7a6405bf11c9e35364a37720af63ca7fc6944b98db35316cd0e319721c4fe1e287dcad69209e1cd219719a97eaef57ad373a\
61fbc6c9867eae98c73f187971fed537504b03041400000008000000210051dfc3b68d0100005103000018000000786c2f776f726b736865\
6574732f7368656574312e786d6c8d934b6fd43010c7ef7c0a6beeacf3d8028a6257adaa8a1e902aa0dcbdf124b16a7b22dbbb59be3d4a42\
97688910b779f8ff9b87edfaf6ec2c3b618886bc807c970143df9036be13f0f2fdf1fd27603129af95258f027e62845bf9ae1e29bcc61e31\
b1b3b33e0ae8531a2ace63d3a353714703fab3b32d05a752dc51e8781c022a3d8b9ce545967de04e190f0ba10affc3a0b6350d3e507374e8\
d30209685532e4636f8608b2d6c6a19fe661015b01777975bf072eebb9f20f83635cd92ca9c337b4d824d4027260d36007a2d729f9a40564\
9394ffa57d9c9b7a0e4c63ab8e367da5f1339aae4f02f29b4bb5079594ac038d2cccf038a86957795580ac9b297897034b02a6be4f32abf9\
49d6bcf99dbb5fe7f24b8e071a2fd062135a5c49165cb1c215dbb87213575e49165cb9c295dbb8fd266e7f255970fb7f74b7ec7fd9e6a03a\
fca242677c6416db2420db7d041696e5cf76a261b66e801d2825726f5e8f4a6398bc12584b94de1c2eeba40e169f5548913574f4d345c22a\
ca4265b480f0a4f3f945fc392e6b7ef90df217504b030414000000080000002100560aa022600100004a02000018000000786c2f776f726b\
7368656574732f7368656574322e786d6c8d92414fdc301085effd15ee70ee3a816e412bdb086985e050095585bbd7992486d813d9c366fb\
ef2b3b5a54a9176eef8dc79fe78dac6e4f6112474cd953d4d06e1a10181d753e0e1a9e7fdf7fbb0191d9c6ce4e1451c31fcc706bbea885d2\
5b1e11599cc214b3869179de4999dd88c1e60dcd184f61ea2905cb79436990794e68bb7a294cf2b2697ec8607d8495b04b9f6150df7b877b\
72ef0123af908493654f318f7ece6054e703c6924724ec35dcb5208daacfbe785cf23f5a941407a2b7621e3b0d4d6995fff5ded7099e92e8\
b0b7ef13ffa2e501fd30b28676fb41df5bb646255a44d2d082c8b32d8b69772d18e54af1ae54eb196b4030aa37ede5d5f7ad6c94ec8d3a9a\
8bfde38b6cbe2a79344a3aa364a2e53cd08aaff22911a32b9945f51549875774bce2b3c36893a7eaa451b31df0a74d838f594cd8b3866673\
0d22ad19aa669aabda8238103385b31bd176988abb02d113f1d994557d7c03f317504b03041400000008000000210031ee99f05701000052\
0200000f000000786c2f776f726b626f6f6b2e786d6c8d90cd4ec3301084ef3c85b5779ac44a225ad5a9042da212821ea03d9b78d358f54f\
643b247d7b945429e5c6693dab996f355eae7aadc8373a2fad6190cc6220684a2ba43932f8fc78be7f00e20337822b6b90c1193dac8abb65\
67dde9cbda13e9b5329e411d42b388225fd6a8b99fd9064daf55659de6c1cfac3b46be71c885af118356118de33cd25c1ab81016ee3f0c5b\
55b2c4b52d5b8d265c200e150fd21a5fcbc643b1aca4c2fda510e14df3c63532e81510c57dd808195030488128dbe19f856b9bc756aa4164\
710651712db9734460c55b153e6ad4139d4142534af3c139b8f6123bff1b1a24e90fd208db31a0690ce43ca92403d28def8314a16690e4f1\
fcba7b4179ac0383799ec7033cbaa18fff374d62c6726b1e389071b3150c12206e210503b715c990bff56e9cb3cedfb8e98d9b8ed7a61325\
57e5ce91618c589a66c91c48d52af5c455f96e5e2d1fcf0da1a975f103504b030414000000080000002100300c9fa907010000d101000014\
000000786c2f7461626c65732f7461626c65312e786d6c658fd14ec2401045dffd8acdbccbb6c418256c89929098a80f821fb0d0816eb23b\
d3ec4c05fedeb418017d3d39f7e6dee9ec90a2f9c22c81c941392ac0206db80eb473f0b95adc3e8011f554fbc8840e8e2830ab6ea6ead711\
cd214512078d6a3bb156360d262f236e910e296e3927af32e2bcb3d266f4b534889aa21d17c5bd4d3e1098503b28c1904fe860d5979660ea\
206df4c7f72b9871ebe0a99c3cdf8151561fe583f7cb86f7e4a0806aea3be545888af952b5d569ea9c639748cc863b520763b8e2d733e6bd\
f3273918e3b311b9cbbd622fdb7f124b3d467ca12d5fde1ae01bd6a14b8f60a4e1fd2264d153b27f30b057ff0ff52f3587166598d8a393f1\
4b8bf390ea1b504b0304140000000800000021006aea6bb8a3000000f100000014000000786c2f736861726564537472696e67732e786d6c\
5dc841aac2301000d0bda708b3b7a9a21f91245d089e400f90df8e36904c6a6622f5f6a2f2f9e0f23dd3cd29aa3b160e992cac9a1614529f\
8740570be7d371b903c5e269f031135a782043e7168659d49c22b1855164da6bcdfd88c9739327a439c54b2ec90b37b95c354f05fdc023a2\
a4a8d76dfba3930f04aacf95c4c21654a570ab78f87803ce707046dc3b8c1667f42bfe32e65abeb7e0f05dbfb1e2ff6966714f504b030414\
000000080000002100b92124a4b2010000d10300000d000000786c2f7374796c65732e786d6ca5534d8bdc300cbdf75718df779c04bab4c5\
f11e0a030b6d59d829f4ea8995c420dbc15686a4bfbe38c96666a050d89e243f3d3d7d44914f93437681986cf0352f0f0567e09b60acef6a\
fef3747cf8c45922ed8dc6e0a1e63324fea43ec84433c26b0f406c72e853cd7ba2e18b10a9e9c1e9740803f8c9611ba2d3940e2176220d11\
b44939c9a1a88ae251386d3d57b20d9e126bc2e8a9e6e50628997eb38bc69a9725174a36014364d483834c124a7aed60657cd568cfd166b0\
d5cee2bcc25506968e369eb33ec40c8ab5c2629292ad45dc1ba872031651c9411341f4478bc836ff340f50731f3cac320bef1fec2eeab9ac\
3ede242c2629790ed140bc1b7d859444684928196dd7674b61103948149c50d258dd05af314bbe656c4e52b201c4d7fc857eb577da53cbfc\
e88e8e9e4dcd0bcef2f46fae45dcdc55667d64fd5bb555fb46b67a972c9bda5dff3fb2991e069c5f62206868bd60aee4b0bf596f8d8105ce\
834ced36cd3ec832d6dd8a7694e5ebaaf98f7cc07853f23c5a24ebffb29ea4a499ae9b59a2a4cf08f7550ace0cb47a443aedc19a5ffdef60\
ece83eefac177b09b4b1aefeb77c17e5e3d2c1f567547f00504b03041400000008000000210018fa4654b6050000521b000013000000786c\
2f7468656d652f7468656d65312e786d6ced594f6fdb3614bfef5310bcb792fc274d822a45edd8edd6a40d12b7438fcf122db2a14881a493\
f836b4c701038675c32e0376db61d856a00576e93e4db70e5b07f42b0c94645b8ae9d669336c43eb434252bff77eef0fdf33295fbe729272\
74449466528438b8e86344442463269210df1ef42fac63a40d8818b81424c413a2f195ad0f2ec3a6a12425e824e5426f4288a931d9a6e7e9\
889214f44599117192f2915429187d51aac48b151c3391a4dc6bf8fe9a97021318094849886f8d462c22686055e2ada9f21e27291146db85\
88ab03ab9ad424726c7c18d87f7aa2bb5ca123e0213e662296c703726230e2a04d97ab10fbf9077b5b97bd9910374b642b72fdfc53ca9502\
f161239753c9702618f45b1b97b667fa7300378bb85eafd7ed05337d3900a28888d2962ab6d55f0f3a539d1550315cd4ddf5db7eab8eafe8\
6f2ee0373a9d4e7ba386cf41c5b0b5805ff7d75a571b357c0e2a86ed45fb3b57bbddb51a3e0715c3b5057cffd2c65aab8ecf41943371b880\
b6f99c65660619497edd095ff77d7f7dba01e628afb2bb0a796196edb514ee49d597c2e4c905c30432938c8c202221ee423a540c2c016c12\
a83c299622bdb064b9908e14cb4c883fca40e00ae4e5d31f5e3e7d8c5e3e7df4ecfe9367f77f7ef6e0c1b3fb3f3904af8348aa822fbefbfc\
af6f3e417f3efef6c5c32fdd785dc5fff6e3a7bffef2851b68aac0e75f3dfafdc9a3e75f7ff6c7f70f1df0ab0a8655f880a544a39be418ed\
cb14848b800cd5d9240614584d02a84cc101ec195a03de9c0077e13aa41ebc3b8a89d805bc36be57b3f580aab1610ee00d9ad680bb52f28e\
544e776e58aeaa3b6391b8c9d5b88adb07387271774fa5b637ce2849a79bb20ea5a466e61e076120218218649fc943421c627719abc57597\
454a6a3932e82e431d60ce900cd8d0b885aeb314384c5c060e28d462b37b07752477a9df264775248804b84b25e1b5305e83b181d46931a4\
bc8adc01435d461e4c54540bb8360a4442b844bd9868ed92b9a52635736f0067eeb4eff2495a472ac30e5dc81d90b28adc96875d0a69e6b4\
99095ac57ea80fa5e480f6a4711a21eb1562e79233104bd37d871173b6b2becd12eade20f6c958955dbbd67f53265ed58c391baad2b8f7cd\
d8ce99b3244eb7e065b8ff61e3dd86b1d82382beefbbeffbee3bd97797d5f2aadd76de60bdeab938d7972e3d248f18e70766c2c98ece5bb3\
969cc57dc6793ec9856667f28c76f994ae864b14e463a4a4f998197a402123210e72864497aa138d32a943ece3a5baf3eb2413a6586b4fef\
80b0a9c1eccab8586e56ef863335f92cd155a2a655b02a59f3d2db9105057045b6a0ed666bbf92cdab44933381c05efc83b546418d74049c\
c436ee8582695ace3d459a424cca1c054e4782e68a61b3f7bcd5d9369a6fc7b64a92aa74ad2574ed73c892bf90256fb11cb9a8cfd0718837\
da8d36461164211e7130184569168758db06043c11218e4ce9ca6b8bf9b4c3ee6d19f84b1dae51644a9b6dd0b490ca1f4d5f9d88b9fd8d76\
cbc6e17c1cf0ded48ae67af02f5ae19d4e2d198d486496accca7e5333936441dd0f8180df958ed431c62bb557d8c62a64d881bd3890ab18d\
763eab577e5905a75fd194d5013ca350f6245ba2530f0b783e9ed990cf2ae6794b6c7f43579ae7e84afbdd75c5ee5c224833ce2f54901205\
c8eed1104b65a84c146494457d2585c9b994348883b126216edf375b5bc9d1bc6f153a8a269750b3cf12a45812624315217ba6f4f335ca82\
b22b9695512a2afbcccc5c9d15ff87e488f081adde35eb3f4674da4dca40e4b8d349abcfcb600c93fe7ff8e4536c9bb31e0fe64485fcaa64\
95a65ff92ad8783b13cef8555b74ac05ba467be5afda0c0c45f64f8823a6223e3fdf0ee43e890c9a9d289109f185e2e0816c2916a3618883\
62b160b3aafed963d43c0533de7ff0f05909767349b0fd954f9f670b7639aac5baba8f1ca1f6164bd41e8fa617997cb6f0c3931cde2391d9\
26231873a38bb74927464177fa93c18e3605632ebaf537504b030414000000080000002100697a98c4b60000002401000023000000786c2f\
776f726b7368656574732f5f72656c732f7368656574312e786d6c2e72656c738dcfb16ac4301004d03e5f21b68f645f1142b07c4d38b836\
f83e6023af6d1169576895e0fbfb1497220729d2cec01b6638ee39992faa1a853df4b603431c648ebc7ab84ca7c76730da90674cc2e4e14a\
0ac7f16178a3842d0aeb168b9a3d27560f5b6be5c5390d1b65542b8578cf69919ab1a995baba82e103577287ae7b72f5b701e39d69ceb387\
7a9e7b30d3b5d07f6c599618e855c267266e7f4cb886ef89c04c58576a1eacbd253f456ff79cc08d83bb3b377e03504b0304140000000800\
00002100c96a40e8260100005002000011000000646f6350726f70732f636f72652e786d6c9d924d6b02311086effd154beebbc9ae624bd8\
5da12d9e2a146a69e92d24a386e68b4cda5dff7d71d555c1538fc93cef333321f5bcb726fb8588dabb869405231938e995769b86bcaf16f9\
03c93009a784f10e1ab20324f3f6ae96814b1fe135fa003169c0acb7c62197a121db9402a714e516acc0c20770bd356b1fad4858f8b8a141\
c86fb1015a3136a31692502209ba17e6613492a352c951197ea219044a523060c125a46551d2339b205abc19182a17a4d56917e0267a2a8e\
748f7a04bbae2bbac980568c95f473f9f236ac9a6bb77f2a09a4ad95e43282483eb635bd3cc8c08dc0b4f44aaf35a8c75d5bd31b77c7450e\
3950598f9a1fc63d553e264fcfab05692b56cdf2b2cacbe98a4df8f49e57d3af7dcbabfc59688f4dfe6d3c090e735f7f82f60f504b030414\
0000000800000021001a78fe437f0100002903000010000000646f6350726f70732f6170702e786d6c9d92416be3301085effd1546f7466e\
28cb12649512b7f4b04b0349bb67ad3c8e45658dd04c8ddd5f5f1c13d76d0f0b7b7bf3e631fa188dbae95b9f7590c86128c4d52a1719048b\
950bc7423c1dee2f7f8a8cd884ca780c50880148dce80bb54b1821b103cafad6072a44c31c3752926da035b4c208a16f7d8da9354c2b4c47\
8975ed2c94685f5b082cd779fe4342cf102aa82ee33c504c13371dffefd00aedc847cf87210209ad6e63f4ce1a7618f46f671312d69cddf5\
16bc92cba62ad1eec1be26c783ce955c966a6f8d876dc2a86be30994fc30d4039871673be31269d5f1a603cb9832726f5088b5c8fe1a8211\
a7109d49ce0416536c2a4eda47e2a4ff607aa1068049c9d93cc96576a9ddb55e9f02eefa4b50ce205ac9cf8807c71ee8b1de99c4ff22f623\
c3c43be19486cd926e56772961fa0e7e46f8f2e816db68c2a0959cd52f175ee8291eb0340ce73d7f36d5be3109aa12edfc0fb3a11e8608c9\
8ff96d63c211aa73e67b63bc8ae7e9f2f5d57a95e7797e3a86b3a7e4c791eb77504b010214001400000008000000210076978a435d010000\
970500001300000000000000000000008001000000005b436f6e74656e745f54797065735d2e786d6c504b01021400140000000800000021\
00f29f49dae90000004b0200000b000000000000000000000080018e0100005f72656c732f2e72656c73504b010214001400000008000000\
2100b4a3cb2ef0000000460300001a00000000000000000000008001a0020000786c2f5f72656c732f776f726b626f6f6b2e786d6c2e7265\
6c73504b010214001400000008000000210051dfc3b68d010000510300001800000000000000000000008001c8030000786c2f776f726b73\
68656574732f7368656574312e786d6c504b0102140014000000080000002100560aa022600100004a020000180000000000000000000000\
80018b050000786c2f776f726b7368656574732f7368656574322e786d6c504b010214001400000008000000210031ee99f0570100005202\
00000f0000000000000000000000800121070000786c2f776f726b626f6f6b2e786d6c504b0102140014000000080000002100300c9fa907\
010000d10100001400000000000000000000008001a5080000786c2f7461626c65732f7461626c65312e786d6c504b010214001400000008\
00000021006aea6bb8a3000000f10000001400000000000000000000008001de090000786c2f736861726564537472696e67732e786d6c50\
4b0102140014000000080000002100b92124a4b2010000d10300000d00000000000000000000008001b30a0000786c2f7374796c65732e78\
6d6c504b010214001400000008000000210018fa4654b6050000521b00001300000000000000000000008001900c0000786c2f7468656d65\
2f7468656d65312e786d6c504b0102140014000000080000002100697a98c4b6000000240100002300000000000000000000008001771200\
00786c2f776f726b7368656574732f5f72656c732f7368656574312e786d6c2e72656c73504b0102140014000000080000002100c96a40e8\
260100005002000011000000000000000000000080016e130000646f6350726f70732f636f72652e786d6c504b0102140014000000080000\
0021001a78fe437f010000290300001000000000000000000000008001c3140000646f6350726f70732f6170702e786d6c504b0506000000\
000d000d0059030000701600000000";
}

const TOOLS: [&str; 7] = [
    "xlsx_help",
    "xlsx_get",
    "xlsx_inspect",
    "xlsx_new",
    "xlsx_edit",
    "xlsx_export",
    "xlsx_print",
];
const READS: [&str; 13] = [
    "info",
    "list_sheets",
    "find",
    "inspect",
    "list_names",
    "list_comments",
    "list_charts",
    "list_rules",
    "trace",
    "errors",
    "functions",
    "page_preview",
    "search",
];
const WRITES: &str = "set clear format copy fill rows columns merge freeze sheet name sort filter \
    replace conditional_format validation comment hyperlink chart sparkline page_setup protection \
    recalc import_csv index";

#[test]
fn mcp_workbook_safety_contract() {
    use bitefoundry_mcp::{assert_mcp_schema_portable, assert_tool_annotations_contract, OpMode};
    let handler = XlsxMcp::new(PathScope::default());
    let tools = handler.tools();
    assert_mcp_schema_portable(tools, mcp::catalog());
    assert_tool_annotations_contract(
        tools,
        &[
            ("xlsx_help", true, false, Some(true), false),
            ("xlsx_get", true, false, Some(true), false),
            ("xlsx_inspect", true, false, Some(true), false),
            ("xlsx_new", false, false, Some(false), false),
            ("xlsx_edit", false, true, Some(false), false),
            ("xlsx_export", false, false, Some(false), false),
            ("xlsx_print", false, true, Some(false), true),
        ],
    );
    // Every former operation is one op of the matching mode, and nothing else is.
    let ops = |modes: &[OpMode]| {
        let specs = mcp::catalog().specs().iter();
        let mut ops: Vec<_> = (specs.filter(|s| modes.contains(&s.mode)))
            .map(|s| s.op.as_str())
            .collect();
        ops.sort_unstable();
        ops.dedup();
        ops
    };
    let sorted = |names: &mut Vec<&'static str>| {
        names.sort_unstable();
        names.clone()
    };
    // `audit` has a CLI command but no `/api` route; the studio ops are only here.
    // Like them, the package, table and query ops are MCP only.
    let mut reads = [
        &READS[..],
        &["audit", "selection", "raw", "validate", "table", "query"],
    ]
    .concat();
    assert_eq!(ops(&[OpMode::ReadOnly]), sorted(&mut reads));
    assert_eq!(
        ops(&[OpMode::BatchEdit, OpMode::StandaloneEdit]),
        sorted(
            &mut WRITES
                .split_whitespace()
                .chain(["goto"])
                .chain(["add_part", "raw_set", "set_range", "shift_cells", "table"])
                .collect()
        )
    );
    assert_eq!(
        ops(&[OpMode::StandaloneEdit]),
        ["goto", "import_csv", "index", "recalc"]
    );
    let all = json!(tools.iter().map(|t| &t.input_schema).collect::<Vec<_>>()).to_string()
        + &json!(mcp::catalog().specs()).to_string();
    for absent in ["strip_macros", "font_dir"] {
        assert!(!all.contains(absent), "{absent}");
    }
}

#[tokio::test]
async fn help_lists_ops_and_explains_one() {
    let handler = XlsxMcp::new(PathScope::default());
    let help = |args| mcp_call(&handler, true, "xlsx_help", args);
    let overview = help(json!({})).await;
    assert!(!tool_failed(&overview));
    assert_eq!(
        overview["result"]["structuredContent"]["categories"]["files"][0]["mode"],
        "standalone_edit"
    );
    let set = help(json!({"op":"set"})).await.to_string();
    assert!(
        set.contains("stored as text") && set.contains("Formula"),
        "{set}"
    );
    let color = help(json!({"op":"sheet","action":"color"})).await;
    let specs = color["result"]["structuredContent"]["specs"].as_array();
    assert_eq!(specs.unwrap().len(), 1, "{color}");
    for bad in [json!({"op":"nope"}), json!({"op":5}), json!({"tool":"set"})] {
        assert!(tool_failed(&help(bad).await));
    }
    // Completion needs path, prefix search refuses it.
    let functions = |args| mcp_call(&handler, true, "xlsx_inspect", args);
    let complete = json!({"address":"A1","draft":"=SU","cursor":3});
    for (path, params, ok) in [
        (None, json!({"prefix":"SUM"}), true),
        (Some(FIXTURE), complete.clone(), true),
        (Some(FIXTURE), json!({"prefix":"SUM"}), false),
        (None, complete, false),
    ] {
        let mut args = json!({"op":"functions","params":params});
        if let Some(path) = path {
            args["path"] = json!(path);
        }
        let reply = functions(args).await;
        assert_eq!(!tool_failed(&reply), ok, "{reply}");
    }
}

#[test]
fn xlsx_edit_rejects_fields_from_other_operations_atomically() {
    let (dir, book) = workbook();
    let original = fs::read(&book).unwrap();
    for mut item in [
        number("A1", 7),
        json!({"op":"sheet","action":"add","name":"Q2"}),
    ] {
        item["kind"] = json!("contents");
        let args = json!({"path":"budget.xlsx","edits":[number("B2",1500),item]});
        let reply = stdio_op(dir.path(), false, 32000, "edit", args);
        assert!(tool_failed(&reply), "{reply}");
        let error = &reply["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "invalid_params", "{reply}");
        assert_eq!(error["op_index"], 1, "{reply}");
        assert!(error["message"].as_str().unwrap().contains("kind"));
        assert_eq!(fs::read(&book).unwrap(), original);
    }
}

#[test]
fn s4_schema_budget() {
    use bitefoundry_mcp::tool_catalog;
    let handler = XlsxMcp::new(PathScope::default());
    for (ro, count, max) in [(false, 7, 6_500), (true, 3, 3_000)] {
        let tools = tool_catalog(handler.tools(), ro);
        assert_eq!(tools.len(), count);
        let compact = json!({"tools":tools}).to_string();
        println!(
            "catalog {count}: {} bytes, {} chars",
            compact.len(),
            compact.chars().count()
        );
        assert!(compact.chars().count() <= max);
    }
}

fn encoded(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("%{b:02X}")).collect()
}
async fn http_rpc(app: &Router, name: &str, a: Value) -> Value {
    let body =
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":a}});
    let (status, reply) = send(app, request("POST", "/mcp", None, Some(body))).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply
}
fn stdio(root: &Path, ro: bool, max: usize, name: &str, args: Value) -> Value {
    use std::{io::Write, process::Stdio};
    let mut command = Process::new(env!("CARGO_BIN_EXE_xlsx"));
    command
        .arg("mcp")
        .arg("--root")
        .arg(root)
        .arg("--max-output-chars")
        .arg(max.to_string());
    if ro {
        command.arg("--read-only");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        rpc(1, "tools/call", json!({"name":name,"arguments":args}))
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    stdout_json(&out)
}

#[tokio::test]
async fn s3_every_read_and_write_permission_across_transports() {
    let (dir, book) = workbook();
    let scope = PathScope::new(Some(dir.path())).unwrap();
    let app = serve::router(scope.clone(), true);
    let defs = XlsxMcp::new(scope);
    let writes = WRITES
        .split_whitespace()
        .chain(["new", "edit", "export", "print"]);
    for name in READS.into_iter().chain(["get"]).chain(writes) {
        let path = format!("/api/{}", name.replace('_', "-"));
        if name != "get" && !READS.contains(&name) {
            let (status, body) = send(&app, request("POST", &path, None, Some(json!({})))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
            let args = json!({"edits":[]});
            for reply in [
                http_op(&app, name, args.clone()).await,
                mcp_op(&defs, true, name, args).await,
            ] {
                assert!(
                    tool_failed(&reply) && reply.to_string().contains("read-only"),
                    "{name}: {reply}"
                );
            }
            continue;
        }
        let mut args = json!({"path":"budget.xlsx"});
        match name {
            "get" | "inspect" | "list_rules" => args["address"] = json!("B2"),
            "find" => args["query"] = json!("금"),
            "functions" => args = json!({"prefix":"SUM"}),
            "trace" => {
                args["address"] = json!("B11");
                args["direction"] = json!("precedents")
            }
            "search" => args = json!({"query":"예산"}),
            _ => {}
        }
        let req = if matches!(name, "find" | "trace" | "functions" | "page_preview") {
            request("POST", &path, None, Some(args.clone()))
        } else {
            let query = args
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| format!("{k}={}", encoded(v.as_str().unwrap())))
                .collect::<Vec<_>>()
                .join("&");
            request("GET", &format!("{path}?{query}"), None, None)
        };
        let (status, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        for reply in [
            http_op(&app, name, args.clone()).await,
            mcp_op(&defs, true, name, args).await,
        ] {
            assert!(!tool_failed(&reply), "{name}: {reply}");
            assert_eq!(reply["result"]["structuredContent"], body, "{name}");
        }
    }
    assert_eq!(fs::read(book).unwrap(), fs::read(FIXTURE).unwrap());
}

#[tokio::test]
async fn s3_atomic_batch_and_auth() {
    for transport in 0..4 {
        let (dir, book) = workbook();
        let app = serve::router(PathScope::new(Some(dir.path())).unwrap(), false);
        let edits = json!([number("B2",1500),{"op":"sheet","action":"add","name":"Q2"},number("Q2!A1",7),{"op":"sheet","action":"rename","sheet":"Q2","name":"Q3"},number("Q3!A2",8)]);
        let cases = [
            edits,
            json!([number("B2", 1), number("XFE1", 2)]),
            json!([{"op":"format","address":"A1","patch":{"font_color":{"Set":{"Theme":{"theme":1,"bogus":1}}}}}]),
            json!([{"op":"sort","address":"B2:B10","keys":[{"column":1,"order":"asc","extra":true}]}]),
            json!([{"op":"export","output_path":"bad.pdf"}]),
            json!([{"op":"set","address":"A1","value":{"type":"Text","value":"hi","extra":false}}]),
            json!([{"op":"sheet","action":"add","name":"X","extra":1}]),
        ];
        for (i, items) in cases.into_iter().enumerate() {
            let dst = dir.path().join(format!("copy-{i}.xlsx"));
            let args = json!({"path":"budget.xlsx","output_path":dst.file_name().unwrap().to_str().unwrap(),"edits":items});
            let (ok, body) = match transport {
                0 => {
                    let out = xlsx(&[
                        "edit",
                        book.to_str().unwrap(),
                        &items.to_string(),
                        "-o",
                        dst.to_str().unwrap(),
                        "--json",
                    ]);
                    (out.status.success(), stdout_json(&out))
                }
                1 => {
                    let (s, b) = send(&app, request("POST", "/api/edit", None, Some(args))).await;
                    assert_eq!(
                        s,
                        if i == 0 {
                            StatusCode::OK
                        } else {
                            StatusCode::BAD_REQUEST
                        },
                        "{b}"
                    );
                    (s.is_success(), b)
                }
                _ => {
                    let reply = if transport == 2 {
                        stdio_op(dir.path(), false, 32000, "edit", args)
                    } else {
                        http_op(&app, "edit", args).await
                    };
                    (!tool_failed(&reply), reply)
                }
            };
            assert_eq!(ok, i == 0, "{transport} {i}: {body}");
            if i == 1 {
                let at = if transport < 2 {
                    "edit 2"
                } else {
                    "\"op_index\":1"
                };
                assert!(body.to_string().contains(at), "{body}")
            }
            assert_eq!(fs::read(&book).unwrap(), fs::read(FIXTURE).unwrap());
            assert_eq!(dst.exists(), ok);
            if ok {
                for (address, want) in [
                    ("예산!B11", 4500.),
                    ("요약!B2", 4950.),
                    ("Q3!A1", 7.),
                    ("Q3!A2", 8.),
                ] {
                    let cells = ops::get(&dst, address, ops::Mode::Values).unwrap().cells;
                    assert!(
                        matches!(cells[0].value,CellValue::Number(n) if (n-want).abs()<1e-6),
                        "{address} {cells:?}"
                    );
                }
            }
        }
    }
    let (dir, _) = workbook();
    let (app, token) = hardened(dir.path(), false);
    for (key, value) in [
        (header::HOST, "untrusted.example"),
        (header::ORIGIN, "https://untrusted.example"),
        (header::AUTHORIZATION, "Bearer invalid"),
    ] {
        let mut req = request("GET", "/api/info?path=budget.xlsx", Some(&token), None);
        req.headers_mut().insert(key, value.parse().unwrap());
        let status = send(&app, req).await.0;
        assert!(
            matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST
            ),
            "{status}"
        );
    }
    for (method, path, body, code) in [
        ("GET", "/api/info?path=..%2Fmissing.xlsx", None, 403),
        ("GET", "/api/info?path=missing.xlsx", None, 404),
        ("GET", "/api/get?path=budget.xlsx&address=XFE1", None, 400),
        (
            "POST",
            "/api/new",
            Some(json!({"output_path":"budget.xlsx"})),
            409,
        ),
        (
            "POST",
            "/api/import-csv",
            Some(json!({"path":"budget.xlsx","source_path":"../bad.csv"})),
            403,
        ),
        (
            "POST",
            "/api/functions",
            Some(json!({"path":"../bad.xlsx","address":"A1","draft":"=SUM","cursor":4})),
            403,
        ),
    ] {
        assert_eq!(
            send(&app, request(method, path, Some(&token), body))
                .await
                .0
                .as_u16(),
            code,
            "{path}"
        )
    }
}

#[tokio::test]
async fn s4_cursor_and_unicode_across_all_transports() {
    let (dir, book) = workbook();
    let path = book.to_str().unwrap();
    let text = "예산 \"인용\"\n다음";
    let edits = json!([{"op":"set","address":"A1","value":{"type":"Text","value":text}},number("B1",1),number("C1",2),number("A2",3),{"op":"clear","address":"B2","kind":"all"},number("C2",4)]);
    assert!(xlsx(&["edit", path, &edits.to_string()]).status.success());
    let reference = stdout_json(&xlsx(&["get", path, "A1:C2", "--json"]));
    assert_eq!(reference["cells"][0]["display"], text);
    let max = 211;
    let app = serve::router_with_budget(PathScope::new(Some(dir.path())).unwrap(), true, max);
    for transport in 0..4 {
        let mut addr = "A1:C2".to_owned();
        let mut cells = vec![];
        loop {
            let args = json!({"path":"budget.xlsx","address":addr});
            let page = match transport {
                0 => stdout_json(&xlsx(&[
                    "get",
                    path,
                    &addr,
                    "--json",
                    "--max-output-chars",
                    &max.to_string(),
                ])),
                1 => {
                    send(
                        &app,
                        request(
                            "GET",
                            &format!("/api/get?path=budget.xlsx&address={}", encoded(&addr)),
                            None,
                            None,
                        ),
                    )
                    .await
                    .1
                }
                _ => {
                    let reply = if transport == 2 {
                        stdio(dir.path(), true, max, "xlsx_get", args)
                    } else {
                        http_rpc(&app, "xlsx_get", args).await
                    };
                    assert!(!tool_failed(&reply), "{reply}");
                    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
                    assert!(text.chars().count() <= max);
                    let page: Value = serde_json::from_str(text).unwrap();
                    assert_eq!(page, reply["result"]["structuredContent"]);
                    page
                }
            };
            assert!(page.to_string().chars().count() <= max, "{page}");
            assert_eq!(page["total"], 5, "{page}");
            if cells.is_empty() {
                assert_eq!(page["next_address"], "'예산'!A1:C2@B1", "{page}")
            }
            cells.extend(page["cells"].as_array().unwrap().clone());
            if page["truncated"] == false {
                break;
            }
            assert!(cells.len() < 6);
            addr = page["next_address"].as_str().unwrap().into();
        }
        assert_eq!(json!(cells), reference["cells"]);
    }
    let long = "가\"나\n".repeat(400);
    let set = json!([{"op":"set","address":"A1","value":{"type":"Text","value":long}}]);
    assert!(xlsx(&["edit", path, &set.to_string()]).status.success());
    let result = stdio(
        dir.path(),
        true,
        max,
        "xlsx_get",
        json!({"path":"budget.xlsx","address":"A1:C2"}),
    );
    let page = &result["result"]["structuredContent"];
    assert_eq!(page["excerpted"], true, "{result}");
    assert_eq!(page["next_address"], "'예산'!A1:C2@B1");
    assert!(long.starts_with(page["cells"][0]["display"].as_str().unwrap()));
    let tiny = stdio(
        dir.path(),
        true,
        12,
        "xlsx_get",
        json!({"path":"budget.xlsx","address":"A1:C2"}),
    );
    assert!(
        tool_failed(&tiny) && tiny.to_string().contains("raise --max-output-chars"),
        "{tiny}"
    );
    assert!(!xlsx(&["set", path, "A1:C2@B1", "1"]).status.success());
}

#[tokio::test]
async fn wave1_defer_flags_schemas_stale_copies_and_workbook_lock_defaults() {
    let (dir, book) = workbook();
    let path = book.to_str().unwrap();
    let ok = |out: Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    let get = |address| String::from_utf8(ok(xlsx(&["get", path, address])).stdout).unwrap();
    // Deferred CLI writes keep their JSON shape and leave dependents for Excel.
    let set = stdout_json(&ok(xlsx(&[
        "set",
        path,
        "예산!B2",
        "1500",
        "--defer",
        "--json",
    ])));
    assert_eq!(set["edited"]["after"]["value"], 1500.0);
    assert_eq!(set["recalculated"][0]["after"]["type"], "Empty");
    assert_eq!(get("예산!B11").trim(), "");
    ok(xlsx(&["edit", path, &batch().to_string(), "--defer"]));
    assert_eq!((get("A1").trim(), get("A2").trim()), ("1200", ""));
    ok(xlsx(&[
        "clear",
        path,
        "예산!B3",
        r#"{"kind":"contents"}"#,
        "--defer",
    ]));
    assert!(parse(&["recalc", path, "--defer"]).is_err());
    // Only edit tools take a boolean defer.
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());
    let root = |op| &mcp::catalog().find(op, None)[0].root_requirements["properties"];
    assert_eq!(root("copy")["defer"]["type"], "boolean");
    assert!(root("recalc").get("defer").is_none());
    let call = |name, args| mcp_op(&handler, false, name, args);
    let bold = json!({"path":"budget.xlsx","address":"B2","patch":{"bold":true},"defer":"yes"});
    assert!(tool_failed(&call("format", bold).await));
    // Copying values while results are deferred would freeze stale numbers.
    let copy = json!({"op":"copy","address":"B11","destination":"C11","mode":"values"});
    let edits = json!({"path":"budget.xlsx","defer":true,"edits":[number("B2", 1), copy]});
    let reply = call("edit", edits).await;
    assert!(reply.to_string().contains("not calculated yet"), "{reply}");
    // A first workbook protection locks the structure; later permissions keep it.
    for (permissions, windows) in [(None, false), (Some(json!({"lock_windows":true})), true)] {
        let mut args = json!({"path":"budget.xlsx","scope":"workbook","op":"set"});
        if let Some(permissions) = permissions {
            args["permissions"] = permissions;
        }
        let reply = call("protection", args).await;
        let protection = &reply["result"]["structuredContent"]["protection"];
        assert_eq!(protection["lock_structure"], true, "{reply}");
        assert_eq!(protection["lock_windows"], windows, "{reply}");
    }
}

#[tokio::test]
async fn s4_confirm_and_parallel_reads() {
    let (dir, book) = workbook();
    let (app, token) = hardened(dir.path(), false);
    for via_mcp in [true, false] {
        let batch = start_batch(&app, &token, dir.path(), via_mcp).await;
        let read = if via_mcp {
            request("GET", "/api/info?path=budget.xlsx", Some(&token), None)
        } else {
            request(
                "POST",
                "/mcp",
                Some(&token),
                Some(
                    json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":"xlsx_inspect","arguments":{"op":"info","path":"budget.xlsx"}}}),
                ),
            )
        };
        let (status, b) = send(&app, read).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!tool_failed(&b));
        assert!(!batch.is_finished(), "small read blocked by write");
        let (s, reply) = batch.await.unwrap();
        assert!(s.is_success() && !tool_failed(&reply), "{reply}");
    }
    let app = serve::router(PathScope::new(Some(dir.path())).unwrap(), false);
    for (name, mut args, lossy) in [
        ("print", json!({"path":"budget.xlsx"}), true),
        (
            "merge",
            json!({"path":"budget.xlsx","address":"F5:G5","op":"merge"}),
            false,
        ),
        (
            "sheet",
            json!({"path":"budget.xlsx","op":"add","name":"Empty"}),
            false,
        ),
        (
            "sheet",
            json!({"path":"budget.xlsx","op":"delete","sheet":"Empty"}),
            false,
        ),
        (
            "merge",
            json!({"path":"budget.xlsx","address":"A1:B1","op":"merge"}),
            true,
        ),
        (
            "sheet",
            json!({"path":"budget.xlsx","op":"delete","sheet":"요약"}),
            true,
        ),
    ] {
        let before = fs::read(&book).unwrap();
        let uri = format!("/api/{name}");
        if lossy {
            let (s, b) = send(&app, request("POST", &uri, None, Some(args.clone()))).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
            assert!(b.to_string().contains("confirm"), "{b}");
            let reply = http_op(&app, name, args.clone()).await;
            assert!(
                tool_failed(&reply) && reply.to_string().contains("confirm"),
                "{reply}"
            );
            assert_eq!(before, fs::read(&book).unwrap());
            if name == "print" {
                continue;
            }
            args["confirm"] = json!(true)
        }
        let reply = http_op(&app, name, args).await;
        assert!(!tool_failed(&reply), "{reply}");
    }
}

#[test]
fn cli_search_quarantines_a_corrupt_local_index() {
    let data = tempfile::tempdir().unwrap();
    let db = data.path().join("index.db");
    drop(xlsx_cli::index::XlsxIndex::open(&db).unwrap());
    let mut bytes = fs::read(&db).unwrap();
    bytes[..4096].fill(0);
    fs::write(&db, &bytes).unwrap();
    let search = |args: &[&str]| {
        Process::new(env!("CARGO_BIN_EXE_xlsx"))
            .env("XLSX_DATA_DIR", data.path())
            .args(["search", "revenue", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!search(&[data.path().join("missing").to_str().unwrap()])
        .status
        .success());
    assert_eq!(fs::read(&db).unwrap(), bytes);
    let out = search(&[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout_json(&out),
        json!({"hits":[],"total":0,"truncated":false,"next_offset":null})
    );
    assert!(!db.exists());
    let saved = fs::read_dir(data.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
        .unwrap();
    assert_eq!(fs::read(saved.path()).unwrap(), bytes);
    assert!(String::from_utf8_lossy(&out.stderr).contains(saved.file_name().to_str().unwrap()));
}

#[test]
fn search_hit_cleans_only_the_serialized_path() {
    use xlsx_cli::index::{SearchHit, SearchMatchKind};
    for (path, expected) in [
        (r"\\?\C:\foo\a.xlsx", r"C:\foo\a.xlsx"),
        (r"\\?\UNC\srv\share\a.xlsx", r"\\srv\share\a.xlsx"),
    ] {
        let hit = SearchHit {
            path: path.into(),
            file_name: "a.xlsx".into(),
            sheet: "Sheet1".into(),
            address: "A1".into(),
            coord: CellCoord::from_a1("A1").unwrap(),
            snippet: String::new(),
            match_kind: SearchMatchKind::FileName,
        };
        assert_eq!(json!(hit)["path"], expected);
        assert_eq!(hit.path, Path::new(path));
    }
}

#[test]
fn quick_open_quarantines_its_own_index_and_warns() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = StudioApp::blank().unwrap();
    app.ui.files_dir = dir.path().into();
    app.index_path = dir.path().join("custom.db");
    fs::write(&app.index_path, b"invalid local database").unwrap();
    app.execute(xlsx_cli::studio::actions::ActionId::FileOpen);
    app.paste("revenue");
    assert!(app.ui.search_hits.is_empty() && app.ui.file_entries.is_empty());
    assert!(!app.index_path.exists());
    assert!(app
        .toasts
        .current()
        .unwrap()
        .message
        .contains("custom.db.corrupt-"));
}

#[tokio::test]
async fn explicit_set_formulas_across_transports() {
    let dir = tempfile::tempdir().unwrap();
    let app = serve::router(PathScope::new(Some(dir.path())).unwrap(), false);
    for transport in ["cli", "stdio", "rest", "http_mcp"] {
        let file = format!("{transport}.xlsx");
        let book = dir.path().join(&file);
        ops::new_workbook(
            &PathScope::default()
                .resolve_write(book.to_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        let edits = json!([number("A1", 5),number("C1", 2),
            {"op":"set","address":"D1","value":{"type":"Formula","value":"C1+1"}}]);
        ops::edit(
            &PathScope::default(),
            &book,
            serde_json::from_value(edits).unwrap(),
            None,
            Default::default(),
        )
        .unwrap();
        let read = || ops::get(&book, "C1:D1", ops::Mode::Formulas).unwrap().cells;
        for (formula, value) in [
            (false, json!("=A1*2")),
            (true, json!("=A1*2")),
            (true, json!(123)),
        ] {
            let mut args = json!({"path":file,"address":"C1","value":value});
            if formula {
                args["formula"] = json!(true);
            }
            let result = match transport {
                "cli" => {
                    let Some(s) = value.as_str() else { continue };
                    let mut args = vec!["set", book.to_str().unwrap(), "C1", s, "--json"];
                    if formula {
                        args.push("--formula");
                    }
                    let out = xlsx(&args);
                    assert!(out.status.success(), "{out:?}");
                    stdout_json(&out)
                }
                "rest" => {
                    let (status, body) =
                        send(&app, request("POST", "/api/set", None, Some(args))).await;
                    if value.is_number() {
                        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                        continue;
                    }
                    assert_eq!(status, StatusCode::OK, "{body}");
                    body
                }
                _ => {
                    let reply = if transport == "stdio" {
                        stdio_op(dir.path(), false, 32000, "set", args)
                    } else {
                        http_op(&app, "set", args).await
                    };
                    assert_eq!(tool_failed(&reply), value.is_number(), "{reply}");
                    if value.is_number() {
                        continue;
                    }
                    let mut result = reply["result"]["structuredContent"].clone();
                    // A batch lists its edited cells.
                    result["edited"] = result["edited"][0].take();
                    result
                }
            };
            let cells = read();
            assert_eq!(
                result["edited"]["coord"],
                json!({"row":1,"col":3}),
                "{result}"
            );
            if !formula {
                assert_eq!(cells[0].value, CellValue::Text("=A1*2".into()));
                assert_eq!(cells[0].formula, None);
                continue;
            }
            assert_eq!(cells[0].formula.as_deref(), Some("A1*2"));
            assert_eq!(cells[0].value, CellValue::Number(10.0));
            assert_eq!(
                result["recalculated"][0]["coord"],
                json!({"row":1,"col":4}),
                "{result}"
            );
            assert_eq!(result["recalculated"][0]["after"]["value"], 11.0);
        }
        assert_eq!(read()[1].value, CellValue::Number(11.0));
    }
}

#[tokio::test]
async fn s5_index_scoped_readonly() {
    // Isolate the default DB without mutating the environment of parallel tests.
    if std::env::var_os("XLSX_S5_CHILD").is_none() {
        let db = tempfile::tempdir().unwrap();
        let out = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", "s5_index_scoped_readonly", "--nocapture"])
            .env("XLSX_S5_CHILD", "1")
            .env("XLSX_DATA_DIR", db.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("inside");
    fs::create_dir(&inside).unwrap();
    let book = inside.join("in.xlsx");
    fs::copy(FIXTURE, &book).unwrap();
    let db = xlsx_cli::index::default_db_path();
    let scope = PathScope::new(Some(&inside)).unwrap();
    let ro = serve::router(scope.clone(), true);
    let rw = serve::router(scope, false);
    let search = |q: &str| {
        request(
            "GET",
            &format!("/api/search?query={}", encoded(q)),
            None,
            None,
        )
    };
    assert_eq!(send(&ro, search("예")).await.1["total"], 0);
    let args = json!({"query":"예산"});
    assert_eq!(
        http_op(&ro, "search", args.clone()).await["result"]["structuredContent"]["total"],
        0
    );
    assert_eq!(
        stdio_op(&inside, true, 32000, "search", args)["result"]["structuredContent"]["total"],
        0
    );
    assert!(xlsx(&["set", book.to_str().unwrap(), "E1", "예산%_"])
        .status
        .success());
    assert!(!db.exists());
    fs::copy(&book, dir.path().join("outside.xlsx")).unwrap();
    let stats = stdout_json(&xlsx(&["index", dir.path().to_str().unwrap(), "--json"]));
    assert_eq!(stats["added"], 2, "{stats}");
    assert!(db.exists());
    let index = json!({"dir":"."});
    assert_eq!(
        send(
            &rw,
            request("POST", "/api/index", None, Some(index.clone()))
        )
        .await
        .1["unchanged"],
        1
    );
    for reply in [
        stdio_op(&inside, false, 32000, "index", index.clone()),
        http_op(&rw, "index", index).await,
    ] {
        assert_eq!(
            reply["result"]["structuredContent"]["unchanged"], 1,
            "{reply}"
        );
    }
    for q in ["예", "예산", "%", "_"] {
        let args = json!({"query":q});
        let responses = [
            stdout_json(&xlsx(&["search", q, inside.to_str().unwrap(), "--json"])),
            send(&ro, search(q)).await.1,
            http_op(&ro, "search", args.clone()).await["result"]["structuredContent"].clone(),
            stdio_op(&inside, true, 32000, "search", args)["result"]["structuredContent"].clone(),
        ];
        for page in responses {
            assert!(page["total"].as_u64().unwrap_or(0) > 0, "{q}: {page}");
            assert!(!page.to_string().contains("outside"), "{page}");
            assert!(page["hits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|h| h["file_name"] == "in.xlsx"));
        }
    }
    assert_eq!(
        send(
            &rw,
            request("POST", "/api/index", None, Some(json!({"dir":".."})))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &ro,
            request("GET", "/api/search?query=a&dir=..", None, None)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        xlsx(&["set", book.to_str().unwrap(), "E1", "refreshMarker"])
            .status
            .success()
    );
    assert_eq!(send(&ro, search("refreshMarker")).await.1["total"], 1);
}

#[tokio::test]
async fn s3_authoring_commands_and_readback() {
    let (dir, book) = workbook();
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());
    let before = fs::read(&book).unwrap();
    fs::write(dir.path().join("input.csv"), "예산,123\n1,2").unwrap();
    for (name, mut args) in [
        ("format", json!({"address":"B2","patch":{"bold":true}})),
        (
            "copy",
            json!({"address":"A1:B2","destination":"E1","transpose":true}),
        ),
        (
            "fill",
            json!({"address":"B2","destination":"B3:B5","step":5}),
        ),
        ("rows", json!({"address":"A2","op":"size","pt":24})),
        ("columns", json!({"address":"B1","op":"autofit"})),
        ("clear", json!({"address":"B2","kind":"contents"})),
        ("freeze", json!({"address":"B2","mode":"cell"})),
        (
            "name",
            json!({"name":"Demo","op":"upsert","ref":"예산!$A$1","scope":"예산"}),
        ),
        (
            "sort",
            json!({"address":"A1:B10","keys":[{"column":2,"order":"asc"}],"header":true}),
        ),
        (
            "filter",
            json!({"address":"A1:B10","op":"apply","columns":[{"column":2,"values":["1000"]}]}),
        ),
        (
            "replace",
            json!({"query":"금","replacement":"돈","scope":"B1"}),
        ),
        (
            "conditional_format",
            json!({"address":"B2:B10","op":"upsert","rule":{"kind":"Expression","formulas":["B2>0"]}}),
        ),
        (
            "validation",
            json!({"address":"B2:B10","op":"upsert","kind":"whole","operator":"between","formula1":"1","formula2":"10000"}),
        ),
        (
            "comment",
            json!({"address":"E5","op":"start","author":"A","text":"hello"}),
        ),
        (
            "hyperlink",
            json!({"op":"upsert","address":"E5","target":"https://example.com","label":"test"}),
        ),
        (
            "chart",
            json!({"op":"add","type":"col","series":[{"values_formula":"예산!$B$2:$B$10"}]}),
        ),
        (
            "sparkline",
            json!({"op":"upsert","address":"E5","source":"B2:B10"}),
        ),
        (
            "page_setup",
            json!({"sheet":"예산","area":"A1:B10","orientation":"landscape"}),
        ),
        ("protection", json!({"scope":"예산","op":"set"})),
        ("recalc", json!({})),
        (
            "import_csv",
            json!({"source_path":"input.csv","destination":"E1","columns":["text","number"]}),
        ),
    ] {
        args["path"] = json!("budget.xlsx");
        args["output_path"] = json!("copy.xlsx");
        let reply = mcp_op(&handler, false, name, args).await;
        assert!(!tool_failed(&reply), "{name} {reply}");
        let result = &reply["result"]["structuredContent"];
        let copy = dir.path().join("copy.xlsx");
        assert!(copy.exists());
        assert_eq!(fs::read(&book).unwrap(), before);
        let read = |address| ops::get(&copy, address, ops::Mode::Values).unwrap().cells;
        match name {
            "fill" => assert_eq!(read("B5")[0].value, CellValue::Number(1015.)),
            "freeze" => assert_eq!(result["freeze"], json!({"rows":1,"cols":1})),
            "clear" => assert!(read("B2").iter().all(|c| c.value == CellValue::Empty)),
            "replace" => assert_eq!(read("B1")[0].display, "돈액"),
            "copy" => assert_eq!(read("E2")[0].display, "금액"),
            "import_csv" => assert_eq!(read("E1")[0].display, "예산"),
            "comment" => {
                let notes = mcp_op(
                    &handler,
                    true,
                    "list_comments",
                    json!({"path":"copy.xlsx","address":"E5"}),
                )
                .await;
                let items = &notes["result"]["structuredContent"];
                assert_eq!(items["total"], 1, "{items}");
                assert_eq!(items["comments"][0]["thread"]["text"], "hello");
            }
            "filter" => {
                for op in ["enable", "reapply", "clear", "remove", "remove"] {
                    let response = mcp_op(
                        &handler,
                        false,
                        "filter",
                        json!({"path":"copy.xlsx","address":"A1:B10","op":op}),
                    )
                    .await;
                    assert!(!tool_failed(&response), "{op} {response}");
                }
            }
            "page_setup" => assert_eq!(result["setup"]["orientation"], "Landscape"),
            "protection" => assert_eq!(result["protection"]["protected"], true),
            "conditional_format" | "validation" => {
                let rules = mcp_op(
                    &handler,
                    true,
                    "list_rules",
                    json!({"path":"copy.xlsx","address":"A1:B2"}),
                )
                .await;
                assert_eq!(rules["result"]["structuredContent"]["total"], 1, "{rules}");
            }
            _ => {}
        }
        fs::remove_file(copy).unwrap();
    }
    for format in ["csv", "tsv", "md", "pdf", "png"] {
        let path = format!("export.{format}");
        let reply = mcp_call(
            &handler,
            false,
            "xlsx_export",
            json!({"path":"budget.xlsx","format":format,"output_path":path,"dpi":72}),
        )
        .await;
        assert!(!tool_failed(&reply), "{format}: {reply}");
        assert!(fs::metadata(dir.path().join(path)).unwrap().len() > 0);
    }
}

#[tokio::test]
async fn s4_lists_preserve_cursors_and_confirmation_is_conditional() {
    let (dir, book) = workbook();
    let app = serve::router_with_budget(PathScope::new(Some(dir.path())).unwrap(), false, 300);
    let mut offset = 0;
    loop {
        let reply = http_op(&app, "functions", json!({"prefix":"SUM","offset":offset})).await;
        let page = &reply["result"]["structuredContent"];
        assert!(page.to_string().chars().count() <= 300);
        let count = page["functions"].as_array().unwrap().len() as u64;
        assert!(count > 0);
        offset += count;
        if page["truncated"] == false {
            assert_eq!(page["total"], offset);
            break;
        }
        assert_eq!(page["next_offset"], offset);
    }
    let original = fs::read(&book).unwrap();
    for operation in [
        json!({"op":"merge","action":"merge","address":"A1:B1"}),
        json!({"op":"sheet","action":"delete","sheet":"요약"}),
    ] {
        let mut args =
            json!({"path":"budget.xlsx","edits":[operation],"output_path":"confirmed.xlsx"});
        let reply = http_op(&app, "edit", args.clone()).await;
        assert!(
            tool_failed(&reply) && reply.to_string().contains("confirm"),
            "{reply}"
        );
        assert!(!dir.path().join("confirmed.xlsx").exists());
        args["confirm"] = json!(true);
        let reply = http_op(&app, "edit", args.clone()).await;
        assert!(!tool_failed(&reply), "{reply}");
        fs::remove_file(dir.path().join("confirmed.xlsx")).unwrap();
        // The HTTP API keeps its batch-wide confirm.
        args["edits"][0]["confirm"] = json!(false);
        let (status, body) = send(&app, request("POST", "/api/edit", None, Some(args))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        fs::remove_file(dir.path().join("confirmed.xlsx")).unwrap();
    }
    assert_eq!(original, fs::read(&book).unwrap());
    let tiny = serve::router_with_budget(PathScope::new(Some(dir.path())).unwrap(), true, 100);
    let reply = http_op(&tiny, "info", json!({"path":"budget.xlsx"})).await;
    let info = &reply["result"]["structuredContent"];
    assert_eq!(info["total"], 2);
    assert_eq!(info["truncated"], true);
    assert!(info["warnings"][0]
        .as_str()
        .unwrap()
        .contains("--max-output-chars"));
}

#[tokio::test]
async fn s4_hidden_formula_and_direct_trace() {
    let (dir, _) = workbook();
    let bytes: Vec<_> = wave3::TABLE_BOOK
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| u8::from_str_radix(std::str::from_utf8(s).unwrap(), 16).unwrap())
        .collect();
    let path = dir.path().join("private.xlsx");
    fs::write(&path, bytes).unwrap();
    let sheet = &ops::list_sheets(&path).unwrap()[1];
    let app = serve::router(PathScope::new(Some(dir.path())).unwrap(), true);
    let reply = http_op(&app, "errors", json!({"path":"private.xlsx","sheet":sheet})).await;
    let error = &reply["result"]["structuredContent"]["errors"][0];
    assert_eq!(error["address"], "A1", "{reply}");
    assert!(error["formula"].is_null());
    let refs = http_op(
        &app,
        "trace",
        json!({"path":"private.xlsx","address":format!("{sheet}!A1"),"direction":"precedents"}),
    )
    .await;
    assert_eq!(
        refs["result"]["structuredContent"]["refs"],
        json!([]),
        "{refs}"
    );
    let refs = http_op(
        &app,
        "trace",
        json!({"path":"budget.xlsx","address":"예산!B2","direction":"dependents"}),
    )
    .await;
    assert_eq!(
        refs["result"]["structuredContent"]["refs"],
        json!([{"sheet":"예산","address":"B11"}]),
        "{refs}"
    );
}

#[tokio::test]
async fn s3a1_types_alerts_owner_and_page_setup() {
    let (dir, book) = workbook();
    let handler = XlsxMcp::new(PathScope::new(Some(dir.path())).unwrap());
    let call = |name: &'static str, mut args: Value| {
        args["path"] = json!("budget.xlsx");
        mcp_op(&handler, false, name, args)
    };
    let ok = |reply: Value| {
        assert!(!tool_failed(&reply), "{reply}");
        reply["result"]["structuredContent"].clone()
    };
    // A warning rule lets the value in and says why.
    let rule = json!({"address":"D1","op":"upsert","kind":"whole","operator":"lessThan","formula1":"5","error_style":"warning","show_error_message":true,"error":"too big"});
    ok(call("validation", rule).await);
    let set = ok(call("set", json!({"address":"D1","value":7})).await);
    assert_eq!(
        set["validation_alerts"].as_array().map(Vec::len),
        Some(1),
        "{set}"
    );
    // Wrong types fail instead of clearing; null clears; 6-digit RGB gains alpha.
    let color = |c: Option<Value>| {
        let mut a = json!({"op":"color","sheet":"예산"});
        if let Some(c) = c {
            a["color"] = c;
        }
        call("sheet", a)
    };
    assert!(tool_failed(&color(Some(json!(5))).await));
    assert!(tool_failed(&color(None).await));
    ok(color(Some(json!("00ff00"))).await);
    ok(color(Some(Value::Null)).await);
    let bad = json!({"address":"C1","patch":{"fill_color":5}});
    assert!(tool_failed(&call("format", bad).await));
    ok(call(
        "format",
        json!({"address":"C1","patch":{"fill_color":"00ff00"}}),
    )
    .await);
    // Sizes outside the address are left out and flagged.
    ok(call("columns", json!({"address":"F1","op":"size","width":30})).await);
    let seen = ok(call("inspect", json!({"address":"C1"})).await);
    assert_eq!(seen["truncated"], true, "{seen}");
    assert!(seen["col_widths"].get("6").is_none());
    assert!(seen["style"].to_string().contains("FF00FF00"), "{seen}");
    // The owner is checked against the range's actual owner.
    let sort = json!({"address":"A1:B5","keys":[{"column":2,"order":"asc"}],"owner":"table"});
    assert!(tool_failed(&call("sort", sort).await));
    // Page setup keeps what is omitted; null turns fitting and headers off.
    let setup = json!({"sheet":"예산","area":"A1:B2,D1:E2","fit":{"width":1,"height":2},"header":"&LLeft","page_order":"over_then_down"});
    let s = ok(call("page_setup", setup).await)["setup"].clone();
    assert_eq!(s["print_area"].as_array().map(Vec::len), Some(2), "{s}");
    assert_eq!(
        (&s["fit_to_page"], &s["page_order"]),
        (&json!(true), &json!("OverThenDown"))
    );
    let off = json!({"sheet":"예산","fit":null,"header":null});
    let s = ok(call("page_setup", off).await)["setup"].clone();
    assert_eq!(s["fit_to_page"], false, "{s}");
    assert_eq!(s["print_area"].as_array().map(Vec::len), Some(2));
    assert!(s["header_footer"]["odd_header"].is_null());
    let wrong = json!({"sheet":"예산","header":5});
    assert!(tool_failed(&call("page_setup", wrong).await));
    let s = ok(call("page_setup", json!({"sheet":"예산","clear":true})).await)["setup"].clone();
    assert_eq!(s["print_area"], json!([]), "{s}");
    // Semicolons and year-first dates import.
    fs::write(dir.path().join("semi.csv"), "a;2024/1/5\nb;2024-1-6").unwrap();
    let csv = json!({"source_path":"semi.csv","destination":"H1","delimiter":";","columns":["text","date"]});
    ok(call("import_csv", csv).await);
    let cells = ops::get(&book, "I1:I2", ops::Mode::Values).unwrap().cells;
    assert_eq!(cells[1].display, "2024-01-06");
}
