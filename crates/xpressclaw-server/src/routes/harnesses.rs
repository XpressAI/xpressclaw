use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use xpressclaw_core::acp::{canonical_agent_kind, ACP_AGENTS};
use xpressclaw_core::harness_runtime::{
    supports_live_update, uses_live_harness_overlay, HarnessUpdateOutcome,
};
use xpressclaw_core::workers::native::{resolve_runner_kind, resolved_runner_image};

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_harnesses))
        .route("/settings", put(update_harness_settings))
        .route("/{kind}/update", post(update_harness))
        .route("/{kind}/rollback", post(rollback_harness))
}

#[derive(Deserialize, Default)]
struct ListHarnessesQuery {
    #[serde(default)]
    refresh: bool,
    #[serde(default)]
    check_upstream: Option<bool>,
}

#[derive(Deserialize, Default)]
struct UpdateHarnessRequest {
    #[serde(default)]
    version: Option<String>,
}

#[derive(Deserialize)]
struct RollbackHarnessRequest {
    version: String,
}

#[derive(Deserialize)]
struct HarnessSettingsRequest {
    auto_update_harnesses: bool,
}

fn bad_request(message: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": message.to_string() })),
    )
}

fn internal_error(message: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": message.to_string() })),
    )
}

async fn list_harnesses(
    State(state): State<AppState>,
    Query(query): Query<ListHarnessesQuery>,
) -> Json<Value> {
    let config = state.config();
    let docker = state.docker().await;
    let check_upstream = query.check_upstream.unwrap_or(true);

    let mut agent_counts: HashMap<String, usize> = HashMap::new();
    let mut kind_image_hints: HashMap<String, String> = HashMap::new();
    for agent in &config.agents {
        if let Ok(kind) = resolve_runner_kind(agent) {
            *agent_counts.entry(kind.clone()).or_insert(0) += 1;
            kind_image_hints
                .entry(kind.clone())
                .or_insert_with(|| resolved_runner_image(&agent.runner, &kind).unwrap_or_default());
        }
    }

    let mut items = Vec::with_capacity(ACP_AGENTS.len());
    for def in ACP_AGENTS {
        let image_version = match (docker.as_ref(), kind_image_hints.get(def.kind)) {
            (Some(docker), Some(image)) if !image.is_empty() => {
                docker
                    .image_label(image, "io.xpressclaw.runner.version")
                    .await
            }
            _ => None,
        };
        let should_check = check_upstream && (query.refresh || agent_counts.contains_key(def.kind));
        if let Some(summary) = state
            .harness_runtime
            .status_for(
                def.kind,
                image_version.as_deref(),
                should_check,
                query.refresh,
            )
            .await
        {
            let mut value = serde_json::to_value(summary).unwrap_or_else(|_| json!({}));
            if let Some(map) = value.as_object_mut() {
                map.insert(
                    "agent_count".into(),
                    json!(agent_counts.get(def.kind).copied().unwrap_or(0)),
                );
            }
            items.push(value);
        }
    }

    Json(json!({
        "auto_update_harnesses": config.system.auto_update_harnesses,
        "harnesses": items,
    }))
}

async fn update_harness_settings(
    State(state): State<AppState>,
    Json(request): Json<HarnessSettingsRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _guard = state.config_write_lock.lock().await;
    let mut next_config = (*state.config()).clone();
    next_config.system.auto_update_harnesses = request.auto_update_harnesses;
    next_config
        .save(&state.config_path)
        .map_err(internal_error)?;
    state.apply_config(std::sync::Arc::new(next_config), None);
    Ok(Json(json!({
        "auto_update_harnesses": request.auto_update_harnesses,
    })))
}

async fn update_harness(
    State(state): State<AppState>,
    Path(raw_kind): Path<String>,
    request: Option<Json<UpdateHarnessRequest>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let kind = canonical_agent_kind(&raw_kind)
        .ok_or_else(|| bad_request(format!("Unknown built-in harness '{raw_kind}'")))?;
    if !supports_live_update(kind) {
        return Err(bad_request(format!(
            "Harness '{kind}' does not support live runtime updates"
        )));
    }
    let docker = state.docker().await.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Docker or Podman is not available" })),
        )
    })?;
    let image_hint = first_agent_image_for_kind(&state, kind);
    let requested_version = request.and_then(|Json(body)| body.version);

    let outcome = state
        .harness_runtime
        .install_or_update(
            &docker,
            kind,
            requested_version.as_deref(),
            image_hint.as_deref(),
        )
        .await
        .map_err(internal_error)?;

    let (retired_agents, busy_agents) = retire_idle_agents_for_kind(&state, kind).await;
    Ok(Json(outcome_json(outcome, retired_agents, busy_agents)))
}

async fn rollback_harness(
    State(state): State<AppState>,
    Path(raw_kind): Path<String>,
    Json(request): Json<RollbackHarnessRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let kind = canonical_agent_kind(&raw_kind)
        .ok_or_else(|| bad_request(format!("Unknown built-in harness '{raw_kind}'")))?;
    if !supports_live_update(kind) {
        return Err(bad_request(format!(
            "Harness '{kind}' does not support live runtime rollback"
        )));
    }
    let docker = state.docker().await.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Docker or Podman is not available" })),
        )
    })?;
    let image_hint = first_agent_image_for_kind(&state, kind);

    let outcome = state
        .harness_runtime
        .rollback(&docker, kind, &request.version, image_hint.as_deref())
        .await
        .map_err(internal_error)?;

    let (retired_agents, busy_agents) = retire_idle_agents_for_kind(&state, kind).await;
    Ok(Json(outcome_json(outcome, retired_agents, busy_agents)))
}

fn first_agent_image_for_kind(state: &AppState, kind: &str) -> Option<String> {
    let config = state.config();
    config.agents.iter().find_map(|agent| {
        if resolve_runner_kind(agent).ok().as_deref() == Some(kind) {
            resolved_runner_image(&agent.runner, kind)
                .ok()
                .filter(|image| uses_live_harness_overlay(image, kind))
        } else {
            None
        }
    })
}

/// Gracefully recycle ACP processes for every idle Agent of `kind` without
/// deleting or rebuilding any container. Busy Agents finish their active turn
/// untouched and automatically pick up the new harness version on their next
/// turn via the in-memory overlay fingerprint.
pub(crate) async fn retire_idle_agents_for_kind(
    state: &AppState,
    kind: &str,
) -> (Vec<String>, Vec<String>) {
    let config = state.config();
    let docker = state.docker().await;
    let mut retired = Vec::new();
    let mut busy = Vec::new();
    for agent in &config.agents {
        if resolve_runner_kind(agent).ok().as_deref() != Some(kind) {
            continue;
        }
        let Ok(image) = resolved_runner_image(&agent.runner, kind) else {
            continue;
        };
        if !uses_live_harness_overlay(&image, kind) {
            continue;
        }
        if let Some(_guard) = state
            .native_runtime_lifecycle
            .try_quiesce_agent(&agent.name)
        {
            state
                .conversation_processes
                .retire_agent_everywhere(&agent.name)
                .await;
            state.project_processes.retire_agent(&agent.name).await;
            if let Some(docker) = docker.as_ref() {
                let _ = docker.stop_preserving(&agent.name).await;
            }
            retired.push(agent.name.clone());
        } else {
            busy.push(agent.name.clone());
        }
    }
    (retired, busy)
}

fn outcome_json(
    outcome: HarnessUpdateOutcome,
    retired_agents: Vec<String>,
    busy_agents: Vec<String>,
) -> Value {
    json!({
        "kind": outcome.kind,
        "previous_version": outcome.previous_version,
        "version": outcome.version,
        "bundled_cli_version": outcome.bundled_cli_version,
        "changed": outcome.changed,
        "live_update": true,
        "environment_preserved": outcome.environment_preserved,
        "rebuild_required": outcome.rebuild_required,
        "installed_versions": outcome.installed_versions,
        "retired_agents": retired_agents,
        "busy_agents": busy_agents,
    })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::routes::api_routes;
    use crate::state::AppState;

    fn test_state() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(
            xpressclaw_core::db::Database::open(&dir.path().join("xpressclaw.db")).unwrap(),
        );
        let config_path = dir.path().join("config.yaml");
        let config = std::sync::Arc::new(xpressclaw_core::config::Config::default());
        let state = AppState::new(config, db, None, config_path, true);
        (dir, state)
    }

    #[tokio::test]
    async fn list_harnesses_returns_catalog_and_settings() {
        let (_dir, state) = test_state();
        let app = api_routes(&state).with_state(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/harnesses?check_upstream=false")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["auto_update_harnesses"], true);
        let harnesses = body["harnesses"].as_array().unwrap();
        assert!(harnesses
            .iter()
            .any(|h| h["kind"] == "codex" && h["supports_live_update"] == true));
        assert!(harnesses
            .iter()
            .any(|h| h["kind"] == "deepseek-harness" && h["supports_live_update"] == false));
    }

    #[tokio::test]
    async fn update_harness_settings_persists_auto_update_flag() {
        let (_dir, state) = test_state();
        let app = api_routes(&state).with_state(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/harnesses/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"auto_update_harnesses":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(!state.config().system.auto_update_harnesses);
    }

    #[tokio::test]
    async fn update_harness_rejects_unknown_or_unsupported_kind() {
        let (_dir, state) = test_state();
        let app = api_routes(&state).with_state(state);
        let unknown = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/harnesses/not-a-harness/update")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), axum::http::StatusCode::BAD_REQUEST);

        let unsupported = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/harnesses/deepseek-harness/update")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unsupported.status(), axum::http::StatusCode::BAD_REQUEST);
    }
}
