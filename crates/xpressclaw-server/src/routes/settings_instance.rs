use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use xpressclaw_core::config::TlsMode;
use zeroize::Zeroizing;

use crate::auth::{hash_password, load_password_hash, password_configured, store_password_hash};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(get_instance).put(put_instance))
        // This endpoint accepts listener settings and, optionally, one
        // password. It must not inherit the attachment-sized API body limit.
        .layer(DefaultBodyLimit::max(8 * 1024))
}

/// Public endpoint serving XpressClaw's local Root CA certificate (never the
/// private key) when the running listener uses local-CA HTTPS.
pub(crate) async fn download_ca_cert(State(state): State<AppState>) -> Response {
    let Some(pem) = state.tls_info().and_then(|info| info.ca_cert_pem) else {
        return super::auth::error_response(
            StatusCode::NOT_FOUND,
            "Local CA certificate is not active on this instance",
        );
    };
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                CONTENT_DISPOSITION,
                "attachment; filename=\"xpressclaw-ca.crt\"",
            ),
            (CACHE_CONTROL, "no-store"),
        ],
        pem,
    )
        .into_response()
}

#[derive(Debug, Serialize)]
struct ListenerSettings {
    bind: IpAddr,
    port: u16,
    authentication_enabled: bool,
    allow_unauthenticated_remote: bool,
    tls: TlsMode,
    effective_https: bool,
    tls_cert_path: Option<String>,
    tls_key_path: Option<String>,
}

#[derive(Debug, Serialize)]
struct InstanceSettingsResponse {
    instance_id: String,
    effective: ListenerSettings,
    saved: ListenerSettings,
    restart_required: bool,
    credential_kind: &'static str,
    password_configured: bool,
    config_path: String,
    data_dir: String,
    workspace_dir: String,
    transport_encryption: &'static str,
    tls_ca_available: bool,
    tls_ca_fingerprint: Option<String>,
    tls_ca_path: Option<String>,
    tls_sans: Vec<String>,
}

async fn get_instance(State(state): State<AppState>) -> Response {
    match response_for(&state) {
        Ok(response) => Json(response).into_response(),
        Err(error) => super::auth::error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Could not inspect instance authentication: {error}"),
        ),
    }
}

#[derive(Deserialize)]
struct UpdateInstanceRequest {
    bind: IpAddr,
    port: u16,
    authentication_enabled: bool,
    #[serde(default)]
    acknowledge_unauthenticated_remote: bool,
    #[serde(default)]
    tls: Option<TlsMode>,
    #[serde(default)]
    tls_cert_path: Option<String>,
    #[serde(default)]
    tls_key_path: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    remove_password: bool,
}

async fn put_instance(
    State(state): State<AppState>,
    Json(mut body): Json<UpdateInstanceRequest>,
) -> Response {
    if body.port == 0 {
        return super::auth::error_response(
            StatusCode::BAD_REQUEST,
            "Port must be between 1 and 65535",
        );
    }
    if !body.bind.is_loopback()
        && !body.authentication_enabled
        && !body.acknowledge_unauthenticated_remote
    {
        return super::auth::error_response(
            StatusCode::BAD_REQUEST,
            "Confirm that this unauthenticated non-loopback listener is protected by an operator-trusted LAN or tailnet",
        );
    }
    if body.remove_password && body.password.is_some() {
        return super::auth::error_response(
            StatusCode::BAD_REQUEST,
            "Choose either a new password or Remove password, not both",
        );
    }
    if let Some(password) = body.password.as_ref() {
        if !(12..=1024).contains(&password.chars().count()) {
            return super::auth::error_response(
                StatusCode::BAD_REQUEST,
                "Password must be between 12 and 1024 characters",
            );
        }
    }

    let next_hash = match body.password.take() {
        Some(password) => match hash_password(Zeroizing::new(password)).await {
            Ok(hash) => Some(Some(hash)),
            Err(error) => {
                return super::auth::error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Could not hash the password: {error}"),
                )
            }
        },
        None if body.remove_password => Some(None),
        None => None,
    };

    let _config_guard = state.config_write_lock.lock().await;
    let mut config = if state.config_path.exists() {
        match xpressclaw_core::config::Config::load(&state.config_path) {
            Ok(config) => config,
            Err(error) => {
                return super::auth::error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Could not reload instance configuration: {error}"),
                )
            }
        }
    } else {
        (*state.config()).clone()
    };

    let previous_auth_enabled = config.instance.authentication_enabled;
    let next_tls_cert_path = match body.tls_cert_path.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        }
        None => config.instance.tls_cert_path.clone(),
    };
    let next_tls_key_path = match body.tls_key_path.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        }
        None => config.instance.tls_key_path.clone(),
    };
    if next_tls_cert_path.is_some() != next_tls_key_path.is_some() {
        return super::auth::error_response(
            StatusCode::BAD_REQUEST,
            "Provide both a TLS certificate path and a TLS private key path, or leave both empty to use XpressClaw's local CA",
        );
    }

    config.instance.bind = body.bind;
    config.instance.port = body.port;
    config.instance.authentication_enabled = body.authentication_enabled;
    config.instance.allow_unauthenticated_remote = !body.bind.is_loopback()
        && !body.authentication_enabled
        && body.acknowledge_unauthenticated_remote;
    if let Some(tls) = body.tls {
        config.instance.tls = tls;
    }
    config.instance.tls_cert_path = next_tls_cert_path;
    config.instance.tls_key_path = next_tls_key_path;

    let data_dir = config.system.data_dir.clone();
    let previous_hash = match load_password_hash(&data_dir) {
        Ok(hash) => hash,
        Err(error) => {
            return super::auth::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Could not read instance authentication secret: {error}"),
            )
        }
    };

    if let Some(hash) = next_hash.as_ref() {
        if let Err(error) = store_password_hash(&data_dir, hash.as_deref()) {
            return super::auth::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Could not update instance authentication secret: {error}"),
            );
        }
    }
    if let Err(error) = config.save(&state.config_path) {
        let rollback_error = if next_hash.is_some() {
            store_password_hash(&data_dir, previous_hash.as_deref()).err()
        } else {
            None
        };
        let message = match rollback_error {
            Some(rollback) => format!(
                "Could not save instance configuration: {error}; the authentication secret also could not be restored: {rollback}"
            ),
            None => format!("Could not save instance configuration: {error}"),
        };
        return super::auth::error_response(StatusCode::INTERNAL_SERVER_ERROR, &message);
    }

    state.apply_config(Arc::new(config), state.llm_router());
    if let Some(hash) = next_hash {
        state.auth.replace_password_hash(hash);
    } else if previous_auth_enabled != body.authentication_enabled {
        state.auth.revoke_all();
    }

    match response_for(&state) {
        Ok(response) => Json(response).into_response(),
        Err(error) => super::auth::error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Instance settings were saved but could not be re-read: {error}"),
        ),
    }
}

fn listener_settings(instance: &xpressclaw_core::config::InstanceConfig) -> ListenerSettings {
    ListenerSettings {
        bind: instance.bind,
        port: instance.port,
        authentication_enabled: instance.authentication_enabled,
        allow_unauthenticated_remote: instance.allow_unauthenticated_remote,
        tls: instance.tls,
        effective_https: instance.uses_tls(),
        tls_cert_path: instance.tls_cert_path.as_deref().map(|path| {
            xpressclaw_core::external_tools::path_for_external_tool(path)
                .display()
                .to_string()
        }),
        tls_key_path: instance.tls_key_path.as_deref().map(|path| {
            xpressclaw_core::external_tools::path_for_external_tool(path)
                .display()
                .to_string()
        }),
    }
}

fn response_for(state: &AppState) -> anyhow::Result<InstanceSettingsResponse> {
    let saved = state.config();
    let effective = state.effective_instance.as_ref();
    let tls_info = state.tls_info();
    let restart_required = saved.instance.bind != effective.bind
        || saved.instance.port != effective.port
        || saved.instance.authentication_enabled != effective.authentication_enabled
        || saved.instance.tls != effective.tls
        || saved.instance.tls_cert_path != effective.tls_cert_path
        || saved.instance.tls_key_path != effective.tls_key_path
        || state.auth.credential_kind() == crate::auth::CredentialKind::RestartRequired;

    let transport_encryption = if let Some(ref info) = tls_info {
        info.source.transport_encryption_label()
    } else if effective.uses_tls() {
        if effective.has_custom_tls_paths() {
            "custom_tls"
        } else {
            "self_signed_local_ca"
        }
    } else {
        "operator_managed"
    };

    Ok(InstanceSettingsResponse {
        instance_id: state.auth.instance_id().to_string(),
        effective: listener_settings(effective),
        saved: listener_settings(&saved.instance),
        restart_required,
        credential_kind: state.auth.credential_kind().as_str(),
        password_configured: password_configured(&saved.system.data_dir)?,
        config_path: state.config_path.display().to_string(),
        data_dir: saved.system.data_dir.display().to_string(),
        workspace_dir: saved.system.workspace_dir.display().to_string(),
        transport_encryption,
        tls_ca_available: tls_info
            .as_ref()
            .and_then(|info| info.ca_cert_pem.as_ref())
            .is_some(),
        tls_ca_fingerprint: tls_info
            .as_ref()
            .and_then(|info| info.ca_fingerprint.clone()),
        tls_ca_path: tls_info.as_ref().and_then(|info| {
            info.ca_cert_path.as_deref().map(|path| {
                xpressclaw_core::external_tools::path_for_external_tool(path)
                    .display()
                    .to_string()
            })
        }),
        tls_sans: tls_info
            .as_ref()
            .map(|info| info.sans.clone())
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use xpressclaw_core::config::Config;
    use xpressclaw_core::db::Database;

    fn state() -> (AppState, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap().keep();
        let config_path = root.join("xpressclaw.yaml");
        let mut config = Config::default();
        config.system.data_dir = root.clone();
        config.system.workspace_dir = root.join("workspaces");
        config.save(&config_path).unwrap();
        let effective = config.instance.clone();
        let state = AppState::new_with_instance(
            Arc::new(config),
            Arc::new(Database::open_memory().unwrap()),
            None,
            config_path,
            true,
            effective,
            None,
        )
        .unwrap();
        (state, root)
    }

    async fn put(state: AppState, body: serde_json::Value) -> Response {
        routes()
            .with_state(state)
            .oneshot(
                Request::put("/")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn non_loopback_no_auth_requires_and_persists_explicit_acknowledgement() {
        let (state, _) = state();
        let body = serde_json::json!({
            "bind": "0.0.0.0",
            "port": 8935,
            "authentication_enabled": false,
            "acknowledge_unauthenticated_remote": false,
        });
        assert_eq!(
            put(state.clone(), body).await.status(),
            StatusCode::BAD_REQUEST
        );

        let accepted = put(
            state.clone(),
            serde_json::json!({
                "bind": "0.0.0.0",
                "port": 9443,
                "authentication_enabled": false,
                "acknowledge_unauthenticated_remote": true,
            }),
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&accepted.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["effective"]["bind"], "127.0.0.1");
        assert_eq!(body["saved"]["bind"], "0.0.0.0");
        assert_eq!(body["saved"]["port"], 9443);
        assert_eq!(body["restart_required"], true);
        let saved = Config::load(&state.config_path).unwrap();
        assert!(saved.instance.allow_unauthenticated_remote);
    }

    #[tokio::test]
    async fn password_updates_store_only_a_verifier_and_never_return_it() {
        let (state, root) = state();
        let response = put(
            state.clone(),
            serde_json::json!({
                "bind": "127.0.0.1",
                "port": 8935,
                "authentication_enabled": true,
                "acknowledge_unauthenticated_remote": false,
                "password": "a durable test password",
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response_text = String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(!response_text.contains("durable test password"));
        assert!(!response_text.contains("argon2"));

        let secret = std::fs::read_to_string(root.join("instance-auth.json")).unwrap();
        assert!(secret.contains("argon2"));
        assert!(!secret.contains("durable test password"));
        assert!(password_configured(&root).unwrap());
        let yaml = std::fs::read_to_string(&state.config_path).unwrap();
        assert!(!yaml.contains("argon2"));
        assert!(!yaml.contains("durable test password"));
    }

    #[tokio::test]
    async fn settings_password_payloads_have_a_dedicated_small_limit() {
        let (state, _) = state();
        let response = put(
            state,
            serde_json::json!({
                "bind": "127.0.0.1",
                "port": 8935,
                "authentication_enabled": true,
                "acknowledge_unauthenticated_remote": false,
                "password": "x".repeat(9 * 1024),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn tls_mode_and_custom_paths_validate_and_trigger_restart_required() {
        let (state, _) = state();

        let partial = put(
            state.clone(),
            serde_json::json!({
                "bind": "127.0.0.1",
                "port": 8935,
                "authentication_enabled": false,
                "tls": "enabled",
                "tls_cert_path": "/tmp/cert.pem",
                "tls_key_path": "",
            }),
        )
        .await;
        assert_eq!(partial.status(), StatusCode::BAD_REQUEST);

        let updated = put(
            state.clone(),
            serde_json::json!({
                "bind": "127.0.0.1",
                "port": 8935,
                "authentication_enabled": false,
                "tls": "enabled",
                "tls_cert_path": "",
                "tls_key_path": "",
            }),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&updated.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["saved"]["tls"], "enabled");
        assert_eq!(body["saved"]["effective_https"], true);
        assert_eq!(body["effective"]["effective_https"], false);
        assert_eq!(body["restart_required"], true);
    }

    #[tokio::test]
    async fn download_ca_cert_serves_active_local_ca_and_404s_when_inactive() {
        let (state, root) = state();
        let inactive = download_ca_cert(State(state.clone())).await;
        assert_eq!(inactive.status(), StatusCode::NOT_FOUND);

        let loaded = crate::tls::load_or_create_tls(
            &root,
            &xpressclaw_core::config::InstanceConfig {
                tls: TlsMode::Enabled,
                ..Default::default()
            },
        )
        .unwrap();
        let expected_pem = loaded.info.ca_cert_pem.clone().unwrap();
        state.set_tls_info(Some(loaded.info));

        let active = download_ca_cert(State(state)).await;
        assert_eq!(active.status(), StatusCode::OK);
        let body = active.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected_pem);
    }
}
