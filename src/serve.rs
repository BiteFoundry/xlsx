//! Hardened loopback HTTP API and Streamable HTTP MCP transport.

use std::{path::Path, sync::Arc};

use anyhow::Result;
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Query, State,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bitefoundry_serve::{
    bind_and_serve, default_http_mcp_config, mcp_router, ApiError, ServeOptions,
};
use bitefoundry_xlsx::EditOptions;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    mcp::{XlsxMcp, SERVER_NAME},
    ops::{self, BatchEditItem, Mode, OpsError, PathScope},
};

#[derive(Clone)]
struct AppState {
    scope: PathScope,
    read_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathQuery {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetQuery {
    path: String,
    address: String,
    #[serde(default)]
    mode: Mode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBody {
    path: String,
    address: String,
    value: Value,
    output_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewBody {
    output_path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditBody {
    path: String,
    edits: Vec<BatchEditItem>,
    output_path: Option<String>,
    #[serde(default)]
    strip_signatures: bool,
    #[serde(default)]
    force_unprotect: bool,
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
type RequestQuery<T> = Result<Query<T>, QueryRejection>;

fn bad_query(error: QueryRejection) -> ApiError {
    ApiError::bad_request(error.body_text())
}

async fn blocking<T: Serialize>(
    op: impl FnOnce() -> Result<T, OpsError> + Send + 'static,
) -> Reply {
    tokio::task::spawn_blocking(move || Ok(Json(op()?).into_response()))
        .await
        .map_err(|_| ApiError::internal("workbook task failed"))?
}

impl AppState {
    fn write<T>(&self, body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
        if self.read_only {
            return Err(ApiError::forbidden("server is running with --read-only"));
        }
        body.map(|Json(b)| b)
            .map_err(|e| ApiError::bad_request(e.body_text()))
    }
}

/// Unhardened router; [`run`] serves it through `bind_and_serve` (Host, Origin and Bearer guards).
pub fn router(scope: PathScope, read_only: bool) -> Router {
    let mcp = mcp_router(
        default_http_mcp_config(SERVER_NAME, env!("CARGO_PKG_VERSION")).with_read_only(read_only),
        Arc::new(XlsxMcp::new(scope.clone())),
    );
    Router::new()
        .route("/api/info", get(http_info))
        .route("/api/list-sheets", get(http_list_sheets))
        .route("/api/new", post(http_new))
        .route("/api/edit", post(http_edit))
        .route("/api/get", get(http_get))
        .route("/api/set", post(http_set))
        .with_state(AppState { scope, read_only })
        .merge(mcp)
}

async fn http_info(State(state): State<AppState>, query: RequestQuery<PathQuery>) -> Reply {
    let Query(q) = query.map_err(bad_query)?;
    blocking(move || ops::info(&state.scope.resolve(&q.path)?)).await
}

async fn http_list_sheets(State(state): State<AppState>, query: RequestQuery<PathQuery>) -> Reply {
    let Query(q) = query.map_err(bad_query)?;
    blocking(move || {
        let sheets = ops::list_sheets(&state.scope.resolve(&q.path)?)?;
        Ok(json!({"sheets":sheets}))
    })
    .await
}

async fn http_get(State(state): State<AppState>, query: RequestQuery<GetQuery>) -> Reply {
    let Query(q) = query.map_err(bad_query)?;
    blocking(move || ops::get(&state.scope.resolve(&q.path)?, &q.address, q.mode)).await
}

async fn http_set(
    State(state): State<AppState>,
    body: Result<Json<SetBody>, JsonRejection>,
) -> Reply {
    let b = state.write(body)?;
    blocking(move || {
        state.scope.set(
            Path::new(&b.path),
            &b.address,
            ops::edit_value(&b.value)?,
            b.output_path.as_deref().map(Path::new),
        )
    })
    .await
}

async fn http_new(
    State(state): State<AppState>,
    body: Result<Json<NewBody>, JsonRejection>,
) -> Reply {
    let b = state.write(body)?;
    blocking(move || ops::new_workbook(&state.scope.resolve_write(&b.output_path)?)).await
}

async fn http_edit(
    State(state): State<AppState>,
    body: Result<Json<EditBody>, JsonRejection>,
) -> Reply {
    let b = state.write(body)?;
    blocking(move || {
        ops::edit(
            &state.scope,
            Path::new(&b.path),
            b.edits,
            b.output_path.as_deref().map(Path::new),
            EditOptions {
                strip_signatures: b.strip_signatures,
                force_unprotect: b.force_unprotect,
            },
        )
    })
    .await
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
