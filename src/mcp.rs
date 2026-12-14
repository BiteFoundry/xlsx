//! Workbook tools over stdio and HTTP MCP.

use std::path::Path;

use crate::{
    api,
    ops::{self, PathScope},
};
use anyhow::Result;
use bitefoundry_mcp::{
    run_stdio, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ToolCallOutput,
    DEFAULT_MAX_OUTPUT_CHARS,
};
use serde_json::Value;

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
        &api::TOOLS
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        raw: Value,
    ) -> BoxFuture<'a, Result<ToolCallOutput, McpError>> {
        Box::pin(async move {
            let scope = self.scope.clone();
            let max = self.max_output_chars;
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                let i = api::TOOLS
                    .iter()
                    .position(|t| t.name == name)
                    .ok_or_else(|| McpError::unknown_tool(&name))?;
                match api::execute(&scope, api::schemas::SPECS[i].0, &raw, max) {
                    Err(ops::OpsError::BadRequest(message)) => Ok(ToolCallOutput::error(message)),
                    other => other.map_err(Into::into),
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

pub async fn run(read_only: bool, root: Option<&Path>, max_output_chars: usize) -> Result<()> {
    let handler = XlsxMcp::new(PathScope::new(root)?).with_max_output_chars(max_output_chars);
    Ok(run_stdio(
        config(read_only).with_max_output_chars(max_output_chars),
        handler,
    )
    .await?)
}
