//! The seven workbook tools over stdio and HTTP MCP.

use std::path::{Path, PathBuf};

use crate::{
    api::{
        self,
        catalog::{legacy_name, CATALOG, INSTRUCTIONS, MCP_TOOLS},
        schemas::Method,
    },
    audit,
    ops::{self, OpsError, PathScope},
};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bitefoundry_mcp::{
    invalid_op_params_error, op_failed_error, run_stdio, BoxFuture, McpError, McpHandler,
    McpServerConfig, McpToolDef, OpCatalog, OpMode, OpSpec, ToolCallOutput, ToolCallResponse,
    DEFAULT_MAX_OUTPUT_CHARS,
};
use bitefoundry_serve::studio_bridge::{
    fetch_selection, post_goto, trim_text_preview, StudioClientError,
};
use serde_json::{json, Value};

pub const SERVER_NAME: &str = "xlsx";
pub struct XlsxMcp {
    scope: PathScope,
    max_output_chars: usize,
}
impl XlsxMcp {
    pub fn new(scope: PathScope) -> Self {
        Self {
            scope,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
        }
    }
    pub fn with_max_output_chars(mut self, max: usize) -> Self {
        self.max_output_chars = max;
        self
    }
}

/// Every op of `xlsx_inspect` and `xlsx_edit`.
pub fn catalog() -> &'static OpCatalog {
    &CATALOG
}

impl McpHandler for XlsxMcp {
    fn tools(&self) -> &[McpToolDef] {
        &MCP_TOOLS
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        raw: Value,
    ) -> BoxFuture<'a, Result<ToolCallOutput, McpError>> {
        Box::pin(async move { Ok(self.call_tool_response(name, raw).await?.into_output()) })
    }

    fn call_tool_response<'a>(
        &'a self,
        name: &'a str,
        raw: Value,
    ) -> BoxFuture<'a, Result<ToolCallResponse, McpError>> {
        Box::pin(async move {
            let scope = self.scope.clone();
            let max = self.max_output_chars;
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                // Failures are finished tool outputs on both sides.
                let reply = match name.as_str() {
                    "xlsx_help" => help(&raw).map(Into::into),
                    "xlsx_inspect" => inspect(&scope, &raw, max),
                    "xlsx_edit" => edit(&scope, raw, max).map(Into::into),
                    "xlsx_export" => export(&scope, &raw, max),
                    "xlsx_get" | "xlsx_new" | "xlsx_print" => {
                        single(&scope, &name["xlsx_".len()..], &raw, max).map(Into::into)
                    }
                    _ => return Err(McpError::unknown_tool(&name)),
                };
                Ok(reply.unwrap_or_else(Into::into))
            })
            .await
            .map_err(|_| McpError::internal("workbook task failed"))?
        })
    }
}

type Reply<T = ToolCallOutput> = std::result::Result<T, ToolCallOutput>;

fn help(args: &Value) -> Reply {
    let field = |k: &str| match &args[k] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.as_str())),
        _ => Err(format!("{k} must be a string")),
    };
    let unknown = (args.as_object().into_iter().flatten())
        .find(|(k, _)| !matches!(k.as_str(), "op" | "action"))
        .map_or(Ok(()), |(k, _)| Err(format!("unknown field {k}")));
    let (op, action) = unknown
        .and_then(|()| Ok((field("op")?, field("action")?)))
        .map_err(|e| {
            let hint = "Call xlsx_help with op and action, or with no arguments.";
            invalid_op_params_error(None, "help", None, e, hint, None)
        })?;
    Ok(CATALOG.help(op, action))
}

fn single(scope: &PathScope, op: &str, args: &Value, max: usize) -> Reply {
    check(op, args)?;
    api::execute(scope, op, args, max).map_err(|e| failed(None, op, None, &e))
}

fn check(op: &str, args: &Value) -> Reply<()> {
    let hint = format!("Match the input schema of xlsx_{op}.");
    api::validate(op, args, false)
        .map(|_| ())
        .map_err(|e| invalid_op_params_error(None, op, None, e.to_string(), hint, None))
}

/// `grid` and `inline_image` belong to MCP; the other fields are those of the CLI and HTTP.
fn export(scope: &PathScope, args: &Value, max: usize) -> Reply<ToolCallResponse> {
    let mut shared = args.clone();
    let inline = shared.as_object_mut().and_then(|map| {
        map.remove("grid");
        map.remove("inline_image")
    });
    if inline.is_some_and(|v| !v.is_boolean()) {
        let hint = "Match the input schema of xlsx_export.";
        let message = "inline_image must be a boolean";
        return Err(invalid_op_params_error(
            None, "export", None, message, hint, None,
        ));
    }
    check("export", &shared)?;
    paged(scope, Method::Write, "export", args, max)
}

/// Runs a page op and attaches its images. `grid` is checked here for both ops that take it.
fn paged(
    scope: &PathScope,
    method: Method,
    name: &str,
    args: &Value,
    max: usize,
) -> Reply<ToolCallResponse> {
    let op = name.replace('-', "_");
    if (args.get("grid")).is_some_and(|g| g != "auto" && g.as_u64().is_none_or(|n| n == 0)) {
        let hint = "Omit grid for separate pages.";
        let message = "grid must be \"auto\" or a column count of at least 1";
        return Err(invalid_op_params_error(
            None, &op, None, message, hint, None,
        ));
    }
    let path = args["path"].as_str().unwrap_or_default();
    let (output, images) = (scope.resolve(path))
        .and_then(|path| ops::write::pages(scope, name, args, &path))
        .and_then(|(v, images)| Ok((api::render(method, name, v, max)?, images)))
        .map_err(|e| failed(None, &op, None, &e))?;
    Ok(images.iter().fold(output.into(), |out, png| {
        ToolCallResponse::with_image(out, "image/png", STANDARD.encode(png))
    }))
}

fn inspect(scope: &PathScope, args: &Value, max: usize) -> Reply<ToolCallResponse> {
    let op = &CATALOG.validate_inspect_request(args)?.op;
    let mut body = args["params"].as_object().cloned().unwrap_or_default();
    for key in ["path", "dir"] {
        if let Some(value) = args.get(key) {
            body.insert(key.into(), value.clone());
        }
    }
    let (name, body) = (legacy_name(op), Value::Object(body));
    match op.as_str() {
        "page_preview" => return paged(scope, Method::Read, &name, &body, max),
        "selection" => {
            let path = studio_path(scope, op, args)?;
            let snapshot = fetch_selection("xlsx", &path).map_err(|e| studio_failed(op, &e))?;
            let mut v = json!(snapshot);
            trim_text_preview(&mut v, max);
            api::render(Method::Read, &name, v, max)
        }
        "audit" => (audit::report(scope, &body, max))
            .and_then(|v| api::render(Method::Read, &name, v, max)),
        "raw" | "validate" | "table" | "query" => (ops::read::package(scope, op, &body, max))
            .and_then(|v| api::render(Method::Read, &name, v, max)),
        _ => api::execute(scope, &name, &body, max),
    }
    .map(Into::into)
    .map_err(|e| failed(None, op, None, &e))
}

fn edit(scope: &PathScope, mut args: Value, max: usize) -> Reply {
    let specs = CATALOG.validate_edit_request(&args)?;
    let root = args.as_object_mut().expect("validated request");
    let ops = root.remove("ops").unwrap_or_default();
    let ops = ops.as_array().map_or(&[][..], Vec::as_slice);
    let macro_loss = root.remove("allow_macro_loss") == Some(json!(true));
    let file = |k: &str| root.get(k).and_then(Value::as_str).map(Path::new);
    if let (false, Some(output)) = (macro_loss, file("output_path")) {
        if ops::is_macro_format_mismatch(file("path"), output) {
            let hint = "Save to .xlsm, or set allow_macro_loss: true at the root.";
            let message = "saving .xlsm as .xlsx loses macros";
            return Err(op_failed_error(
                None,
                &specs[0].op,
                None,
                message,
                hint,
                None,
            ));
        }
    }
    if specs[0].mode == OpMode::StandaloneEdit {
        let op = &specs[0].op;
        if op == "goto" {
            let path = studio_path(scope, op, &args)?;
            let shown =
                post_goto("xlsx", &path, &ops[0]["params"]).map_err(|e| studio_failed(op, &e))?;
            return api::render(Method::Read, op, shown, max)
                .map_err(|e| failed(None, op, None, &e));
        }
        root.extend(ops[0]["params"].as_object().cloned().unwrap_or_default());
        if op == "index" {
            return api::execute(scope, op, &args, max).map_err(|e| {
                let index = matches!(e, OpsError::BadRequest(_)).then_some(0);
                failed(index, op, None, &e)
            });
        }
        return save(scope, &legacy_name(op), op, &specs, &args, max);
    }
    let mut edits = vec![];
    for (i, (spec, op)) in specs.iter().zip(ops).enumerate() {
        let mut item = op["params"].as_object().cloned().unwrap_or_default();
        if spec.op == "set" {
            let formula = item.remove("formula") == Some(json!(true));
            let value = typed(item["value"].take(), formula).map_err(|e| {
                let hint = "Omit formula for a value that is not a formula.";
                invalid_op_params_error(Some(i), "set", None, e, hint, None)
            })?;
            item.insert("value".into(), value);
        }
        item.insert("op".into(), json!(legacy_name(&spec.op)));
        if let Some(action) = &spec.action {
            item.insert("action".into(), json!(action));
        }
        edits.push(Value::Object(item));
    }
    root.insert("edits".into(), Value::Array(edits));
    save(scope, "edit", "edit", &specs, &args, max)
}

fn studio_path(scope: &PathScope, op: &str, args: &Value) -> Reply<PathBuf> {
    scope
        .resolve(args["path"].as_str().unwrap_or_default())
        .map_err(|e| failed(None, op, None, &e))
}

fn studio_failed(op: &str, error: &StudioClientError) -> ToolCallOutput {
    let hint = match error {
        StudioClientError::NoActiveStudio { .. } => {
            "The user has to open the workbook with xlsx, without --no-bridge."
        }
        StudioClientError::Rejected { code, .. } if code == "dirty" => {
            "The user has unsaved edits. Retry after they save."
        }
        StudioClientError::Rejected { code, .. } if code == "active_interaction" => {
            "The user is in the middle of an action. Retry shortly."
        }
        _ => "Nothing was moved or written.",
    };
    op_failed_error(None, op, None, error.to_string(), hint, None)
}

/// Runs a traced write. `whole` names a failure that no single op caused.
fn save(
    scope: &PathScope,
    name: &str,
    whole: &str,
    specs: &[&OpSpec],
    args: &Value,
    max: usize,
) -> Reply {
    let result = ops::write::run_ops(scope, name, args).map_err(|(index, e)| {
        let spec = index.map(|i| specs[i]);
        let op = spec.map_or(whole, |s| &s.op);
        failed(index, op, spec.and_then(|s| s.action.as_deref()), &e)
    })?;
    api::render(Method::Write, name, result, max).map_err(|e| failed(None, whole, None, &e))
}

/// The tagged form of a `set` value. Strings are text unless `formula` is set.
fn typed(value: Value, formula: bool) -> std::result::Result<Value, &'static str> {
    let kind = match &value {
        Value::String(_) if formula => "Formula",
        _ if formula => return Err("formula: true requires a string value"),
        Value::String(_) => "Text",
        Value::Number(_) => "Number",
        Value::Bool(_) => "Bool",
        _ => return Ok(value),
    };
    Ok(json!({ "type": kind, "value": value }))
}

fn failed(
    index: Option<usize>,
    op: &str,
    action: Option<&str>,
    error: &OpsError,
) -> ToolCallOutput {
    let hint = match (error, CATALOG.find(op, action).is_empty()) {
        (OpsError::Conflict(_), _) => "Nothing was written. Retry after checking the file.",
        (OpsError::Forbidden(_) | OpsError::NotFound(_), _) => {
            "Nothing was written. Check the path."
        }
        (_, false) => "Nothing was written. xlsx_help with this op has its schema and an example.",
        _ => "Nothing was written.",
    };
    op_failed_error(index, op, action, error.to_string(), hint, None)
}

pub fn config(read_only: bool) -> McpServerConfig {
    McpServerConfig::new(SERVER_NAME, env!("CARGO_PKG_VERSION"))
        .with_instructions(INSTRUCTIONS)
        .with_read_only(read_only)
}

pub async fn run(read_only: bool, root: Option<&Path>, max_output_chars: usize) -> Result<()> {
    let handler = XlsxMcp::new(PathScope::new(root)?).with_max_output_chars(max_output_chars);
    Ok(run_stdio(
        config(read_only).with_max_output_chars(max_output_chars),
        handler,
    )
    .await?)
}
