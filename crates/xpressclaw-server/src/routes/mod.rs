use axum::middleware;
use axum::routing::{get, post};
use axum::Router;

use crate::state::AppState;

mod agent_auth;
mod agents;
pub(crate) mod auth;
mod conversations;
mod dashboard;
mod environment;
mod harnesses;
mod health;
mod memory;
mod open_url;
pub(crate) mod project_storage;
mod projects;
mod schedules;
mod sessions;
mod settings;
mod settings_collaboration;
mod settings_instance;
mod settings_proxy;
mod settings_sync;
mod setup;
mod speech;
mod task_controls;
mod tasks;
mod ui;
mod usage;
mod visualizations;
mod workflows;
mod workspace;

pub fn api_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/health", get(health::health_check))
        .route("/tls/ca.crt", get(settings_instance::download_ca_cert))
        .nest("/auth", auth::routes())
        .merge(protected_api_routes(state))
}

/// Runner-only callbacks. These routes are mounted exclusively on the
/// independently authenticated callback listener and never on the public API.
pub fn internal_api_routes() -> Router<AppState> {
    Router::new()
        .nest("/workspaces", workspace::internal_routes())
        .nest("/environments", environment::internal_routes())
}

/// Public browser API. Health/bootstrap/login remain reachable while all
/// instance data, files, streams, and WebSocket handshakes share one auth
/// boundary.
pub fn public_api_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/health", get(health::health_check))
        .route("/tls/ca.crt", get(settings_instance::download_ca_cert))
        .nest("/auth", auth::routes())
        .merge(
            protected_api_routes(state).route_layer(middleware::from_fn_with_state(
                state.auth.clone(),
                crate::server::require_user_session,
            )),
        )
}

fn protected_api_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/open-url", post(open_url::open_url))
        .nest("/agents", agents::routes())
        .nest("/conversations", conversations::routes())
        .nest("/dashboard", dashboard::routes())
        .nest("/environments", environment::routes())
        .nest("/harnesses", harnesses::routes())
        .nest("/memory", memory::routes())
        .nest("/projects", projects::routes())
        .nest("/tasks", tasks::routes())
        .nest("/schedules", schedules::routes())
        .nest("/sessions", sessions::routes())
        .nest("/settings", settings::routes())
        .nest("/speech", speech::routes())
        .nest("/setup", setup::routes())
        .nest("/ui", ui::routes())
        .nest("/usage", usage::routes())
        .nest("/workflows", workflows::routes())
        .nest("/workspaces", workspace::routes())
        .route_layer(middleware::from_fn_with_state(
            state.db.clone(),
            ui::attach_ui_revisions_header,
        ))
}
