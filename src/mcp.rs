//! MCP tools (`xlsx_info`, `xlsx_list_sheets`, `xlsx_get`, `xlsx_set`) over stdio and HTTP `/mcp`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use bitefoundry_mcp::{
    run_stdio, Args, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ToolCallOutput,
};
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
        ];
        Self { scope, tools }
    }

    fn path(&self, raw: &str) -> Result<PathBuf, McpError> {
        self.scope
            .resolve(raw)
            .map_err(|e| McpError::invalid_params(e.to_string()))
    }
}

fn op_error(err: anyhow::Error) -> McpError {
    McpError::invalid_params(format!("{err:#}"))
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
            let args = Args::new(&raw)?;
            match name {
                "xlsx_info" => {
                    args.reject_unknown(&["path"])?;
                    let path = self.path(&args.required_str("path")?)?;
                    ToolCallOutput::json_structured(&ops::info(&path).map_err(op_error)?)
                }
                "xlsx_list_sheets" => {
                    args.reject_unknown(&["path"])?;
                    let path = self.path(&args.required_str("path")?)?;
                    let sheets = ops::list_sheets(&path).map_err(op_error)?;
                    ToolCallOutput::json_structured(&json!({ "sheets": sheets }))
                }
                "xlsx_get" => {
                    args.reject_unknown(&["path", "address", "mode"])?;
                    let path = self.path(&args.required_str("path")?)?;
                    let mode = match args.optional_str("mode")?.as_deref() {
                        None | Some("values") => Mode::Values,
                        Some("formulas") => Mode::Formulas,
                        Some(other) => {
                            return Err(McpError::invalid_params(format!(
                                "mode must be \"values\" or \"formulas\", got {other:?}"
                            )))
                        }
                    };
                    let result =
                        ops::get(&path, &args.required_str("address")?, mode).map_err(op_error)?;
                    ToolCallOutput::json_structured(&result)
                }
                "xlsx_set" => {
                    args.reject_unknown(&["path", "address", "value", "output_path"])?;
                    let path = self.path(&args.required_str("path")?)?;
                    let value = args.get("value").ok_or_else(|| {
                        McpError::invalid_params("missing required argument: 'value'")
                    })?;
                    let value = ops::edit_value(value).map_err(op_error)?;
                    let output = match args.optional_str("output_path")? {
                        Some(raw) => Some(self.path(&raw)?),
                        None => None,
                    };
                    let result = ops::set(
                        &path,
                        &args.required_str("address")?,
                        value,
                        output.as_deref(),
                    )
                    .map_err(op_error)?;
                    ToolCallOutput::json_structured(&result)
                }
                other => Err(McpError::unknown_tool(other)),
            }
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
