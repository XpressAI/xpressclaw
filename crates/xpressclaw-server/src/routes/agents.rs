use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use xpressclaw_core::acp::{is_builtin_runner_image_for_kind, latest_runner_image};
use xpressclaw_core::agents::registry::{AgentRecord, AgentRegistry};
use xpressclaw_core::config::{
    AgentConfig, AgentLlmConfig, BudgetConfig, HooksConfig, NativeRunnerConfig, RateLimitConfig,
    WakeOnConfig,
};
use xpressclaw_core::sessions::LogicalSession;
use xpressclaw_core::sessions::SessionManager;
use xpressclaw_core::workers::acp::AcpInterruptMode;
use xpressclaw_core::workers::native::{resolve_runner_kind, runner_image_compatible};

use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct StartRequest {
    // Reserved for future use (image override, etc.)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_agents))
        .route("/{id}", get(get_agent).delete(delete_agent))
        .route("/{id}/config", axum::routing::patch(update_agent_config))
        .route(
            "/{id}/runner-image/update",
            axum::routing::post(update_runner_image),
        )
        .route("/{id}/environment", get(environment_status))
        .route(
            "/{id}/environment/rebuild",
            axum::routing::post(rebuild_environment),
        )
        .route("/{id}/start", axum::routing::post(start_agent))
        .route("/{id}/stop", axum::routing::post(stop_agent))
        .route("/{id}/logs", get(raw_logs_removed))
}

/// Build the legacy `/agents` compatibility response from a logical session.
fn agent_json(
    record: &AgentRecord,
    config: &xpressclaw_core::config::Config,
    session: Option<&LogicalSession>,
) -> Value {
    let agent_cfg = config.agents.iter().find(|a| a.name == record.name);
    let status = session.map(|s| s.status.as_str()).unwrap_or("idle");
    json!({
        "id": record.id,
        "name": record.name,
        "title": agent_cfg.map(|config| config.context_label()).unwrap_or_else(|| record.name.clone()),
        "backend": record.backend,
        "project_id": record.project_id,
        "status": status,
        "desired_status": "available",
        "observed_status": "native",
        "container_id": Value::Null,
        "created_at": record.created_at,
        "started_at": record.started_at,
        "stopped_at": record.stopped_at,
        "error_message": record.error_message,
        "restart_count": record.restart_count,
        "config": agent_cfg.map(|c| json!({
            // For backward compat with frontend code that reads `model` at
            // the top level — same value as `llm.model`.
            "model": c.effective_model(),
            "llm": c.llm,
            "runner": c.runner,
            "tools": c.tools,
            "skills": c.skills,
            "volumes": c.volumes,
            "budget": c.budget,
            "rate_limit": c.rate_limit,
            "wake_on": c.wake_on,
            "idle_prompt": c.idle_prompt,
        })),
    })
}

async fn list_agents(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = AgentRegistry::new(state.db.clone());
    let agents = registry.list().map_err(internal_error)?;
    let config = state.config();

    let sessions = xpressclaw_core::sessions::SessionManager::new(state.db.clone());
    let mut result = Vec::new();
    for a in &agents {
        let title = config
            .agents
            .iter()
            .find(|cfg| cfg.name == a.name)
            .map(|cfg| cfg.context_label())
            .unwrap_or_else(|| a.name.clone());
        let session = sessions.ensure(&a.id, Some(&title)).ok();
        result.push(agent_json(a, &config, session.as_ref()));
    }
    Ok(Json(json!(result)))
}

async fn get_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = AgentRegistry::new(state.db.clone());
    let record = registry.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&e),
        _ => internal_error(e),
    })?;
    let config = state.config();
    let title = config
        .agents
        .iter()
        .find(|agent| agent.name == record.name)
        .map(|agent| agent.context_label())
        .unwrap_or_else(|| record.name.clone());
    let session = xpressclaw_core::sessions::SessionManager::new(state.db.clone())
        .ensure(&record.id, Some(&title))
        .ok();
    Ok(Json(agent_json(&record, &config, session.as_ref())))
}

async fn delete_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    // Match rebuild/Project deletion lock ordering and keep both boundaries
    // until the environment, configuration, and durable records are removed.
    let _config_guard = state.config_write_lock.lock().await;
    let registry = AgentRegistry::new(state.db.clone());
    let record = registry.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&e),
        _ => internal_error(e),
    })?;
    state
        .native_runtime_lifecycle
        .release_finished_workers(&state.db, &record.name)
        .map_err(internal_error)?;
    let _runtime_guards = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state.native_runtime_lifecycle.quiesce_agents(std::slice::from_ref(&record.name)),
    ).await.map_err(|_| environment_conflict(
        "The Agent runtime is busy. Stop active work or wait for environment recovery to finish, then retry deletion."
    ))?;
    let sessions = xpressclaw_core::sessions::SessionManager::new(state.db.clone());
    // Cleanup is not a paginated history view: an older active attempt may
    // still own a container even after thousands of newer completed attempts.
    let attempts = sessions
        .list_attempts(&id, None, -1)
        .map_err(internal_error)?;
    if let Some(docker) = state.docker().await {
        docker
            .ensure_project_removable(&record.name)
            .await
            .map_err(environment_conflict)?;
        for attempt in attempts.iter().filter(|attempt| {
            !matches!(
                attempt.status.as_str(),
                "completed" | "failed" | "cancelled" | "interrupted"
            )
        }) {
            docker
                .stop(&format!("attempt-{}", attempt.id))
                .await
                .map_err(environment_conflict)?;
        }
        // Project deletion is the explicit cleanup boundary for the retained
        // environment (and also removes a pre-ADR-025 legacy container).
        docker
            .remove_owned_workload(&record.name)
            .await
            .map_err(environment_conflict)?;
    }
    let old_config = state.config();
    let mut new_config = (*old_config).clone();
    new_config.agents.retain(|agent| agent.name != record.name);
    new_config
        .collaboration
        .authorized_agents
        .retain(|agent| agent != &record.name && agent != &record.id);
    // Persist the protected config mutation first. A write failure must not
    // delete the database record and leave an assignment that Settings can no
    // longer render or repair.
    new_config
        .save(&state.config_path)
        .map_err(internal_error)?;

    if let Err(error) = registry.delete_with_running_conversation_turns(&id, |turn_id| {
        state
            .turn_controls
            .request_interrupt(turn_id, AcpInterruptMode::Immediate);
        state.elicitations.cancel_attempt(turn_id);
    }) {
        return match old_config.save(&state.config_path) {
            Ok(()) => Err(internal_error(error)),
            Err(rollback_error) => Err(internal_error(format!(
                "failed to delete Agent ({error}) and failed to restore its configuration ({rollback_error})"
            ))),
        };
    }

    let new_config = std::sync::Arc::new(new_config);
    state.apply_config(new_config, state.llm_router());
    state
        .conversation_processes
        .retire_agent_everywhere(&id)
        .await;
    sessions.delete(&id).map_err(internal_error)?;

    Ok(StatusCode::NO_CONTENT)
}

/// Compatibility endpoint. Logical sessions are always available; worker
/// containers are created only after work is queued.
async fn start_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    _body: Option<Json<StartRequest>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = AgentRegistry::new(state.db.clone());
    // Validate agent exists
    registry.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&e),
        _ => internal_error(e),
    })?;

    let config = state.config();
    let record = registry.get(&id).map_err(internal_error)?;
    let session = xpressclaw_core::sessions::SessionManager::new(state.db.clone())
        .ensure(&record.id, Some(&record.name))
        .ok();
    Ok(Json(agent_json(&record, &config, session.as_ref())))
}

/// Compatibility endpoint. There is no persistent agent process to stop;
/// individual attempts are cancelled through the sessions API.
async fn stop_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = AgentRegistry::new(state.db.clone());
    let _record = registry.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&e),
        _ => internal_error(e),
    })?;

    let config = state.config();
    let record = registry.get(&id).map_err(internal_error)?;
    let session = xpressclaw_core::sessions::SessionManager::new(state.db.clone())
        .ensure(&record.id, Some(&record.name))
        .ok();
    Ok(Json(agent_json(&record, &config, session.as_ref())))
}

/// Update a built-in ACP harness. For harnesses that support the decoupled
/// shared runtime volume (`xpressclaw-harnesses`), installs the latest upstream
/// version directly into the shared volume, smoke-tests it, and recycles idle
/// ACP processes without deleting or rebuilding any container. Falls back to
/// pulling a new published image for non-live harnesses or when no base image
/// is present locally yet.
async fn update_runner_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = AgentRegistry::new(state.db.clone());
    let record = registry.get(&id).map_err(|error| match &error {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&error),
        _ => internal_error(error),
    })?;
    let docker = state.docker().await.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Docker or Podman is not available" })),
        )
    })?;

    let current_config = state.config();
    let current_agent = current_config
        .agents
        .iter()
        .find(|agent| agent.name == record.name)
        .ok_or_else(|| not_found(format!("Agent configuration not found: {}", record.name)))?;
    let kind = resolve_runner_kind(current_agent).map_err(bad_request)?;
    if !is_builtin_runner_image_for_kind(&current_agent.runner.image, &kind)
        && !current_agent.runner.image.trim().is_empty()
    {
        return Err(bad_request(
            "Only built-in XpressClaw harness images can be updated from the published registry",
        ));
    }

    if xpressclaw_core::harness_runtime::supports_live_update(&kind) {
        let image_hint =
            xpressclaw_core::workers::native::resolved_runner_image(&current_agent.runner, &kind)
                .ok();
        let retained_image = docker
            .retained_project_image(&record.name)
            .await
            .ok()
            .flatten();
        let has_local_base = retained_image.is_some()
            || match image_hint.as_deref() {
                Some(img) => docker.has_image(img).await,
                None => false,
            };
        if has_local_base {
            let installer_hint = retained_image.as_deref().or(image_hint.as_deref());
            let outcome = state
                .harness_runtime
                .install_or_update(&docker, &kind, None, installer_hint)
                .await
                .map_err(internal_error)?;
            let (retired_agents, busy_agents) =
                super::harnesses::retire_idle_agents_for_kind(&state, &kind).await;
            return Ok(Json(json!({
                "kind": outcome.kind,
                "image": current_agent.runner.image,
                "previous_version": outcome.previous_version,
                "version": outcome.version,
                "bundled_cli_version": outcome.bundled_cli_version,
                "changed": outcome.changed,
                "live_update": true,
                "rebuild_required": false,
                "environment_stopped": false,
                "environment_preserved": true,
                "installed_versions": outcome.installed_versions,
                "retired_agents": retired_agents,
                "busy_agents": busy_agents,
            })));
        }
    }

    let latest_image = latest_runner_image(&kind, current_agent.runner.container_engine)
        .ok_or_else(|| bad_request("The selected harness has no published XpressClaw image"))?;
    docker
        .pull_image(&latest_image)
        .await
        .map_err(internal_error)?;
    let host_image = current_agent.runner.container_engine
        == xpressclaw_core::config::ContainerEngineAccess::Host;
    if !runner_image_compatible(&docker, &latest_image, true, host_image, Some(&kind)).await {
        return Err(internal_error(format!(
            "The newest published {kind} image is incompatible with this XpressClaw version"
        )));
    }
    let image = docker
        .image_repo_digest(&latest_image)
        .await
        .map_err(internal_error)?;
    let version = docker
        .image_label(&latest_image, "io.xpressclaw.runner.version")
        .await;

    let changed =
        pin_downloaded_runner_image(&state, &record.name, &current_agent.runner, &kind, &image)
            .await?;

    Ok(Json(json!({
        "kind": kind,
        "image": image,
        "version": version,
        "changed": changed,
        "live_update": false,
        "rebuild_required": true,
        "environment_stopped": false,
        "environment_preserved": true,
    })))
}

async fn pin_downloaded_runner_image(
    state: &AppState,
    agent_name: &str,
    original_runner: &NativeRunnerConfig,
    kind: &str,
    image: &str,
) -> Result<bool, (StatusCode, Json<Value>)> {
    // Do not hold the global configuration lock during a registry download.
    // Merge into the latest config and refuse to overwrite a concurrent change
    // to this Agent's image or harness selection.
    let _config_guard = state.config_write_lock.lock().await;
    let current_config = state.config();
    let current_agent = current_config
        .agents
        .iter()
        .find(|agent| agent.name == agent_name)
        .ok_or_else(|| not_found(format!("Agent configuration not found: {}", agent_name)))?;
    if resolve_runner_kind(current_agent).map_err(bad_request)? != kind
        || current_agent.runner.kind != original_runner.kind
        || current_agent.runner.container_engine != original_runner.container_engine
        || (current_agent.runner.image != original_runner.image
            && current_agent.runner.image != image)
    {
        return Err(environment_conflict("Harness settings changed during the download. The image was downloaded; retry to select it for this Agent."));
    }
    let changed = current_agent.runner.image != image;
    if changed {
        let mut new_config = (*current_config).clone();
        let agent = new_config
            .agents
            .iter_mut()
            .find(|agent| agent.name == agent_name)
            .ok_or_else(|| not_found(format!("Agent configuration not found: {}", agent_name)))?;
        agent.runner.image = image.to_string();
        new_config
            .save(&state.config_path)
            .map_err(internal_error)?;
        let new_config = std::sync::Arc::new(new_config);
        let new_router = std::sync::Arc::new(
            xpressclaw_core::llm::router::LlmRouter::build_from_config(&new_config),
        );
        state.apply_config(new_config, Some(new_router));
    }

    Ok(changed)
}

async fn environment_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let record = AgentRegistry::new(state.db.clone())
        .get(&id)
        .map_err(not_found)?;
    let docker = state
        .docker()
        .await
        .ok_or_else(|| environment_conflict("Docker or Podman is not available"))?;
    let preserved = docker
        .preserved_project_environments(&record.name)
        .await
        .map_err(internal_error)?;
    Ok(Json(json!({ "preserved_environments": preserved })))
}

async fn enter_environment_maintenance(
    state: &AppState,
    agent: &str,
) -> Result<Vec<tokio::sync::OwnedRwLockWriteGuard<()>>, (StatusCode, Json<Value>)> {
    ensure_agent_has_no_active_work(state, agent)?;
    state
        .native_runtime_lifecycle
        .release_finished_workers(&state.db, agent)
        .map_err(internal_error)?;
    let guards = match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state
            .native_runtime_lifecycle
            .quiesce_agents(&[agent.to_string()]),
    )
    .await
    {
        Ok(guards) => guards,
        Err(_) => {
            ensure_agent_has_no_active_work(state, agent)?;
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "code": "runtime_busy",
                    "error": "No active work remains, but another environment operation is still finishing. Retry the rebuild shortly."
                })),
            ));
        }
    };
    // A dispatcher can claim work while maintenance waits for the real lease.
    ensure_agent_has_no_active_work(state, agent)?;
    Ok(guards)
}

#[derive(Deserialize)]
struct RebuildEnvironmentRequest {
    discard_installed_tools: bool,
}

fn environment_conflict(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": error.to_string()})),
    )
}

/// The only image/configuration update path that discards an existing
/// environment. The next queued turn creates it from the saved settings.
async fn rebuild_environment(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<RebuildEnvironmentRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !request.discard_installed_tools {
        return Err(bad_request(
            "Confirm that rebuilding discards installed tools and files outside mounted folders",
        ));
    }
    let _config_guard = state.config_write_lock.lock().await;
    let record = AgentRegistry::new(state.db.clone())
        .get(&id)
        .map_err(|error| match &error {
            xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&error),
            _ => internal_error(error),
        })?;
    let _runtime_guards = enter_environment_maintenance(&state, &record.name).await?;
    let docker = state.docker().await.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"Docker or Podman is not available"})),
        )
    })?;
    // Stopped helper containers keep an archived parent instead of preventing
    // a rebuild. Running helpers are reported by name before any changes.
    let preserved = docker
        .rebuild_project_environment(&record.name)
        .await
        .map_err(environment_conflict)?;
    state
        .conversation_processes
        .retire_agent_everywhere(&record.name)
        .await;
    SessionManager::new(state.db.clone())
        .invalidate_native_sessions(&record.id)
        .map_err(internal_error)?;
    Ok(Json(
        json!({"rebuilt": true, "preserved_environments": preserved}),
    ))
}

fn ensure_agent_has_no_active_work(
    state: &AppState,
    agent_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let blockers = state
        .db
        .with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT 'Task: ' || COALESCE(t.title, a.id) FROM work_attempts a
             LEFT JOIN tasks t ON t.id=a.task_id WHERE a.session_id=?1
             AND a.status NOT IN ('queued','completed','failed','cancelled','interrupted')
             UNION SELECT CASE WHEN a.status IN ('completed','failed','cancelled','interrupted')
                 THEN 'Task worker finishing: ' ELSE 'Task: ' END || COALESCE(t.title, CAST(q.id AS TEXT))
             FROM task_queue q LEFT JOIN tasks t ON t.id=q.task_id
             LEFT JOIN work_attempts a ON a.id=q.attempt_id
             WHERE q.agent_id=?1 AND q.status='running'
             UNION SELECT 'Conversation: ' || COALESCE(c.title, r.conversation_id)
             FROM conversation_turns r LEFT JOIN conversations c ON c.id=r.conversation_id
             WHERE r.agent_id=?1 AND r.status='running'",
            )?;
            let rows = statement.query_map([agent_id], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
        })
        .map_err(internal_error)?;
    if blockers.is_empty() {
        Ok(())
    } else {
        Err((
            StatusCode::CONFLICT,
            Json(json!({
                "code": "active_work", "blockers": blockers,
                "error": format!("Wait for or stop this Agent's work before rebuilding: {}", blockers.join("; "))
            })),
        ))
    }
}

#[derive(Debug, Deserialize)]
struct UpdateAgentConfigRequest {
    model: Option<String>,
    llm: Option<AgentLlmConfig>,
    runner: Option<NativeRunnerConfig>,
    tools: Option<Vec<String>>,
    skills: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    budget: Option<BudgetConfig>,
    rate_limit: Option<RateLimitConfig>,
    wake_on: Option<Vec<WakeOnConfig>>,
    hooks: Option<HooksConfig>,
    idle_prompt: Option<String>,
}

/// Update an agent's configuration in the YAML config file and reload.
async fn update_agent_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateAgentConfigRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _config_guard = state.config_write_lock.lock().await;
    let registry = AgentRegistry::new(state.db.clone());
    let record = registry.get(&id).map_err(|e| match &e {
        xpressclaw_core::error::Error::AgentNotFound { .. } => not_found(&e),
        _ => internal_error(e),
    })?;

    let old_config = state.config();
    let mut new_agents = old_config.agents.clone();

    // Find or create the agent config entry
    let agent_idx = new_agents.iter().position(|a| a.name == record.name);
    let agent = if let Some(idx) = agent_idx {
        &mut new_agents[idx]
    } else {
        new_agents.push(AgentConfig {
            name: record.name.clone(),
            backend: record.backend.clone(),
            ..Default::default()
        });
        new_agents.last_mut().unwrap()
    };

    // Model lives on llm.model now. If the request supplies a top-level
    // `model`, write it into llm.model — creating the AgentLlmConfig if
    // missing, so the field never gets silently dropped.
    if let Some(model) = req.model {
        let normalized = if model.is_empty() { None } else { Some(model) };
        let llm = agent.llm.get_or_insert_with(AgentLlmConfig::default);
        llm.model = normalized;
        // Drop the legacy top-level field if it was populated by an old YAML.
        agent.model = None;
    }
    if let Some(llm) = req.llm {
        // Empty provider means clear the per-agent config entirely (the agent
        // will then have no binding and the router will return a clear error
        // rather than silently routing somewhere).
        if llm.provider.as_deref().is_some_and(|p| !p.is_empty()) {
            agent.llm = Some(llm);
        } else {
            agent.llm = None;
        }
    }
    if let Some(runner) = req.runner {
        runner
            .validate_memory_limit()
            .map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))))?;
        agent.runner = runner;
    }
    if let Some(mut tools) = req.tools {
        // Ensure shell + filesystem are always present
        for default_tool in ["filesystem", "shell"] {
            if !tools.iter().any(|t| t == default_tool) {
                tools.insert(0, default_tool.to_string());
            }
        }
        agent.tools = tools;
    }
    if let Some(skills) = req.skills {
        agent.skills = skills;
    }
    if let Some(volumes) = req.volumes {
        agent.volumes = volumes;
    }
    if let Some(budget) = req.budget {
        agent.budget = Some(budget);
    }
    if let Some(rate_limit) = req.rate_limit {
        agent.rate_limit = Some(rate_limit);
    }
    if let Some(wake_on) = req.wake_on {
        agent.wake_on = wake_on;
    }
    if let Some(hooks) = req.hooks {
        agent.hooks = hooks;
    }
    if let Some(idle_prompt) = req.idle_prompt {
        agent.idle_prompt = if idle_prompt.is_empty() {
            None
        } else {
            Some(idle_prompt)
        };
    }

    let needs_restart = false;

    // Save updated config — preserve all top-level fields
    let new_config = xpressclaw_core::config::Config {
        agents: new_agents,
        instance: old_config.instance.clone(),
        collaboration: old_config.collaboration.clone(),
        proxy: old_config.proxy.clone(),
        llm: old_config.llm.clone(),
        mcp_servers: old_config.mcp_servers.clone(),
        system: old_config.system.clone(),
        tools: old_config.tools.clone(),
        tool_policies: old_config.tool_policies.clone(),
        memory: old_config.memory.clone(),
    };
    new_config
        .save(&state.config_path)
        .map_err(internal_error)?;

    // Rebuild the LLM router so changes to the agent's llm config take
    // effect immediately. Reusing the old router would silently keep the
    // pre-edit binding live until the next server restart.
    let new_config = std::sync::Arc::new(new_config);
    let new_router = std::sync::Arc::new(
        xpressclaw_core::llm::router::LlmRouter::build_from_config(&new_config),
    );
    state.apply_config(new_config.clone(), Some(new_router));

    // Find the updated agent config to return
    let updated = new_config
        .agents
        .iter()
        .find(|a| a.name == record.name)
        .cloned()
        .unwrap_or_default();

    Ok(Json(json!({
        "agent": {
            "name": updated.name,
            "title": updated.context_label(),
            "backend": updated.backend,
            "model": updated.effective_model(),
            "llm": updated.llm.as_ref().map(|l| json!({
                "provider": l.provider,
                "model": l.model,
                "has_api_key": l.api_key.is_some(),
                "base_url": l.base_url,
            })),
            "runner": updated.runner,
            "tools": updated.tools,
            "volumes": updated.volumes,
            "budget": updated.budget.as_ref().map(|b| json!({
                "daily": b.daily, "monthly": b.monthly, "per_task": b.per_task,
                "on_exceeded": serde_json::to_value(&b.on_exceeded).unwrap_or(json!("pause")),
                "fallback_model": b.fallback_model,
                "warn_at_percent": b.warn_at_percent,
            })),
            "rate_limit": updated.rate_limit.as_ref().map(|r| json!({
                "requests_per_minute": r.requests_per_minute,
                "tokens_per_minute": r.tokens_per_minute,
                "concurrent_requests": r.concurrent_requests,
            })),
            "wake_on": updated.wake_on.iter().map(|w| json!({
                "schedule": w.schedule, "event": w.event, "condition": w.condition,
            })).collect::<Vec<_>>(),
            "hooks": {
                "before_message": updated.hooks.before_message,
                "after_message": updated.hooks.after_message,
            },
            "idle_prompt": updated.idle_prompt,
        },
        "needs_restart": needs_restart,
    })))
}

async fn raw_logs_removed() -> (StatusCode, Json<Value>) {
    (
        StatusCode::GONE,
        Json(json!({
            "error": "raw terminal logs were replaced by structured session events and artifacts"
        })),
    )
}

fn internal_error(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": e.to_string() })),
    )
}

fn not_found(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": e.to_string() })),
    )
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

    use super::*;

    fn test_app() -> (Router, Arc<Database>) {
        let db = Arc::new(Database::open_memory().unwrap());
        let config = Arc::new(Config::load_default().unwrap());
        let state = AppState::new(
            config,
            db.clone(),
            None,
            std::path::PathBuf::from("test.yaml"),
            true,
        );

        (
            Router::new().nest("/agents", routes()).with_state(state),
            db,
        )
    }

    async fn body_json(body: Body) -> Value {
        let bytes = body.collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn rebuild_requires_explicit_acknowledgement_before_engine_access() {
        let (app, _) = test_app();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agents/atlas/environment/rebuild")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"discard_installed_tools":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(response.into_body()).await["error"]
            .as_str()
            .unwrap()
            .contains("Confirm"));
    }

    #[tokio::test]
    async fn rebuild_refuses_an_active_attempt_without_changing_it() {
        use xpressclaw_core::tasks::{
            board::{CreateTask, TaskBoard},
            queue::TaskQueue,
        };
        let (app, db) = test_app();
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", None).unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "active work".into(),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let item = queue.enqueue(&task.id, "atlas").unwrap();
        let attempt = sessions
            .get_attempt(item.attempt_id.as_deref().unwrap())
            .unwrap();
        sessions
            .transition_attempt(&attempt.id, "preparing", "Preparing", None, None)
            .unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agents/atlas/environment/rebuild")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"discard_installed_tools":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response.into_body()).await;
        assert_eq!(body["code"], "active_work");
        assert!(body["error"].as_str().unwrap().contains("active work"));
        assert_eq!(
            sessions.get_attempt(&attempt.id).unwrap().status,
            "preparing"
        );
    }

    #[tokio::test]
    async fn downloaded_image_can_be_selected_during_work_without_overwriting_concurrent_settings()
    {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        let db = Arc::new(Database::open_memory().unwrap());
        let mut config = Config::default();
        let mut agent = AgentConfig {
            name: "atlas".into(),
            backend: "codex".into(),
            ..Default::default()
        };
        agent.runner.kind = "codex".into();
        agent.runner.image = "old-image".into();
        let original = agent.runner.clone();
        agent
            .runner
            .environment
            .insert("CONCURRENT_SETTING".into(), "keep".into());
        config.agents.push(agent);
        config.save(&path).unwrap();
        let state = AppState::new(Arc::new(config), db.clone(), None, path.clone(), true);
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        SessionManager::new(db.clone())
            .ensure("atlas", None)
            .unwrap();
        db.with_conn(|conn| conn.execute("INSERT INTO work_attempts(id,session_id,runner,status) VALUES ('attempt','atlas','codex','running')", [])).unwrap();
        let _busy = state
            .native_runtime_lifecycle
            .quiesce_agents(&["atlas".into()])
            .await;
        assert!(ensure_agent_has_no_active_work(&state, "atlas").is_err());
        assert!(pin_downloaded_runner_image(
            &state,
            "atlas",
            &original,
            "codex",
            "downloaded-image"
        )
        .await
        .unwrap());
        assert_eq!(state.config().agents[0].runner.image, "downloaded-image");
        assert_eq!(
            state.config().agents[0].runner.environment["CONCURRENT_SETTING"],
            "keep"
        );
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt("attempt")
                .unwrap()
                .status,
            "running"
        );
        let saved = std::fs::read(&path).unwrap();
        assert!(pin_downloaded_runner_image(
            &state,
            "atlas",
            &original,
            "codex",
            "another-download"
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
    }

    #[tokio::test]
    async fn maintenance_reports_runtime_contention_without_inventing_active_work() {
        let state = AppState::new(
            Arc::new(Config::default()),
            Arc::new(Database::open_memory().unwrap()),
            None,
            "test.yaml".into(),
            true,
        );
        let held = state
            .native_runtime_lifecycle
            .quiesce_agents(&["atlas".into()])
            .await;
        let error = enter_environment_maintenance(&state, "atlas")
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(error.1["code"], "runtime_busy");
        drop(held);
        assert!(enter_environment_maintenance(&state, "atlas").await.is_ok());
    }

    #[test]
    fn environment_maintenance_allows_queued_work_but_preserves_running_leases() {
        let db = Arc::new(Database::open_memory().unwrap());
        let state = AppState::new(
            Arc::new(Config::default()),
            db.clone(),
            None,
            "test.yaml".into(),
            true,
        );
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        SessionManager::new(db.clone())
            .ensure("atlas", None)
            .unwrap();
        db.with_conn(|conn| {
            conn.execute("INSERT INTO work_attempts (id, session_id, runner, status) VALUES ('attempt', 'atlas', 'codex', 'queued')", [])?;
            conn.execute("INSERT INTO conversations (id,title) VALUES ('chat','Queued chat')", [])?;
            conn.execute("INSERT INTO conversation_turns (id,conversation_id,agent_id,status) VALUES ('turn','chat','atlas','queued')", [])?;
            Ok::<_, xpressclaw_core::error::Error>(())
        }).unwrap();
        assert!(ensure_agent_has_no_active_work(&state, "atlas").is_ok());
        for status in ["preparing", "running", "waiting_for_input", "review"] {
            db.with_conn(|conn| conn.execute("UPDATE work_attempts SET status=?1", [status]))
                .unwrap();
            assert!(
                ensure_agent_has_no_active_work(&state, "atlas").is_err(),
                "{status}"
            );
        }
        db.with_conn(|conn| conn.execute("UPDATE work_attempts SET status='failed'", []))
            .unwrap();
        assert!(ensure_agent_has_no_active_work(&state, "atlas").is_ok());
        db.with_conn(|conn| conn.execute("UPDATE conversation_turns SET status='running'", []))
            .unwrap();
        assert!(ensure_agent_has_no_active_work(&state, "atlas").is_err());
        db.with_conn(|conn| conn.execute("UPDATE conversation_turns SET status='failed'", []))
            .unwrap();
        db.with_conn(|conn| {
            conn.execute("INSERT INTO tasks (id,title) VALUES ('task','Failed task')", [])?;
            conn.execute("INSERT INTO task_queue (task_id,agent_id,status,attempt_id) VALUES ('task','atlas','running','attempt')", [])?;
            Ok::<_, xpressclaw_core::error::Error>(())
        }).unwrap();
        assert!(ensure_agent_has_no_active_work(&state, "atlas").is_err());
    }

    /// Exercise the HTTP lifecycle against the engine, including writable-layer
    /// loss and a legacy attempt that cannot be removed. Only isolated fixtures
    /// belonging to this test installation are mutated.
    #[tokio::test]
    #[ignore = "requires Docker/Podman and XPRESSCLAW_RETENTION_TEST_IMAGE"]
    async fn rebuild_and_delete_preserve_session_and_container_boundaries() {
        use bollard::{
            container::{Config as EngineConfig, CreateContainerOptions, RemoveContainerOptions},
            models::HostConfig,
            Docker,
        };
        use futures_util::FutureExt;
        use xpressclaw_core::docker::manager::{ContainerSpec, DockerManager};

        let Ok(image) = std::env::var("XPRESSCLAW_RETENTION_TEST_IMAGE") else {
            eprintln!("skipping Agent environment lifecycle integration test; set XPRESSCLAW_RETENTION_TEST_IMAGE to the built fixture image to run it");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.yaml");
        let agent = format!("retention-routes-{}", uuid::Uuid::new_v4());
        let other = format!("other-{agent}");
        let attempt_id = format!("work-{agent}");
        let legacy_id = format!("attempt-{attempt_id}");
        let child_name = format!("child-{agent}");
        let db = Arc::new(Database::open_memory().unwrap());
        let mut config = Config::default();
        for name in [&agent, &other] {
            config.agents.push(AgentConfig {
                name: name.clone(),
                ..Default::default()
            });
            AgentRegistry::new(db.clone())
                .ensure(name, "codex")
                .unwrap();
            SessionManager::new(db.clone()).ensure(name, None).unwrap();
            db.with_conn(|conn| {
                conn.execute("INSERT INTO work_attempts (id, session_id, runner, status, native_session_id, result) VALUES (?1,?2,'codex','completed','native-task','saved result')", [&format!("work-{name}"), name])?;
                conn.execute("INSERT INTO conversations (id,title) VALUES (?1,'preserved conversation')", [name])?;
                conn.execute("INSERT INTO conversation_agent_sessions (conversation_id,agent_id,native_session_id) VALUES (?1,?1,'native-chat')", [name])?;
                Ok::<_, xpressclaw_core::error::Error>(())
            }).unwrap();
        }
        config.save(&config_path).unwrap();
        let state = AppState::new(
            Arc::new(config),
            db.clone(),
            None,
            config_path.clone(),
            true,
        );
        let docker = Arc::new(
            DockerManager::connect_for_installation(&db.installation_id().unwrap())
                .await
                .unwrap(),
        );
        *state.docker.write().unwrap() = Some(docker.clone());
        let app = Router::new()
            .nest("/agents", routes())
            .with_state(state.clone());
        let engine = Docker::connect_with_defaults().unwrap();
        let spec = ContainerSpec {
            image: image.clone(),
            expose_port: None,
            cmd: Some(vec![
                "node".into(),
                "-e".into(),
                "setInterval(()=>{},1000)".into(),
            ]),
            ..Default::default()
        };
        let retained = docker.launch_project_attached(&agent, &spec).await.unwrap();
        let result = std::panic::AssertUnwindSafe(async {
            async fn child(engine: &Docker, name: &str, image: &str, parent: &str) {
                let child = engine.create_container(Some(CreateContainerOptions { name, platform: None }), EngineConfig {
                    image: Some(image), cmd: Some(vec!["node", "-e", "setInterval(()=>{},1000)"]),
                    host_config: Some(HostConfig { network_mode: Some(format!("container:{parent}")), ..Default::default() }), ..Default::default()
                }).await.unwrap();
                engine.start_container::<String>(&child.id,None).await.unwrap();
            }
            async fn request(app: &Router, agent: &str, rebuild: bool) -> axum::response::Response {
                let request = if rebuild {
                    Request::builder().method("POST").uri(format!("/agents/{agent}/environment/rebuild"))
                        .header("content-type", "application/json").body(Body::from(r#"{"discard_installed_tools":true}"#)).unwrap()
                } else {
                    Request::builder().method("DELETE").uri(format!("/agents/{agent}")).body(Body::empty()).unwrap()
                };
                app.clone().oneshot(request).await.unwrap()
            }
            fn native_ids(db: &Arc<Database>, agent: &str) -> (Option<String>, Option<String>) {
                db.with_conn(|conn| (
                    conn.query_row("SELECT native_session_id FROM work_attempts WHERE session_id=?1", [agent], |row| row.get(0)).unwrap(),
                    conn.query_row("SELECT native_session_id FROM conversation_agent_sessions WHERE agent_id=?1", [agent], |row| row.get(0)).unwrap(),
                ))
            }

            child(&engine, &child_name, &image, &retained.info.container_id).await;
            let blocked = request(&app, &agent, true).await;
            assert_eq!(blocked.status(), StatusCode::CONFLICT);
            assert_eq!(native_ids(&db,&agent), (Some("native-task".into()),Some("native-chat".into())));
            assert!(docker.is_container_running(&retained.info.container_id).await);
            engine.stop_container(&child_name, Some(bollard::container::StopContainerOptions { t: 1 })).await.unwrap();

            let rebuilt = request(&app, &agent, true).await;
            assert_eq!(rebuilt.status(), StatusCode::OK);
            let saved = body_json(rebuilt.into_body()).await;
            assert_eq!(saved["preserved_environments"][0]["container_id"], retained.info.container_id);
            assert_eq!(saved["preserved_environments"][0]["dependents"][0], child_name);
            let inventory = app.clone().oneshot(Request::builder().uri(format!("/agents/{agent}/environment")).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(body_json(inventory.into_body()).await["preserved_environments"], saved["preserved_environments"]);
            assert!(engine.inspect_container(&child_name, None).await.is_ok());
            engine.remove_container(&child_name,Some(RemoveContainerOptions{force:true,..Default::default()})).await.unwrap();
            assert_eq!(native_ids(&db,&agent), (None,None));
            assert_eq!(native_ids(&db,&other), (Some("native-task".into()),Some("native-chat".into())));
            let attempt = SessionManager::new(db.clone()).get_attempt(&attempt_id).unwrap();
            assert_eq!(attempt.result.as_deref(),Some("saved result"));
            assert_eq!(attempt.status,"completed");
            assert!(!docker.is_container_running(&retained.info.container_id).await);

            let retained = docker.launch_project_attached(&agent, &spec).await.unwrap();
            let legacy = docker.launch(&legacy_id,&spec).await.unwrap();
            db.with_conn(|conn| {
                conn.execute("UPDATE work_attempts SET status='running',container_id=?1,created_at='2000-01-01' WHERE id=?2", [&legacy.container_id,&attempt_id])?;
                conn.execute("WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<1001)
                    INSERT INTO work_attempts(id,session_id,runner,status)
                    SELECT ?1 || '-history-' || n,?1,'codex','completed' FROM history", [&agent])?;
                Ok::<_, xpressclaw_core::error::Error>(())
            }).unwrap();
            child(&engine, &child_name, &image, &legacy.container_id).await;
            let saved_config = std::fs::read(&config_path).unwrap();
            let blocked = request(&app, &agent, false).await;
            assert_eq!(blocked.status(), StatusCode::CONFLICT);
            assert!(body_json(blocked.into_body()).await["error"].as_str().unwrap().contains(&child_name));
            assert!(AgentRegistry::new(db.clone()).get(&agent).is_ok());
            assert_eq!(std::fs::read(&config_path).unwrap(),saved_config);
            assert!(state.config().agents.iter().any(|record| record.name==agent));
            assert_eq!(SessionManager::new(db.clone()).get_attempt(&attempt_id).unwrap().status,"running");
            assert!(docker.is_container_running(&retained.info.container_id).await);
            assert!(docker.is_container_running(&legacy.container_id).await);
            assert!(docker.is_container_running(&child_name).await);

            engine.remove_container(&child_name,Some(RemoveContainerOptions{force:true,..Default::default()})).await.unwrap();
            // Queued work has no legacy container yet. Its absence must not
            // prevent retrying deletion after the dependency is repaired.
            db.with_conn(|conn| conn.execute("INSERT INTO work_attempts (id,session_id,runner,status) VALUES (?1,?2,'codex','queued')", [&format!("queued-{agent}"),&agent])).unwrap();
            // Deletion must wait across the recovery rename/create boundary,
            // then remove the replacement too before deleting the Agent row.
            let recovery = state.native_runtime_lifecycle.quiesce_agents(std::slice::from_ref(&agent)).await;
            let deleting_app = app.clone();
            let deleting_agent = agent.clone();
            let mut deletion = tokio::spawn(async move { request(&deleting_app, &deleting_agent, false).await });
            assert!(tokio::time::timeout(std::time::Duration::from_millis(50), &mut deletion).await.is_err());
            assert!(AgentRegistry::new(db.clone()).get(&agent).is_ok());
            assert!(docker.is_container_running(&retained.info.container_id).await);
            let changed = ContainerSpec { environment: vec!["RECOVERED=yes".into()], ..spec.clone() };
            docker.recover_project_configuration(&agent, &changed).await.unwrap();
            docker.finish_project_recovery(&agent).await.unwrap();
            let replacement = docker.launch_project_attached(&agent, &changed).await.unwrap();
            // A busy operation can outlast the bounded HTTP wait. It must
            // leave both the Agent and its replacement intact for retry.
            let blocked = deletion.await.unwrap();
            assert_eq!(blocked.status(), StatusCode::CONFLICT);
            assert!(AgentRegistry::new(db.clone()).get(&agent).is_ok());
            assert!(docker.is_container_running(&replacement.info.container_id).await);
            drop(recovery);
            let deleted = request(&app, &agent, false).await;
            assert_eq!(deleted.status(),StatusCode::NO_CONTENT);
            assert!(AgentRegistry::new(db.clone()).get(&agent).is_err());
            assert!(!docker.is_container_running(&retained.info.container_id).await);
            assert!(!docker.is_container_running(&legacy.container_id).await);
            assert!(matches!(engine.inspect_container(&replacement.info.container_id, None).await, Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. })));
        }).catch_unwind().await;
        let _ = engine
            .remove_container(
                &child_name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        docker.remove_owned_workload(&legacy_id).await.unwrap();
        docker.remove_owned_workload(&agent).await.unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn test_list_agents() {
        let (app, db) = test_app();
        let registry = AgentRegistry::new(db);
        registry.ensure("atlas", "generic").unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agents")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert!(!body.as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_get_agent() {
        let (app, db) = test_app();
        let registry = AgentRegistry::new(db);
        registry.ensure("atlas", "generic").unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agents/atlas")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["id"], "atlas");
        assert_eq!(body["status"], "idle");
    }

    #[tokio::test]
    async fn test_get_not_found() {
        let (app, _) = test_app();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agents/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_delete_agent() {
        let (app, db) = test_app();
        let registry = AgentRegistry::new(db);
        registry.ensure("atlas", "generic").unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/agents/atlas")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agents/atlas")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// Helper: create a test app with a real config file path for update tests.
    fn test_app_with_config() -> (Router, std::path::PathBuf) {
        let config_path = std::env::temp_dir().join(format!(
            "test-xpressclaw-agent-{}.yaml",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Database::open_memory().unwrap());
        // Create a config with a test session
        let mut config = Config::load_default().unwrap();
        config.agents.push(AgentConfig {
            name: "atlas".to_string(),
            backend: "generic".to_string(),
            ..Default::default()
        });
        config.save(&config_path).unwrap();
        let config = Arc::new(config);
        // Register agent in DB
        let registry = AgentRegistry::new(db.clone());
        registry.ensure("atlas", "generic").unwrap();
        let state = AppState::new(config, db, None, config_path.clone(), true);
        let app = Router::new().nest("/agents", routes()).with_state(state);
        (app, config_path)
    }

    #[tokio::test]
    async fn deleting_an_agent_removes_its_collaboration_assignment() {
        let config_path = std::env::temp_dir().join(format!(
            "test-xpressclaw-agent-collaboration-{}.yaml",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Database::open_memory().unwrap());
        let mut config = Config::default();
        config.agents.push(AgentConfig {
            name: "atlas".to_string(),
            backend: "generic".to_string(),
            ..Default::default()
        });
        config.collaboration.enabled = true;
        config.collaboration.authorized_agents = vec!["atlas".to_string()];
        config.save(&config_path).unwrap();
        AgentRegistry::new(db.clone())
            .ensure("atlas", "generic")
            .unwrap();
        let state = AppState::new(Arc::new(config), db, None, config_path.clone(), true);
        let app = Router::new()
            .nest("/agents", routes())
            .nest(
                "/settings/collaboration",
                crate::routes::settings_collaboration::routes(),
            )
            .with_state(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/agents/atlas")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let saved = Config::load(&config_path).unwrap();
        assert!(!saved.agents.iter().any(|agent| agent.name == "atlas"));
        assert!(saved.collaboration.authorized_agents.is_empty());
        saved.collaboration.validate().unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/settings/collaboration")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&saved.collaboration).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = std::fs::remove_file(config_path);
    }

    #[tokio::test]
    async fn test_update_config_budget() {
        let (app, config_path) = test_app_with_config();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "budget": {
                                "daily": "$10.00",
                                "monthly": "$200.00",
                                "per_task": null,
                                "on_exceeded": "alert",
                                "fallback_model": "local",
                                "warn_at_percent": 90
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["agent"]["budget"]["daily"], "$10.00");
        assert_eq!(body["agent"]["budget"]["on_exceeded"], "alert");
        assert_eq!(body["agent"]["budget"]["warn_at_percent"], 90);

        // Verify persisted to YAML
        let config = Config::load(&config_path).unwrap();
        let agent = config.agents.iter().find(|a| a.name == "atlas").unwrap();
        let budget = agent.budget.as_ref().unwrap();
        assert_eq!(budget.daily.as_deref(), Some("$10.00"));
        assert_eq!(budget.warn_at_percent, 90);

        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn test_update_config_rate_limit() {
        let (app, config_path) = test_app_with_config();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "rate_limit": {
                                "requests_per_minute": 30,
                                "tokens_per_minute": 50000,
                                "concurrent_requests": 2
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["agent"]["rate_limit"]["requests_per_minute"], 30);
        assert_eq!(body["agent"]["rate_limit"]["concurrent_requests"], 2);

        let config = Config::load(&config_path).unwrap();
        let agent = config.agents.iter().find(|a| a.name == "atlas").unwrap();
        let rl = agent.rate_limit.as_ref().unwrap();
        assert_eq!(rl.requests_per_minute, 30);

        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn test_update_config_wake_on_and_hooks() {
        let (app, config_path) = test_app_with_config();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "wake_on": [
                                {"schedule": "every 30 minutes", "event": null, "condition": null},
                                {"schedule": null, "event": "user.message", "condition": null}
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        let wake_on = body["agent"]["wake_on"].as_array().unwrap();
        assert_eq!(wake_on.len(), 2);
        assert_eq!(wake_on[0]["schedule"], "every 30 minutes");
        assert_eq!(wake_on[1]["event"], "user.message");

        let hooks = &body["agent"]["hooks"];
        assert!(hooks["before_message"].as_array().unwrap().is_empty());
        assert!(hooks["after_message"].as_array().unwrap().is_empty());

        // Verify YAML persistence
        let config = Config::load(&config_path).unwrap();
        let agent = config.agents.iter().find(|a| a.name == "atlas").unwrap();
        assert_eq!(agent.wake_on.len(), 2);
        assert!(agent.hooks.before_message.is_empty());
        assert!(agent.hooks.after_message.is_empty());

        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn test_update_config_preserves_unmodified_fields() {
        let (app, config_path) = test_app_with_config();

        // First: set budget
        app.clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "budget": {
                                "daily": "$5.00",
                                "on_exceeded": "pause",
                                "fallback_model": "local",
                                "warn_at_percent": 80
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Second: update only mounts — budget should be preserved
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "volumes": ["/tmp:/tmp:ro"] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["agent"]["volumes"][0], "/tmp:/tmp:ro");
        // Budget should still be there
        assert_eq!(body["agent"]["budget"]["daily"], "$5.00");

        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn test_stop_already_stopped() {
        let (app, db) = test_app();
        let registry = AgentRegistry::new(db);
        registry.ensure("atlas", "generic").unwrap();

        // Stop already-stopped agent — idempotent, returns 200
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agents/atlas/stop")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn agent_get_endpoints_do_not_retrigger_ui_revisions_once_ensured() {
        let (app, db) = test_app();
        let registry = AgentRegistry::new(db.clone());
        registry.ensure("atlas", "generic").unwrap();

        let warmup = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agents")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(warmup.status(), StatusCode::OK);
        let baseline = db.ui_revisions();

        for uri in ["/agents", "/agents/atlas"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                db.ui_revisions(),
                baseline,
                "GET {uri} must not bump UI revisions"
            );
        }
    }

    #[tokio::test]
    async fn update_agent_config_persists_and_validates_memory_limit_mb() {
        let config_path = std::env::temp_dir().join(format!(
            "test-xpressclaw-memory-limit-{}.yaml",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::remove_file(&config_path);

        let db = Arc::new(Database::open_memory().unwrap());
        let registry = AgentRegistry::new(db.clone());
        registry.ensure("atlas", "codex").unwrap();

        let mut config = Config::load_default().unwrap();
        config.agents.push(AgentConfig {
            name: "atlas".into(),
            backend: "codex".into(),
            runner: NativeRunnerConfig {
                kind: "codex".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let state = AppState::new(Arc::new(config), db, None, config_path.clone(), false);
        let app = Router::new().nest("/agents", routes()).with_state(state);

        // Valid custom memory limit (8 GiB)
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runner": {
                                "kind": "codex",
                                "memory_limit_mb": 8192
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body = body_json(ok.into_body()).await;
        assert_eq!(body["agent"]["runner"]["memory_limit_mb"], 8192);

        // Unlimited (0) is accepted
        let unlimited = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runner": {
                                "kind": "codex",
                                "memory_limit_mb": 0
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unlimited.status(), StatusCode::OK);
        let unlimited_body = body_json(unlimited.into_body()).await;
        assert_eq!(unlimited_body["agent"]["runner"]["memory_limit_mb"], 0);

        // Below minimum (256 MiB) is rejected with 400
        let too_small = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/agents/atlas/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runner": {
                                "kind": "codex",
                                "memory_limit_mb": 256
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_small.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_file(&config_path);
    }
}
