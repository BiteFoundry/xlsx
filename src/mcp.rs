//! Workbook tools over stdio and HTTP MCP.

use std::path::Path;

use anyhow::Result;
use bitefoundry_mcp::{
    run_stdio, Args, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ToolCallOutput,
};
use bitefoundry_xlsx::EditOptions;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::ops::{self, Mode, PathScope};

pub const SERVER_NAME: &str = "xlsx";

pub struct XlsxMcp {
    scope: PathScope,
    tools: Vec<McpToolDef>,
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

impl XlsxMcp {
    pub fn new(scope: PathScope) -> Self {
        let path = json!({ "type": "string", "description": "Path to a .xlsx or .xlsm workbook" });
        let address = json!({
            "type": "string",
            "description": "Cell or range: \"/예산/A1:C11\", \"예산!B2\", \"'My Sheet'!A1\", or \"B11\" (first sheet)"
        });
        let scalar = |tags: &[&str], kind: &str| {
            schema(
                json!({ "type": { "enum": tags }, "value": { "type": kind } }),
                &["type", "value"],
            )
        };
        let set = schema(
            json!({
                "op": { "const": "set" },
                "address": address,
                "value": { "oneOf": [
                    scalar(&["Text", "Formula"], "string"),
                    scalar(&["Number"], "number"),
                    scalar(&["Bool"], "boolean"),
                    schema(json!({ "type": { "const": "Empty" } }), &["type"])
                ]}
            }),
            &["op", "address", "value"],
        );
        let clear = schema(
            json!({
                "op": { "const": "clear" },
                "address": address,
                "kind": { "enum": ["contents", "formats", "all"] }
            }),
            &["op", "address", "kind"],
        );
        let tools = vec![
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
                        "output_path": { "type": "string", "description": "Save the edited workbook here instead of overwriting path" }
                    }),
                    &["path", "address", "value"],
                ),
            ),
            McpToolDef::write(
                "xlsx_new",
                "Create a blank workbook without overwriting an existing file",
                schema(json!({ "output_path": path }), &["output_path"]),
            ),
            McpToolDef::write(
                "xlsx_edit",
                "Apply a batch of set and clear operations in one save",
                schema(
                    json!({
                        "path": path,
                        "output_path": path,
                        "edits": { "type": "array", "items": { "oneOf": [set, clear] } },
                        "strip_signatures": { "type": "boolean", "default": false },
                        "force_unprotect": { "type": "boolean", "default": false }
                    }),
                    &["path", "edits"],
                ),
            ),
        ];
        Self { scope, tools }
    }
}

impl From<ops::OpsError> for McpError {
    fn from(err: ops::OpsError) -> Self {
        match err {
            ops::OpsError::Conflict(message) => Self::coded("409", message),
            other => Self::invalid_params(other.to_string()),
        }
    }
}

impl McpHandler for XlsxMcp {
    fn tools(&self) -> &[McpToolDef] {
        &self.tools
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        raw: Value,
    ) -> BoxFuture<'a, Result<ToolCallOutput, McpError>> {
        Box::pin(async move {
            let scope = self.scope.clone();
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                let args = Args::new(&raw)?;
                match name.as_str() {
                    "xlsx_info" => {
                        args.reject_unknown(&["path"])?;
                        let path = scope.resolve(&args.required_str("path")?)?;
                        ToolCallOutput::json_structured(&ops::info(&path)?)
                    }
                    "xlsx_list_sheets" => {
                        args.reject_unknown(&["path"])?;
                        let path = scope.resolve(&args.required_str("path")?)?;
                        let sheets = ops::list_sheets(&path)?;
                        ToolCallOutput::json_structured(&json!({ "sheets": sheets }))
                    }
                    "xlsx_get" => {
                        args.reject_unknown(&["path", "address", "mode"])?;
                        let path = scope.resolve(&args.required_str("path")?)?;
                        let mode = match args.optional_str("mode")?.as_deref() {
                            None | Some("values") => Mode::Values,
                            Some("formulas") => Mode::Formulas,
                            Some(other) => {
                                return Err(McpError::invalid_params(format!(
                                    "mode must be \"values\" or \"formulas\", got {other:?}"
                                )))
                            }
                        };
                        let result = ops::get(&path, &args.required_str("address")?, mode)?;
                        ToolCallOutput::json_structured(&result)
                    }
                    "xlsx_set" => {
                        args.reject_unknown(&["path", "address", "value", "output_path"])?;
                        let value = args.get("value").ok_or_else(|| {
                            McpError::invalid_params("missing required argument: 'value'")
                        })?;
                        let result = scope.set(
                            Path::new(&args.required_str("path")?),
                            &args.required_str("address")?,
                            ops::edit_value(value)?,
                            args.optional_str("output_path")?.as_deref().map(Path::new),
                        )?;
                        ToolCallOutput::json_structured(&result)
                    }
                    "xlsx_new" => {
                        args.reject_unknown(&["output_path"])?;
                        let dst = scope.resolve_write(&args.required_str("output_path")?)?;
                        ToolCallOutput::json_structured(&ops::new_workbook(&dst)?)
                    }
                    "xlsx_edit" => {
                        args.reject_unknown(&[
                            "path",
                            "edits",
                            "output_path",
                            "strip_signatures",
                            "force_unprotect",
                        ])?;
                        let edits = Vec::deserialize(&raw["edits"])
                            .map_err(|e| McpError::invalid_params(e.to_string()))?;
                        let result = ops::edit(
                            &scope,
                            Path::new(&args.required_str("path")?),
                            edits,
                            args.optional_str("output_path")?.as_deref().map(Path::new),
                            EditOptions {
                                strip_signatures: args
                                    .optional_bool("strip_signatures")?
                                    .unwrap_or_default(),
                                force_unprotect: args
                                    .optional_bool("force_unprotect")?
                                    .unwrap_or_default(),
                            },
                        )?;
                        ToolCallOutput::json_structured(&result)
                    }
                    other => Err(McpError::unknown_tool(other)),
                }
            })
            .await
            .map_err(|_| McpError::internal("workbook task failed"))?
        })
    }
}

pub fn config(read_only: bool) -> McpServerConfig {
    McpServerConfig::new(SERVER_NAME, env!("CARGO_PKG_VERSION")).with_read_only(read_only)
}

pub async fn run(read_only: bool, root: Option<&Path>) -> Result<()> {
    let handler = XlsxMcp::new(PathScope::new(root)?);
    Ok(run_stdio(config(read_only), handler).await?)
}
