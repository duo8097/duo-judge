use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::judge::{Judge, SubmitResult};
use crate::problems::{self, Catalog, ProblemSummary};
use crate::toolchain::{Toolchain, ToolchainStatus};

#[derive(Clone)]
pub struct AppState {
    pub problems: Arc<RwLock<Catalog>>,
    pub toolchain: Toolchain,
    pub judge: Judge,
}

impl AppState {
    pub fn new(catalog: Catalog, toolchain: Toolchain) -> Self {
        let judge = Judge::new(toolchain.clone());
        Self {
            problems: Arc::new(RwLock::new(catalog)),
            toolchain,
            judge,
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/status", get(get_status))
        .route("/api/problems", get(list_problems))
        .route("/api/problems/reload", post(reload_problems))
        .route("/api/problems/{id}", get(get_problem))
        .route("/api/submit", post(submit))
        .with_state(state)
}

async fn get_status(State(state): State<AppState>) -> Json<ToolchainStatus> {
    Json(state.toolchain.status().await)
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

#[derive(Serialize)]
struct ProblemDetail {
    id: String,
    title: String,
    time_limit_ms: u64,
    memory_limit_mb: u64,
    statement: String,
}

#[derive(Serialize)]
struct ReloadResult {
    reloaded: usize,
    errors: Vec<String>,
}

async fn list_problems(State(state): State<AppState>) -> Json<Vec<ProblemSummary>> {
    let catalog = state.problems.read().await;
    Json(catalog.summaries())
}

async fn get_problem(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProblemDetail>, ApiError> {
    let catalog = state.problems.read().await;
    let problem = catalog
        .problems
        .get(&id)
        .ok_or_else(|| ApiError::NotFound(format!("Không tìm thấy bài '{id}'")))?;
    Ok(Json(ProblemDetail {
        id: problem.id.clone(),
        title: problem.title.clone(),
        time_limit_ms: problem.time_limit_ms,
        memory_limit_mb: problem.memory_limit_mb,
        statement: problem.statement.clone(),
    }))
}

async fn reload_problems(State(state): State<AppState>) -> Json<ReloadResult> {
    let catalog = problems::scan(std::path::Path::new("problems"));
    let errors = catalog.errors.clone();
    for error in &errors {
        eprintln!("[problems] {error}");
    }
    let reloaded = catalog.problems.len();
    *state.problems.write().await = catalog;
    Json(ReloadResult { reloaded, errors })
}

#[derive(Debug, Deserialize)]
struct SubmitRequest {
    problem_id: String,
    code: String,
}

async fn submit(
    State(state): State<AppState>,
    axum::Json(request): axum::Json<SubmitRequest>,
) -> Result<Json<SubmitResult>, ApiError> {
    let status = state.toolchain.status().await;
    if !status.ready {
        return Err(ApiError::Unavailable(status.message));
    }

    let problem = {
        let catalog = state.problems.read().await;
        catalog
            .problems
            .get(&request.problem_id)
            .cloned()
            .ok_or_else(|| {
                ApiError::NotFound(format!("Không tìm thấy bài '{}'", request.problem_id))
            })?
    };

    let result = state
        .judge
        .submit(&problem, request.code)
        .await
        .map_err(|err| ApiError::Internal(format!("{err:#}")))?;
    Ok(Json(result))
}

#[derive(Debug)]
enum ApiError {
    NotFound(String),
    Unavailable(String),
    Internal(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::NotFound(message) => (StatusCode::NOT_FOUND, message),
            ApiError::Unavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
            ApiError::Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}
