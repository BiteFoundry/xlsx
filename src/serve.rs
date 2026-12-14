//! Hardened loopback HTTP API and Streamable HTTP MCP transport.

use std::{path::Path, sync::Arc};

use crate::{
    api::{
        self,
        schemas::{Method, SPECS},
    },
    mcp::{XlsxMcp, SERVER_NAME},
    ops::{OpsError, PathScope},
};
use anyhow::Result;
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        MatchedPath, Query, State,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bitefoundry_serve::{
    bind_and_serve, default_http_mcp_config, mcp_router, ApiError, ServeOptions,
};
use serde_json::Value;
#[derive(Clone)]
struct AppState {
    scope: PathScope,
    read_only: bool,
    max_output_chars: usize,
}
impl From<OpsError> for ApiError {
    fn from(err: OpsError) -> Self {
        match err {
            OpsError::BadRequest(msg) => Self::bad_request(msg),
            OpsError::Forbidden(msg) => Self::forbidden(msg),
            OpsError::NotFound(msg) => Self::not_found(msg),
            OpsError::Conflict(msg) => Self::conflict(msg),
        }
    }
}

type Reply = Result<Response, ApiError>;

type Body = Result<Json<Value>, JsonRejection>;
impl AppState {
    fn read_json(&self, body: Body) -> Result<Value, ApiError> {
        body.map(|Json(b)| b)
            .map_err(|e| ApiError::bad_request(e.body_text()))
    }
    fn write(&self, body: Body) -> Result<Value, ApiError> {
        if self.read_only {
            return Err(ApiError::forbidden("server is running with --read-only"));
        }
        self.read_json(body)
    }
    async fn run(self, route: MatchedPath, args: Value) -> Reply {
        tokio::task::spawn_blocking(move || {
            let output = api::execute(
                &self.scope,
                route.as_str().trim_start_matches("/api/"),
                &args,
                self.max_output_chars,
            )?;
            Ok(Json(output.structured_content).into_response())
        })
        .await
        .map_err(|_| ApiError::internal("workbook task failed"))?
    }
}

pub fn router(scope: PathScope, read_only: bool) -> Router {
    router_with_budget(scope, read_only, bitefoundry_mcp::DEFAULT_MAX_OUTPUT_CHARS)
}
pub fn router_with_budget(scope: PathScope, read_only: bool, max_output_chars: usize) -> Router {
    let mcp = mcp_router(
        default_http_mcp_config(SERVER_NAME, env!("CARGO_PKG_VERSION"))
            .with_read_only(read_only)
            .with_max_output_chars(max_output_chars),
        Arc::new(XlsxMcp::new(scope.clone()).with_max_output_chars(max_output_chars)),
    );
    let mut app = Router::new();
    for &(name, method, ..) in SPECS {
        let handler = match method {
            Method::Get => get(http_get),
            Method::Read => post(http_read),
            Method::Write => post(http_write),
        };
        app = app.route(&format!("/api/{name}"), handler);
    }
    app.with_state(AppState {
        scope,
        read_only,
        max_output_chars,
    })
    .merge(mcp)
}
async fn http_get(
    State(s): State<AppState>,
    route: MatchedPath,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Reply {
    let Query(pairs) = query.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let mut args = serde_json::Map::new();
    for (k, v) in pairs {
        let value = if k == "offset" {
            Value::from(
                v.parse::<usize>()
                    .map_err(|_| ApiError::bad_request("invalid offset"))?,
            )
        } else {
            Value::String(v)
        };
        if args.insert(k, value).is_some() {
            return Err(ApiError::bad_request("duplicate parameter"));
        }
    }
    s.run(route, Value::Object(args)).await
}
async fn http_read(State(s): State<AppState>, route: MatchedPath, body: Body) -> Reply {
    let args = s.read_json(body)?;
    s.run(route, args).await
}
async fn http_write(State(s): State<AppState>, route: MatchedPath, body: Body) -> Reply {
    let args = s.write(body)?;
    s.run(route, args).await
}
pub async fn run(
    host: String,
    port: u16,
    read_only: bool,
    root: Option<&Path>,
    max_output_chars: usize,
) -> Result<()> {
    let opts = ServeOptions {
        bind: host,
        port,
        ..ServeOptions::default()
    };
    let bound = bind_and_serve(
        router_with_budget(PathScope::new(root)?, read_only, max_output_chars),
        &opts,
    )
    .await?;
    eprintln!("xlsx listening on http://{}", bound.local_addr());
    if let Some(token) = bound.auth().token() {
        eprintln!("bearer token: {token}");
    }
    Ok(bound.serve().await?)
}
