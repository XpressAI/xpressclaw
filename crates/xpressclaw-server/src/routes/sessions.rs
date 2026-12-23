use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use xpressclaw_core::acp::{
    is_builtin_runner_image, is_builtin_runner_image_for_kind, is_host_runner_image,
};
use xpressclaw_core::agents::registry::AgentRegistry;
use xpressclaw_core::config::{default_native_runner_image, AgentConfig, ContainerEngineAccess};
use xpressclaw_core::docker::manager::DockerManager;
use xpressclaw_core::sessions::{NewEvent, SessionManager};
use xpressclaw_core::tasks::attachments::{decode_image_attachments, ImageAttachmentInput};
use xpressclaw_core::tasks::board::{CreateTask, TaskBoard};
use xpressclaw_core::tasks::conversation::TaskConversation;
use xpressclaw_core::tasks::queue::TaskQueue;
use xpressclaw_core::workers::native::{
    compatible_retained_runner_image, host_ssh_agent_socket, local_runner_image_alias,
    presentation_runtime_available, resolve_runner_kind, resolved_runner_image,
    runner_image_compatible,
};

use crate::state::AppState;

#[derive(Debug, Default, Deserialize)]
struct SessionQuery {
    #[serde(default)]
    include_details: bool,
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    after: Option<i64>,
    event_type: Option<String>,
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AttemptsQuery {
    status: Option<String>,
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct MessageInput {
    content: String,
    #[serde(default)]
    attachments: Vec<ImageAttachmentInput>,
    priority: Option<i32>,
    #[serde(default)]
    new_session: bool,
    #[serde(default)]
    config_options: std::collections::HashMap<String, Value>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(super::agent_auth::routes())
        .route("/{id}", get(get_session))
        .route("/{id}/events", get(get_events))
        .route("/{id}/attempts", get(get_attempts))
        .route("/{id}/readiness", get(get_readiness).post(prepare_runner))
        .route("/{id}/messages", post(post_message))
        .route(
            "/{id}/attempts/{attempt_id}/interrupt",
            post(interrupt_attempt),
        )
        .route("/{id}/attempts/{attempt_id}/cancel", post(cancel_attempt))
}

async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let sessions = SessionManager::new(state.db.clone());
    let overview = if query.include_details {
        sessions.overview(&id)
    } else {
        sessions.overview_summary(&id)
    }
    .map_err(internal_error)?;
    Ok(Json(json!(overview)))
}

async fn get_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let events = SessionManager::new(state.db.clone())
        .list_events_filtered(
            &id,
            query.after,
            query.event_type.as_deref(),
            query.limit.unwrap_or(100).clamp(1, 500),
        )
        .map_err(internal_error)?;
    Ok(Json(json!(events)))
}

async fn get_attempts(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<AttemptsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let attempts = SessionManager::new(state.db.clone())
        .list_attempts(
            &id,
            query.status.as_deref(),
            query.limit.unwrap_or(50).clamp(1, 200),
        )
        .map_err(internal_error)?;
    Ok(Json(json!(attempts)))
}

async fn get_readiness(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let agent = session_config(&state, &id)?;
    Ok(Json(readiness(&state, &agent).await?))
}

async fn prepare_runner(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let agent = session_config(&state, &id)?;
    let kind = resolve_runner_kind(&agent).map_err(bad_request)?;
    if kind == "custom" && agent.runner.command.is_empty() {
        return Err(bad_request(
            "custom ACP agents require a server command in the Runner tab",
        ));
    }
    let image = resolved_runner_image(&agent.runner, &kind).map_err(bad_request)?;
    let docker = state.docker().await.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Docker or Podman is not available" })),
        )
    })?;
    if agent.runner.container_engine == ContainerEngineAccess::Host
        && docker.host_engine_socket().is_none()
    {
        return Err(bad_request(
            "host container-engine access requires a local Docker-compatible Unix socket",
        ));
    }
    let current = readiness(&state, &agent).await?;
    if current["can_prepare"].as_bool().unwrap_or(false) {
        docker.pull_image(&image).await.map_err(internal_error)?;
    }
    let readiness = readiness(&state, &agent).await?;
    if readiness
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        AgentRegistry::new(state.db.clone())
            .clear_error(&id)
            .map_err(internal_error)?;
    }
    Ok(Json(readiness))
}

async fn readiness(
    state: &AppState,
    agent: &AgentConfig,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let kind = resolve_runner_kind(agent).map_err(bad_request)?;
    let image = resolved_runner_image(&agent.runner, &kind).map_err(bad_request)?;
    let workspace = session_workspace(state, agent);
    let workspace_present = workspace.is_dir();
    let command_present = kind != "custom" || !agent.runner.command.is_empty();
    let authentication = state
        .project_processes
        .connected_process(&agent.name, &kind)
        .await
        .map(|process| process.authentication())
        .unwrap_or_default();
    let auth_present =
        authentication.status != xpressclaw_core::workers::acp::AcpAuthenticationStatus::Required;
    let docker = state.docker().await;
    let docker_available = docker.is_some();
    let container_engine_available = agent.runner.container_engine != ContainerEngineAccess::Host
        || docker
            .as_ref()
            .is_some_and(|docker| docker.host_engine_socket().is_some());
    let ssh_agent_socket = host_ssh_agent_socket();
    let ssh_agent_available = ssh_agent_socket.is_some();
    let mut retained_issue = None;
    let mut using_retained = false;
    let runtime_image = match docker.as_ref() {
        Some(docker) => match compatible_retained_runner_image(
            docker,
            agent,
            is_builtin_runner_image_for_kind(&image, &kind),
        )
        .await
        {
            Ok(Some(image)) => {
                using_retained = true;
                Some(image)
            }
            Ok(None) => available_runner_image(docker, &image, &kind).await,
            Err(error) => {
                retained_issue = Some(error.to_string());
                None
            }
        },
        None => None,
    };
    let can_prepare = docker_available && runtime_image.is_none() && retained_issue.is_none();
    let image_present = runtime_image.is_some();
    let runtime_image_version = match (docker.as_ref(), runtime_image.as_deref()) {
        (Some(docker), Some(current)) => {
            docker
                .image_label(current, "io.xpressclaw.runner.version")
                .await
        }
        _ => None,
    };
    let harness_runtime =
        if xpressclaw_core::harness_runtime::uses_live_harness_overlay(&image, &kind) {
            state
                .harness_runtime
                .status_for(&kind, runtime_image_version.as_deref(), false, false)
                .await
        } else {
            None
        };
    let has_live_overlay = harness_runtime
        .as_ref()
        .is_some_and(|status| status.active_version.is_some());
    let runner_update = if has_live_overlay {
        None
    } else {
        match (docker.as_ref(), runtime_image.as_deref()) {
            (Some(docker), Some(current)) if using_retained => {
                downloaded_runner_update(docker, current, &image, &kind).await
            }
            _ => None,
        }
    };
    let presentation_supported = kind == "codex";
    let presentation_available = match (docker.as_ref(), runtime_image.as_deref()) {
        (Some(docker), Some(image)) if presentation_supported => {
            presentation_runtime_available(docker, image).await
        }
        _ => false,
    };
    let mut issues = Vec::new();
    if !docker_available {
        issues.push("Docker or Podman is not available".to_string());
    } else if let Some(issue) = retained_issue {
        issues.push(issue);
    } else if !image_present {
        let detail = if default_native_runner_image(&kind, agent.runner.container_engine)
            == Some(image.as_str())
        {
            "has not been pulled or is missing the required ACP/container-engine compatibility labels"
        } else {
            "has not been pulled"
        };
        issues.push(format!("Runner image {image} {detail}"));
    }
    if !workspace_present {
        issues.push(format!(
            "Workspace {} does not exist or is not a directory",
            workspace.display()
        ));
    }
    if !container_engine_available {
        issues.push(
            "Host container-engine access needs a local Docker or Podman Unix socket".to_string(),
        );
    }
    if !command_present {
        issues.push(
            "Custom ACP server command is not configured; add it in the Runner tab".to_string(),
        );
    }
    if !auth_present {
        issues.push("Sign in to this Agent in XpressClaw to continue".into());
    }
    Ok(json!({
        "protocol": "acp",
        "ready": docker_available && image_present && workspace_present && auth_present && command_present && container_engine_available,
        "docker_available": docker_available,
        "container_runtime": docker.as_ref().map(|docker| docker.runtime()),
        "container_runtime_version": docker.as_ref().and_then(|docker| docker.runtime_version()),
        "kind": kind,
        "image": image,
        "runtime_image": runtime_image,
        "image_present": image_present,
        "using_retained": using_retained,
        "can_prepare": can_prepare,
        "runner_update": runner_update,
        "harness_runtime": harness_runtime,
        "workspace": workspace.display().to_string(),
        "workspace_present": workspace_present,
        "model": agent.runner.model,
        "container_engine": agent.runner.container_engine,
        "container_engine_available": container_engine_available,
        "container_engine_socket": docker.as_ref().and_then(|docker| docker.host_engine_socket()).map(|path| path.display().to_string()),
        "ssh_agent_forwarding": agent.runner.ssh_agent_forwarding,
        "ssh_agent_available": ssh_agent_available,
        "ssh_agent_socket": ssh_agent_socket.map(|path| path.display().to_string()),
        "command_present": command_present,
        "subscription_auth": agent.runner.subscription_auth,
        "auth_present": auth_present,
        "authentication_status": authentication.status,
        "presentation_artifacts": {
            "supported": presentation_supported,
            "available": presentation_available,
            "capability": presentation_available.then_some(xpressclaw_core::workers::presentations::PRESENTATION_CAPABILITY),
            "runtime": presentation_available.then_some(format!("PptxGenJS {}", xpressclaw_core::workers::presentations::PRESENTATION_RUNTIME_VERSION)),
            "reason": if presentation_supported && !presentation_available {
                Some("This runner image does not include the pinned XpressClaw presentation runtime; incompatible OpenAI desktop artifact skills are disabled")
            } else {
                None
            },
        },
        "issues": issues,
    }))
}

#[derive(Debug, Serialize)]
struct RunnerUpdate {
    current_version: String,
    available_version: String,
}

impl RunnerUpdate {
    fn from_versions(current: &str, available: &str) -> Option<Self> {
        let parse =
            |value: &str| semver::Version::parse(value.strip_prefix('v').unwrap_or(value)).ok();
        if !parse(available)?.cmp_precedence(&parse(current)?).is_gt() {
            return None;
        }
        Some(Self {
            current_version: current.to_string(),
            available_version: available.to_string(),
        })
    }
}

// Compare version labels on the retained base and the locally available selected
// image. Checking readiness never contacts the registry or changes an environment.
async fn downloaded_runner_update(
    docker: &DockerManager,
    current: &str,
    selected: &str,
    kind: &str,
) -> Option<RunnerUpdate> {
    if !is_builtin_runner_image_for_kind(selected, kind) {
        return None;
    }
    let available = available_runner_image(docker, selected, kind).await?;
    if !docker
        .image_has_label(&available, "io.xpressclaw.agent", kind)
        .await
    {
        return None;
    }
    let current_version = docker
        .image_label(current, "io.xpressclaw.runner.version")
        .await?;
    let available_version = docker
        .image_label(&available, "io.xpressclaw.runner.version")
        .await?;
    RunnerUpdate::from_versions(&current_version, &available_version)
}

async fn available_runner_image(docker: &DockerManager, image: &str, kind: &str) -> Option<String> {
    let host_engine_image = is_host_runner_image(image);
    let built_in = is_builtin_runner_image(image);
    let mcp_bridge_kind = built_in.then_some(kind);
    if runner_image_compatible(docker, image, built_in, host_engine_image, mcp_bridge_kind).await {
        return Some(image.to_string());
    }
    if let Some(local_image) = local_runner_image_alias(image) {
        if runner_image_compatible(
            docker,
            local_image,
            built_in,
            host_engine_image,
            mcp_bridge_kind,
        )
        .await
        {
            return Some(local_image.to_string());
        }
    }
    None
}

fn session_config(state: &AppState, id: &str) -> Result<AgentConfig, (StatusCode, Json<Value>)> {
    state
        .config()
        .agents
        .iter()
        .find(|agent| agent.name == id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("session configuration not found: {id}") })),
            )
        })
}

fn session_workspace(state: &AppState, agent: &AgentConfig) -> std::path::PathBuf {
    let configured = agent
        .runner
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let Some(configured) = configured else {
        return state.config().system.workspace_dir.clone();
    };
    if let Some(rest) = configured.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(configured)
}

async fn post_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<MessageInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let content = input.content.trim().to_string();
    if content.is_empty() && input.attachments.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "message must include text or an image" })),
        ));
    }
    let attachments = decode_image_attachments(&input.attachments).map_err(bad_request)?;
    let summary = if content.is_empty() {
        if attachments.len() == 1 {
            "Sent an image".to_string()
        } else {
            format!("Sent {} images", attachments.len())
        }
    } else {
        content.clone()
    };
    ensure_session(&state, &id)?;
    let sessions = SessionManager::new(state.db.clone());
    let event = sessions
        .append_event(
            &id,
            NewEvent {
                attempt_id: None,
                task_id: None,
                source_type: "user",
                source_id: Some("local-user"),
                event_type: "message_received",
                summary: &summary,
                payload: json!({
                    "content": content,
                    "attachments": attachments.iter().map(|attachment| json!({
                        "name": attachment.name,
                        "mime_type": attachment.mime_type,
                        "size": attachment.data.len(),
                    })).collect::<Vec<_>>(),
                    "config_options": input.config_options.clone(),
                }),
            },
        )
        .map_err(internal_error)?;

    let title = if content.is_empty() {
        if attachments.len() == 1 {
            "Image attachment".to_string()
        } else {
            "Image attachments".to_string()
        }
    } else {
        concise_title(&content)
    };
    let board = TaskBoard::new(state.db.clone());
    let task = board
        .create(&CreateTask {
            backlog: false,
            start_after: None,
            title,
            description: (!content.is_empty()).then(|| content.clone()),
            agent_id: Some(id.clone()),
            parent_task_id: None,
            sop_id: None,
            conversation_id: None,
            priority: input.priority,
            context: Some(json!({
                "origin": "session_message",
                "kind": "interactive",
                "source_event_id": event.id,
                "session_mode": if input.new_session { "new" } else { "continue" },
                "session_config": input.config_options,
            })),
        })
        .map_err(internal_error)?;
    TaskConversation::new(state.db.clone())
        .add_message_with_attachments(&task.id, "user", &content, &attachments)
        .map_err(internal_error)?;
    let queue_item = TaskQueue::new(state.db.clone())
        .enqueue(&task.id, &id)
        .map_err(internal_error)?;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "event": event,
            "task": task,
            "attempt_id": queue_item.attempt_id,
            "queued": true,
        })),
    ))
}

async fn cancel_attempt(
    State(state): State<AppState>,
    Path((id, attempt_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let sessions = SessionManager::new(state.db.clone());
    let attempt = sessions.get_attempt(&attempt_id).map_err(not_found)?;
    if attempt.session_id != id {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "attempt does not belong to this session" })),
        ));
    }
    if let Some(task_id) = &attempt.task_id {
        TaskBoard::new(state.db.clone())
            .ensure_locally_managed(task_id)
            .map_err(bad_request)?;
    }
    let was_live = matches!(
        attempt.status.as_str(),
        "preparing" | "running" | "waiting_for_input" | "review"
    );
    let cancelled = sessions
        .transition_attempt(
            &attempt_id,
            "cancelled",
            "Work cancelled by user",
            None,
            None,
        )
        .map_err(internal_error)?;
    if cancelled.status != "cancelled" {
        return Ok(Json(json!(cancelled)));
    }

    state.elicitations.cancel_attempt(&attempt_id);
    let mut container_stopped = !was_live || cancelled.container_id.is_none();
    if was_live && cancelled.container_id.is_some() {
        if let Some(docker) = state.docker().await {
            container_stopped = docker.stop_preserving(&cancelled.session_id).await.is_ok();
        }
    }
    if container_stopped {
        let _ = sessions.clear_container(&attempt_id);
    }
    // The running queue row is the lease on the shared Agent container.
    // Release it only after the retained environment has stopped.
    state
        .db
        .with_conn(|conn| {
            if let Some(queue_id) = cancelled.queue_id {
                conn.execute(
                    "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                        harness_response = 'cancelled by user' WHERE id = ?1",
                    [queue_id],
                )?;
            }
            if let Some(task_id) = cancelled.task_id.as_deref() {
                let has_sibling_context: bool = conn.query_row(
                    "SELECT (SELECT COUNT(*) > 1 FROM task_threads WHERE task_id = ?1)
                        OR EXISTS(
                            SELECT 1 FROM task_queue
                            WHERE task_id = ?1 AND status IN ('queued', 'running')
                        )
                        OR EXISTS(
                            SELECT 1 FROM work_attempts
                            WHERE task_id = ?1 AND id != ?2
                              AND status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')
                        )
                        OR EXISTS(
                            SELECT 1 FROM task_pull_requests
                            WHERE task_id = ?1 AND status IN ('waiting', 'attention')
                        )",
                    [task_id, attempt_id.as_str()],
                    |row| row.get(0),
                )?;
                if !has_sibling_context {
                    conn.execute(
                        "UPDATE tasks SET status = 'cancelled', completed_at = CURRENT_TIMESTAMP,
                            updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                        [task_id],
                    )?;
                } else {
                    let next_status: &str = if conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM task_queue WHERE task_id = ?1 AND status IN ('queued', 'running')
                         ) OR EXISTS(
                             SELECT 1 FROM work_attempts WHERE task_id = ?1
                               AND status IN ('queued', 'preparing', 'running', 'review')
                         ) OR EXISTS(
                             SELECT 1 FROM task_pull_requests WHERE task_id = ?1 AND status = 'waiting'
                         )",
                        [task_id],
                        |row| row.get::<_, bool>(0),
                    )? {
                        "in_progress"
                    } else if conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM task_threads WHERE task_id = ?1 AND status = 'waiting_for_input'
                         ) OR EXISTS(
                             SELECT 1 FROM task_pull_requests WHERE task_id = ?1 AND status = 'attention'
                         )",
                        [task_id],
                        |row| row.get::<_, bool>(0),
                    )? {
                        "waiting_for_input"
                    } else if conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM task_threads WHERE task_id = ?1 AND status = 'blocked'
                         )",
                        [task_id],
                        |row| row.get::<_, bool>(0),
                    )? {
                        "blocked"
                    } else {
                        "pending"
                    };
                    conn.execute(
                        "UPDATE tasks SET status = ?1, updated_at = CURRENT_TIMESTAMP
                         WHERE id = ?2 AND status NOT IN ('completed', 'cancelled')",
                        [next_status, task_id],
                    )?;
                }
            }
            Ok::<_, xpressclaw_core::error::Error>(())
        })
        .map_err(internal_error)?;
    let _ = sessions.refresh_status(&cancelled.session_id);
    Ok(Json(json!(cancelled)))
}

async fn interrupt_attempt(
    State(state): State<AppState>,
    Path((id, attempt_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    ensure_session(&state, &id)?;
    let attempt = SessionManager::new(state.db.clone())
        .get_attempt(&attempt_id)
        .map_err(not_found)?;
    if attempt.session_id != id {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "attempt does not belong to this session" })),
        ));
    }
    if let Some(task_id) = &attempt.task_id {
        TaskBoard::new(state.db.clone())
            .ensure_locally_managed(task_id)
            .map_err(bad_request)?;
    }
    let interrupted = state
        .interrupt_attempt(&attempt_id)
        .await
        .map_err(internal_error)?;
    Ok(Json(json!(interrupted)))
}

fn ensure_session(state: &AppState, id: &str) -> Result<(), (StatusCode, Json<Value>)> {
    let record = AgentRegistry::new(state.db.clone())
        .get(id)
        .map_err(not_found)?;
    let title = state
        .config()
        .agents
        .iter()
        .find(|agent| agent.name == id)
        .map(|agent| agent.context_label())
        .unwrap_or(record.name);
    SessionManager::new(state.db.clone())
        .ensure(id, Some(&title))
        .map_err(internal_error)?;
    Ok(())
}

fn concise_title(content: &str) -> String {
    let mut title: String = content.chars().take(72).collect();
    if content.chars().count() > 72 {
        title.push('…');
    }
    title
}

fn internal_error(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": error.to_string() })),
    )
}

fn bad_request(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": error.to_string() })),
    )
}

fn not_found(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": error.to_string() })),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use xpressclaw_core::config::{AgentConfig, Config};
    use xpressclaw_core::db::Database;
    use xpressclaw_core::tasks::board::TaskStatus;

    use super::*;

    #[test]
    fn upgrade_notice_requires_newer_version_precedence() {
        for (current, available, expected) in [
            ("2.1.1", "2.2.2", true),
            ("2.9.0", "2.10.0", true),
            ("2.2.2", "2.1.1", false),
            ("2.2.2", "2.2.2", false),
            ("2.2.2+old-image", "2.2.2+new-image", false),
            ("2.2.2-rc.1", "2.2.2", true),
            ("2.2.2", "2.2.2-rc.1", false),
            ("v2.1.1", "v2.2.2", true),
            ("", "2.2.2", false),
            ("2.1.1", "latest", false),
            ("custom", "2.2.2", false),
        ] {
            let update = RunnerUpdate::from_versions(current, available);
            assert_eq!(update.is_some(), expected, "{current} -> {available}");
        }
    }

    fn test_app_with_db() -> (Router, Arc<Database>) {
        let db = Arc::new(Database::open_memory().unwrap());
        AgentRegistry::new(db.clone())
            .ensure("builder", "codex")
            .unwrap();
        let mut config = Config::default();
        config.agents.push(AgentConfig {
            name: "builder".to_string(),
            backend: "codex".to_string(),
            ..Default::default()
        });
        let state = AppState::new(
            Arc::new(config),
            db.clone(),
            None,
            std::path::PathBuf::from("test.yaml"),
            true,
        );
        (
            Router::new().nest("/sessions", routes()).with_state(state),
            db,
        )
    }

    fn test_app() -> Router {
        test_app_with_db().0
    }

    #[tokio::test]
    async fn message_is_accepted_while_work_runs_in_background() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sessions/builder/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "content": "Implement the feature" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["queued"], true);
        assert!(value["attempt_id"].is_string());
        assert_eq!(value["task"]["context"]["session_mode"], "continue");
    }

    #[tokio::test]
    async fn message_can_request_a_fresh_native_conversation() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sessions/builder/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "content": "Try another approach", "new_session": true })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["task"]["context"]["session_mode"], "new");
    }

    #[tokio::test]
    async fn image_message_is_persisted_before_it_is_queued() {
        let (app, db) = test_app_with_db();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sessions/builder/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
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
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["task"]["title"], "Image attachment");
        let task_id = value["task"]["id"].as_str().unwrap();
        let messages = TaskConversation::new(db).get_messages(task_id).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].content.is_empty());
        assert_eq!(messages[0].attachments[0].name, "screen.png");
    }

    #[tokio::test]
    async fn interrupt_stops_only_the_waiting_attempt() {
        let (app, db) = test_app_with_db();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sessions/builder/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "content": "Long task" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let attempt_id = value["attempt_id"].as_str().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(attempt_id, "running", "Working", None, None)
            .unwrap();
        sessions
            .transition_attempt(
                attempt_id,
                "waiting_for_input",
                "Waiting for your answer",
                None,
                None,
            )
            .unwrap();
        let task_id = value["task"]["id"].as_str().unwrap();
        TaskBoard::new(db.clone())
            .update_status(task_id, "waiting_for_input", Some("builder"))
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/sessions/builder/attempts/{attempt_id}/interrupt"))
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["status"], "interrupted");
        let task_id = value["task_id"].as_str().unwrap();
        assert_eq!(
            TaskBoard::new(db.clone()).get(task_id).unwrap().status,
            TaskStatus::Pending
        );
        assert_eq!(TaskQueue::new(db).pending_count("builder").unwrap(), 0);
    }

    #[tokio::test]
    async fn cancelling_a_completed_attempt_preserves_completion_state() {
        let (app, db) = test_app_with_db();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sessions/builder/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "content": "Quick task" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let attempt_id = value["attempt_id"].as_str().unwrap().to_string();
        let task_id = value["task"]["id"].as_str().unwrap().to_string();

        let sessions = SessionManager::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let queue_id = sessions.get_attempt(&attempt_id).unwrap().queue_id.unwrap();
        sessions
            .transition_attempt(&attempt_id, "completed", "Done", Some("Done"), None)
            .unwrap();
        queue.complete(queue_id, "Done").unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task_id, "completed", Some("builder"))
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/sessions/builder/attempts/{attempt_id}/cancel"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(value["status"], "completed");
        assert_eq!(
            sessions.get_attempt(&attempt_id).unwrap().status,
            "completed"
        );
        let queue_item = queue.get(queue_id).unwrap();
        assert_eq!(queue_item.status, "completed");
        assert_eq!(queue_item.harness_response.as_deref(), Some("Done"));
        assert_eq!(
            TaskBoard::new(db).get(&task_id).unwrap().status,
            TaskStatus::Completed
        );
    }

    #[tokio::test]
    #[ignore = "requires Docker/Podman and XPRESSCLAW_RETENTION_TEST_IMAGE"]
    async fn readiness_and_prepare_reuse_retained_environment_without_pulling() {
        use futures_util::FutureExt;
        use xpressclaw_core::docker::manager::ContainerSpec;

        let Ok(image) = std::env::var("XPRESSCLAW_RETENTION_TEST_IMAGE") else {
            eprintln!("skipping retained readiness integration test; set XPRESSCLAW_RETENTION_TEST_IMAGE to run it");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_memory().unwrap());
        let agent_id = format!("readiness-{}", uuid::Uuid::new_v4());
        let mut agent = AgentConfig {
            name: agent_id.clone(),
            ..Default::default()
        };
        agent.runner.kind = "custom".into();
        // No registry is listening here. A redundant Prepare pull must fail.
        agent.runner.image = "127.0.0.1:1/runner:missing".into();
        agent.runner.command = vec!["node".into()];
        agent.runner.subscription_auth = false;
        agent.runner.workspace = Some(directory.path().display().to_string());
        let mut config = Config::default();
        config.agents.push(agent);
        AgentRegistry::new(db.clone())
            .ensure(&agent_id, "custom")
            .unwrap();
        let state = AppState::new(
            Arc::new(config.clone()),
            db.clone(),
            None,
            directory.path().join("config.yaml"),
            true,
        );
        let docker = Arc::new(
            DockerManager::connect_for_installation(&db.installation_id().unwrap())
                .await
                .unwrap(),
        );
        *state.docker.write().unwrap() = Some(docker.clone());
        let app = Router::new()
            .nest("/sessions", routes())
            .with_state(state.clone());
        async fn request(app: &Router, agent: &str, method: &str) -> Value {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(format!("/sessions/{agent}/readiness"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice(&body).unwrap()
        }
        let missing = request(&app, &agent_id, "GET").await;
        assert_eq!(missing["ready"], false);
        assert_eq!(missing["can_prepare"], true);
        let retained = docker
            .launch_project_attached(
                &agent_id,
                &ContainerSpec {
                    image,
                    expose_port: None,
                    cmd: Some(vec![
                        "node".into(),
                        "-e".into(),
                        "setInterval(()=>{},1000)".into(),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let engine = bollard::Docker::connect_with_defaults().unwrap();
        let result = std::panic::AssertUnwindSafe(async {
            let before = engine
                .inspect_container(&retained.info.container_id, None)
                .await
                .unwrap();
            for method in ["GET", "POST", "POST"] {
                let ready = request(&app, &agent_id, method).await;
                assert_eq!(ready["ready"], true, "{ready}");
                assert_eq!(ready["using_retained"], true);
                assert_eq!(ready["can_prepare"], false);
                assert_eq!(ready["runtime_image"].as_str(), before.image.as_deref());
                assert_eq!(ready["issues"], json!([]));
                assert!(ready["runner_update"].is_null());
            }
            // A retained custom image cannot satisfy a newly selected built-in
            // harness. Pulling another tag would not repair that environment.
            config.agents[0].runner.kind = "codex".into();
            config.agents[0].runner.image = String::new();
            state.apply_config(Arc::new(config), None);
            for method in ["GET", "POST"] {
                let incompatible = request(&app, &agent_id, method).await;
                assert_eq!(incompatible["ready"], false);
                assert_eq!(incompatible["can_prepare"], false);
                assert!(incompatible["issues"][0]
                    .as_str()
                    .unwrap()
                    .contains("retained environment"));
            }
            let after = engine
                .inspect_container(&retained.info.container_id, None)
                .await
                .unwrap();
            assert_eq!(before.id, after.id);
            assert_eq!(before.image, after.image);
            assert_eq!(
                before.state.as_ref().unwrap().started_at,
                after.state.as_ref().unwrap().started_at
            );
            assert_eq!(after.state.as_ref().unwrap().running, Some(true));
            let containers = docker.list().await.unwrap();
            assert_eq!(containers.len(), 1);
            assert_eq!(containers[0].container_id, retained.info.container_id);
        })
        .catch_unwind()
        .await;
        docker.remove_owned_workload(&agent_id).await.unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn readiness_describes_the_resolved_acp_agent() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .uri("/sessions/builder/readiness")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["protocol"], "acp");
        assert_eq!(value["kind"], "codex");
        assert_eq!(
            value["image"],
            default_native_runner_image("codex", ContainerEngineAccess::None).unwrap()
        );
        assert!(value["workspace_present"].as_bool().is_some());
        assert_eq!(value["presentation_artifacts"]["supported"], true);
        assert_eq!(value["presentation_artifacts"]["available"], false);
        assert!(value["presentation_artifacts"]["reason"]
            .as_str()
            .unwrap()
            .contains("does not include the pinned XpressClaw presentation runtime"));
        assert!(value["issues"].is_array());
    }

    #[tokio::test]
    async fn session_overview_defaults_to_summary_and_events_support_type_filter() {
        let (app, db) = test_app_with_db();
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("builder", Some("Builder")).unwrap();
        sessions
            .append_event(
                "builder",
                xpressclaw_core::sessions::NewEvent {
                    attempt_id: None,
                    task_id: None,
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "tool_call",
                    summary: "Ran rg",
                    payload: json!({ "output": "x".repeat(2048) }),
                },
            )
            .unwrap();
        sessions
            .append_event(
                "builder",
                xpressclaw_core::sessions::NewEvent {
                    attempt_id: None,
                    task_id: None,
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "available_commands",
                    summary: "Commands updated",
                    payload: json!({ "available_commands": [{ "name": "review" }] }),
                },
            )
            .unwrap();
        TaskBoard::new(db)
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Active work".to_string(),
                description: None,
                agent_id: Some("builder".to_string()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        let summary_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sessions/builder")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(summary_resp.status(), StatusCode::OK);
        let summary_bytes = summary_resp.into_body().collect().await.unwrap().to_bytes();
        let summary: Value = serde_json::from_slice(&summary_bytes).unwrap();
        assert_eq!(summary["active_task_count"], 1);
        assert_eq!(summary["recent_events"].as_array().unwrap().len(), 0);

        let detail_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sessions/builder?include_details=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(detail_resp.status(), StatusCode::OK);
        let detail_bytes = detail_resp.into_body().collect().await.unwrap().to_bytes();
        let detail: Value = serde_json::from_slice(&detail_bytes).unwrap();
        assert_eq!(detail["recent_events"].as_array().unwrap().len(), 2);

        let filtered_events = app
            .oneshot(
                Request::builder()
                    .uri("/sessions/builder/events?event_type=available_commands&limit=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(filtered_events.status(), StatusCode::OK);
        let events_bytes = filtered_events
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let events: Value = serde_json::from_slice(&events_bytes).unwrap();
        let events_arr = events.as_array().unwrap();
        assert_eq!(events_arr.len(), 1);
        assert_eq!(events_arr[0]["event_type"], "available_commands");
    }

    #[tokio::test]
    async fn session_get_endpoints_do_not_retrigger_ui_revisions_once_ensured() {
        let (app, db) = test_app_with_db();

        // First read ensures the logical session row once.
        let initial = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sessions/builder")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let baseline = db.ui_revisions();

        for uri in [
            "/sessions/builder",
            "/sessions/builder?include_details=true",
            "/sessions/builder/events",
            "/sessions/builder/attempts",
            "/sessions/builder/readiness",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "failed GET {uri}");
            assert_eq!(
                db.ui_revisions(),
                baseline,
                "GET {uri} must not bump UI revisions"
            );
        }
    }
}
