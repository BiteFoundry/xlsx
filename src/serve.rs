//! Hardened loopback HTTP API (`/api/info`, `/api/get`, `/api/set`) plus Streamable HTTP `/mcp`.

use std::{path::Path, sync::Arc};

use anyhow::Result;
use axum::{
    extract::{Query, State},
    routing::{get, post},
    Json, Router,
};
use bitefoundry_serve::{
    bind_and_serve, default_http_mcp_config, mcp_router, ApiError, ServeOptions,
};
use bitefoundry_xlsx::WorkbookInfo;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    mcp::{XlsxMcp, SERVER_NAME},
    ops::{self, GetResult, Mode, OutsideRoot, PathScope, SetResult},
};

#[derive(Clone)]
struct AppState {
    scope: Arc<PathScope>,
    read_only: bool,
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

#[derive(Deserialize)]
struct GetQuery {
    path: String,
    address: String,
    #[serde(default)]
    mode: Mode,
}

#[derive(Deserialize)]
struct SetBody {
    path: String,
    address: String,
    value: Value,
    output_path: Option<String>,
}

fn forbidden(err: OutsideRoot) -> ApiError {
    ApiError::forbidden(err.to_string())
}

fn bad_request(err: anyhow::Error) -> ApiError {
    ApiError::bad_request(format!("{err:#}"))
}

/// Unhardened router; [`run`] serves it through `bind_and_serve` (Host, Origin and Bearer guards).
pub fn router(scope: PathScope, read_only: bool) -> Router {
    let mcp = mcp_router(
        default_http_mcp_config(SERVER_NAME, env!("CARGO_PKG_VERSION")).with_read_only(read_only),
        Arc::new(XlsxMcp::new(scope.clone())),
    );
    Router::new()
        .route("/api/info", get(http_info))
        .route("/api/get", get(http_get))
        .route("/api/set", post(http_set))
        .with_state(AppState {
            scope: Arc::new(scope),
            read_only,
        })
        .merge(mcp)
}

async fn http_info(
    State(state): State<AppState>,
    Query(q): Query<PathQuery>,
) -> Result<Json<WorkbookInfo>, ApiError> {
    let path = state.scope.resolve(&q.path).map_err(forbidden)?;
    Ok(Json(ops::info(&path).map_err(bad_request)?))
}

async fn http_get(
    State(state): State<AppState>,
    Query(q): Query<GetQuery>,
) -> Result<Json<GetResult>, ApiError> {
    let path = state.scope.resolve(&q.path).map_err(forbidden)?;
    Ok(Json(
        ops::get(&path, &q.address, q.mode).map_err(bad_request)?,
    ))
}

async fn http_set(
    State(state): State<AppState>,
    Json(body): Json<SetBody>,
) -> Result<Json<SetResult>, ApiError> {
    if state.read_only {
        return Err(ApiError::forbidden("server is running with --read-only"));
    }
    let path = state.scope.resolve(&body.path).map_err(forbidden)?;
    let output = body
        .output_path
        .map(|raw| state.scope.resolve(&raw))
        .transpose()
        .map_err(forbidden)?;
    let value = ops::edit_value(&body.value).map_err(bad_request)?;
    let result = ops::set(&path, &body.address, value, output.as_deref()).map_err(bad_request)?;
    Ok(Json(result))
}

pub async fn run(host: String, port: u16, read_only: bool, root: Option<&Path>) -> Result<()> {
    let opts = ServeOptions {
        bind: host,
        port,
        ..ServeOptions::default()
    };
    let bound = bind_and_serve(router(PathScope::new(root)?, read_only), &opts).await?;
    eprintln!("xlsx listening on http://{}", bound.local_addr());
    if let Some(token) = bound.auth().token() {
        eprintln!("bearer token: {token}");
    }
    Ok(bound.serve().await?)
}
