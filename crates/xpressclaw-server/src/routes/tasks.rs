use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use xpressclaw_core::sessions::SessionManager;
use xpressclaw_core::tasks::attachments::{
    decode_attachments, is_prompt_image, ImageAttachmentInput,
};
use xpressclaw_core::tasks::board::{CreateTask, Task, TaskBoard, UpdateTask};
use xpressclaw_core::tasks::conversation::TaskConversation;
use xpressclaw_core::tasks::queue::TaskQueue;
use xpressclaw_core::tasks::threads::{
    CreateTaskThread, TaskThreadManager, UpdateTaskThread, THREAD_KIND_FORK, THREAD_KIND_THREAD,
};
use xpressclaw_core::visualizations::VisualizationManager;
use xpressclaw_core::workers::acp::{
    AcpElicitationResponseError, AcpInterruptMode, CreateElicitationResponse,
};
use xpressclaw_core::workers::{github, github_review::GithubReviewManager, native};
use xpressclaw_core::workflows::definition::{PipelineStageSpec, WorkflowDefinition};
use xpressclaw_core::workflows::engine::WorkflowEngine;
use xpressclaw_core::workflows::manager::{CreateWorkflow, WorkflowManager};

use crate::state::AppState;

use super::visualizations;

#[derive(Deserialize)]
pub struct ListParams {
    pub status: Option<String>,
    pub statuses: Option<String>,
    pub agent_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    #[serde(default)]
    pub sort: TaskListSort,
    pub exclude_statuses: Option<String>,
    pub search: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskListSort {
    #[default]
    Scheduler,
    Recent,
}

#[derive(Deserialize)]
pub struct RecentByAgentParams {
    pub limit: Option<i64>,
    pub include_details: Option<bool>,
}

#[derive(Deserialize)]
pub struct MessagesParams {
    pub after_id: Option<i64>,
    pub before_id: Option<i64>,
    pub limit: Option<i64>,
    pub thread_id: Option<String>,
    #[serde(default)]
    pub paginated: bool,
}

#[derive(Deserialize)]
pub struct StatusUpdate {
    pub status: String,
    pub agent_id: Option<String>,
    /// Optional thread to target when retrying/resuming work (`status: "in_progress"`).
    pub thread_id: Option<String>,
    /// User-override completion: closes remaining non-terminal subtasks/threads
    /// when marking the parent task completed (ADR-050).
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize)]
pub struct CreateThreadInput {
    pub title: Option<String>,
    pub kind: Option<String>,
    pub agent_id: Option<String>,
    pub session_mode: Option<String>,
    pub session_config: Option<Value>,
    pub prompt: Option<String>,
    pub handoff_from_thread_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ForkThreadInput {
    pub title: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Deserialize)]
pub struct RunTaskWorkflowInput {
    pub workflow_id: Option<String>,
    pub handoff_thread_id: Option<String>,
    #[serde(default)]
    pub inputs: Value,
    pub pipeline_name: Option<String>,
    #[serde(default)]
    pub stages: Vec<PipelineStageSpec>,
    #[serde(default)]
    pub save_as_workflow: bool,
}

#[derive(Deserialize)]
pub struct ForkTaskRequest {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub priority: Option<i32>,
    pub thread_id: Option<String>,
}

#[derive(Deserialize)]
pub struct MessageInput {
    pub role: String,
    pub content: String,
    pub thread_id: Option<String>,
    #[serde(default)]
    pub attachments: Vec<ImageAttachmentInput>,
    #[serde(default)]
    pub config_options: std::collections::HashMap<String, Value>,
    #[serde(default)]
    pub delivery: MessageDelivery,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageDelivery {
    #[default]
    AfterTool,
    Immediate,
}

#[derive(Deserialize)]
pub struct ActivityParams {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
    pub thread_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ElicitationResponseInput {
    pub action: String,
    pub content: Option<Value>,
    pub message: Option<String>,
}

#[derive(Deserialize)]
pub struct PullRequestInput {
    pub url: Option<String>,
    pub agent_id: String,
    pub thread_id: Option<String>,
    pub registration_id: Option<String>,
    pub registration_key: Option<String>,
    #[serde(default)]
    pub phase: PullRequestRegistrationPhase,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestRegistrationPhase {
    Begin,
    #[default]
    Register,
    Cancel,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_tasks).post(create_task))
        .route("/batch", axum::routing::post(create_tasks_batch))
        .route("/counts", get(task_counts))
        .route("/planning", get(list_planning))
        .route("/{id}/planning", get(get_planning).patch(change_planning))
        .route("/recent-by-agent", get(list_recent_tasks_by_agent))
        .route("/attention", get(list_attention_tasks))
        .route(
            "/{id}",
            get(get_task).patch(update_task).delete(delete_task),
        )
        .route("/{id}/status", patch(update_task_status))
        .route("/{id}/fork", post(fork_task))
        .route(
            "/{id}/threads",
            get(list_task_threads).post(create_task_thread),
        )
        .route("/{id}/threads/{thread_id}", patch(update_task_thread))
        .route("/{id}/threads/{thread_id}/fork", post(fork_task_thread))
        .route("/{id}/run-workflow", post(run_task_workflow))
        .route("/{id}/messages", get(get_messages).post(add_message))
        .route(
            "/{id}/messages/{message_id}/attachments/{attachment_id}",
            get(get_message_attachment),
        )
        .route(
            "/{id}/messages/{message_id}/visualizations/{artifact_id}",
            get(get_message_visualization),
        )
        .route("/{id}/activity", get(get_activity))
        .route(
            "/{id}/attempts/{attempt_id}/error-dismissal",
            post(dismiss_attempt_error),
        )
        .route(
            "/{id}/config",
            get(super::task_controls::get_route).post(super::task_controls::set_route),
        )
        .route("/{id}/pull-requests", post(register_pull_request))
        .route(
            "/{id}/elicitations/{elicitation_id}/response",
            post(respond_to_elicitation),
        )
        .route("/{id}/dependencies", axum::routing::post(add_dependency))
}

async fn register_pull_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<PullRequestInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    TaskBoard::new(state.db.clone())
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;
    if headers
        .get("x-xpressclaw-agent-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|agent_id| agent_id != request.agent_id)
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "pull-request registration must target the calling Agent" })),
        ));
    }
    let config = state.config();
    let agent = config
        .agents
        .iter()
        .find(|agent| agent.name == request.agent_id)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "the assigned agent is not configured" })),
            )
        })?;
    let workspace = native::resolved_workspace(&config, agent);
    let access = github_access_for_workspace(&state, agent.name.clone(), workspace)
        .await?
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "project-scoped GitHub access is unavailable" })),
            )
        })?;
    let manager = GithubReviewManager::new(state.db.clone());
    match request.phase {
        PullRequestRegistrationPhase::Begin => {
            let registration_id = registration_id(&request)?;
            let registration_key = registration_key(&request)?;
            let (registration_id, reused) = manager
                .begin_registration_for_thread(
                    &id,
                    &request.agent_id,
                    request.thread_id.as_deref(),
                    &access.repository(),
                    registration_id,
                    registration_key,
                )
                .map_err(pull_request_registration_error)?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "status": "registration_pending",
                    "registration_id": registration_id,
                    "reused": reused,
                })),
            ))
        }
        PullRequestRegistrationPhase::Register => {
            let registration_id = registration_id(&request)?;
            let registration_key = registration_key(&request)?;
            let url = request.url.as_deref().ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "pull-request registration requires a URL" })),
                )
            })?;
            let pull_request = manager
                .register_pending_for_thread(
                    &id,
                    &request.agent_id,
                    request.thread_id.as_deref(),
                    &access.repository(),
                    url,
                    registration_id,
                    registration_key,
                )
                .map_err(pull_request_registration_error)?;
            Ok((StatusCode::CREATED, Json(json!(pull_request))))
        }
        PullRequestRegistrationPhase::Cancel => {
            let registration_id = registration_id(&request)?;
            let registration_key = registration_key(&request)?;
            manager
                .cancel_registration_for_thread(
                    &id,
                    &request.agent_id,
                    request.thread_id.as_deref(),
                    &access.repository(),
                    registration_id,
                    registration_key,
                )
                .map_err(pull_request_registration_error)?;
            Ok((
                StatusCode::OK,
                Json(json!({ "status": "registration_cancelled" })),
            ))
        }
    }
}

fn registration_id(request: &PullRequestInput) -> Result<&str, (StatusCode, Json<Value>)> {
    request.registration_id.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "this registration phase requires a registration ID" })),
        )
    })
}

fn registration_key(request: &PullRequestInput) -> Result<&str, (StatusCode, Json<Value>)> {
    request.registration_key.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "this registration phase requires a registration key" })),
        )
    })
}

fn pull_request_registration_error(
    error: xpressclaw_core::error::Error,
) -> (StatusCode, Json<Value>) {
    match error {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": error.to_string() })),
        ),
        xpressclaw_core::error::Error::Task(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error.to_string() })),
        ),
        _ => internal_error(error),
    }
}

fn planning_error(error: xpressclaw_core::error::Error) -> (StatusCode, Json<Value>) {
    let status = match &error {
        xpressclaw_core::error::Error::TaskNotFound { .. } => StatusCode::NOT_FOUND,
        xpressclaw_core::error::Error::Task(_) => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(json!({"error":error.to_string()})))
}
async fn list_planning(
    State(state): State<AppState>,
    Query(filter): Query<xpressclaw_core::tasks::planning::PlanningFilter>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let page = xpressclaw_core::tasks::planning::TaskPlanner::new(state.db.clone())
        .list(&filter)
        .map_err(planning_error)?;
    let mut payload = json!(page);
    if let Some(items) = payload.get_mut("tasks").and_then(Value::as_array_mut) {
        attach_thread_summaries(&state.db, items);
    }
    Ok(Json(payload))
}
async fn get_planning(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(json!(
        xpressclaw_core::tasks::planning::TaskPlanner::new(state.db.clone())
            .get(&id)
            .map_err(planning_error)?
    )))
}
async fn change_planning(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(change): Json<xpressclaw_core::tasks::planning::PlanningChange>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(json!(
        xpressclaw_core::tasks::planning::TaskPlanner::new(state.db.clone())
            .change(&id, &change)
            .map_err(planning_error)?
    )))
}

async fn list_tasks(
    State(state): State<AppState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let limit = params.limit.unwrap_or(100).clamp(1, 100);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty());
    if search.is_some_and(|search| search.chars().count() > 200) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "task search must be 200 characters or fewer" })),
        ));
    }

    let tasks = if let Some(ref parent_id) = params.parent_task_id {
        board.list_subtasks(parent_id).map_err(internal_error)?
    } else {
        let included_statuses = params
            .status
            .as_deref()
            .map(|status| vec![status])
            .unwrap_or_else(|| parse_comma_separated(params.statuses.as_deref()));
        let excluded_statuses = parse_comma_separated(params.exclude_statuses.as_deref());
        match params.sort {
            TaskListSort::Scheduler => board
                .list_page_excluding(
                    &included_statuses,
                    params.agent_id.as_deref(),
                    &excluded_statuses,
                    search,
                    limit,
                    offset,
                )
                .map_err(internal_error)?,
            TaskListSort::Recent => board
                .list_recent_page(
                    &included_statuses,
                    params.agent_id.as_deref(),
                    &excluded_statuses,
                    search,
                    limit,
                    offset,
                )
                .map_err(internal_error)?,
        }
    };

    let counts = if params.parent_task_id.is_some() {
        board.counts()
    } else {
        board.counts_for_search(search)
    }
    .map_err(internal_error)?;

    let mut enriched = enrich_tasks(&board, &tasks);
    attach_thread_summaries(&state.db, &mut enriched);
    Ok(Json(json!({
        "tasks": enriched,
        "counts": counts,
    })))
}

fn attach_thread_summaries(
    db: &std::sync::Arc<xpressclaw_core::db::Database>,
    tasks: &mut [Value],
) {
    let ids: Vec<String> = tasks
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if ids.is_empty() {
        return;
    }
    let summary_map = TaskThreadManager::new(db.clone())
        .summarize_counts(&ids)
        .unwrap_or_default();

    for item in tasks.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let (count, active) = summary_map.get(id).copied().unwrap_or((1, 0));
        obj.insert("thread_count".into(), json!(count));
        obj.insert("active_thread_count".into(), json!(active));
    }
}

fn parse_comma_separated(value: Option<&str>) -> Vec<&str> {
    value
        .map(|items| {
            items
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

async fn list_attention_tasks(
    State(state): State<AppState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let tasks = board
        .list_attention(params.agent_id.as_deref())
        .map_err(internal_error)?;
    Ok(Json(json!({ "tasks": enrich_tasks(&board, &tasks) })))
}

async fn list_recent_tasks_by_agent(
    State(state): State<AppState>,
    Query(params): Query<RecentByAgentParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let limit = params.limit.unwrap_or(5).clamp(1, 100);
    let tasks = board.list_recent_per_agent(limit).map_err(internal_error)?;
    let mut enriched = enrich_tasks(&board, &tasks);
    if !params.include_details.unwrap_or(false) {
        for item in &mut enriched {
            item["description"] = Value::Null;
            item["context"] = json!({});
        }
    }

    Ok(Json(json!({ "tasks": enriched })))
}

pub(super) fn enrich_tasks(board: &TaskBoard, tasks: &[Task]) -> Vec<Value> {
    tasks
        .iter()
        .map(|t| {
            let mut v = json!(t);
            v["error_message"] = json!(board.current_error(t).unwrap_or_default());
            v["parent_title"] = json!(t
                .parent_task_id
                .as_deref()
                .and_then(|id| board.get(id).ok())
                .map(|parent| parent.title));
            v["depends_on"] = json!(board.get_dependencies(&t.id).unwrap_or_default());
            v["blocked_by"] = json!(board.get_blockers(&t.id).unwrap_or_default());
            v["ready"] = json!(board.is_ready(&t.id).unwrap_or(true));
            v["activity_status"] = json!(board
                .activity_status(t)
                .unwrap_or_else(|_| t.status.as_str().to_string()));
            v
        })
        .collect()
}

async fn create_task(
    State(state): State<AppState>,
    Json(req): Json<CreateTask>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let task = board.create(&req).map_err(task_write_error)?;

    // Auto-enqueue for the dispatcher if the task has an assigned agent
    if let Some(agent_id) = task.agent_id.as_ref().filter(|_| !task.backlog) {
        let queue = xpressclaw_core::tasks::queue::TaskQueue::new(state.db.clone());
        if let Err(e) = queue.enqueue(&task.id, agent_id) {
            tracing::warn!(
                task_id = task.id,
                agent_id,
                error = %e,
                "failed to enqueue task for dispatch"
            );
        }
    }

    // Enqueueing updates session fields and advances the planning revision.
    let task = board.get(&task.id).map_err(internal_error)?;
    Ok((StatusCode::CREATED, Json(json!(task))))
}

async fn fork_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ForkTaskRequest>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let source = board.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;

    let requested_thread_id = req
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| source.default_thread_id.as_deref().unwrap_or(&id));
    let source_thread = Some(
        TaskThreadManager::new(state.db.clone())
            .get_for_task(&id, requested_thread_id)
            .map_err(|e| match &e {
                xpressclaw_core::error::Error::TaskNotFound { .. } => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": e.to_string() })),
                ),
                _ => internal_error(e),
            })?,
    );

    let agent_id = source_thread
        .as_ref()
        .and_then(|t| t.agent_id.as_deref())
        .or(source.agent_id.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Assign this task to an Agent before forking its session."
                })),
            )
        })?
        .to_string();

    let runner = state
        .config()
        .agents
        .iter()
        .find(|agent| agent.name == agent_id)
        .and_then(|agent| native::resolve_runner_kind(agent).ok());
    let has_forkable = if let Some(ref st) = source_thread {
        SessionManager::new(state.db.clone())
            .has_forkable_thread_session(&st.id, &agent_id, runner.as_deref())
            .map_err(internal_error)?
    } else {
        SessionManager::new(state.db.clone())
            .has_forkable_session(&source.id, &agent_id, runner.as_deref())
            .map_err(internal_error)?
    };
    if !has_forkable {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "This task does not have a saved agent session to fork yet."
            })),
        ));
    }

    let prompt = req
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| bad_request("Enter a prompt for the forked session."))?
        .to_string();

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if source.title.starts_with("Fork: ") {
                source.title.clone()
            } else {
                format!("Fork: {}", source.title)
            }
        });

    let mut context = serde_json::Map::new();
    context.insert("origin".into(), json!("task_fork"));
    context.insert("fork_source_task_id".into(), json!(source.id));
    context.insert("fork_source_task_title".into(), json!(source.title));
    if let Some(ref st) = source_thread {
        context.insert("fork_source_thread_id".into(), json!(st.id));
        if let Some(cfg) = st.session_config.as_ref().filter(|v| v.is_object()) {
            context.insert("session_config".into(), cfg.clone());
        }
    }
    if !context.contains_key("session_config") {
        if let Some(session_config) = source
            .context
            .as_ref()
            .and_then(|value| value.get("session_config"))
            .filter(|value| value.is_object())
        {
            context.insert("session_config".into(), session_config.clone());
        }
    }

    let created = board
        .create(&CreateTask {
            backlog: false,
            start_after: None,
            title,
            description: Some(prompt.clone()),
            agent_id: Some(agent_id.clone()),
            parent_task_id: None,
            sop_id: None,
            conversation_id: None,
            priority: req.priority.or(Some(source.priority)),
            context: Some(Value::Object(context)),
        })
        .map_err(task_write_error)?;

    TaskConversation::new(state.db.clone())
        .add_message(&created.id, "user", &prompt)
        .map_err(internal_error)?;
    TaskQueue::new(state.db.clone())
        .enqueue(&created.id, &agent_id)
        .map_err(internal_error)?;

    let task = board.get(&created.id).map_err(internal_error)?;
    Ok((StatusCode::CREATED, Json(json!(task))))
}

async fn get_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let task = board.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    // Enrich with dependency info (ADR-020)
    let depends_on = board.get_dependencies(&id).unwrap_or_default();
    let dependents = board.get_dependents(&id).unwrap_or_default();
    let blocked_by = board.get_blockers(&id).unwrap_or_default();
    let ready = board.is_ready(&id).unwrap_or(true);
    let mut result = json!(task);
    result["error_message"] = json!(board.current_error(&task).map_err(internal_error)?);
    result["parent_title"] = json!(task
        .parent_task_id
        .as_deref()
        .and_then(|id| board.get(id).ok())
        .map(|parent| parent.title));
    result["depends_on"] = json!(depends_on);
    result["dependents"] = json!(dependents);
    result["blocked_by"] = json!(blocked_by);
    result["ready"] = json!(ready);
    result["activity_status"] = json!(board
        .activity_status(&task)
        .unwrap_or_else(|_| task.status.as_str().to_string()));
    result["threads"] = json!(TaskThreadManager::new(state.db.clone())
        .list(&id)
        .unwrap_or_default());
    Ok(Json(result))
}

async fn list_task_threads(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let threads = TaskThreadManager::new(state.db.clone())
        .list(&id)
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            _ => internal_error(e),
        })?;
    let sessions = SessionManager::new(state.db.clone());
    let config = state.config();
    let enriched: Vec<Value> = threads
        .into_iter()
        .map(|thread| {
            let can_fork = thread
                .agent_id
                .as_deref()
                .map(|agent_id| {
                    let runner = config
                        .agents
                        .iter()
                        .find(|agent| agent.name == agent_id)
                        .and_then(|agent| native::resolve_runner_kind(agent).ok());
                    sessions
                        .has_forkable_thread_session(&thread.id, agent_id, runner.as_deref())
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            let mut value = json!(thread);
            value["can_fork"] = json!(can_fork);
            value
        })
        .collect();
    Ok(Json(json!({ "threads": enriched })))
}

async fn create_task_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateThreadInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let _task = board.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;

    let mut context = serde_json::Map::new();
    context.insert("origin".into(), json!("task_thread"));
    if let Some(mode) = req
        .session_mode
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        context.insert("session_mode".into(), json!(mode));
    } else {
        // New cross-agent or parallel threads start a clean ACP session unless
        // explicitly forked or set to continue.
        context.insert("session_mode".into(), json!("new"));
    }

    let handoff_context = if let Some(source_thread_id) = req
        .handoff_from_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let source_thread = TaskThreadManager::new(state.db.clone())
            .get_for_task(&id, source_thread_id)
            .map_err(|e| match &e {
                xpressclaw_core::error::Error::TaskNotFound { .. } => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": e.to_string() })),
                ),
                _ => internal_error(e),
            })?;
        context.insert("handoff_from_thread_id".into(), json!(source_thread.id));
        context.insert(
            "handoff_from_thread_title".into(),
            json!(source_thread.title),
        );
        TaskConversation::new(state.db.clone())
            .latest_assistant_content_for_thread(&id, Some(&source_thread.id))
            .map_err(internal_error)?
            .map(|summary| (source_thread.title, summary))
    } else {
        None
    };

    let thread = TaskThreadManager::new(state.db.clone())
        .create(
            &id,
            &CreateTaskThread {
                title: req.title,
                kind: req.kind.or_else(|| Some(THREAD_KIND_THREAD.to_string())),
                agent_id: req.agent_id,
                fork_source_thread_id: None,
                workflow_step_execution_id: None,
                session_config: req.session_config,
                context: Some(Value::Object(context)),
            },
        )
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. }
            | xpressclaw_core::error::Error::AgentNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            _ => task_write_error(e),
        })?;

    let user_prompt = req
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let combined_prompt = match (handoff_context, user_prompt) {
        (Some((source_title, summary)), Some(prompt)) => Some(format!(
            "Context handed off from thread \"{source_title}\":\n\n{summary}\n\n---\n\n{prompt}"
        )),
        (Some((source_title, summary)), None) => Some(format!(
            "Continue from thread \"{source_title}\":\n\n{summary}"
        )),
        (None, Some(prompt)) => Some(prompt.to_string()),
        (None, None) => None,
    };

    let mut message = None;
    let mut queued = false;
    if let Some(prompt_text) = combined_prompt {
        let conv = TaskConversation::new(state.db.clone());
        let agent_for_dispatch = thread.agent_id.as_deref();
        if let Some(agent_id) = agent_for_dispatch {
            SessionManager::new(state.db.clone())
                .ensure(agent_id, Some(agent_id))
                .map_err(internal_error)?;
        }
        let (msg, continuation) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &id,
                Some(&thread.id),
                agent_for_dispatch,
                &prompt_text,
                &[],
            )
            .map_err(internal_error)?;
        message = Some(msg);
        queued = continuation.is_some();
    }

    let refreshed = TaskThreadManager::new(state.db.clone())
        .get_for_task(&id, &thread.id)
        .map_err(internal_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "thread": refreshed,
            "message": message,
            "queued": queued,
        })),
    ))
}

async fn run_task_workflow(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunTaskWorkflowInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let task = board.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;

    let workflow_id = if let Some(existing_id) = req
        .workflow_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        existing_id.to_string()
    } else if !req.stages.is_empty() {
        let name = req
            .pipeline_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Pipeline: {}", task.title));
        let definition = WorkflowDefinition::from_pipeline_stages(
            &name,
            Some(format!("Stage pipeline started from task {}", task.id)),
            &req.stages,
        )
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
        })?;
        let yaml_content = definition.to_yaml().map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
        })?;
        let mgr = WorkflowManager::new(state.db.clone());
        let created = mgr
            .create(&CreateWorkflow {
                name,
                description: definition.description.clone(),
                yaml_content,
            })
            .map_err(|e| match &e {
                xpressclaw_core::error::Error::Workflow(_) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e.to_string() })),
                ),
                _ => internal_error(e),
            })?;
        if let Some(project_id) = task.project_id.as_deref() {
            let all_stages_in_project = req.stages.iter().all(|stage| {
                state.db.with_conn(|conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1 AND project_id = ?2)",
                        [stage.agent_id.trim(), project_id],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
                })
            });
            if all_stages_in_project {
                let _ = state.db.with_conn(|conn| {
                    conn.execute(
                        "UPDATE workflows SET project_id = ?1 WHERE id = ?2",
                        [project_id, created.id.as_str()],
                    )
                });
            }
        }
        if !req.save_as_workflow {
            let _ = mgr.set_enabled(&created.id, false);
        }
        created.id
    } else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provide either workflow_id or at least one pipeline stage" })),
        ));
    };

    let engine = WorkflowEngine::new(state.db.clone());
    let (instance_id, first_thread_id) = engine
        .start_instance_for_task(
            &workflow_id,
            &id,
            req.handoff_thread_id.as_deref(),
            req.inputs,
        )
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. }
            | xpressclaw_core::error::Error::WorkflowNotFound { .. }
            | xpressclaw_core::error::Error::AgentNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            xpressclaw_core::error::Error::Workflow(_) | xpressclaw_core::error::Error::Task(_) => {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e.to_string() })),
                )
            }
            _ => internal_error(e),
        })?;

    let updated_task = board.get(&id).map_err(internal_error)?;
    let threads = TaskThreadManager::new(state.db.clone())
        .list(&id)
        .map_err(internal_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "instance_id": instance_id,
            "workflow_id": workflow_id,
            "task": updated_task,
            "threads": threads,
            "first_thread_id": first_thread_id,
        })),
    ))
}

async fn update_task_thread(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, String)>,
    Json(req): Json<UpdateTaskThread>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let updated = TaskThreadManager::new(state.db.clone())
        .update(&id, &thread_id, &req)
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. }
            | xpressclaw_core::error::Error::AgentNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            _ => task_write_error(e),
        })?;
    Ok(Json(json!(updated)))
}

async fn fork_task_thread(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, String)>,
    Json(req): Json<ForkThreadInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let _task = board.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;

    let threads = TaskThreadManager::new(state.db.clone());
    let source = threads
        .get_for_task(&id, &thread_id)
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            _ => internal_error(e),
        })?;

    let agent_id = source
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Assign this thread to an Agent before forking its session."
                })),
            )
        })?
        .to_string();

    let runner = state
        .config()
        .agents
        .iter()
        .find(|agent| agent.name == agent_id)
        .and_then(|agent| native::resolve_runner_kind(agent).ok());
    let has_forkable = SessionManager::new(state.db.clone())
        .has_forkable_thread_session(&source.id, &agent_id, runner.as_deref())
        .map_err(internal_error)?;
    if !has_forkable {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "This thread does not have a saved agent session to fork yet."
            })),
        ));
    }

    let prompt = req
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| bad_request("Enter a prompt for the forked thread."))?
        .to_string();

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if source.title.starts_with("Fork: ") {
                source.title.clone()
            } else {
                format!("Fork: {}", source.title)
            }
        });

    let created = threads
        .create(
            &id,
            &CreateTaskThread {
                title: Some(title),
                kind: Some(THREAD_KIND_FORK.to_string()),
                agent_id: Some(agent_id.clone()),
                fork_source_thread_id: Some(source.id.clone()),
                workflow_step_execution_id: None,
                session_config: source.session_config.clone(),
                context: Some(json!({
                    "origin": "task_thread_fork",
                    "fork_source_thread_id": source.id,
                    "fork_source_thread_title": source.title,
                })),
            },
        )
        .map_err(task_write_error)?;

    let (message, continuation) = TaskConversation::new(state.db.clone())
        .add_user_message_for_thread_with_attachments_and_enqueue(
            &id,
            Some(&created.id),
            Some(agent_id.as_str()),
            &prompt,
            &[],
        )
        .map_err(internal_error)?;

    let refreshed = threads
        .get_for_task(&id, &created.id)
        .map_err(internal_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "thread": refreshed,
            "message": message,
            "queued": continuation.is_some(),
        })),
    ))
}

async fn update_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateTask>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());

    // Check if agent is being assigned — we may need to enqueue
    let new_agent = req.agent_id.clone();
    let agent_repository = if let Some(agent_id) = new_agent.as_deref() {
        github_access_for_agent(&state, agent_id).await
    } else {
        None
    };

    let task = board
        .update_with_agent_repository(
            &id,
            &req,
            agent_repository
                .as_ref()
                .map(|access| (access.owner.as_str(), access.repo.as_str())),
        )
        .map_err(|e| match &e {
            xpressclaw_core::error::Error::TaskNotFound { .. }
            | xpressclaw_core::error::Error::AgentNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            ),
            xpressclaw_core::error::Error::Task(_) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            ),
            _ => internal_error(e),
        })?;

    // If agent was assigned and task is actionable, enqueue for dispatcher
    if let Some(ref agent_id) = new_agent {
        if !agent_id.is_empty()
            && !task.backlog
            && (task.status == xpressclaw_core::tasks::board::TaskStatus::Pending
                || task.status == xpressclaw_core::tasks::board::TaskStatus::InProgress)
        {
            let queue = TaskQueue::new(state.db.clone());
            let _ = queue.enqueue_continuation(&task.id, agent_id);
            // Also set to in_progress if it was pending
            if task.status == xpressclaw_core::tasks::board::TaskStatus::Pending {
                let _ = board.update_status(&task.id, "in_progress", Some(agent_id));
            }
        }
    }

    // Re-fetch to get updated status
    let task = board.get(&id).map_err(internal_error)?;
    Ok(Json(json!(task)))
}

async fn delete_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;
    state.elicitations.cancel_task(&id);
    board.delete(&id).map_err(internal_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Signal and clean up any live attempts that raced with atomic force-completion.
/// A running queue row acts as the lease on a retained container, so it is only
/// finalized after the container has been stopped (or when no container existed);
/// otherwise the lease is preserved for worker-exit cleanup.
async fn release_raced_force_complete_attempts(
    state: &AppState,
    raced_live_attempts: &[(String, String, Option<i64>, bool)],
) {
    let sessions = SessionManager::new(state.db.clone());
    let mut sessions_to_stop = std::collections::BTreeMap::<String, bool>::new();
    for (attempt_id, session_id, _, has_container) in raced_live_attempts {
        state.turn_controls.request_interrupt(
            attempt_id,
            xpressclaw_core::workers::acp::AcpInterruptMode::Immediate,
        );
        state.elicitations.cancel_attempt(attempt_id);
        sessions_to_stop
            .entry(session_id.clone())
            .and_modify(|flag| *flag |= *has_container)
            .or_insert(*has_container);
    }
    let docker = state.docker().await;
    let mut stopped_sessions = std::collections::BTreeSet::new();
    for (session_id, has_container) in sessions_to_stop {
        let stopped = if !has_container {
            true
        } else if let Some(docker) = docker.as_ref() {
            docker.stop_preserving(&session_id).await.is_ok()
        } else {
            false
        };
        if stopped {
            stopped_sessions.insert(session_id);
        }
    }
    for (attempt_id, session_id, queue_id, _) in raced_live_attempts {
        if stopped_sessions.contains(session_id) {
            let _ = sessions.clear_container(attempt_id);
            if let Some(queue_id) = queue_id {
                let _ = state.db.with_conn(|conn| {
                    conn.execute(
                        "UPDATE task_queue
                         SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                             harness_response = 'completed by user'
                         WHERE id = ?1 AND status = 'running'",
                        [queue_id],
                    )
                });
            }
        }
    }
    for session_id in stopped_sessions {
        let _ = sessions.refresh_status(&session_id);
    }
}

async fn update_task_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<StatusUpdate>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    // Reject local lifecycle changes before cancelling attempts, interrupting
    // parked workers, or applying any task/queue transition.
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;
    if req.status == "completed"
        && board
            .get(&id)
            .map_err(internal_error)?
            .parent_review_required
    {
        return Err((
            StatusCode::CONFLICT,
            Json(
                json!({"error":"The parent Agent must review and accept this delegated result before completion"}),
            ),
        ));
    }
    if req.status == "completed" {
        if req.force {
            // Check non-overridable gates before stopping live workers or mutating state.
            board.ensure_force_completable(&id).map_err(|e| match &e {
                xpressclaw_core::error::Error::TaskNotFound { .. } => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": e.to_string() })),
                ),
                xpressclaw_core::error::Error::Task(_) => (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": e.to_string() })),
                ),
                _ => internal_error(e),
            })?;
            // Interrupt live workers/containers *before* terminalizing attempts.
            let (live_children, live_attempts) = board
                .list_active_attempts_for_force_completion(&id)
                .map_err(internal_error)?;
            state.elicitations.cancel_task(&id);
            for child_id in live_children {
                state.elicitations.cancel_task(&child_id);
            }
            for attempt_id in live_attempts {
                let _ = state.interrupt_attempt(&attempt_id).await;
            }
            // Atomically fence new admissions, retire descendants/PR monitors, and
            // mark the task completed in a single transaction.
            let (completed_task, closed_children, raced_live_attempts) = board
                .force_complete_in_transaction(&id)
                .map_err(|e| match &e {
                    xpressclaw_core::error::Error::TaskNotFound { .. } => (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "error": e.to_string() })),
                    ),
                    xpressclaw_core::error::Error::Task(_) => (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": e.to_string() })),
                    ),
                    _ => internal_error(e),
                })?;
            state.elicitations.cancel_task(&id);
            for child_id in closed_children {
                state.elicitations.cancel_task(&child_id);
            }
            if !raced_live_attempts.is_empty() {
                release_raced_force_complete_attempts(&state, &raced_live_attempts).await;
            }
            let conversation = TaskConversation::new(state.db.clone());
            let workflows = WorkflowEngine::new(state.db.clone());
            let output = conversation
                .latest_assistant_content(&completed_task.id)
                .unwrap_or_default()
                .unwrap_or_default();
            if let Err(error) =
                workflows.on_task_completed(&completed_task.id, "completed", &output)
            {
                tracing::warn!(
                    task_id = completed_task.id,
                    error = %error,
                    "failed to advance workflow after force task completion"
                );
            }
            if let Some(parent_id) = completed_task.parent_task_id.as_deref() {
                if board
                    .get(&completed_task.id)
                    .map(|t| t.status == xpressclaw_core::tasks::board::TaskStatus::Completed)
                    .unwrap_or(false)
                {
                    let _ = board.complete_ancestors_with(parent_id, |ancestor| {
                        let ancestor_output = conversation
                            .latest_assistant_content(&ancestor.id)
                            .unwrap_or_default()
                            .unwrap_or_default();
                        if let Err(error) =
                            workflows.on_task_completed(&ancestor.id, "completed", &ancestor_output)
                        {
                            tracing::warn!(
                                task_id = ancestor.id,
                                error = %error,
                                "failed to advance workflow after parent roll-up"
                            );
                        }
                        Ok(())
                    });
                }
            }
            let final_task = board.get(&id).map_err(internal_error)?;
            return Ok(Json(json!(final_task)));
        }
        if !board.subtasks_complete(&id).map_err(internal_error)? {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({ "error": "all subtasks must be completed first" })),
            ));
        }
    }
    if req.status == "completed" {
        // A task parked on an ACP elicitation still owns a live attempt even
        // though the user has decided the visible work is done. Release that
        // attempt before applying the completion transition so it cannot keep
        // the task (and any attached default workflow) waiting indefinitely.
        let parked_attempts = SessionManager::new(state.db.clone())
            .task_activity(&id, None, None, 1, 50)
            .map_err(internal_error)?
            .attempts
            .into_iter()
            .filter(|attempt| attempt.status == "waiting_for_input")
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>();
        for attempt_id in parked_attempts {
            state
                .interrupt_attempt(&attempt_id)
                .await
                .map_err(internal_error)?;
        }
    }
    if req.status == "cancelled" {
        let sessions = SessionManager::new(state.db.clone());
        let Some(cancelled) = sessions
            .cancel_task_attempts(&id, "Work cancelled by user")
            .map_err(internal_error)?
        else {
            return Ok(Json(json!(board.get(&id).map_err(internal_error)?)));
        };
        if let Err(error) = WorkflowEngine::new(state.db.clone()).on_task_completed(
            &id,
            "cancelled",
            "Work cancelled by user",
        ) {
            tracing::warn!(
                task_id = id,
                error = %error,
                "failed to release workflows attached to cancelled task"
            );
        }
        state.elicitations.cancel_task(&id);

        let mut sessions_to_stop = std::collections::BTreeMap::<String, bool>::new();
        for attempt in &cancelled {
            state.elicitations.cancel_attempt(&attempt.id);
            sessions_to_stop
                .entry(attempt.session_id.clone())
                .and_modify(|has_container| {
                    *has_container |= attempt.container_id.is_some();
                })
                .or_insert(attempt.container_id.is_some());
        }
        let docker = state.docker().await;
        let mut stopped_sessions = std::collections::BTreeSet::new();
        for (session_id, has_container) in sessions_to_stop {
            let stopped = if !has_container {
                true
            } else if let Some(docker) = docker.as_ref() {
                docker.stop_preserving(&session_id).await.is_ok()
            } else {
                false
            };
            if stopped {
                stopped_sessions.insert(session_id);
            }
        }
        for attempt in &cancelled {
            if stopped_sessions.contains(&attempt.session_id) {
                let _ = sessions.clear_container(&attempt.id);
            }
        }
        // Running dispatch rows are the lease on a retained project
        // container. Release them only after every affected session has had
        // its stop attempt; queued rows were failed in the atomic transition.
        state
            .db
            .with_conn(|conn| {
                for queue_id in cancelled.iter().filter_map(|attempt| attempt.queue_id) {
                    conn.execute(
                        "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                            harness_response = 'cancelled by user'
                         WHERE id = ?1 AND status = 'running'",
                        [queue_id],
                    )?;
                }
                Ok::<_, xpressclaw_core::error::Error>(())
            })
            .map_err(internal_error)?;
        return Ok(Json(json!(board.get(&id).map_err(internal_error)?)));
    }
    let target_thread = if req.status == "in_progress" {
        match req
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(tid) => {
                let thread = TaskThreadManager::new(state.db.clone())
                    .get_for_task(&id, tid)
                    .map_err(|e| match &e {
                        xpressclaw_core::error::Error::TaskNotFound { .. } => (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "error": e.to_string() })),
                        ),
                        _ => internal_error(e),
                    })?;
                if let Some(requested_agent) = req
                    .agent_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let current_task = board.get(&id).map_err(internal_error)?;
                    let effective_agent = thread
                        .agent_id
                        .as_deref()
                        .or(current_task.agent_id.as_deref());
                    if effective_agent != Some(requested_agent) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": "agent_id does not match the selected thread's assignment"
                            })),
                        ));
                    }
                }
                Some(thread)
            }
            None => None,
        }
    } else {
        None
    };
    let task_level_agent = if target_thread.is_some() {
        None
    } else {
        req.agent_id.as_deref()
    };
    let agent_repository = if req.status == "completed" {
        None
    } else if let Some(agent_id) = task_level_agent {
        github_access_for_agent(&state, agent_id).await
    } else {
        None
    };
    let updated = if req.status == "completed" {
        let conversation = TaskConversation::new(state.db.clone());
        let workflows = WorkflowEngine::new(state.db.clone());
        board
            .complete_and_roll_up_with(&id, req.agent_id.as_deref(), |completed| {
                let output = conversation
                    .latest_assistant_content(&completed.id)
                    .unwrap_or_default()
                    .unwrap_or_default();
                if let Err(error) = workflows.on_task_completed(&completed.id, "completed", &output)
                {
                    tracing::warn!(
                        task_id = completed.id,
                        error = %error,
                        "failed to advance workflow after manual task completion"
                    );
                }
                Ok(())
            })
            .and_then(|completed_tasks| {
                if completed_tasks.is_empty() {
                    return Err(xpressclaw_core::error::Error::Task(
                        "task is not ready".into(),
                    ));
                }
                // A continue step may have reopened the requested task while
                // dispatching its fixed prompt, so return its current state.
                board.get(&id)
            })
    } else {
        board.update_status_with_agent_repository(
            &id,
            &req.status,
            task_level_agent,
            agent_repository
                .as_ref()
                .map(|access| (access.owner.as_str(), access.repo.as_str())),
        )
    };
    let mut task = updated.map_err(|e| match &e {
        xpressclaw_core::error::Error::TaskNotFound { .. }
        | xpressclaw_core::error::Error::AgentNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        ),
        xpressclaw_core::error::Error::Task(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        ),
        _ => internal_error(e),
    })?;
    // Starting or retrying must create dispatchable work. Reuse an existing
    // queued/running attempt so repeated requests cannot create extra turns.
    if req.status == "in_progress" && !task.backlog {
        if let Some(ref target_thread) = target_thread {
            if let Some(agent_id) = target_thread
                .agent_id
                .as_deref()
                .or(task.agent_id.as_deref())
                .filter(|aid| !aid.is_empty())
            {
                TaskQueue::new(state.db.clone())
                    .ensure_enqueued_for_thread(&id, Some(&target_thread.id), agent_id)
                    .map_err(task_write_error)?;
                task = board.get(&id).map_err(internal_error)?;
            }
        } else if let Some(agent_id) = task.agent_id.as_deref().filter(|id| !id.is_empty()) {
            TaskQueue::new(state.db.clone())
                .ensure_enqueued(&id, agent_id)
                .map_err(task_write_error)?;
            task = board.get(&id).map_err(internal_error)?;
        }
    }
    Ok(Json(json!(task)))
}

async fn github_access_for_agent(
    state: &AppState,
    agent_id: &str,
) -> Option<github::GithubSessionAccess> {
    let config = state.config();
    let agent = config.agents.iter().find(|agent| agent.name == agent_id)?;
    let workspace = native::resolved_workspace(&config, agent);
    github_access_for_workspace(state, agent.name.clone(), workspace)
        .await
        .ok()
        .flatten()
}

async fn github_access_for_workspace(
    state: &AppState,
    agent_id: String,
    workspace: std::path::PathBuf,
) -> Result<Option<github::GithubSessionAccess>, (StatusCode, Json<Value>)> {
    xpressclaw_core::repositories::discover_active_github_access(&state.db, &agent_id, &workspace)
        .await
        .map_err(internal_error)
}

async fn task_counts(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let counts = board.counts().map_err(internal_error)?;
    Ok(Json(json!(counts)))
}

async fn get_messages(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<MessagesParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if params.after_id.is_some() && params.before_id.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "use either 'after_id' or 'before_id', not both" })),
        ));
    }
    let conv = TaskConversation::new(state.db.clone());
    let thread_id = params.thread_id.as_deref();
    if params.paginated || params.limit.is_some() || params.before_id.is_some() {
        let limit = params.limit.unwrap_or(80).clamp(1, 500);
        let page = conv
            .get_messages_page_for_thread(&id, thread_id, params.after_id, params.before_id, limit)
            .map_err(|error| match &error {
                xpressclaw_core::error::Error::TaskNotFound { .. } => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": error.to_string() })),
                ),
                _ => internal_error(error),
            })?;
        return Ok(Json(json!(page)));
    }
    let messages = conv
        .get_messages_after_for_thread(&id, thread_id, params.after_id)
        .map_err(|error| match &error {
            xpressclaw_core::error::Error::TaskNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": error.to_string() })),
            ),
            _ => internal_error(error),
        })?;
    Ok(Json(json!(messages)))
}

async fn get_message_attachment(
    State(state): State<AppState>,
    Path((id, message_id, attachment_id)): Path<(String, i64, String)>,
) -> Result<Response<Body>, (StatusCode, Json<Value>)> {
    let attachment = TaskConversation::new(state.db.clone())
        .get_attachment(&id, message_id, &attachment_id)
        .map_err(internal_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "attachment not found" })),
            )
        })?;
    let disposition = if is_prompt_image(&attachment.mime_type) {
        "inline"
    } else {
        "attachment"
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, attachment.mime_type)
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "{disposition}; filename=\"{}\"",
                safe_attachment_filename(&attachment.name)
            ),
        )
        .header("x-content-type-options", "nosniff")
        .header(
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        )
        .body(Body::from(attachment.data))
        .map_err(internal_error)
}

fn safe_attachment_filename(name: &str) -> String {
    name.chars()
        .map(|character| match character {
            '\r' | '\n' | '"' | '\\' => '_',
            other if other == ' ' || other.is_ascii_graphic() => other,
            _ => '_',
        })
        .collect()
}

async fn get_message_visualization(
    State(state): State<AppState>,
    Path((id, message_id, artifact_id)): Path<(String, i64, String)>,
    headers: HeaderMap,
) -> Result<Response<Body>, (StatusCode, Json<Value>)> {
    let token = visualizations::retrieval_token(&headers).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "visualization not found" })),
        )
    })?;
    let artifact = VisualizationManager::new(state.db.clone())
        .task_artifact(&id, message_id, &artifact_id, token)
        .map_err(internal_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "visualization not found" })),
            )
        })?;
    visualizations::artifact_response(artifact).map_err(internal_error)
}

async fn dismiss_attempt_error(
    State(state): State<AppState>,
    Path((task_id, attempt_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let attempt = SessionManager::new(state.db.clone())
        .dismiss_task_attempt_error(&task_id, &attempt_id)
        .map_err(internal_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "attempt error not found" })),
            )
        })?;
    Ok(Json(json!(attempt)))
}

async fn get_activity(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<ActivityParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if params.after.is_some() && params.before.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "use either 'after' or 'before', not both" })),
        ));
    }
    let task = TaskBoard::new(state.db.clone())
        .get(&id)
        .map_err(|error| match &error {
            xpressclaw_core::error::Error::TaskNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": error.to_string() })),
            ),
            _ => internal_error(error),
        })?;
    let sessions = SessionManager::new(state.db.clone());
    let limit = params.limit.unwrap_or(250).clamp(1, 500);
    let requested_thread = params
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (activity, queue_wait) = if requested_thread == Some("all") {
        let activity = sessions
            .task_activity_feed(&id, params.after, params.before, limit, 20)
            .map_err(internal_error)?;
        let queue_wait = TaskQueue::new(state.db.clone())
            .queued_wait_for_task(&id)
            .map_err(internal_error)?;
        (activity, queue_wait)
    } else {
        let resolved_thread_id = if let Some(thread_id) = requested_thread {
            TaskThreadManager::new(state.db.clone())
                .get_for_task(&id, thread_id)
                .map_err(|error| match &error {
                    xpressclaw_core::error::Error::TaskNotFound { .. } => (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "error": error.to_string() })),
                    ),
                    _ => internal_error(error),
                })?
                .id
        } else {
            task.default_thread_id.clone().unwrap_or_else(|| id.clone())
        };
        let activity = sessions
            .thread_activity_feed(
                &id,
                &resolved_thread_id,
                params.after,
                params.before,
                limit,
                20,
            )
            .map_err(internal_error)?;
        let queue_wait = TaskQueue::new(state.db.clone())
            .queued_wait_for_thread(&id, &resolved_thread_id)
            .map_err(internal_error)?;
        (activity, queue_wait)
    };
    let mut result = json!(activity);
    result["delegated_work"] =
        json!(xpressclaw_core::tasks::delegation::list(&state.db, &id).map_err(internal_error)?);
    // What a queued response is waiting for, so the UI can name the blocker.
    result["queue_wait"] = json!(queue_wait);
    Ok(Json(result))
}

async fn respond_to_elicitation(
    State(state): State<AppState>,
    Path((id, elicitation_id)): Path<(String, String)>,
    Json(req): Json<ElicitationResponseInput>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    TaskBoard::new(state.db.clone())
        .get(&id)
        .map_err(|error| match &error {
            xpressclaw_core::error::Error::TaskNotFound { .. } => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": error.to_string() })),
            ),
            _ => internal_error(error),
        })?;

    if !matches!(req.action.as_str(), "accept" | "decline" | "cancel") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "action must be accept, decline, or cancel" })),
        ));
    }
    let mut wire = json!({ "action": req.action });
    if req.action == "accept" {
        let content = req.content.clone().unwrap_or_else(|| json!({}));
        if !content.is_object() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "accepted elicitation content must be an object" })),
            ));
        }
        wire["content"] = content;
    }
    let response: CreateElicitationResponse = serde_json::from_value(wire).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("invalid elicitation response: {error}") })),
        )
    })?;

    let attempt_id = state
        .elicitations
        .respond(&id, &elicitation_id, response)
        .map_err(|error| match error {
            AcpElicitationResponseError::WrongTask => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "elicitation does not belong to this task" })),
            ),
            AcpElicitationResponseError::NotFound | AcpElicitationResponseError::Closed => (
                StatusCode::CONFLICT,
                Json(json!({ "error": "this question is no longer awaiting a response" })),
            ),
        })?;
    state.db.bump_ui_domains(
        xpressclaw_core::db::ui_domains::TASKS | xpressclaw_core::db::ui_domains::SESSIONS,
    );

    if req.action == "accept" {
        let message = req
            .message
            .as_deref()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Answered the agent's question".to_string());
        let thread_id = SessionManager::new(state.db.clone())
            .get_attempt(&attempt_id)
            .ok()
            .and_then(|attempt| attempt.thread_id);
        if let Err(error) = TaskConversation::new(state.db.clone())
            .add_message_for_thread_with_attempt(
                &id,
                thread_id.as_deref(),
                Some(&attempt_id),
                "user",
                &message,
            )
        {
            tracing::warn!(%error, task_id = id, "failed to persist elicitation answer in task chat");
        }
    }

    Ok(Json(json!({ "resolved": true, "action": req.action })))
}

async fn add_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<MessageInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if req.role != "user" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "task chat only accepts user messages" })),
        ));
    }
    let content = req.content.trim().to_string();
    if content.is_empty() && req.attachments.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "message must include text or a file" })),
        ));
    }
    let attachments = decode_attachments(&req.attachments).map_err(bad_request)?;

    let board = TaskBoard::new(state.db.clone());
    let task = board.get(&id).map_err(|error| match &error {
        xpressclaw_core::error::Error::TaskNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": error.to_string() })),
        ),
        _ => internal_error(error),
    })?;
    let summary = if content.is_empty() {
        if attachments.len() == 1 {
            "Sent a file".to_string()
        } else {
            format!("Sent {} files", attachments.len())
        }
    } else {
        content.clone()
    };

    let thread = if let Some(thread_id) = req
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(
            TaskThreadManager::new(state.db.clone())
                .get_for_task(&id, thread_id)
                .map_err(|error| match &error {
                    xpressclaw_core::error::Error::TaskNotFound { .. } => (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "error": error.to_string() })),
                    ),
                    _ => internal_error(error),
                })?,
        )
    } else {
        None
    };
    let target_agent_id = thread
        .as_ref()
        .and_then(|t| t.agent_id.clone())
        .or_else(|| task.agent_id.clone());
    let target_thread_id = thread.as_ref().map(|t| t.id.as_str());
    let resolved_thread_id = target_thread_id
        .map(str::to_string)
        .or_else(|| task.default_thread_id.clone())
        .unwrap_or_else(|| task.id.clone());

    let sessions = SessionManager::new(state.db.clone());
    let active_attempt = if let Some(agent_id) = target_agent_id.as_ref().filter(|_| !task.backlog)
    {
        sessions
            .ensure(agent_id, Some(agent_id))
            .map_err(internal_error)?;
        let attempts = sessions
            .thread_activity_feed(&id, &resolved_thread_id, None, None, 1, 50)
            .map_err(internal_error)?
            .attempts;
        attempts.into_iter().find(|attempt| {
            matches!(
                attempt.status.as_str(),
                "preparing" | "running" | "waiting_for_input" | "review"
            )
        })
    } else {
        None
    };
    let waiting_for_input = active_attempt
        .as_ref()
        .is_some_and(|attempt| attempt.status == "waiting_for_input");
    let conv = TaskConversation::new(state.db.clone());
    let (msg, continuation) = conv
        .add_user_message_for_thread_with_attachments_and_enqueue(
            &id,
            target_thread_id,
            target_agent_id.as_deref(),
            &content,
            &attachments,
        )
        .map_err(internal_error)?;

    let mut delivery = "stored";
    if let Some(agent_id) = target_agent_id.as_ref().filter(|_| !task.backlog) {
        sessions
            .append_event_for_thread(
                agent_id,
                Some(&resolved_thread_id),
                xpressclaw_core::sessions::NewEvent {
                    attempt_id: None,
                    task_id: Some(&id),
                    source_type: "user",
                    source_id: Some("local-user"),
                    event_type: "task_message_received",
                    summary: &summary,
                    payload: json!({
                        "role": req.role,
                        "content": content,
                        "attachments": msg.attachments,
                        "config_options": req.config_options,
                    }),
                },
            )
            .map_err(internal_error)?;

        delivery = if let Some(active_attempt) = active_attempt {
            // A deferred interruption cannot reach a turn parked on an elicitation.
            // Cancel that request and hand off to the queued guidance immediately.
            if req.delivery == MessageDelivery::Immediate || waiting_for_input {
                state
                    .interrupt_attempt(&active_attempt.id)
                    .await
                    .map_err(internal_error)?;
                "immediate"
            } else {
                state
                    .turn_controls
                    .request_interrupt(&active_attempt.id, AcpInterruptMode::AfterTool);
                state.monitor_guidance_interrupt(active_attempt.id.clone());
                "after_tool"
            }
        } else {
            "queued"
        };
        tracing::info!(
            task_id = id,
            agent_id,
            continuation_queued = continuation.is_some(),
            "received task chat message"
        );
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "message": msg,
            "continuation_queued": continuation.is_some(),
            "attempt_id": continuation.and_then(|item| item.attempt_id),
            "delivery": delivery,
        })),
    ))
}

/// Batch create tasks with ref-based dependencies (ADR-020).
async fn create_tasks_batch(
    State(state): State<AppState>,
    Json(req): Json<BatchCreateRequest>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    let tasks = board
        .create_batch(&req.tasks, req.parent_task_id.as_deref())
        .map_err(task_write_error)?;

    // Enqueue tasks that have agents assigned
    let queue = xpressclaw_core::tasks::queue::TaskQueue::new(state.db.clone());
    for task in &tasks {
        if let Some(agent_id) = task.agent_id.as_ref().filter(|_| !task.backlog) {
            let _ = queue.enqueue(&task.id, agent_id);
        }
    }

    // Return snapshots after every creation/enqueue mutation so callers can
    // use these revisions for their first planning edit.
    let tasks = tasks
        .iter()
        .map(|task| board.get(&task.id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal_error)?;
    Ok((StatusCode::CREATED, Json(json!(tasks))))
}

#[derive(Deserialize)]
struct BatchCreateRequest {
    tasks: Vec<xpressclaw_core::tasks::board::BatchTaskInput>,
    parent_task_id: Option<String>,
}

/// Add a dependency to an existing task.
#[derive(Deserialize)]
struct AddDependencyRequest {
    depends_on: String,
}

async fn add_dependency(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AddDependencyRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let board = TaskBoard::new(state.db.clone());
    board
        .ensure_locally_managed(&id)
        .map_err(task_write_error)?;
    board
        .add_dependency(&id, &req.depends_on)
        .map_err(internal_error)?;
    Ok(Json(json!({ "task_id": id, "depends_on": req.depends_on })))
}

fn internal_error(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": e.to_string() })),
    )
}

fn task_write_error(error: xpressclaw_core::error::Error) -> (StatusCode, Json<Value>) {
    match &error {
        xpressclaw_core::error::Error::AgentNotFound { .. }
        | xpressclaw_core::error::Error::ProjectNotFound { .. } => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": error.to_string() })),
        ),
        xpressclaw_core::error::Error::Project(_) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": error.to_string() })),
        ),
        xpressclaw_core::error::Error::Task(_) => bad_request(error),
        _ => internal_error(error),
    }
}

fn bad_request(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": e.to_string() })),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use xpressclaw_core::config::Config;
    use xpressclaw_core::db::Database;
    use xpressclaw_core::message_artifacts::PublishedFileAttachment;
    use xpressclaw_core::tasks::board::TaskStatus;
    use xpressclaw_core::workflows::manager::{CreateWorkflow, WorkflowManager};

    use super::*;

    fn test_app_with_db() -> (Router, Arc<Database>) {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO agents (id, name, backend, config) VALUES
                    ('atlas', 'Atlas', 'native', '{}'),
                    ('developer', 'Developer', 'native', '{}'),
                    ('website-codex', 'Website Codex', 'native', '{}'),
                    ('alpha', 'Alpha', 'native', '{}'),
                    ('beta', 'Beta', 'native', '{}'),
                    ('zephyr', 'Zephyr', 'native', '{}');",
            )
        })
        .unwrap();
        let config = Arc::new(Config::load_default().unwrap());
        let state = AppState::new(
            config,
            db.clone(),
            None,
            std::path::PathBuf::from("test.yaml"),
            true,
        );

        (
            Router::new()
                .nest("/tasks", routes())
                .nest("/sessions", crate::routes::sessions::routes())
                .with_state(state),
            db,
        )
    }

    fn test_app() -> Router {
        test_app_with_db().0
    }

    async fn body_json(body: Body) -> Value {
        let bytes = body.collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn connected_task_local_mutations_preserve_platform_dispatch() {
        use xpressclaw_core::agents::registry::AgentRegistry;
        use xpressclaw_core::connect::{Binding, Command, ConnectJournal, TurnPayload};

        for phase in ["queued", "running", "waiting_for_input"] {
            let (app, db) = test_app_with_db();
            let registry = AgentRegistry::new(db.clone());
            registry.ensure("connect-agent", "native").unwrap();
            registry.ensure("connect-helper", "native").unwrap();
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE agents SET project_id='connect-agent' WHERE id='connect-helper'",
                    [],
                )
            })
            .unwrap();
            let journal = ConnectJournal::new(db.clone());
            let binding = Binding {
                id: uuid::Uuid::new_v4().to_string(),
                local_project_id: "connect-agent".into(),
                local_agent_id: "connect-agent".into(),
                project_id: "cloud-project".into(),
                agent_name: "connect-agent".into(),
                generation: 1,
                active: true,
            };
            journal.bind("instance", &binding).unwrap();
            let command = Command {
                version: 1,
                id: uuid::Uuid::new_v4().to_string(),
                binding,
                kind: "task_turn".into(),
                work_id: "platform-task".into(),
                source_conversation_id: None,
                payload: TurnPayload {
                    text: "Perform the platform assignment".into(),
                    history: vec![],
                },
                expires_at: "2099-01-01T00:00:00Z".into(),
                cancel_requested: false,
            };
            let now = chrono::Utc::now().timestamp();
            let execution = journal.admit("instance", &command, now + 90, now).unwrap();
            let task_id = execution.task_id.as_deref().unwrap();
            let attempt_id = execution.attempt_id.as_deref().unwrap();
            let queue = TaskQueue::new(db.clone());
            let sessions = SessionManager::new(db.clone());
            let board = TaskBoard::new(db.clone());
            if phase != "queued" {
                queue.claim("connect-agent").unwrap().unwrap();
                sessions
                    .transition_attempt(attempt_id, "running", "Working", None, None)
                    .unwrap();
                board
                    .update_status(task_id, "in_progress", Some("connect-agent"))
                    .unwrap();
                if phase == "waiting_for_input" {
                    sessions
                        .transition_attempt(attempt_id, phase, "Needs approval", None, None)
                        .unwrap();
                    board
                        .update_status(task_id, phase, Some("connect-agent"))
                        .unwrap();
                }
            }
            let before_task = json!(board.get(task_id).unwrap());
            let before_queue = json!(queue.list(None, None, 100).unwrap());
            let before_attempt = json!(sessions.get_attempt(attempt_id).unwrap());
            for (suffix, request) in [
                (
                    "",
                    json!({"agent_id":"connect-helper","title":"Local edit","description":"Local description","priority":100}),
                ),
                ("", json!({"agent_id":""})),
                ("", json!({"title":"Local edit"})),
                (
                    "/status",
                    json!({"status":"in_progress","agent_id":"connect-helper"}),
                ),
                ("/status", json!({"status":"in_progress","agent_id":""})),
                (
                    "/status",
                    json!({"status":"in_progress","agent_id":"connect-agent"}),
                ),
                ("/status", json!({"status":"cancelled"})),
                ("/status", json!({"status":"completed"})),
                ("/status", json!({"status":"pending"})),
                ("/status", json!({"status":"blocked"})),
                ("/status", json!({"status":"waiting_for_input"})),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::patch(format!("/tasks/{task_id}{suffix}"))
                            .header("content-type", "application/json")
                            .body(Body::from(request.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{request}");
                let body = body_json(response.into_body()).await;
                assert!(body["error"]
                    .as_str()
                    .unwrap()
                    .contains("continue it on the platform"));
                assert_eq!(json!(board.get(task_id).unwrap()), before_task);
                assert_eq!(json!(queue.list(None, None, 100).unwrap()), before_queue);
                assert_eq!(
                    json!(sessions.get_attempt(attempt_id).unwrap()),
                    before_attempt
                );
            }
            // Alternate lifecycle endpoints must reject before touching dispatch.
            for request in [
                Request::post("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title":"Local child","parent_task_id":task_id}).to_string(),
                    ))
                    .unwrap(),
                Request::delete(format!("/tasks/{task_id}"))
                    .body(Body::empty())
                    .unwrap(),
                Request::post(format!("/tasks/{task_id}/dependencies"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"depends_on":"another-task"}).to_string()))
                    .unwrap(),
                Request::post(format!("/tasks/{task_id}/pull-requests"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"agent_id":"connect-agent","phase":"begin"}).to_string(),
                    ))
                    .unwrap(),
                Request::post(format!(
                    "/sessions/connect-agent/attempts/{attempt_id}/cancel"
                ))
                .body(Body::empty())
                .unwrap(),
                Request::post(format!(
                    "/sessions/connect-agent/attempts/{attempt_id}/interrupt"
                ))
                .body(Body::empty())
                .unwrap(),
            ] {
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let body = body_json(response.into_body()).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{phase}: {body}");
                assert!(body["error"]
                    .as_str()
                    .unwrap()
                    .contains("continue it on the platform"));
                assert_eq!(json!(board.get(task_id).unwrap()), before_task);
                assert_eq!(json!(queue.list(None, None, 100).unwrap()), before_queue);
                assert_eq!(
                    json!(sessions.get_attempt(attempt_id).unwrap()),
                    before_attempt
                );
            }
            // Core callers cannot bypass deletion or dependency ownership either.
            assert!(board
                .delete(task_id)
                .unwrap_err()
                .to_string()
                .contains("continue it on the platform"));
            assert!(board
                .add_dependency(task_id, "another-task")
                .unwrap_err()
                .to_string()
                .contains("continue it on the platform"));
            assert_eq!(
                board
                    .delete_by_status(before_task["status"].as_str().unwrap())
                    .unwrap(),
                0
            );
            assert_eq!(json!(board.get(task_id).unwrap()), before_task);
            journal.collect("instance").unwrap();
            assert_eq!(
                journal.pending("instance").unwrap()[0].receipt.status,
                "accepted"
            );
            // Local edits cannot break renewal or divert the accepted work.
            journal.renew("instance", &command.id, now + 180).unwrap();
            assert_eq!(
                journal.pending("instance").unwrap()[0].lease_until,
                now + 180
            );
            assert!(queue.claim("connect-helper").unwrap().is_none());
            if phase == "queued" {
                assert_eq!(
                    queue.claim("connect-agent").unwrap().unwrap().attempt_id,
                    execution.attempt_id
                );
            }
            // The worker can still update status using the existing owner.
            board
                .update_status(task_id, "in_progress", Some("connect-agent"))
                .unwrap();
            board
                .update_status(task_id, "waiting_for_input", Some("connect-agent"))
                .unwrap();
            // Cancellation authorized by a platform command remains available.
            journal.stop_task(&command.id, None).unwrap();
            journal.collect("instance").unwrap();
            assert_eq!(
                sessions.get_attempt(attempt_id).unwrap().status,
                "cancelled"
            );
        }
    }

    async fn assert_creation_revisions_are_ready_for_planning(batch: bool) {
        let (app, db) = test_app_with_db();
        let inputs = vec![
            json!({"title":"Queued task", "agent_id":"atlas"}),
            json!({"title":"Backlog task", "agent_id":"atlas", "backlog":true}),
            json!({"title":"Unassigned task"}),
        ];
        let requests = if batch {
            vec![json!({"tasks":inputs})]
        } else {
            inputs
        };
        for request in requests {
            let response = app
                .clone()
                .oneshot(
                    Request::post(if batch { "/tasks/batch" } else { "/tasks" })
                        .header("content-type", "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let response = body_json(response.into_body()).await;
            let tasks = if batch {
                response.as_array().unwrap().clone()
            } else {
                vec![response]
            };
            assert_eq!(tasks.len(), if batch { 3 } else { 1 });
            for task in tasks {
                let id = task["id"].as_str().unwrap();
                let patch = || {
                    Request::patch(format!("/tasks/{id}/planning"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"action":"priority", "priority":10, "expected_revision":task["revision"]}).to_string())).unwrap()
                };
                // A creation response must be usable immediately, without a GET
                // to discover mutations performed by creation itself.
                let response = app.clone().oneshot(patch()).await.unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "Creation of {} returned a stale revision",
                    task["title"]
                );
                let updated = body_json(response.into_body()).await;
                assert_eq!(updated["priority"], 10);
                let stored = TaskBoard::new(db.clone()).get(id).unwrap();
                assert_eq!(updated["revision"], stored.revision);
                // The same revision must still reject a genuinely stale edit.
                let response = app.clone().oneshot(patch()).await.unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
            }
        }
    }

    #[tokio::test]
    async fn single_task_creation_returns_current_revision_for_planning() {
        assert_creation_revisions_are_ready_for_planning(false).await;
    }

    #[tokio::test]
    async fn batch_task_creation_returns_current_revisions_for_planning() {
        assert_creation_revisions_are_ready_for_planning(true).await;
    }

    #[tokio::test]
    async fn batch_schedule_errors_leave_no_tasks_or_queue_entries_on_retry() {
        let (app, db) = test_app_with_db();
        let mut request = json!({"tasks":[
            {"title":"Ready", "agent_id":"atlas"},
            {"title":"Parked", "agent_id":"atlas", "backlog":true},
            {"title":"Unassigned"},
            {"title":"Scheduled", "agent_id":"atlas"}
        ]});
        let post = |request: &Value| {
            Request::post("/tasks/batch")
                .header("content-type", "application/json")
                .body(Body::from(request.to_string()))
                .unwrap()
        };
        for invalid in ["not-a-date", "9999-12-31T23:59:59-01:00"] {
            request["tasks"][3]["start_after"] = json!(invalid);
            for _ in 0..2 {
                let response = app.clone().oneshot(post(&request)).await.unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert!(body_json(response.into_body()).await["error"]
                    .as_str()
                    .is_some_and(|error| !error.is_empty()));
                for table in ["tasks", "task_dependencies", "task_queue", "work_attempts"] {
                    let count: i64 = db
                        .with_conn(|conn| {
                            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                                row.get(0)
                            })
                        })
                        .unwrap();
                    assert_eq!(count, 0, "rejected batch left rows in {table}");
                }
            }
        }

        request["tasks"][3]["start_after"] = json!("2100-01-01T09:00:00+09:00");
        let response = app.clone().oneshot(post(&request)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body_json(response.into_body()).await;
        let tasks = created.as_array().unwrap();
        assert_eq!(tasks.len(), 4);
        assert_eq!(TaskBoard::new(db.clone()).counts().unwrap().pending, 4);
        assert_eq!(tasks[3]["start_after"], "2100-01-01T00:00:00.000Z");
        let planner = xpressclaw_core::tasks::planning::TaskPlanner::new(db);
        for (index, lane, queued) in [
            (0, "queue", true),
            (1, "backlog", false),
            (2, "queue", false),
            (3, "scheduled", true),
        ] {
            let task = planner.get(tasks[index]["id"].as_str().unwrap()).unwrap();
            assert_eq!(task.planning.lane, lane);
            assert_eq!(task.planning.queued, queued);
        }
    }

    #[tokio::test]
    async fn planning_api_filters_projects_and_enforces_revision_and_execution_boundaries() {
        let (app, db) = test_app_with_db();
        db.with_conn(|conn| conn.execute_batch("INSERT INTO projects(id,name) VALUES ('store','Store'),('lab','Lab'); UPDATE agents SET project_id='store' WHERE id='atlas'; UPDATE agents SET project_id='lab' WHERE id='beta';")).unwrap();
        let create = |agent: &str, title: &str| {
            Request::post("/tasks")
            .header("content-type", "application/json")
            .body(Body::from(json!({"title":title,"agent_id":agent,"start_after":"2100-01-01T09:00:00+09:00"}).to_string())).unwrap()
        };
        let response = app
            .clone()
            .oneshot(create("atlas", "Store integration"))
            .await
            .unwrap();
        let created = body_json(response.into_body()).await;
        let id = created["id"].as_str().unwrap();
        app.clone()
            .oneshot(create("beta", "Lab integration"))
            .await
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::get(
                    "/tasks/planning?project_id=store&status=scheduled&search=integration",
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response.into_body()).await;
        assert_eq!(page["total"], 1);
        assert_eq!(page["counts"]["scheduled"], 1);
        assert_eq!(page["tasks"][0]["start_after"], "2100-01-01T00:00:00.000Z");
        assert!(TaskQueue::new(db.clone()).claim_next().unwrap().is_none());
        let revision = page["tasks"][0]["revision"].as_i64().unwrap();
        let patch = |revision, action: Value| {
            let mut value = action;
            value["expected_revision"] = json!(revision);
            Request::patch(format!("/tasks/{id}/planning"))
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(patch(revision, json!({"action":"priority","priority":10})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let changed = body_json(response.into_body()).await;
        let response = app
            .clone()
            .oneshot(patch(
                revision,
                json!({"action":"schedule","start_after":null}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let response = app
            .clone()
            .oneshot(patch(
                changed["revision"].as_i64().unwrap(),
                json!({"action":"schedule","start_after":null}),
            ))
            .await
            .unwrap();
        let changed = body_json(response.into_body()).await;
        let item = TaskQueue::new(db.clone()).claim_next().unwrap().unwrap();
        assert_eq!(item.task_id, id);
        let response = app
            .oneshot(patch(
                changed["revision"].as_i64().unwrap(),
                json!({"action":"schedule","start_after":"2100-01-01T00:00:00Z"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(TaskBoard::new(db).get(id).unwrap().start_after.is_none());
    }

    #[tokio::test]
    async fn planning_history_filters_and_orders_before_paginating() {
        let (app, db) = test_app_with_db();
        db.with_conn(|conn| conn.execute_batch(
            "INSERT INTO projects(id,name) VALUES ('store','Store'),('lab','Lab');
             UPDATE agents SET project_id='store' WHERE id IN ('atlas','beta');
             UPDATE agents SET project_id='lab' WHERE id='zephyr';
             INSERT INTO tasks(id,title,project_id,agent_id,status,priority,position,created_at,updated_at) VALUES
             ('oldest','Old urgent task','store','atlas','pending',10,0,'2026-11-10 10:00:00','2026-11-20 10:00:00'),
             ('middle','Finished task','store','atlas','completed',0,1,'2026-11-10T12:00:00Z','2026-11-10 12:00:00'),
             ('newest','New task','store','beta','pending',0,2,'2026-11-10 13:00:00','2026-11-10 13:00:00'),
             ('unassigned','Unassigned task','store',NULL,'pending',0,3,'2026-11-10T12:00:00+01:00','2026-11-10 11:00:00'),
             ('other','Other project','lab','zephyr','pending',0,4,'2026-11-10 14:00:00','2026-11-10 14:00:00');"
        )).unwrap();

        for (query, expected, total) in [
            (
                "project_id=store&sort=newest&limit=2",
                vec!["newest", "middle"],
                4,
            ),
            (
                "project_id=store&sort=newest&limit=2&offset=2",
                vec!["unassigned", "oldest"],
                4,
            ),
            ("agent_id=atlas&sort=newest&limit=1", vec!["middle"], 2),
            (
                "agent_id=atlas&sort=newest&limit=1&offset=1",
                vec!["oldest"],
                2,
            ),
            (
                "project_id=store&agent_id=beta&sort=newest",
                vec!["newest"],
                1,
            ),
            ("project_id=lab&agent_id=atlas&sort=newest", vec![], 0),
            ("project_id=store&limit=2", vec!["oldest", "middle"], 4),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/tasks/planning?status=all&{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{query}");
            let page = body_json(response.into_body()).await;
            let ids: Vec<_> = page["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| task["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected, "{query}");
            assert_eq!(page["total"], total, "{query}");
            assert_eq!(
                page["counts"]
                    .as_object()
                    .unwrap()
                    .values()
                    .map(|count| count.as_i64().unwrap())
                    .sum::<i64>(),
                total,
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn backlog_creation_never_dispatches_and_default_creation_remains_to_do() {
        let (app, db) = test_app_with_db();
        for batch in [false, true] {
            let payload = json!({"title":"Backlog idea", "agent_id":"atlas", "backlog":true});
            let request = Request::post(if batch { "/tasks/batch" } else { "/tasks" })
                .header("content-type", "application/json")
                .body(Body::from(
                    if batch {
                        json!({"tasks":[payload]})
                    } else {
                        payload
                    }
                    .to_string(),
                ))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let created = body_json(response.into_body()).await;
            let task = if batch { &created[0] } else { &created };
            assert_eq!(task["backlog"], true);
            assert_eq!(task["status"], "pending");
            // Existing detail assignment must not turn a backlog idea into work.
            let response = app
                .clone()
                .oneshot(
                    Request::patch(format!("/tasks/{}", task["id"].as_str().unwrap()))
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"agent_id":"atlas"}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_json(response.into_body()).await["status"], "pending");
        }
        let queue = TaskQueue::new(db.clone());
        assert!(queue.list(None, Some("queued"), 100).unwrap().is_empty());
        assert!(queue.claim_next().unwrap().is_none());
        for batch in [false, true] {
            let payload = json!({"title":"Ordinary new work", "agent_id":"beta"});
            let response = app
                .clone()
                .oneshot(
                    Request::post(if batch { "/tasks/batch" } else { "/tasks" })
                        .header("content-type", "application/json")
                        .body(Body::from(
                            if batch {
                                json!({"tasks":[payload]})
                            } else {
                                payload
                            }
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let created = body_json(response.into_body()).await;
            let task = if batch { &created[0] } else { &created };
            assert_eq!(task["backlog"], false);
        }
        assert_eq!(
            queue.list(Some("beta"), Some("queued"), 100).unwrap().len(),
            2
        );
        assert!(queue.claim("beta").unwrap().is_some());
    }

    #[tokio::test]
    async fn test_create_and_list_tasks() {
        let app = test_app();

        // Create a task
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Test task",
                            "description": "A test",
                            "agent_id": "atlas"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["title"], "Test task");
        assert_eq!(body["status"], "pending");
        let task_id = body["id"].as_str().unwrap().to_string();

        // List tasks
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/tasks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(body["counts"]["pending"], 1);

        // Get single task
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{task_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["id"], task_id);
    }

    #[tokio::test]
    async fn task_create_rejects_an_agent_removed_by_completed_cascade() {
        let (app, db) = test_app_with_db();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO projects (id, name) VALUES ('project-one', 'Project One');
                 INSERT INTO agents (id, name, backend, config, status, project_id)
                 VALUES ('deleted-agent', 'Deleted Agent', 'native', '{}', 'running', 'project-one');",
            )
        })
        .unwrap();

        // Simulate a request that resolved its Agent before the cascade
        // committed, then reaches task creation after that Agent is gone.
        let projects = xpressclaw_core::projects::ProjectManager::new(db.clone());
        projects.begin_cascade("project-one").unwrap();
        projects.finish_cascade("project-one").unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Stale task request",
                            "agent_id": "deleted-agent"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response.into_body()).await;
        assert_eq!(body["error"], "agent not found: deleted-agent");
        db.with_conn(|conn| {
            for table in ["tasks", "task_queue", "work_attempts", "logical_sessions"] {
                let count =
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get::<_, i64>(0)
                    })?;
                assert_eq!(count, 0, "{table} must not retain stale work");
            }
            Ok::<_, xpressclaw_core::error::Error>(())
        })
        .unwrap();
    }

    #[tokio::test]
    async fn delegated_task_attention_is_not_hidden_by_history_or_native_steps() {
        let (app, db) = test_app_with_db();
        db.conn().execute_batch("INSERT INTO tasks(id,title,status) VALUES('parent','Benchmark','in_progress');
            INSERT INTO tasks(id,title,status,agent_id,parent_task_id,provenance) VALUES
              ('review','Review','blocked','reviewer','parent','durable'),
              ('plan','Checklist','blocked','reviewer','parent','native_plan');
            INSERT INTO logical_sessions(id,agent_id) VALUES('reviewer','reviewer');
            INSERT INTO work_attempts(id,session_id,task_id,runner,status,error_message)
              VALUES('failed','reviewer','review','codex','failed','Preserved environment needs attention');").unwrap();
        for path in [
            "/tasks?agent_id=reviewer",
            "/tasks?agent_id=reviewer&sort=recent",
            "/tasks/attention?agent_id=reviewer",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response.into_body()).await;
            assert_eq!(body["tasks"].as_array().unwrap().len(), 1, "{path}");
            assert_eq!(body["tasks"][0]["id"], "review");
            assert_eq!(body["tasks"][0]["parent_title"], "Benchmark");
            assert_eq!(
                body["tasks"][0]["error_message"],
                "Preserved environment needs attention"
            );
        }
        // More than a page of old work must not hide the unresolved child.
        for i in 0..110 {
            db.conn().execute("INSERT INTO tasks(id,title,status,agent_id) VALUES(?1,'Old work','completed','reviewer')", [format!("old-{i}")]).unwrap();
        }
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/tasks/attention?agent_id=reviewer")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            body_json(response.into_body()).await["tasks"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        db.conn()
            .execute("UPDATE tasks SET status='cancelled' WHERE id='review'", [])
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/tasks/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(body_json(response.into_body()).await["error_message"].is_null());
        // Cancellation does not satisfy a required review gate. Surface the
        // parent that still needs an explicit resolution.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/tasks/attention")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(response.into_body()).await;
        assert_eq!(body["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(body["tasks"][0]["id"], "parent");
        assert_eq!(body["tasks"][0]["status"], "in_progress");
        assert_eq!(body["tasks"][0]["activity_status"], "blocked");
    }

    #[tokio::test]
    async fn test_recent_tasks_are_limited_per_agent_after_ordering() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let create_task = |title: &str, agent_id: Option<&str>, priority: i32| {
            board
                .create(&CreateTask {
                    title: title.to_string(),
                    agent_id: agent_id.map(str::to_string),
                    priority: Some(priority),
                    ..Default::default()
                })
                .unwrap()
        };
        let alpha_old = create_task("Alpha old priority", Some("alpha"), 100);
        let alpha_second = create_task("Alpha second", Some("alpha"), 0);
        let alpha_newest = create_task("Alpha newest", Some("alpha"), 0);
        let beta_old = create_task("Beta old", Some("beta"), 0);
        let beta_second = create_task("Beta second", Some("beta"), 0);
        let beta_newest = create_task("Beta newest", Some("beta"), 0);
        let unassigned_old = create_task("Unassigned old", None, 0);
        let unassigned_second = create_task("Unassigned second", None, 0);
        let unassigned_newest = create_task("Unassigned newest", None, 0);

        {
            let conn = db.conn();
            for (task, updated_at) in [
                (&alpha_old, "2026-01-01 00:00:00"),
                (&unassigned_old, "2026-01-02 00:00:00"),
                (&beta_old, "2026-01-03 00:00:00"),
                (&unassigned_second, "2026-01-04 00:00:00"),
                (&alpha_second, "2026-01-05 00:00:00"),
                (&beta_second, "2026-01-06 00:00:00"),
                (&unassigned_newest, "2026-01-07 00:00:00"),
                (&alpha_newest, "2026-01-08 00:00:00"),
                (&beta_newest, "2026-01-09 00:00:00"),
            ] {
                conn.execute(
                    "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
                    [updated_at, task.id.as_str()],
                )
                .unwrap();
            }
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/tasks/recent-by-agent?limit=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        let task_ids = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            task_ids,
            vec![
                beta_newest.id,
                alpha_newest.id,
                unassigned_newest.id,
                beta_second.id,
                alpha_second.id,
                unassigned_second.id,
            ]
        );
    }

    #[tokio::test]
    async fn test_list_tasks_orders_recent_before_limiting() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let create_task = |title: &str, agent_id: &str, priority: i32| {
            board
                .create(&CreateTask {
                    title: title.to_string(),
                    agent_id: Some(agent_id.to_string()),
                    priority: Some(priority),
                    ..Default::default()
                })
                .unwrap()
        };
        let old_high_priority = create_task("Old high priority", "atlas", 100);
        let second_newest = create_task("Second newest", "atlas", 0);
        let newest = create_task("Newest", "atlas", 0);
        let waiting = create_task("Waiting", "atlas", 0);
        let other_agent = create_task("Other agent", "zephyr", 0);

        {
            let conn = db.conn();
            for (task, status, updated_at) in [
                (&old_high_priority, "pending", "2026-01-01 00:00:00"),
                (&second_newest, "completed", "2026-01-03 00:00:00"),
                (&newest, "pending", "2026-01-04 00:00:00"),
                (&waiting, "waiting_for_input", "2026-01-05 00:00:00"),
                (&other_agent, "pending", "2026-01-06 00:00:00"),
            ] {
                conn.execute(
                    "UPDATE tasks SET status = ?1, updated_at = ?2 WHERE id = ?3",
                    [status, updated_at, task.id.as_str()],
                )
                .unwrap();
            }
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/tasks?agent_id=atlas&sort=recent&exclude_statuses=waiting_for_input%2Cblocked&limit=2",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        let task_ids = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(task_ids, vec![newest.id, second_newest.id]);
    }

    #[tokio::test]
    async fn test_list_tasks_filters_statuses_and_applies_offset() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let create_task = |title: &str| {
            board
                .create(&CreateTask {
                    title: title.to_string(),
                    ..Default::default()
                })
                .unwrap()
        };
        let pending = create_task("Pending");
        let completed_first = create_task("Completed first");
        let cancelled = create_task("Cancelled");
        let completed_last = create_task("Completed last");

        {
            let conn = db.conn();
            for (task, status, created_at) in [
                (&pending, "pending", "2026-01-01 00:00:00"),
                (&completed_first, "completed", "2026-01-02 00:00:00"),
                (&cancelled, "cancelled", "2026-01-03 00:00:00"),
                (&completed_last, "completed", "2026-01-04 00:00:00"),
            ] {
                conn.execute(
                    "UPDATE tasks SET status = ?1, created_at = ?2, updated_at = ?2 WHERE id = ?3",
                    [status, created_at, task.id.as_str()],
                )
                .unwrap();
            }
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/tasks?statuses=completed%2Ccancelled&limit=2&offset=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        let task_ids = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(task_ids, vec![cancelled.id, completed_last.id]);
        assert_eq!(body["counts"]["completed"], 2);
        assert_eq!(body["counts"]["cancelled"], 1);
    }

    #[tokio::test]
    async fn test_list_tasks_searches_task_text_and_conversation_history() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let conversation_match = board
            .create(&CreateTask {
                title: "Investigate the browser".to_string(),
                ..Default::default()
            })
            .unwrap();
        TaskConversation::new(db.clone())
            .add_message(
                &conversation_match.id,
                "user",
                "The MOBILE connection erased my draft",
            )
            .unwrap();
        let completed_match = board
            .create(&CreateTask {
                title: "Reconnect safely".to_string(),
                description: Some("Keep the mobile draft intact".to_string()),
                ..Default::default()
            })
            .unwrap();
        board
            .update_status(&completed_match.id, "completed", None)
            .unwrap();
        board
            .create(&CreateTask {
                title: "Unrelated task".to_string(),
                ..Default::default()
            })
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/tasks?search=mobile%20DRAFT&statuses=completed&sort=recent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        let tasks = body["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], completed_match.id);
        assert_eq!(body["counts"]["pending"], 1);
        assert_eq!(body["counts"]["completed"], 1);
    }

    #[tokio::test]
    async fn test_update_task_status() {
        let (app, db) = test_app_with_db();

        // Create
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "Status test"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        // Update status
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{task_id}/status"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"status": "in_progress", "agent_id": "atlas"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["status"], "in_progress");
        assert_eq!(body["agent_id"], "atlas");
        let queued = TaskQueue::new(db.clone()).claim("atlas").unwrap().unwrap();
        assert_eq!(queued.task_id, task_id);
        assert_eq!(
            body["revision"],
            TaskBoard::new(db).get(&task_id).unwrap().revision
        );
    }

    #[tokio::test]
    async fn retry_after_authentication_failure_queues_one_attempt_without_a_message() {
        // A previous retry could already have changed the task's status
        // without creating work. Retrying that task must also recover it.
        for status in ["blocked", "in_progress"] {
            let (app, db) = test_app_with_db();
            let board = TaskBoard::new(db.clone());
            let task = board
                .create(&CreateTask {
                    title: "Get familiar with this project".into(),
                    agent_id: Some("atlas".into()),
                    ..Default::default()
                })
                .unwrap();
            let conversation = TaskConversation::new(db.clone());
            let (original_message, original_dispatch) = conversation
                .add_user_message_with_attachments_and_enqueue(
                    &task.id,
                    Some("atlas"),
                    "Inspect the login flow",
                    &[],
                )
                .unwrap();
            let queue = TaskQueue::new(db.clone());
            let failed = queue.claim("atlas").unwrap().unwrap();
            assert_eq!(failed.id, original_dispatch.unwrap().id);
            let sessions = SessionManager::new(db.clone());
            sessions
                .transition_attempt(
                    failed.attempt_id.as_deref().unwrap(),
                    "preparing",
                    "Preparing",
                    None,
                    None,
                )
                .unwrap();
            let error = "backend error: ACP turn failed: Authentication required";
            sessions
                .transition_attempt(
                    failed.attempt_id.as_deref().unwrap(),
                    "failed",
                    "Work attempt failed",
                    None,
                    Some(error),
                )
                .unwrap();
            queue.fail(failed.id, error).unwrap();
            board.update_status(&task.id, status, None).unwrap();

            let mut retry_attempt_id = None;
            for expected_status in ["queued", "queued", "preparing"] {
                if expected_status == "preparing" {
                    let claimed = queue.claim("atlas").unwrap().unwrap();
                    assert_eq!(claimed.attempt_id, retry_attempt_id);
                }
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("PATCH")
                            .uri(format!("/tasks/{}/status", task.id))
                            .header("content-type", "application/json")
                            .body(Body::from(json!({"status": "in_progress"}).to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = body_json(response.into_body()).await;
                assert_eq!(body["status"], "in_progress");
                let dispatches = queue.list(Some("atlas"), None, 10).unwrap();
                assert_eq!(dispatches.len(), 2);
                let retry = dispatches.iter().find(|item| item.id != failed.id).unwrap();
                let active_id = retry.attempt_id.as_deref().unwrap();
                assert_ne!(Some(active_id), failed.attempt_id.as_deref());
                let attempt = sessions.get_attempt(active_id).unwrap();
                assert_eq!(attempt.status, expected_status);
                assert_eq!(attempt.trigger_message_id, Some(original_message.id));
                if let Some(previous) = &retry_attempt_id {
                    assert_eq!(active_id, previous);
                }
                retry_attempt_id = Some(active_id.to_string());
            }

            let messages = conversation.get_messages(&task.id).unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].id, original_message.id);
            assert_eq!(queue.get(failed.id).unwrap().status, "failed");
            assert_eq!(
                sessions
                    .get_attempt(failed.attempt_id.as_deref().unwrap())
                    .unwrap()
                    .error_message
                    .as_deref(),
                Some(error)
            );
        }
    }

    #[tokio::test]
    async fn starting_backlog_or_unassigned_tasks_does_not_queue_work() {
        for (backlog, agent_id) in [(true, Some("atlas")), (false, None), (false, Some(""))] {
            let (app, db) = test_app_with_db();
            let task = TaskBoard::new(db.clone())
                .create(&CreateTask {
                    title: "Not ready to dispatch".into(),
                    agent_id: agent_id.filter(|id| !id.is_empty()).map(str::to_string),
                    backlog,
                    ..Default::default()
                })
                .unwrap();
            let response = app
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri(format!("/tasks/{}/status", task.id))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({"status": "in_progress", "agent_id": agent_id}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(TaskQueue::new(db).list(None, None, 10).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn manual_status_completion_defers_unfinished_plan_items() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db);
        let task = board
            .create(&CreateTask {
                title: "Manual completion".to_string(),
                ..Default::default()
            })
            .unwrap();
        board
            .sync_reported_subtasks(
                &task.id,
                "attempt-1",
                &[xpressclaw_core::tasks::board::ReportedSubtask {
                    title: "Future follow-up".to_string(),
                    status: TaskStatus::InProgress,
                }],
            )
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "status": "completed" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        assert_eq!(body["status"], "completed");
        let plan = board.list_subtasks(&task.id).unwrap().remove(0);
        assert_eq!(plan.status, TaskStatus::Cancelled);
        assert_eq!(
            plan.context
                .as_ref()
                .and_then(|context| context.get("plan_disposition"))
                .and_then(Value::as_str),
            Some("deferred")
        );
    }

    #[tokio::test]
    async fn manual_completion_releases_parked_attempt_and_advances_default_workflow() {
        let (app, db) = test_app_with_db();
        let workflow = WorkflowManager::new(db.clone())
            .create(&CreateWorkflow {
                name: "manual-completion-review".into(),
                description: None,
                yaml_content: r#"
name: manual-completion-review
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI for unnecessary messages.
"#
                .into(),
            })
            .unwrap();
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow.id, true)
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let parent = board
            .create(&CreateTask {
                title: "Unassigned parent".into(),
                agent_id: Some("developer".into()),
                ..Default::default()
            })
            .unwrap();
        let task = board
            .create(&CreateTask {
                title: "Parked source task".into(),
                agent_id: Some("developer".into()),
                parent_task_id: Some(parent.id.clone()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE tasks SET agent_id = NULL WHERE id = ?1",
                [&parent.id],
            )?;
            Ok::<_, xpressclaw_core::error::Error>(())
        })
        .unwrap();
        let engine = WorkflowEngine::new(db.clone());
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();

        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "developer").unwrap();
        let original = queue.claim("developer").unwrap().unwrap();
        let attempt_id = original.attempt_id.as_deref().unwrap().to_string();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(&attempt_id, "running", "Working", None, None)
            .unwrap();
        sessions
            .transition_attempt(
                &attempt_id,
                "waiting_for_input",
                "Waiting for an answer",
                None,
                None,
            )
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "waiting_for_input", Some("developer"))
            .unwrap();
        TaskConversation::new(db.clone())
            .add_message(&task.id, "assistant", "Do you want me to continue?")
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "status": "completed" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response.into_body()).await;
        assert_eq!(body["status"], "pending");
        assert_eq!(board.get(&parent.id).unwrap().status, TaskStatus::Pending);
        assert!(!board.subtasks_complete(&parent.id).unwrap());
        assert_eq!(
            sessions.get_attempt(&attempt_id).unwrap().status,
            "interrupted"
        );
        assert_eq!(queue.get(original.id).unwrap().status, "completed");
        assert_eq!(queue.pending_count("developer").unwrap(), 1);

        let messages = TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap();
        let fixed_prompts = messages
            .iter()
            .filter(|message| message.role == "user")
            .collect::<Vec<_>>();
        assert_eq!(fixed_prompts.len(), 1);
        assert_eq!(
            fixed_prompts[0].content,
            "Check the UI for unnecessary messages."
        );
        let execution_statuses = db
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT step_id, status FROM workflow_step_executions
                     WHERE instance_id = ?1 ORDER BY rowid",
                )?;
                let rows = statement
                    .query_map([&instance_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok::<_, xpressclaw_core::error::Error>(rows)
            })
            .unwrap();
        assert_eq!(
            execution_statuses,
            vec![
                ("__source_task__".to_string(), "completed".to_string()),
                ("review_ui".to_string(), "running".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_after_attempt_completion_preserves_terminal_state() {
        let (app, db) = test_app_with_db();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title": "Race task", "agent_id": "developer"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        let queue = TaskQueue::new(db.clone());
        let queue_item = queue.list(Some("developer"), Some("queued"), 1).unwrap()[0].clone();
        let attempt_id = queue_item.attempt_id.as_deref().unwrap().to_string();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(&attempt_id, "completed", "Done", Some("Done"), None)
            .unwrap();
        queue.complete(queue_item.id, "Done").unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task_id, "completed", Some("developer"))
            .unwrap();

        // Model a cancel handler that read the active attempt immediately
        // before the worker committed its terminal transition.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE tasks SET active_attempt_id = ?1 WHERE id = ?2",
                [attempt_id.as_str(), task_id.as_str()],
            )?;
            Ok::<_, xpressclaw_core::error::Error>(())
        })
        .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{task_id}/status"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"status": "cancelled"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;

        assert_eq!(body["status"], "completed");
        assert_eq!(
            sessions.get_attempt(&attempt_id).unwrap().status,
            "completed"
        );
        let queue_item = queue.get(queue_item.id).unwrap();
        assert_eq!(queue_item.status, "completed");
        assert_eq!(queue_item.harness_response.as_deref(), Some("Done"));
        assert_eq!(
            TaskBoard::new(db).get(&task_id).unwrap().status,
            TaskStatus::Completed
        );
    }

    #[tokio::test]
    async fn cancelling_a_task_releases_its_default_workflow_source_gate() {
        let (app, db) = test_app_with_db();
        let workflow = WorkflowManager::new(db.clone())
            .create(&CreateWorkflow {
                name: "cancelled-source".into(),
                description: None,
                yaml_content: r#"
name: cancelled-source
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI for unnecessary messages.
  on_error:
    steps:
      - id: retry_cancelled_task
        type: continue
        prompt: This must not revive a task the user cancelled.
"#
                .into(),
            })
            .unwrap();
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow.id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Cancel default workflow source".into(),
                agent_id: Some("developer".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "developer")
            .unwrap();
        let engine = WorkflowEngine::new(db.clone());
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();

        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "status": "cancelled" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let (instance_status, step_id, execution_status) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT instance.status, execution.step_id, execution.status
                     FROM workflow_instances instance
                     JOIN workflow_step_executions execution
                       ON execution.instance_id = instance.id
                     WHERE instance.id = ?1",
                    [&instance_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(xpressclaw_core::error::Error::from)
            })
            .unwrap();
        assert_eq!(instance_status, "cancelled");
        assert_eq!(step_id, "__source_task__");
        assert_eq!(execution_status, "cancelled");
        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            TaskStatus::Cancelled
        );
        assert!(TaskConversation::new(db)
            .get_messages(&task.id)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_invalid_status_returns_400() {
        let app = test_app();

        // Create
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "Bad status"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        // Invalid status
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{task_id}/status"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"status": "invalid_status"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_not_found_returns_404() {
        let app = test_app();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/tasks/nonexistent-id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_delete_task() {
        let app = test_app();

        // Create
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "To delete"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        // Delete
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/tasks/{task_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Verify gone
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{task_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_task_messages() {
        let app = test_app();

        // Create task first
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "Message test"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        // Add message
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"role": "user", "content": "Hello agent"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["message"]["role"], "user");
        assert_eq!(body["message"]["content"], "Hello agent");
        assert_eq!(body["continuation_queued"], false);
        assert_eq!(body["delivery"], "stored");

        // Get messages
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{task_id}/messages"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn image_only_task_message_can_be_previewed() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "Image message"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "role": "user",
                            "content": "",
                            "attachments": [{
                                "name": "screen.png",
                                "mime_type": "image/png",
                                "data": "iVBORw0KGgpieXRlcw=="
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        let message_id = body["message"]["id"].as_i64().unwrap();
        let attachment = &body["message"]["attachments"][0];
        assert_eq!(attachment["name"], "screen.png");
        assert_eq!(attachment["size"], 13);
        assert!(attachment.get("data").is_none());
        let attachment_id = attachment["id"].as_str().unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/tasks/{task_id}/messages/{message_id}/attachments/{attachment_id}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/png");
        assert_eq!(
            resp.headers()["content-disposition"],
            "inline; filename=\"screen.png\""
        );
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), b"\x89PNG\r\n\x1a\nbytes");
    }

    #[tokio::test]
    async fn generated_presentation_is_downloaded_without_content_sniffing() {
        let (app, db) = test_app_with_db();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Presentation".into(),
                ..Default::default()
            })
            .unwrap();
        let message = TaskConversation::new(db)
            .add_final_assistant_message(
                &task.id,
                "The checked deck is attached.",
                "attempt-presentation",
                &[],
                &[PublishedFileAttachment {
                    name: "Résumé \"deck\"\r\n.pptx".into(),
                    mime_type:
                        "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                            .into(),
                    data: b"pptx fixture".to_vec(),
                }],
            )
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/tasks/{}/messages/{}/attachments/{}",
                        task.id, message.id, message.attachments[0].id
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        );
        assert_eq!(
            response.headers()["content-disposition"],
            "attachment; filename=\"R_sum_ _deck___.pptx\""
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), b"pptx fixture");
    }

    #[tokio::test]
    async fn rejects_an_image_with_a_mismatched_type() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"title": "Bad image"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "role": "user",
                            "content": "Inspect this",
                            "attachments": [{
                                "name": "fake.jpg",
                                "mime_type": "image/jpeg",
                                "data": "iVBORw0KGgpieXRlcw=="
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn completed_task_message_queues_one_continuation() {
        let (app, db) = test_app_with_db();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title": "Correct this", "agent_id": "developer"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();

        let queue = TaskQueue::new(db.clone());
        let first = queue.list(Some("developer"), Some("queued"), 10).unwrap()[0].clone();
        let attempt_id = first.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(attempt_id, "completed", "Done", Some("Done"), None)
            .unwrap();
        queue.complete(first.id, "Done").unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task_id, "completed", Some("developer"))
            .unwrap();

        let send = |content: &str| {
            Request::builder()
                .method("POST")
                .uri(format!("/tasks/{task_id}/messages"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"role": "user", "content": content}).to_string(),
                ))
                .unwrap()
        };
        let resp = app
            .clone()
            .oneshot(send("Please fix the mistake"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["continuation_queued"], true);
        assert!(body["attempt_id"].is_string());
        let continuation_attempt_id = body["attempt_id"].as_str().unwrap().to_string();
        assert_eq!(body["delivery"], "queued");
        let reopened = TaskBoard::new(db.clone()).get(&task_id).unwrap();
        assert_eq!(reopened.status, TaskStatus::Pending);
        assert!(reopened.completed_at.is_none());

        let resp = app.clone().oneshot(send("One more detail")).await.unwrap();
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["continuation_queued"], false);
        assert_eq!(queue.pending_count("developer").unwrap(), 1);
        let latest_message = TaskConversation::new(db.clone())
            .get_messages(&task_id)
            .unwrap()
            .pop()
            .unwrap();
        let continuation_attempt = SessionManager::new(db)
            .get_attempt(&continuation_attempt_id)
            .unwrap();
        assert_eq!(
            continuation_attempt.trigger_message_id,
            Some(latest_message.id)
        );
        assert_eq!(
            continuation_attempt.response_queued_at.as_deref(),
            Some(latest_message.timestamp.as_str())
        );
    }

    #[tokio::test]
    async fn running_task_message_yields_after_the_current_tool() {
        let (app, db) = test_app_with_db();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title": "Steer this", "agent_id": "developer"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();
        let queue = TaskQueue::new(db.clone());
        let first = queue.claim("developer").unwrap().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                first.attempt_id.as_deref().unwrap(),
                "running",
                "Working",
                None,
                None,
            )
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"role": "user", "content": "Use the smaller API"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["delivery"], "after_tool");
        assert_eq!(body["continuation_queued"], true);
        assert_eq!(
            SessionManager::new(db)
                .get_attempt(first.attempt_id.as_deref().unwrap())
                .unwrap()
                .status,
            "running"
        );
    }

    #[tokio::test]
    async fn waiting_task_message_interrupts_the_attempt_and_runs_the_continuation() {
        let (app, db) = test_app_with_db();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title": "Answer this", "agent_id": "developer"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();
        let queue = TaskQueue::new(db.clone());
        let first = queue.claim("developer").unwrap().unwrap();
        let attempt_id = first.attempt_id.as_deref().unwrap().to_string();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(&attempt_id, "running", "Working", None, None)
            .unwrap();
        sessions
            .transition_attempt(
                &attempt_id,
                "waiting_for_input",
                "Waiting for your answer",
                None,
                None,
            )
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task_id, "waiting_for_input", Some("developer"))
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "role": "user",
                            "content": "Continue without that plugin"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["delivery"], "immediate");
        assert_eq!(body["continuation_queued"], true);
        assert!(body["attempt_id"].is_string());
        assert_eq!(
            sessions.get_attempt(&attempt_id).unwrap().status,
            "interrupted"
        );
        assert_eq!(queue.get(first.id).unwrap().status, "completed");
        assert_eq!(queue.pending_count("developer").unwrap(), 1);
        assert_eq!(
            TaskBoard::new(db).get(&task_id).unwrap().status,
            TaskStatus::InProgress
        );
    }

    #[tokio::test]
    async fn immediate_message_interrupts_the_running_attempt_and_keeps_the_continuation() {
        let (app, db) = test_app_with_db();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"title": "Interrupt this", "agent_id": "developer"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap().to_string();
        let queue = TaskQueue::new(db.clone());
        let first = queue.claim("developer").unwrap().unwrap();
        let attempt_id = first.attempt_id.as_deref().unwrap().to_string();
        SessionManager::new(db.clone())
            .transition_attempt(&attempt_id, "running", "Working", None, None)
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{task_id}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "role": "user",
                            "content": "Stop and do this instead",
                            "delivery": "immediate"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["delivery"], "immediate");
        assert_eq!(body["continuation_queued"], true);
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(&attempt_id)
                .unwrap()
                .status,
            "interrupted"
        );
        assert_eq!(
            TaskBoard::new(db).get(&task_id).unwrap().status,
            TaskStatus::InProgress
        );
    }

    #[tokio::test(start_paused = true)]
    async fn queued_guidance_recovers_when_the_harness_ignores_cancellation() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use xpressclaw_core::docker::manager::{AttachedContainer, ContainerInfo};
        use xpressclaw_core::workers::acp::{
            AcpEventRecorder, AcpProcess, AcpSessionStart, AcpTurnOptions, AcpTurnRuntime,
        };

        let db = Arc::new(Database::open_memory().unwrap());
        xpressclaw_core::agents::registry::AgentRegistry::new(db.clone())
            .ensure("developer", "native")
            .unwrap();
        let state = AppState::new(
            Arc::new(Config::default()),
            db.clone(),
            None,
            "test.yaml".into(),
            true,
        );
        let app = Router::new()
            .nest("/tasks", routes())
            .with_state(state.clone());
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Resume stalled work".into(),
                agent_id: Some("developer".into()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "developer").unwrap();
        let active = queue.claim("developer").unwrap().unwrap();
        let attempt = active.attempt_id.clone().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(&attempt, "running", "Working", None, None)
            .unwrap();
        board.update_status(&task.id, "in_progress", None).unwrap();
        state.turn_controls.begin_attempt(&attempt);

        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output, input) = tokio::sync::mpsc::channel(8);
        let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let mock = tokio::spawn(async move {
            let mut lines = BufReader::new(agent_input).lines();
            let mut prompt_tx = Some(prompt_tx);
            let mut cancel_tx = Some(cancel_tx);
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => json!({"protocolVersion":1,"agentCapabilities":{}}),
                    "session/new" => json!({"sessionId":"stalled-session"}),
                    "session/prompt" => {
                        prompt_tx.take().unwrap().send(()).unwrap();
                        continue;
                    }
                    "session/cancel" => {
                        cancel_tx.take().unwrap().send(()).unwrap();
                        continue;
                    }
                    method => panic!("unexpected method: {method}"),
                };
                let mut bytes = serde_json::to_vec(
                    &json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                )
                .unwrap();
                bytes.push(b'\n');
                output
                    .send(Ok(bollard::container::LogOutput::StdOut {
                        message: bytes.into(),
                    }))
                    .await
                    .unwrap();
            }
        });
        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "mock-container".into(),
                agent_id: "developer".into(),
                status: "running".into(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(tokio_stream::wrappers::ReceiverStream::new(input)),
        })
        .await
        .unwrap();
        let runner = process.clone();
        let runtime = AcpTurnRuntime::new(
            AcpEventRecorder::new(db.clone(), "developer", &attempt, &task.id, "codex"),
            state.elicitations.clone(),
            state.turn_controls.clone(),
        );
        let work = tokio::spawn(async move {
            runner
                .run_turn(
                    runtime,
                    AcpSessionStart::New,
                    std::path::Path::new("/workspace"),
                    "Original assignment",
                    AcpTurnOptions::default(),
                )
                .await
        });
        prompt_rx.await.unwrap();
        let (_, queued) = TaskConversation::new(db.clone())
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("developer"),
                "First queued message",
                &[],
            )
            .unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{}/messages", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"role":"user","content":"Please resume with this guidance"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(body_json(resp.into_body()).await["delivery"], "after_tool");
        cancel_rx.await.unwrap();
        tokio::time::advance(std::time::Duration::from_secs(29)).await;
        assert_eq!(sessions.get_attempt(&attempt).unwrap().status, "running");
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sessions.get_attempt(&attempt).unwrap().status,
            "interrupted"
        );
        assert_eq!(queue.pending_count("developer").unwrap(), 1);
        assert_eq!(
            queue.claim("developer").unwrap().unwrap().id,
            queued.unwrap().id
        );
        assert_eq!(board.get(&task.id).unwrap().status, TaskStatus::InProgress);
        state.turn_controls.finish_attempt(&attempt);
        mock.abort();
        let _ = mock.await;
        process.shutdown();
        let _ = work.await;
    }

    #[tokio::test]
    async fn attempt_error_dismissal_is_durable_scoped_and_does_not_restart_work() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Dismiss a notice".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let other = board
            .create(&CreateTask {
                title: "Other task".into(),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let attempt_id = queued.attempt_id.as_deref().unwrap();
        sessions
            .transition_attempt(attempt_id, "failed", "Failed", None, Some("An old error"))
            .unwrap();
        queue.fail(queued.id, "An old error").unwrap();
        board.update_status(&task.id, "blocked", None).unwrap();
        let original = board.get(&task.id).unwrap();

        for (task_id, attempt) in [(&other.id, attempt_id), (&task.id, "missing")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/tasks/{task_id}/attempts/{attempt}/error-dismissal"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        assert!(sessions
            .get_attempt(attempt_id)
            .unwrap()
            .error_dismissed_at
            .is_none());
        let mut dismissal = None;
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/tasks/{}/attempts/{attempt_id}/error-dismissal",
                            task.id
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response.into_body()).await;
            let saved = body["error_dismissed_at"].as_str().unwrap().to_owned();
            if let Some(first) = &dismissal {
                assert_eq!(&saved, first);
            }
            dismissal = Some(saved);
            assert_eq!(body["error_message"], "An old error");
            assert_eq!(body["status"], "failed");
        }
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{}/activity", task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(response.into_body()).await;
        assert_eq!(
            body["attempts"][0]["error_dismissed_at"].as_str(),
            dismissal.as_deref()
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{}", task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(body_json(response.into_body()).await["error_message"].is_null());
        assert_eq!(board.get(&task.id).unwrap().status, original.status);
        assert_eq!(board.get(&task.id).unwrap().revision, original.revision);
        assert_eq!(queue.list(None, None, 10).unwrap().len(), 1);
        assert_eq!(queue.get(queued.id).unwrap().status, "failed");
        assert!(TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap()
            .is_empty());

        let fresh = queue.enqueue(&task.id, "atlas").unwrap();
        let fresh_id = fresh.attempt_id.as_deref().unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/tasks/{}/attempts/{fresh_id}/error-dismissal",
                        task.id
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(sessions
            .get_attempt(fresh_id)
            .unwrap()
            .error_dismissed_at
            .is_none());
    }

    #[tokio::test]
    async fn task_activity_includes_native_attempt_events() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Visible native work",
                            "agent_id": "website-codex"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp.into_body()).await;
        let task_id = body["id"].as_str().unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/tasks/{task_id}/activity"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["attempts"].as_array().unwrap().len(), 1);
        assert!(body["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["event_type"] == "attempt_queued"));
    }

    #[tokio::test]
    async fn incremental_task_activity_refreshes_delegated_work_without_parent_events() {
        let (app, db) = test_app_with_db();
        db.conn().execute_batch("INSERT INTO tasks(id,title,status) VALUES('parent','Parent','in_progress');
            INSERT INTO tasks(id,title,parent_task_id,status,agent_id) VALUES('child','Review','parent','pending','website-codex');").unwrap();
        for status in ["pending", "completed"] {
            db.conn()
                .execute("UPDATE tasks SET status=?1 WHERE id='child'", [status])
                .unwrap();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/tasks/parent/activity?after=99999")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response.into_body()).await;
            assert!(body["events"].as_array().unwrap().is_empty());
            assert_eq!(body["delegated_work"][0]["task_id"], "child");
            assert_eq!(body["delegated_work"][0]["agent_id"], "website-codex");
            assert_eq!(body["delegated_work"][0]["status"], status);
            assert_eq!(
                body["delegated_work"][0]["blocks_parent"],
                status != "completed"
            );
        }
    }

    #[tokio::test]
    async fn visualization_retrieval_requires_its_message_scoped_capability() {
        let (app, db) = test_app_with_db();
        let message_id = db
            .with_conn(|connection| -> std::result::Result<i64, xpressclaw_core::error::Error> {
                connection.execute(
                    "INSERT INTO tasks (id, title) VALUES ('visual-task', 'Visual'), ('other-task', 'Other')",
                    [],
                )?;
                connection.execute(
                    "INSERT INTO task_messages (task_id, role, content)
                     VALUES ('visual-task', 'assistant', 'visual')",
                    [],
                )?;
                let message_id = connection.last_insert_rowid();
                connection.execute(
                    "INSERT INTO message_visualizations
                     (id, task_message_id, reference_index, title, display_mode,
                      status, content, content_sha256, size, retrieval_token)
                     VALUES ('viz-route', ?1, 0, 'Route test', 'normal',
                             'ready', '<div data-secret>safe</div>',
                             '0000000000000000000000000000000000000000000000000000000000000000',
                             27, 'route-token')",
                    [message_id],
                )?;
                Ok(message_id)
            })
            .unwrap();

        let path = format!("/tasks/visual-task/messages/{message_id}/visualizations/viz-route");
        let response = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header(visualizations::RETRIEVAL_TOKEN_HEADER, "route-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert!(response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("connect-src 'none'"));
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains("<div data-secret>safe</div>"));
        assert!(body.contains("const encodedDocument ="));
        assert!(body.contains("child.setAttribute(\"sandbox\", \"allow-scripts\")"));

        for request in [
            Request::get(&path)
                .header(visualizations::RETRIEVAL_TOKEN_HEADER, "wrong")
                .body(Body::empty())
                .unwrap(),
            Request::get(format!(
                "/tasks/other-task/messages/{message_id}/visualizations/viz-route"
            ))
            .header(visualizations::RETRIEVAL_TOKEN_HEADER, "route-token")
            .body(Body::empty())
            .unwrap(),
        ] {
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    #[tokio::test]
    async fn incremental_messages_and_slim_recent_by_agent_payloads() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let created = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Sidebar summary check".to_string(),
                description: Some("x".repeat(4096)),
                agent_id: Some("atlas".to_string()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: Some(json!({ "heavy": "y".repeat(4096) })),
            })
            .unwrap();
        let conv = TaskConversation::new(db);
        let first = conv.add_message(&created.id, "user", "First").unwrap();
        let second = conv
            .add_message(&created.id, "assistant", "Second")
            .unwrap();

        let delta_resp = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/tasks/{}/messages?after_id={}",
                    created.id, first.id
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delta_resp.status(), StatusCode::OK);
        let delta_messages = body_json(delta_resp.into_body()).await;
        let arr = delta_messages.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], second.id);

        let slim_recent = app
            .clone()
            .oneshot(
                Request::get("/tasks/recent-by-agent?limit=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(slim_recent.status(), StatusCode::OK);
        let slim_body = body_json(slim_recent.into_body()).await;
        assert!(slim_body["tasks"][0]["description"].is_null());
        assert_eq!(slim_body["tasks"][0]["context"], json!({}));

        let full_recent = app
            .clone()
            .oneshot(
                Request::get("/tasks/recent-by-agent?limit=5&include_details=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(full_recent.status(), StatusCode::OK);
        let full_body = body_json(full_recent.into_body()).await;
        assert_eq!(
            full_body["tasks"][0]["description"].as_str().unwrap().len(),
            4096
        );

        board
            .update_status(&created.id, "completed", Some("agent-1"))
            .unwrap();
        let active_only = app
            .oneshot(
                Request::get("/tasks?exclude_statuses=completed,cancelled")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(active_only.status(), StatusCode::OK);
        let active_body = body_json(active_only.into_body()).await;
        assert_eq!(active_body["tasks"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn paginated_task_messages_route_preserves_legacy_array_and_scopes_attachments() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Paginated route test".to_string(),
                agent_id: Some("atlas".to_string()),
                ..Default::default()
            })
            .unwrap();
        let conv = TaskConversation::new(db.clone());
        let mut ids = Vec::new();
        for index in 0..5 {
            let attachments = if index == 0 || index == 4 {
                vec![
                    xpressclaw_core::tasks::attachments::DecodedImageAttachment {
                        name: format!("file-{index}.png"),
                        mime_type: "image/png".to_string(),
                        data: b"png".to_vec(),
                    },
                ]
            } else {
                Vec::new()
            };
            let msg = conv
                .add_message_with_attachments(
                    &task.id,
                    if index % 2 == 0 { "user" } else { "assistant" },
                    &format!("Msg {index}"),
                    &attachments,
                )
                .unwrap();
            ids.push(msg.id);
        }

        // Legacy bare route still returns a JSON array of all messages.
        let legacy = app
            .clone()
            .oneshot(
                Request::get(format!("/tasks/{}/messages", task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy.status(), StatusCode::OK);
        assert_eq!(
            body_json(legacy.into_body())
                .await
                .as_array()
                .unwrap()
                .len(),
            5
        );

        // Legacy after_id route still returns a JSON array.
        let legacy_after = app
            .clone()
            .oneshot(
                Request::get(format!("/tasks/{}/messages?after_id={}", task.id, ids[3]))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy_after.status(), StatusCode::OK);
        let legacy_after_body = body_json(legacy_after.into_body()).await;
        assert_eq!(legacy_after_body.as_array().unwrap().len(), 1);
        assert_eq!(legacy_after_body[0]["id"], ids[4]);

        // Paginated initial page returns newest `limit` messages + metadata + scoped attachments.
        let first_page = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/tasks/{}/messages?paginated=true&limit=2",
                    task.id
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first_page.status(), StatusCode::OK);
        let first_body = body_json(first_page.into_body()).await;
        assert_eq!(first_body["total"], 5);
        assert_eq!(first_body["has_more_before"], true);
        assert_eq!(first_body["has_more_after"], false);
        let first_msgs = first_body["messages"].as_array().unwrap();
        assert_eq!(first_msgs.len(), 2);
        assert_eq!(first_msgs[0]["id"], ids[3]);
        assert_eq!(first_msgs[1]["id"], ids[4]);
        assert_eq!(first_msgs[1]["attachments"][0]["name"], "file-4.png");

        // Cursor before_id loads older page with its attachments.
        let second_page = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/tasks/{}/messages?before_id={}&limit=3",
                    task.id, ids[3]
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second_page.status(), StatusCode::OK);
        let second_body = body_json(second_page.into_body()).await;
        assert_eq!(second_body["total"], 5);
        assert_eq!(second_body["has_more_before"], false);
        let second_msgs = second_body["messages"].as_array().unwrap();
        assert_eq!(second_msgs.len(), 3);
        assert_eq!(second_msgs[0]["id"], ids[0]);
        assert_eq!(second_msgs[0]["attachments"][0]["name"], "file-0.png");

        // Reject combining after_id and before_id.
        let bad = app
            .oneshot(
                Request::get(format!(
                    "/tasks/{}/messages?after_id={}&before_id={}",
                    task.id, ids[0], ids[4]
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn activity_route_slims_attempts_and_oversized_tool_payloads() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Heavy activity route".to_string(),
                agent_id: Some("atlas".to_string()),
                ..Default::default()
            })
            .unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status) VALUES (1, ?1, 'atlas', 'completed')",
                [&task.id],
            )
        })
        .unwrap();
        let attempt = sessions
            .create_attempt(
                "atlas",
                &task.id,
                1,
                "codex",
                "task",
                "task",
                None,
                &"H".repeat(25_000),
            )
            .unwrap();
        sessions
            .transition_attempt(&attempt.id, "completed", "Done", Some("Final answer"), None)
            .unwrap();
        sessions
            .append_event(
                "atlas",
                xpressclaw_core::sessions::NewEvent {
                    attempt_id: Some(&attempt.id),
                    task_id: Some(&task.id),
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "tool_call_update",
                    summary: "Completed command",
                    payload: json!({
                        "toolCallId": "tool-1",
                        "rawOutput": "L".repeat(50_000),
                    }),
                },
            )
            .unwrap();

        let resp = app
            .oneshot(
                Request::get(format!("/tasks/{}/activity", task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["attempts"][0]["prompt"], "");
        assert_eq!(body["attempts"][0]["result"], "Final answer");
        let tool_event = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event_type"] == "tool_call_update")
            .unwrap();
        let raw_output = tool_event["payload"]["rawOutput"].as_str().unwrap();
        assert!(raw_output.contains("[truncated,"));
        assert!(raw_output.len() < 18_000);
    }

    #[tokio::test]
    async fn fork_task_creates_independent_task_targeting_source_session() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();

        let source = board
            .create(&CreateTask {
                title: "Investigate caching".to_string(),
                agent_id: Some("atlas".to_string()),
                priority: Some(2),
                context: Some(json!({
                    "session_config": { "model": "gpt-5.4" },
                })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let item = queue.enqueue(&source.id, "atlas").unwrap();
        let attempt_id = item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed' WHERE id = ?1",
                [attempt_id],
            )
        })
        .unwrap();
        sessions
            .set_native_session(attempt_id, "native-session-1")
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::post(format!("/tasks/{}/fork", source.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "prompt": "Try an alternate caching strategy",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        let forked_id = body["id"].as_str().unwrap().to_string();
        assert_ne!(forked_id, source.id);
        assert_eq!(body["title"], "Fork: Investigate caching");
        assert_eq!(body["agent_id"], "atlas");
        assert_eq!(body["priority"], 2);
        assert!(body["parent_task_id"].is_null());
        assert_eq!(body["context"]["origin"], "task_fork");
        assert_eq!(body["context"]["fork_source_task_id"], source.id);
        assert_eq!(
            body["context"]["fork_source_task_title"],
            "Investigate caching"
        );
        assert_eq!(body["context"]["session_config"]["model"], "gpt-5.4");

        let messages = TaskConversation::new(db.clone())
            .get_messages(&forked_id)
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "Try an alternate caching strategy");

        let queued_count: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM task_queue WHERE task_id = ?1",
                    [&forked_id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(queued_count, 1);
    }

    #[tokio::test]
    async fn fork_task_rejects_missing_unassigned_unsaved_and_empty_prompt() {
        let (app, db) = test_app_with_db();
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();

        // Unknown task -> 404
        let missing = app
            .clone()
            .oneshot(
                Request::post("/tasks/does-not-exist/fork")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "prompt": "Fork it" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Unassigned task -> 409
        let unassigned = board
            .create(&CreateTask {
                title: "Unassigned".to_string(),
                ..Default::default()
            })
            .unwrap();
        let unassigned_resp = app
            .clone()
            .oneshot(
                Request::post(format!("/tasks/{}/fork", unassigned.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "prompt": "Fork it" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unassigned_resp.status(), StatusCode::CONFLICT);

        // Assigned task without saved native session -> 409
        let no_session = board
            .create(&CreateTask {
                title: "No session yet".to_string(),
                agent_id: Some("atlas".to_string()),
                ..Default::default()
            })
            .unwrap();
        let no_session_resp = app
            .clone()
            .oneshot(
                Request::post(format!("/tasks/{}/fork", no_session.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "prompt": "Fork it" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_session_resp.status(), StatusCode::CONFLICT);

        // Task with saved session but empty prompt -> 400
        let queue = TaskQueue::new(db.clone());
        let item = queue.enqueue(&no_session.id, "atlas").unwrap();
        let attempt_id = item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed' WHERE id = ?1",
                [attempt_id],
            )
        })
        .unwrap();
        sessions
            .set_native_session(attempt_id, "native-session-2")
            .unwrap();
        let empty_prompt = app
            .oneshot(
                Request::post(format!("/tasks/{}/fork", no_session.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "prompt": "   " }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_prompt.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn task_threads_api_supports_multi_agent_handoff_in_task_fork_and_isolation() {
        let (app, db) = test_app_with_db();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (id, name, backend, config)
                 VALUES ('coder', 'Coder', 'native', '{}')",
                [],
            )
        })
        .unwrap();
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();
        sessions.ensure("coder", Some("Coder")).unwrap();

        let task = board
            .create(&CreateTask {
                title: "Multi-thread task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();

        // Seed Main thread with an assistant reply and a saved native session.
        TaskConversation::new(db.clone())
            .add_message(
                &task.id,
                "assistant",
                "Design spec: add task_threads table.",
            )
            .unwrap();
        let main_item = TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let main_attempt = main_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed' WHERE id = ?1",
                [main_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(main_attempt, "main-acp-session")
            .unwrap();

        // GET /tasks/{id}/threads shows Main with can_fork = true
        let list_resp = app
            .clone()
            .oneshot(
                Request::get(format!("/tasks/{}/threads", task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = body_json(list_resp.into_body()).await;
        assert_eq!(list_body["threads"].as_array().unwrap().len(), 1);
        assert_eq!(list_body["threads"][0]["id"], task.id);
        assert_eq!(list_body["threads"][0]["can_fork"], true);

        // POST /tasks/{id}/threads creates a cross-agent handoff thread targeting 'coder'
        let handoff_resp = app
            .clone()
            .oneshot(
                Request::post(format!("/tasks/{}/threads", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Implement",
                            "agent_id": "coder",
                            "handoff_from_thread_id": task.id,
                            "prompt": "Implement the schema migration.",
                            "session_config": { "model": "opus-5.6" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(handoff_resp.status(), StatusCode::CREATED);
        let handoff_body = body_json(handoff_resp.into_body()).await;
        let impl_thread_id = handoff_body["thread"]["id"].as_str().unwrap().to_string();
        assert_ne!(impl_thread_id, task.id);
        assert_eq!(handoff_body["thread"]["agent_id"], "coder");
        assert_eq!(handoff_body["queued"], true);
        assert!(handoff_body["message"]["content"]
            .as_str()
            .unwrap()
            .contains("Design spec: add task_threads table."));

        // Messages on Main thread stay isolated from Implement thread
        let main_msgs_resp = app
            .clone()
            .oneshot(
                Request::get(format!("/tasks/{}/messages?thread_id={}", task.id, task.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let main_msgs = body_json(main_msgs_resp.into_body()).await;
        assert_eq!(main_msgs.as_array().unwrap().len(), 1);

        let impl_msgs_resp = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/tasks/{}/messages?thread_id={}",
                    task.id, impl_thread_id
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let impl_msgs = body_json(impl_msgs_resp.into_body()).await;
        assert_eq!(impl_msgs.as_array().unwrap().len(), 1);
        assert_eq!(impl_msgs[0]["thread_id"], impl_thread_id);

        // POST /tasks/{id}/threads/{main}/fork creates an in-task fork thread
        let fork_resp = app
            .clone()
            .oneshot(
                Request::post(format!("/tasks/{}/threads/{}/fork", task.id, task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Fork: Alternate schema",
                            "prompt": "Compare normalized vs denormalized threads."
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fork_resp.status(), StatusCode::CREATED);
        let fork_body = body_json(fork_resp.into_body()).await;
        assert_eq!(fork_body["thread"]["kind"], "fork");
        assert_eq!(fork_body["thread"]["fork_source_thread_id"], task.id);
        assert_eq!(fork_body["thread"]["agent_id"], "atlas");

        // Posting a default-thread (Main) message while the coder thread has a running attempt
        // must NOT interrupt the coder thread.
        let coder_running_id: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT id FROM work_attempts WHERE thread_id = ?1 ORDER BY created_at DESC LIMIT 1",
                    [impl_thread_id.as_str()],
                    |row| row.get(0),
                )
            })
            .unwrap();
        sessions
            .transition_attempt(&coder_running_id, "running", "Running", None, None)
            .unwrap();
        let main_msg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{}/messages", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "role": "user",
                            "content": "Follow up on Main only",
                            "delivery": "immediate"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(main_msg_resp.status(), StatusCode::CREATED);
        let main_msg_body = body_json(main_msg_resp.into_body()).await;
        assert_eq!(main_msg_body["delivery"], "queued");
        assert_eq!(
            sessions.get_attempt(&coder_running_id).unwrap().status,
            "running"
        );

        // Forking a non-default thread into a separate task uses that thread's agent and session.
        sessions
            .set_native_session(&coder_running_id, "acp-coder-session-1")
            .unwrap();
        let sep_fork_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{}/fork", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "thread_id": impl_thread_id,
                            "title": "Forked coder task",
                            "prompt": "Explore alternate impl"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sep_fork_resp.status(), StatusCode::CREATED);
        let sep_fork_body = body_json(sep_fork_resp.into_body()).await;
        assert_eq!(sep_fork_body["agent_id"], "coder");
        assert_eq!(
            sep_fork_body["context"]["fork_source_thread_id"],
            impl_thread_id
        );

        // PATCH /tasks/{id}/status with force: true closes open threads and blocking subtasks
        let child = board
            .create(&CreateTask {
                title: "Blocked QA subtask".into(),
                agent_id: Some("coder".into()),
                parent_task_id: Some(task.id.clone()),
                ..Default::default()
            })
            .unwrap();
        board
            .update_status(&child.id, "blocked", Some("coder"))
            .unwrap();

        let blocked_complete = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "status": "completed" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked_complete.status(), StatusCode::CONFLICT);

        let forced_complete = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "status": "completed", "force": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forced_complete.status(), StatusCode::OK);
        assert_eq!(board.get(&task.id).unwrap().status, TaskStatus::Completed);
        assert_eq!(board.get(&child.id).unwrap().status, TaskStatus::Completed);
        for thread in TaskThreadManager::new(db.clone()).list(&task.id).unwrap() {
            assert_eq!(thread.status, "completed");
        }

        // Force-completing the last blocking child of a multi-thread parent
        // must preserve the ancestor guard and keep the multi-thread parent open.
        let mt_parent = board
            .create(&CreateTask {
                title: "Multi-thread parent".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let mt_child = board
            .create(&CreateTask {
                title: "Blocking child".into(),
                agent_id: Some("coder".into()),
                parent_task_id: Some(mt_parent.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let _mt_secondary = TaskThreadManager::new(db.clone())
            .create(
                &mt_parent.id,
                &xpressclaw_core::tasks::threads::CreateTaskThread {
                    title: Some("Coder".into()),
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let force_child = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/tasks/{}/status", mt_child.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "status": "completed", "force": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(force_child.status(), StatusCode::OK);
        assert_eq!(
            board.get(&mt_child.id).unwrap().status,
            TaskStatus::Completed
        );
        assert_ne!(
            board.get(&mt_parent.id).unwrap().status,
            TaskStatus::Completed
        );
        for thread in TaskThreadManager::new(db).list(&mt_parent.id).unwrap() {
            assert_ne!(thread.status, "completed");
        }
    }

    #[tokio::test]
    async fn raced_force_complete_retains_dispatch_lease_when_container_stop_fails() {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO agents (id, name, backend, config) VALUES
                    ('atlas', 'Atlas', 'native', '{}'),
                    ('coder', 'Coder', 'native', '{}');",
            )
        })
        .unwrap();
        let config = Arc::new(Config::load_default().unwrap());
        let state = AppState::new(
            config,
            db.clone(),
            None,
            std::path::PathBuf::from("test.yaml"),
            true,
        );
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let sessions = SessionManager::new(db.clone());

        let container_task = board
            .create(&CreateTask {
                title: "Container-backed raced work".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let host_task = board
            .create(&CreateTask {
                title: "Containerless raced work".into(),
                agent_id: Some("coder".into()),
                ..Default::default()
            })
            .unwrap();

        let _ = queue.enqueue(&container_task.id, "atlas").unwrap();
        let _ = queue.enqueue(&host_task.id, "coder").unwrap();
        let claimed_container = queue.claim("atlas").unwrap().unwrap();
        let claimed_host = queue.claim("coder").unwrap().unwrap();
        let container_attempt_id = claimed_container.attempt_id.clone().unwrap();
        let host_attempt_id = claimed_host.attempt_id.clone().unwrap();
        sessions
            .set_container(&container_attempt_id, "live-container-123")
            .unwrap();

        let (_, _, raced_container) = board
            .force_complete_in_transaction(&container_task.id)
            .unwrap();
        let (_, _, raced_host) = board.force_complete_in_transaction(&host_task.id).unwrap();
        let mut combined = raced_container;
        combined.extend(raced_host);

        // In unit tests `state.docker()` is None, simulating a failed stop for
        // the container-backed attempt while the containerless attempt can
        // safely finalize its running dispatch lease immediately.
        release_raced_force_complete_attempts(&state, &combined).await;

        assert_eq!(queue.get(claimed_container.id).unwrap().status, "running");
        assert_eq!(
            sessions
                .get_attempt(&container_attempt_id)
                .unwrap()
                .container_id
                .as_deref(),
            Some("live-container-123")
        );
        // Because the dispatch lease is retained, another queued task for the
        // same agent cannot enter the still-running container.
        let follow_up = board
            .create(&CreateTask {
                title: "Follow-up task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let _ = queue.enqueue(&follow_up.id, "atlas").unwrap();
        assert!(queue.claim("atlas").unwrap().is_none());

        assert_eq!(queue.get(claimed_host.id).unwrap().status, "failed");
        assert!(sessions
            .get_attempt(&host_attempt_id)
            .unwrap()
            .container_id
            .is_none());
    }

    #[tokio::test]
    async fn run_task_workflow_runs_inline_stage_pipeline_as_threads_on_existing_task() {
        let (app, db) = test_app_with_db();
        for (id, name) in [("planner", "Planner"), ("coder", "Coder")] {
            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO agents (id, name, backend, config) VALUES (?1, ?2, 'native', '{}')",
                    [id, name],
                )
            })
            .unwrap();
        }
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Refactor auth middleware".into(),
                description: Some("Need OAuth2 PKCE support".into()),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/tasks/{}/run-workflow", task.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "pipeline_name": "Plan -> Build",
                            "stages": [
                                { "label": "Planner", "agent_id": "planner", "prompt": "Draft spec" },
                                { "label": "Implementer", "agent_id": "coder", "prompt": "Build spec" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["task"]["stage"], "Planner");
        assert!(body["first_thread_id"].as_str().is_some());
        assert_eq!(body["threads"].as_array().unwrap().len(), 2);
        assert_eq!(body["threads"][1]["kind"], "workflow_step");
        assert_eq!(body["threads"][1]["title"], "Planner");
    }

    #[tokio::test]
    async fn planning_list_includes_stage_and_thread_counts() {
        let (app, db) = test_app_with_db();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (id, name, backend, config) VALUES ('planner', 'Planner', 'native', '{}')",
                [],
            )
        })
        .unwrap();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Stage board task".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        board.set_stage(&task.id, Some("Implementer")).unwrap();
        TaskThreadManager::new(db.clone())
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Implementer".into()),
                    kind: Some("workflow_step".into()),
                    agent_id: Some("planner".into()),
                    fork_source_thread_id: None,
                    workflow_step_execution_id: None,
                    session_config: None,
                    context: None,
                },
            )
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/tasks/planning?status=all")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        let found = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == task.id)
            .unwrap();
        assert_eq!(found["stage"], "Implementer");
        assert_eq!(found["thread_count"], 2);
    }
}
