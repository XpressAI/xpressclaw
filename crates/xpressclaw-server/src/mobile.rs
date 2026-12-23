use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Component, Path as FsPath, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use chrono::Utc;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;
use xpressclaw_core::agents::registry::AgentRegistry;
use xpressclaw_core::conversations::event_bus::ConversationEvent;
use xpressclaw_core::conversations::{ConversationManager, CreateConversation, SendMessage};
use xpressclaw_core::external_tools::path_for_external_tool;
use xpressclaw_core::projects::ProjectManager;
use xpressclaw_core::repositories::AgentRepositoryManager;
use xpressclaw_core::sessions::SessionManager;
use xpressclaw_core::tasks::board::{CreateTask, Task, TaskBoard, TaskStatus};
use xpressclaw_core::tasks::conversation::TaskConversation;
use xpressclaw_core::tasks::queue::TaskQueue;
use xpressclaw_core::workers::acp::{
    AcpElicitationResponseError, AcpInterruptMode, CreateElicitationResponse,
};
use xpressclaw_core::workers::native;
use xpressclaw_core::workflows::definition::{WorkflowDefinition, WorkflowInputType};
use xpressclaw_core::workflows::engine::{WorkflowContext, WorkflowEngine};
use xpressclaw_core::workflows::instance::InstanceManager;
use xpressclaw_core::workflows::manager::WorkflowManager;

use crate::state::AppState;

const SETTINGS_FILE: &str = "xpressclaw-mobile.json";
const AUTH_HEADER: &str = "X-XpressClaw-Mobile-Auth";
const API_PREFIX: &str = "/api/mobile/v1";

const UI_COALESCE_WINDOW: Duration = Duration::from_millis(150);
const RTDB_SSE_READ_TIMEOUT: Duration = Duration::from_secs(75);
const RTDB_RECONNECT_BASE: Duration = Duration::from_secs(2);
const RTDB_RECONNECT_MAX: Duration = Duration::from_secs(60);
const ACTIVE_SESSION_WINDOW: Duration = Duration::from_secs(120);
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(300);
const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

const MAX_LIST_TASKS: i64 = 100;
const MAX_LIST_CONVERSATIONS: i64 = 50;
const MAX_FETCH_MESSAGES: usize = 100;
const MAX_WORKFLOW_RECENT_RUNS: i64 = 10;
const MAX_EVENT_CACHE: usize = 500;
const MAX_PREVIEW_CHARS: usize = 200;

const MAX_TREE_ENTRIES: usize = 500;
const INLINE_TEXT_LIMIT: usize = 128 * 1024;
const MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;
const MAX_GIT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

const GOOGLE_IDENTITY_TOOLKIT_ORIGIN: &str = "https://identitytoolkit.googleapis.com";
const GOOGLE_SECURE_TOKEN_ORIGIN: &str = "https://securetoken.googleapis.com";

/// Live runtime synchronization status for the XpressClaw Mobile relay.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MobileSyncStatus {
    pub connected: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
}

/// User-controlled notification event toggles persisted in `xpressclaw-mobile.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationPreferences {
    pub needs_input: bool,
    pub blocked: bool,
    pub review: bool,
    pub completed: bool,
    pub failed: bool,
    pub conversation_reply: bool,
    pub workflow_finished: bool,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            needs_input: true,
            blocked: true,
            review: true,
            completed: true,
            failed: true,
            conversation_reply: true,
            workflow_finished: true,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    base_url: String,
    name: String,
    instance_id: Option<String>,
    owner_uid: Option<String>,
    shard_url: String,
    firebase_api_key: String,
    credential: String,
    refresh_token: String,
    /// Optional loopback override for Firebase Auth emulator or tests.
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_origin_override: Option<String>,
    enabled: bool,
    pairing: Option<Pairing>,
    notifications: NotificationPreferences,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pairing {
    pairing_id: String,
    device_code: String,
    user_code: String,
    verification_path: String,
    expires_at: String,
    interval: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairStatus {
    status: String,
    instance_id: Option<String>,
    credential: Option<String>,
    owner_uid: Option<String>,
    name: Option<String>,
    custom_token: Option<String>,
    firebase_api_key: Option<String>,
    shard_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomTokenExchangeResponse {
    id_token: String,
    refresh_token: String,
    #[allow(dead_code)]
    #[serde(default)]
    expires_in: String,
}

#[derive(Deserialize)]
struct RefreshTokenResponse {
    id_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: String,
}

#[derive(Deserialize)]
struct StartPairingRequest {
    base_url: String,
    name: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingCommand {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: Value,
    #[allow(dead_code)]
    created_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlobUploadResponse {
    #[allow(dead_code)]
    blob_id: Option<String>,
    storage_path: String,
    mime_type: Option<String>,
    size_bytes: Option<usize>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(get_settings).delete(disconnect))
        .route("/pair", post(start_pairing))
        .route("/pair/poll", post(poll_pairing))
        .route("/preferences", put(update_preferences))
}

impl Settings {
    fn load(directory: &FsPath) -> Result<Self, MobileError> {
        match std::fs::read(directory.join(SETTINGS_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| internal("Could not read Mobile relay settings")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err(internal("Could not read Mobile relay settings")),
        }
    }

    fn save(&self, directory: &FsPath) -> Result<(), MobileError> {
        let save = || -> anyhow::Result<()> {
            std::fs::create_dir_all(directory)?;
            let mut file = tempfile::Builder::new()
                .prefix(".mobile-")
                .tempfile_in(directory)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            #[cfg(windows)]
            xpressclaw_core::workers::native::set_windows_owner_only_acl(file.path(), false)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.as_file().sync_all()?;
            file.persist(directory.join(SETTINGS_FILE))?;
            Ok(())
        };
        save().map_err(|_| internal("Could not save Mobile relay settings"))
    }

    fn connected(&self) -> Result<&str, MobileError> {
        if !self.enabled || self.credential.is_empty() {
            return Err(bad("Connect this instance to XpressClaw Mobile first"));
        }
        self.instance_id
            .as_deref()
            .ok_or_else(|| bad("Connect this instance to XpressClaw Mobile first"))
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<T, MobileError> {
        let base = validate_origin(&self.base_url)?;
        let started = Instant::now();
        let request_error = |kind, upstream_status, mut error: MobileError| {
            error.request = Some(Box::new(RequestFailure {
                method: method.clone(),
                origin: base.clone(),
                path: format!("{API_PREFIX}{path}"),
                elapsed_ms: started.elapsed().as_millis() as u64,
                kind,
                upstream_status,
            }));
            error
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .build()
            .map_err(|_| internal("Could not initialize Mobile relay client"))?;
        let mut request = client.request(method.clone(), format!("{base}{API_PREFIX}{path}"));
        if !self.credential.is_empty() {
            request = request.header(AUTH_HEADER, format!("Bearer {}", self.credential));
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request.send().await.map_err(|error| {
            let (kind, message) = if error.is_timeout() {
                ("timeout", "XpressClaw Mobile request timed out")
            } else if error.is_connect() {
                ("connection", "Cannot connect to XpressClaw Mobile backend")
            } else {
                ("transport", "Cannot send XpressClaw Mobile request")
            };
            request_error(kind, None, unavailable(message))
        })?;
        let upstream_status = response.status();
        if !upstream_status.is_success() {
            return Err(request_error(
                "http_status",
                Some(upstream_status),
                MobileError::new(
                    if upstream_status == StatusCode::UNAUTHORIZED {
                        StatusCode::BAD_GATEWAY
                    } else {
                        upstream_status
                    },
                    match upstream_status.as_u16() {
                        401 | 403 => "XpressClaw Mobile denied this instance credential",
                        404 => "XpressClaw Mobile endpoint or resource is unavailable",
                        409 => "XpressClaw Mobile rejected a conflicting request",
                        429 => "XpressClaw Mobile is busy; try again shortly",
                        _ => "XpressClaw Mobile could not process the request",
                    },
                ),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            request_error(
                if error.is_timeout() {
                    "timeout"
                } else {
                    "response_body"
                },
                Some(upstream_status),
                unavailable("Could not read XpressClaw Mobile response"),
            )
        })? {
            if bytes.len() + chunk.len() > MAX_HTTP_RESPONSE_BYTES {
                return Err(request_error(
                    "response_size",
                    Some(upstream_status),
                    unavailable("XpressClaw Mobile response exceeded the size limit"),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| {
            request_error(
                "decode",
                Some(upstream_status),
                unavailable("XpressClaw Mobile returned an incompatible response"),
            )
        })
    }

    async fn upload_blob(
        &self,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<BlobUploadResponse, MobileError> {
        if bytes.len() > MAX_BLOB_BYTES {
            return Err(bad("File exceeds the 8 MiB mobile transfer limit"));
        }
        let safe_name = sanitize_filename(filename);
        let data_base64 = STANDARD.encode(bytes);
        self.request(
            reqwest::Method::POST,
            "/instance/blobs",
            Some(json!({
                "filename": safe_name,
                "mimeType": mime_type,
                "dataBase64": data_base64,
            })),
            Duration::from_secs(30),
        )
        .await
    }
}

fn validate_origin(input: &str) -> Result<String, MobileError> {
    let url = reqwest::Url::parse(input.trim())
        .map_err(|_| bad("Enter a valid XpressClaw Mobile origin"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(bad(
            "Use an HTTPS backend origin without credentials, paths, or query parameters",
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn is_safe_remote_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn validate_verification_path(path: &str) -> bool {
    (path.starts_with("/pair?") || path.starts_with("/pair/"))
        && !path.starts_with("//")
        && path.len() <= 512
        && !path.chars().any(char::is_control)
}

fn local_hostname(fallback: &str) -> String {
    if let Ok(host) = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")) {
        let trimmed = host.trim();
        if !trimmed.is_empty() && trimmed.len() <= 128 {
            return trimmed.to_string();
        }
    }
    #[cfg(unix)]
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed.len() <= 128 {
            return trimmed.to_string();
        }
    }
    fallback.to_string()
}

fn public_settings(state: &AppState, config: &Settings) -> Value {
    let status = state.mobile_status.read().unwrap().clone();
    let pending = config.pairing.as_ref().map(|pairing| {
        json!({
            "user_code": pairing.user_code,
            "verification_url": format!("{}{}", config.base_url, pairing.verification_path),
            "expires_at": pairing.expires_at,
            "interval": pairing.interval,
        })
    });
    json!({
        "base_url": config.base_url,
        "name": config.name,
        "instance_id": config.instance_id,
        "enabled": config.enabled,
        "paired": !config.credential.is_empty(),
        "pairing": pending,
        "notifications": config.notifications,
        "connected": config.enabled && !config.credential.is_empty() && status.connected,
        "last_sync_at": status.last_sync_at,
        "last_error": status.last_error,
    })
}

async fn get_settings(State(state): State<AppState>) -> Result<Json<Value>, MobileError> {
    let config = Settings::load(&state.config().system.data_dir)?;
    Ok(Json(public_settings(&state, &config)))
}

async fn start_pairing(
    State(state): State<AppState>,
    Json(input): Json<StartPairingRequest>,
) -> Result<Json<Value>, MobileError> {
    let _guard = state.config_write_lock.lock().await;
    let saved = Settings::load(&state.config().system.data_dir)?;
    if saved.enabled || !saved.credential.is_empty() {
        return Err(bad(
            "Disconnect the current mobile pairing before pairing again",
        ));
    }
    let name = input.name.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(bad("Enter an instance name of 1–128 characters"));
    }
    let mut config = Settings {
        base_url: validate_origin(&input.base_url)?,
        name: name.into(),
        notifications: saved.notifications,
        auth_origin_override: saved.auth_origin_override,
        ..Settings::default()
    };
    let pairing: Pairing = config
        .request(
            reqwest::Method::POST,
            "/pair/start",
            Some(json!({
                "name": name,
                "version": env!("CARGO_PKG_VERSION"),
                "hostname": local_hostname(name),
            })),
            Duration::from_secs(15),
        )
        .await?;
    if !validate_verification_path(&pairing.verification_path)
        || !is_safe_remote_id(&pairing.pairing_id)
        || pairing.device_code.is_empty()
        || pairing.device_code.len() > 256
        || pairing.user_code.is_empty()
        || pairing.user_code.len() > 64
    {
        return Err(unavailable(
            "XpressClaw Mobile returned an invalid pairing session",
        ));
    }
    config.pairing = Some(pairing);
    config.save(&state.config().system.data_dir)?;
    Ok(Json(public_settings(&state, &config)))
}

async fn poll_pairing(State(state): State<AppState>) -> Result<Json<Value>, MobileError> {
    let _guard = state.config_write_lock.lock().await;
    let mut config = Settings::load(&state.config().system.data_dir)?;
    let pairing = config
        .pairing
        .as_ref()
        .ok_or_else(|| bad("Start pairing first"))?;
    let result: PairStatus = config
        .request(
            reqwest::Method::POST,
            "/pair/poll",
            Some(json!({
                "pairingId": pairing.pairing_id,
                "deviceCode": pairing.device_code,
            })),
            Duration::from_secs(15),
        )
        .await?;
    let mut should_wakeup = false;
    match result.status.as_str() {
        "pending" => {}
        "approved" => {
            let id = result
                .instance_id
                .filter(|id| is_safe_remote_id(id))
                .ok_or_else(|| unavailable("Missing or invalid instance identity"))?;
            let owner_uid = result
                .owner_uid
                .filter(|uid| is_safe_remote_id(uid))
                .ok_or_else(|| unavailable("Missing or invalid owner identity"))?;
            let credential = result
                .credential
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(|| unavailable("Missing mobile relay credential"))?;
            let shard_url = result
                .shard_url
                .as_deref()
                .ok_or_else(|| unavailable("Missing mobile relay shard URL"))
                .and_then(validate_origin)?;
            let custom_token = result
                .custom_token
                .filter(|s| !s.is_empty() && s.len() <= 8192)
                .ok_or_else(|| unavailable("Missing mobile relay auth token"))?;
            let api_key = result
                .firebase_api_key
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(|| unavailable("Missing mobile relay auth API key"))?;

            let exchanged = exchange_custom_token(
                config.auth_origin_override.as_deref(),
                &api_key,
                &custom_token,
            )
            .await?;

            if let Some(remote_name) = result
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.len() <= 128 && !n.chars().any(char::is_control))
            {
                config.name = remote_name.to_string();
            }
            config.instance_id = Some(id);
            config.owner_uid = Some(owner_uid);
            config.shard_url = shard_url;
            config.firebase_api_key = api_key;
            config.credential = credential;
            config.refresh_token = exchanged.refresh_token;
            config.enabled = true;
            config.pairing = None;
            {
                let mut status = state.mobile_status.write().unwrap();
                status.last_error = None;
            }
            should_wakeup = true;
        }
        "expired" | "collected" => {
            config.pairing = None;
            config.save(&state.config().system.data_dir)?;
            return Err(bad(
                "Pairing expired or was already collected; start pairing again",
            ));
        }
        _ => return Err(unavailable("Unsupported pairing status")),
    }
    config.save(&state.config().system.data_dir)?;
    if should_wakeup {
        state.mobile_wakeup.notify_one();
    }
    Ok(Json(public_settings(&state, &config)))
}

async fn update_preferences(
    State(state): State<AppState>,
    Json(prefs): Json<NotificationPreferences>,
) -> Result<Json<Value>, MobileError> {
    let _guard = state.config_write_lock.lock().await;
    let mut config = Settings::load(&state.config().system.data_dir)?;
    config.notifications = prefs;
    config.save(&state.config().system.data_dir)?;
    Ok(Json(public_settings(&state, &config)))
}

async fn disconnect(State(state): State<AppState>) -> Result<Json<Value>, MobileError> {
    let saved = {
        let _guard = state.config_write_lock.lock().await;
        let saved = Settings::load(&state.config().system.data_dir)?;
        Settings {
            base_url: saved.base_url.clone(),
            name: saved.name.clone(),
            notifications: saved.notifications.clone(),
            ..Settings::default()
        }
        .save(&state.config().system.data_dir)?;
        {
            let mut status = state.mobile_status.write().unwrap();
            status.connected = false;
            status.last_error = None;
        }
        state.mobile_wakeup.notify_one();
        saved
    };
    let revoked = if saved.credential.is_empty() {
        true
    } else {
        saved
            .request::<Value>(
                reqwest::Method::POST,
                "/instance/disconnect",
                Some(json!({})),
                Duration::from_secs(15),
            )
            .await
            .is_ok()
    };
    Ok(Json(json!({
        "disconnected": true,
        "remote_revoked": revoked,
    })))
}

const MAX_COMMAND_RESULT_CACHE: usize = 256;

// -- Firebase Auth Token Exchange & Refresh (0 Cloud Functions) --

fn auth_endpoint_origin(
    override_origin: Option<&str>,
    default_origin: &str,
) -> Result<String, MobileError> {
    match override_origin.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => validate_origin(custom),
        None => Ok(default_origin.to_string()),
    }
}

async fn post_json_no_auth<T: DeserializeOwned>(
    url: &str,
    body: Value,
    timeout: Duration,
    label: &str,
) -> Result<T, MobileError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .build()
        .map_err(|_| internal("Could not initialize HTTP client"))?;
    let mut response = client
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|_| unavailable(label))?;
    if !response.status().is_success() {
        return Err(unavailable(label));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unavailable("Could not read authentication response"))?
    {
        if bytes.len() + chunk.len() > 256 * 1024 {
            return Err(unavailable("Authentication response exceeded size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| unavailable("Authentication service returned an incompatible response"))
}

async fn exchange_custom_token(
    auth_origin_override: Option<&str>,
    api_key: &str,
    custom_token: &str,
) -> Result<CustomTokenExchangeResponse, MobileError> {
    let origin = auth_endpoint_origin(auth_origin_override, GOOGLE_IDENTITY_TOOLKIT_ORIGIN)?;
    let url = format!("{origin}/v1/accounts:signInWithCustomToken?key={api_key}");
    let exchanged: CustomTokenExchangeResponse = post_json_no_auth(
        &url,
        json!({
            "token": custom_token,
            "returnSecureToken": true,
        }),
        Duration::from_secs(15),
        "Could not complete mobile relay token exchange",
    )
    .await?;
    if exchanged.id_token.is_empty() || exchanged.refresh_token.is_empty() {
        return Err(unavailable(
            "Mobile relay auth exchange returned empty tokens",
        ));
    }
    Ok(exchanged)
}

async fn refresh_id_token(
    auth_origin_override: Option<&str>,
    api_key: &str,
    refresh_token: &str,
) -> Result<(String, Option<String>, Duration), MobileError> {
    let origin = auth_endpoint_origin(auth_origin_override, GOOGLE_SECURE_TOKEN_ORIGIN)?;
    let url = format!("{origin}/v1/token?key={api_key}");
    let refreshed: RefreshTokenResponse = post_json_no_auth(
        &url,
        json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }),
        Duration::from_secs(15),
        "Could not refresh mobile relay session token",
    )
    .await?;
    if refreshed.id_token.is_empty() {
        return Err(unavailable(
            "Mobile relay token refresh returned an empty ID token",
        ));
    }
    let ttl_secs = refreshed
        .expires_in
        .trim()
        .parse::<u64>()
        .unwrap_or(3600)
        .clamp(120, 86_400);
    Ok((
        refreshed.id_token,
        refreshed.refresh_token.filter(|t| !t.is_empty()),
        Duration::from_secs(ttl_secs),
    ))
}

struct RtdbAuthSession {
    id_token: String,
    refresh_at: Instant,
}

impl RtdbAuthSession {
    async fn refresh(config: &Settings) -> Result<Self, MobileError> {
        if config.refresh_token.is_empty() || config.firebase_api_key.is_empty() {
            return Err(bad(
                "Mobile relay auth credentials are incomplete; pair again",
            ));
        }
        let (id_token, _rotated, ttl) = refresh_id_token(
            config.auth_origin_override.as_deref(),
            &config.firebase_api_key,
            &config.refresh_token,
        )
        .await?;
        let delay = ttl
            .saturating_sub(TOKEN_REFRESH_MARGIN)
            .max(Duration::from_secs(60));
        Ok(Self {
            id_token,
            refresh_at: Instant::now() + delay,
        })
    }
}

// -- Event-Only Push Tracker & Command Idempotency Cache --

#[derive(Default)]
struct EventTracker {
    initialized: bool,
    instance_id: Option<String>,
    task_statuses: HashMap<String, String>,
    conv_last_assistant_msg_id: HashMap<String, i64>,
    workflow_run_statuses: HashMap<String, String>,
    emitted_event_ids: HashSet<String>,
    emitted_event_order: VecDeque<String>,
    completed_commands: HashMap<String, Value>,
    completed_command_order: VecDeque<String>,
}

impl EventTracker {
    fn reset_for_instance(&mut self, instance_id: Option<&str>) {
        if self.instance_id.as_deref() != instance_id {
            *self = Self::default();
            self.instance_id = instance_id.map(str::to_string);
        }
    }

    fn record_emitted_event(&mut self, event_id: &str) -> bool {
        if self.emitted_event_ids.contains(event_id) {
            return false;
        }
        if self.emitted_event_order.len() >= MAX_EVENT_CACHE {
            if let Some(oldest) = self.emitted_event_order.pop_front() {
                self.emitted_event_ids.remove(&oldest);
            }
        }
        self.emitted_event_ids.insert(event_id.to_string());
        self.emitted_event_order.push_back(event_id.to_string());
        true
    }

    fn record_completed_command(&mut self, command_id: &str, response_envelope: Value) {
        if !self.completed_commands.contains_key(command_id) {
            if self.completed_command_order.len() >= MAX_COMMAND_RESULT_CACHE {
                if let Some(oldest) = self.completed_command_order.pop_front() {
                    self.completed_commands.remove(&oldest);
                }
            }
            self.completed_command_order
                .push_back(command_id.to_string());
        }
        self.completed_commands
            .insert(command_id.to_string(), response_envelope);
    }
}

struct EventBatch {
    events: Vec<Value>,
    emitted_event_ids: Vec<String>,
    next_task_statuses: HashMap<String, String>,
    next_conv_assistant_ids: HashMap<String, i64>,
    next_workflow_run_statuses: HashMap<String, String>,
}

fn select_message_batch<T: Clone>(
    messages: Vec<T>,
    cap: usize,
    incremental: bool,
) -> (Vec<T>, bool) {
    if cap == 0 {
        return (Vec::new(), incremental && !messages.is_empty());
    }
    if messages.len() <= cap {
        return (messages, false);
    }
    if incremental {
        (messages[..cap].to_vec(), true)
    } else {
        (messages[messages.len() - cap..].to_vec(), false)
    }
}

/// Inspect local SQLite state for new user-notifiable transitions.
///
/// The first invocation (`!tracker.initialized`) establishes per-task,
/// per-conversation, and per-workflow baselines and returns zero events so
/// connecting never floods historical notifications.
fn collect_notification_events(
    state: &AppState,
    config: &Settings,
    tracker: &EventTracker,
) -> Result<EventBatch, MobileError> {
    let board = TaskBoard::new(state.db.clone());
    let tasks_list = board
        .list_recent_page(&[], None, &[], None, MAX_LIST_TASKS, 0)
        .map_err(core_error)?;

    let mut next_task_statuses = HashMap::with_capacity(tasks_list.len());
    let mut events = Vec::new();
    let mut emitted_event_ids = Vec::new();

    for task in &tasks_list {
        let activity = board
            .activity_status(task)
            .unwrap_or_else(|_| task.status.as_str().to_string());
        let current_error = board.current_error(task).unwrap_or(None);
        let (mobile_status, _, mut attention_reason) =
            classify_task_status(task, &activity, current_error.as_deref());
        let pending_elicitations = pending_task_elicitations(state, &task.id);
        if let Some(question) = pending_elicitations
            .first()
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            attention_reason = Some(truncate_preview(question, MAX_PREVIEW_CHARS));
        }

        next_task_statuses.insert(task.id.clone(), mobile_status.to_string());
        if tracker.initialized {
            let prev = tracker.task_statuses.get(&task.id).map(String::as_str);
            if prev != Some(mobile_status) {
                let default_thread_id = task.default_thread_id.as_deref().unwrap_or(&task.id);
                let (_, last_message_preview) =
                    task_message_summary(state, &task.id, default_thread_id);
                if let Some((kind, title, body)) = build_task_event(
                    &config.notifications,
                    task,
                    mobile_status,
                    attention_reason.as_deref(),
                    last_message_preview.as_deref(),
                ) {
                    let event_id = format!(
                        "evt-task-{}-{}-{}",
                        task.id,
                        mobile_status,
                        compact_timestamp(&task.updated_at)
                    );
                    if !tracker.emitted_event_ids.contains(&event_id) {
                        emitted_event_ids.push(event_id.clone());
                        events.push(json!({
                            "eventId": event_id,
                            "kind": kind,
                            "title": title,
                            "body": body,
                            "taskId": task.id,
                            "conversationId": task.conversation_id,
                            "workflowId": Value::Null,
                            "agentId": task.agent_id,
                            "status": mobile_status,
                            "createdAt": to_iso8601_utc(&task.updated_at),
                        }));
                    }
                }
            }
        }
    }

    // Conversations: baseline per conversation independently of message transfer.
    let conv_mgr = ConversationManager::new(state.db.clone());
    let conversations_list = conv_mgr.list(MAX_LIST_CONVERSATIONS).map_err(core_error)?;
    let mut next_conv_assistant_ids = HashMap::with_capacity(conversations_list.len());

    for conv in &conversations_list {
        let prev_assistant = tracker.conv_last_assistant_msg_id.get(&conv.id).copied();
        if let Some(threshold) = prev_assistant {
            let latest_id = latest_conversation_assistant_msg_id(state, &conv.id);
            next_conv_assistant_ids.insert(conv.id.clone(), latest_id.max(threshold));
            if tracker.initialized
                && config.notifications.conversation_reply
                && latest_id > threshold
            {
                let new_msgs = conv_mgr
                    .get_messages_after(&conv.id, threshold)
                    .unwrap_or_default();
                for msg in new_msgs
                    .iter()
                    .filter(|m| m.sender_type != "user" && m.id > threshold)
                {
                    let event_id = format!("evt-conv-{}-msg-{}", conv.id, msg.id);
                    if !tracker.emitted_event_ids.contains(&event_id) {
                        emitted_event_ids.push(event_id.clone());
                        let sender = msg
                            .sender_name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&msg.sender_id);
                        let title = match conv.title.as_deref().filter(|t| !t.is_empty()) {
                            Some(conv_title) => format!("{sender} in {conv_title}"),
                            None => format!("Reply from {sender}"),
                        };
                        events.push(json!({
                            "eventId": event_id,
                            "kind": "conversation_reply",
                            "title": title,
                            "body": truncate_preview(&msg.content, MAX_PREVIEW_CHARS),
                            "taskId": msg.linked_task_id,
                            "conversationId": conv.id,
                            "workflowId": Value::Null,
                            "agentId": if msg.sender_type == "agent" { Some(&msg.sender_id) } else { None },
                            "status": Value::Null,
                            "createdAt": to_iso8601_utc(&msg.created_at),
                        }));
                    }
                }
            }
        } else {
            let baseline = latest_conversation_assistant_msg_id(state, &conv.id);
            next_conv_assistant_ids.insert(conv.id.clone(), baseline);
        }
    }

    // Workflows: notify on completed / failed transitions.
    let wf_mgr = WorkflowManager::new(state.db.clone());
    let inst_mgr = InstanceManager::new(state.db.clone());
    let workflows_list = wf_mgr.list().map_err(core_error)?;
    let mut next_workflow_run_statuses = HashMap::new();

    for wf in &workflows_list {
        let recent_runs = inst_mgr
            .list_instances(&wf.id, MAX_WORKFLOW_RECENT_RUNS)
            .unwrap_or_default();
        for run in &recent_runs {
            next_workflow_run_statuses.insert(run.id.clone(), run.status.clone());
            if tracker.initialized
                && config.notifications.workflow_finished
                && matches!(run.status.as_str(), "completed" | "failed")
            {
                let prev = tracker
                    .workflow_run_statuses
                    .get(&run.id)
                    .map(String::as_str);
                if !matches!(prev, Some("completed" | "failed")) {
                    let event_id = format!("evt-wf-{}-run-{}-{}", wf.id, run.id, run.status);
                    if !tracker.emitted_event_ids.contains(&event_id) {
                        emitted_event_ids.push(event_id.clone());
                        let body = run
                            .error_message
                            .as_deref()
                            .filter(|e| !e.is_empty())
                            .map(|e| truncate_preview(e, MAX_PREVIEW_CHARS))
                            .unwrap_or_else(|| {
                                if run.status == "completed" {
                                    "Workflow finished successfully".to_string()
                                } else {
                                    "Workflow execution failed".to_string()
                                }
                            });
                        events.push(json!({
                            "eventId": event_id,
                            "kind": "workflow_finished",
                            "title": format!("Workflow {}: {}", run.status, wf.name),
                            "body": body,
                            "taskId": Value::Null,
                            "conversationId": run.conversation_id,
                            "workflowId": wf.id,
                            "agentId": Value::Null,
                            "status": run.status,
                            "createdAt": to_iso8601_utc(
                                run.completed_at.as_deref().unwrap_or(&run.started_at)
                            ),
                        }));
                    }
                }
            }
        }
    }

    Ok(EventBatch {
        events,
        emitted_event_ids,
        next_task_statuses,
        next_conv_assistant_ids,
        next_workflow_run_statuses,
    })
}

fn commit_event_batch(tracker: &mut EventTracker, batch: EventBatch) {
    tracker.initialized = true;
    tracker.task_statuses = batch.next_task_statuses;
    for (conv_id, msg_id) in batch.next_conv_assistant_ids {
        tracker
            .conv_last_assistant_msg_id
            .entry(conv_id)
            .and_modify(|current| *current = (*current).max(msg_id))
            .or_insert(msg_id);
    }
    tracker.workflow_run_statuses = batch.next_workflow_run_statuses;
    for event_id in batch.emitted_event_ids {
        tracker.record_emitted_event(&event_id);
    }
}

/// Event-only notification sender. Makes ZERO network requests when no
/// notifiable transition occurred.
async fn flush_events_if_any(
    state: &AppState,
    config: &Settings,
    tracker: &mut EventTracker,
) -> Result<usize, MobileError> {
    let batch = collect_notification_events(state, config, tracker)?;
    if batch.events.is_empty() {
        commit_event_batch(tracker, batch);
        return Ok(0);
    }
    let count = batch.events.len();
    let payload = json!({
        "instance": {
            "name": config.name,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "events": batch.events,
    });
    config
        .request::<Value>(
            reqwest::Method::POST,
            "/notify",
            Some(payload),
            Duration::from_secs(15),
        )
        .await?;
    commit_event_batch(tracker, batch);
    Ok(count)
}

// -- Direct Firebase Realtime Database REST + SSE Helpers (0 Cloud Functions) --

#[derive(Debug, PartialEq)]
enum RtdbSseEvent {
    Requests(Vec<PendingCommand>),
    KeepAlive,
    AuthRevoked,
    Cancel,
}

fn parse_rtdb_sse_frame(event_name: &str, data_str: &str) -> Option<RtdbSseEvent> {
    match event_name.trim() {
        "keep-alive" => Some(RtdbSseEvent::KeepAlive),
        "auth_revoked" => Some(RtdbSseEvent::AuthRevoked),
        "cancel" => Some(RtdbSseEvent::Cancel),
        "put" | "patch" => {
            let parsed: Value = serde_json::from_str(data_str.trim()).ok()?;
            let path = parsed.get("path").and_then(Value::as_str).unwrap_or("/");
            let data = parsed.get("data")?;
            if data.is_null() {
                return None;
            }
            let mut commands = Vec::new();
            if path == "/" {
                if let Some(map) = data.as_object() {
                    for (key, value) in map {
                        if let Some(cmd) = decode_rtdb_command(key, value) {
                            commands.push(cmd);
                        }
                    }
                }
            } else {
                let key = path.trim_start_matches('/');
                if !key.contains('/') {
                    if let Some(cmd) = decode_rtdb_command(key, data) {
                        commands.push(cmd);
                    }
                }
            }
            if commands.is_empty() {
                None
            } else {
                Some(RtdbSseEvent::Requests(commands))
            }
        }
        _ => None,
    }
}

fn decode_rtdb_command(req_key: &str, value: &Value) -> Option<PendingCommand> {
    let obj = value.as_object()?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(req_key);
    if !is_safe_remote_id(id) || !is_safe_remote_id(req_key) {
        return None;
    }
    let kind = obj.get("type").and_then(Value::as_str)?.trim();
    if kind.is_empty() {
        return None;
    }
    let payload = obj.get("payload").cloned().unwrap_or_else(|| json!({}));
    let created_at = obj
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(PendingCommand {
        id: req_key.to_string(),
        kind: kind.to_string(),
        payload,
        created_at,
    })
}

async fn rtdb_put(
    client: &reqwest::Client,
    shard_url: &str,
    path: &str,
    id_token: &str,
    body: &Value,
) -> Result<(), MobileError> {
    let base = validate_origin(shard_url)?;
    let url = format!("{base}/{path}.json?auth={id_token}");
    let resp = client
        .put(url)
        .json(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| unavailable("Could not write to mobile relay"))?;
    if !resp.status().is_success() {
        return Err(MobileError::new(
            if resp.status() == StatusCode::UNAUTHORIZED {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_GATEWAY
            },
            "Mobile relay rejected write",
        ));
    }
    Ok(())
}

async fn rtdb_delete(
    client: &reqwest::Client,
    shard_url: &str,
    path: &str,
    id_token: &str,
) -> Result<(), MobileError> {
    let base = validate_origin(shard_url)?;
    let url = format!("{base}/{path}.json?auth={id_token}");
    let resp = client
        .delete(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| unavailable("Could not clear processed relay request"))?;
    if !resp.status().is_success() {
        return Err(unavailable("Mobile relay rejected delete"));
    }
    Ok(())
}

async fn handle_rtdb_request(
    state: &AppState,
    config: &Settings,
    client: &reqwest::Client,
    id_token: &str,
    tracker: &mut EventTracker,
    command: &PendingCommand,
) {
    let (Some(owner_uid), Some(instance_id)) =
        (config.owner_uid.as_deref(), config.instance_id.as_deref())
    else {
        return;
    };
    let envelope = if let Some(cached) = tracker.completed_commands.get(&command.id) {
        cached.clone()
    } else {
        let outcome = execute_command(state, config, command).await;
        let body = match outcome {
            Ok(result) => json!({
                "id": command.id,
                "status": "ok",
                "result": result,
                "error": Value::Null,
                "completedAt": Utc::now().to_rfc3339(),
            }),
            Err(error) => {
                tracing::warn!(
                    command_id = %command.id,
                    command_type = %command.kind,
                    error = %error,
                    "mobile RPC execution failed"
                );
                json!({
                    "id": command.id,
                    "status": "error",
                    "result": Value::Null,
                    "error": error,
                    "completedAt": Utc::now().to_rfc3339(),
                })
            }
        };
        tracker.record_completed_command(&command.id, body.clone());
        body
    };

    let res_path = format!("relay/{owner_uid}/{instance_id}/res/{}", command.id);
    if let Err(error) = rtdb_put(client, &config.shard_url, &res_path, id_token, &envelope).await {
        error.warn("Could not write mobile RPC response");
        return;
    }
    let req_path = format!("relay/{owner_uid}/{instance_id}/req/{}", command.id);
    let _ = rtdb_delete(client, &config.shard_url, &req_path, id_token).await;
}

const NOTIFY_RETRY_BASE: Duration = Duration::from_secs(5);
const NOTIFY_RETRY_MAX: Duration = Duration::from_secs(120);
const NOTIFY_RETRY_MAX_ATTEMPTS: u32 = 6;
const RTDB_SSE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const RTDB_HEALTHY_STREAM_THRESHOLD: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamExit {
    PlannedRefresh,
    DisabledOrSwitched,
    UnexpectedDisconnect,
}

fn next_reconnect_backoff(current: Duration, stream_uptime: Duration) -> (Duration, Duration) {
    let delay = if stream_uptime >= RTDB_HEALTHY_STREAM_THRESHOLD {
        RTDB_RECONNECT_BASE
    } else {
        current
    };
    let next = (delay * 2).min(RTDB_RECONNECT_MAX);
    (delay, next)
}

#[derive(Debug, Default)]
struct NotifyRetryState {
    pending: bool,
    attempts: u32,
    next_attempt_at: Option<Instant>,
}

impl NotifyRetryState {
    fn clear(&mut self) {
        self.pending = false;
        self.attempts = 0;
        self.next_attempt_at = None;
    }

    fn record_failure(&mut self, now: Instant) {
        self.pending = true;
        if self.attempts < NOTIFY_RETRY_MAX_ATTEMPTS {
            let shift = self.attempts.min(5);
            let delay = NOTIFY_RETRY_BASE
                .saturating_mul(1u32 << shift)
                .min(NOTIFY_RETRY_MAX);
            self.attempts += 1;
            self.next_attempt_at = Some(now + delay);
        } else {
            self.next_attempt_at = None;
        }
    }

    fn reset_for_fresh_trigger(&mut self) {
        self.attempts = 0;
        self.next_attempt_at = None;
    }
}

/// Zero-polling background mobile relay loop.
///
/// - When unpaired: sleeps passively on `mobile_wakeup` (0 CPU, 0 network).
/// - When paired: holds ONE outbound HTTPS SSE stream to the realtime relay
///   for instant on-demand RPCs from the phone, and sends event-only
///   `POST /notify` pushes strictly when local `UiRevisions` produces a real
///   task/conversation/workflow event.
pub async fn run(state: AppState) {
    let mut ui_rx = state.db.subscribe_ui_revisions();
    let _ = ui_rx.borrow_and_update();
    let mut tracker = EventTracker::default();
    let mut notify_retry = NotifyRetryState::default();
    let mut backoff = RTDB_RECONNECT_BASE;

    let rest_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let sse_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    loop {
        let config = match Settings::load(&state.config().system.data_dir) {
            Ok(cfg) => cfg,
            Err(error) => {
                error.warn("Could not load Mobile relay settings");
                tokio::time::sleep(backoff).await;
                continue;
            }
        };

        let Ok(instance_id) = config.connected() else {
            tracker.reset_for_instance(None);
            notify_retry.clear();
            {
                let mut status = state.mobile_status.write().unwrap();
                status.connected = false;
                status.last_error = None;
            }
            // Idle wait until paired — ZERO polling!
            state.mobile_wakeup.notified().await;
            backoff = RTDB_RECONNECT_BASE;
            continue;
        };

        let instance_id = instance_id.to_string();
        let Some(owner_uid) = config.owner_uid.clone().filter(|u| is_safe_remote_id(u)) else {
            {
                let mut status = state.mobile_status.write().unwrap();
                status.connected = false;
                status.last_error = Some("Incomplete mobile pairing; reconnect in Settings".into());
            }
            state.mobile_wakeup.notified().await;
            continue;
        };

        if tracker.instance_id.as_deref() != Some(instance_id.as_str()) {
            notify_retry.clear();
        }
        tracker.reset_for_instance(Some(&instance_id));
        if !tracker.initialized {
            // Establish local baseline with ZERO network traffic.
            if let Ok(baseline) = collect_notification_events(&state, &config, &tracker) {
                commit_event_batch(&mut tracker, baseline);
            }
        }

        let auth = match RtdbAuthSession::refresh(&config).await {
            Ok(session) => session,
            Err(error) => {
                error.warn("Mobile relay auth refresh failed");
                {
                    let mut status = state.mobile_status.write().unwrap();
                    status.connected = false;
                    status.last_error = Some(error.message.clone());
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = state.mobile_wakeup.notified() => {}
                }
                backoff = (backoff * 2).min(RTDB_RECONNECT_MAX);
                continue;
            }
        };

        let Ok(shard_origin) = validate_origin(&config.shard_url) else {
            {
                let mut status = state.mobile_status.write().unwrap();
                status.connected = false;
                status.last_error = Some("Invalid mobile relay shard URL".into());
            }
            state.mobile_wakeup.notified().await;
            continue;
        };

        let presence_path = format!("relay/{owner_uid}/{instance_id}/presence");
        let sse_url = format!(
            "{shard_origin}/relay/{owner_uid}/{instance_id}/req.json?auth={}",
            auth.id_token
        );
        let sse_connect = tokio::select! {
            res = tokio::time::timeout(
                RTDB_SSE_HANDSHAKE_TIMEOUT,
                sse_client
                    .get(&sse_url)
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .send(),
            ) => res,
            _ = state.mobile_wakeup.notified() => {
                backoff = RTDB_RECONNECT_BASE;
                continue;
            }
        };

        let mut response = match sse_connect {
            Ok(Ok(resp)) if resp.status().is_success() => {
                // Mark online presence once the SSE stream is established.
                let _ = rtdb_put(
                    &rest_client,
                    &shard_origin,
                    &presence_path,
                    &auth.id_token,
                    &json!({
                        "online": true,
                        "version": env!("CARGO_PKG_VERSION"),
                        "updatedAt": Utc::now().to_rfc3339(),
                    }),
                )
                .await;
                {
                    let mut status = state.mobile_status.write().unwrap();
                    status.connected = true;
                    status.last_sync_at = Some(Utc::now().to_rfc3339());
                    status.last_error = None;
                }
                resp
            }
            Ok(Ok(resp)) => {
                let code = resp.status();
                tracing::warn!(status = %code, "Mobile relay SSE stream rejected");
                {
                    let mut status = state.mobile_status.write().unwrap();
                    status.connected = false;
                    status.last_error = Some(format!("Mobile relay stream rejected ({code})"));
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = state.mobile_wakeup.notified() => {}
                }
                backoff = (backoff * 2).min(RTDB_RECONNECT_MAX);
                continue;
            }
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("Mobile relay SSE stream could not connect before timeout");
                {
                    let mut status = state.mobile_status.write().unwrap();
                    status.connected = false;
                    status.last_error = Some("Cannot reach mobile relay stream".into());
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = state.mobile_wakeup.notified() => {}
                }
                backoff = (backoff * 2).min(RTDB_RECONNECT_MAX);
                continue;
            }
        };

        let connected_at = Instant::now();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut current_event = String::new();
        let mut current_data = String::new();
        let mut active_session_until: Option<Instant> = None;
        let mut poke_rev: u64 = 0;

        // Flush any notifications that failed earlier or occurred while disconnected.
        if notify_retry.pending || ui_rx.has_changed().unwrap_or(false) {
            let _ = ui_rx.borrow_and_update();
            notify_retry.reset_for_fresh_trigger();
            match flush_events_if_any(&state, &config, &mut tracker).await {
                Ok(sent) => {
                    notify_retry.clear();
                    if sent > 0 {
                        let mut status = state.mobile_status.write().unwrap();
                        status.last_sync_at = Some(Utc::now().to_rfc3339());
                    }
                }
                Err(error) => {
                    error
                        .warn("Mobile notification delivery failed on reconnect; scheduling retry");
                    notify_retry.record_failure(Instant::now());
                }
            }
        }

        let stream_exit = loop {
            let token_sleep =
                tokio::time::sleep_until(tokio::time::Instant::from_std(auth.refresh_at));
            let retry_sleep = async {
                match notify_retry.next_attempt_at {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = token_sleep => {
                    // Refresh Firebase ID token cleanly (~once per 55 minutes).
                    break StreamExit::PlannedRefresh;
                }
                _ = retry_sleep => {
                    notify_retry.next_attempt_at = None;
                    let current_cfg = Settings::load(&state.config().system.data_dir).unwrap_or_else(|_| config.clone());
                    if !current_cfg.enabled {
                        break StreamExit::DisabledOrSwitched;
                    }
                    match flush_events_if_any(&state, &current_cfg, &mut tracker).await {
                        Ok(sent) => {
                            notify_retry.clear();
                            if sent > 0 {
                                let mut status = state.mobile_status.write().unwrap();
                                status.last_sync_at = Some(Utc::now().to_rfc3339());
                            }
                        }
                        Err(error) => {
                            error.warn("Mobile notification retry failed");
                            notify_retry.record_failure(Instant::now());
                        }
                    }
                }
                _ = state.mobile_wakeup.notified() => {
                    let latest = Settings::load(&state.config().system.data_dir).unwrap_or_default();
                    if !latest.enabled || latest.instance_id.as_deref() != Some(instance_id.as_str()) {
                        let _ = rtdb_put(
                            &rest_client,
                            &shard_origin,
                            &presence_path,
                            &auth.id_token,
                            &json!({
                                "online": false,
                                "updatedAt": Utc::now().to_rfc3339(),
                            }),
                        )
                        .await;
                        break StreamExit::DisabledOrSwitched;
                    }
                    // Reload preferences without dropping SSE stream.
                }
                changed = ui_rx.changed() => {
                    if changed.is_err() {
                        break StreamExit::DisabledOrSwitched;
                    }
                    tokio::time::sleep(UI_COALESCE_WINDOW).await;
                    let _ = ui_rx.borrow_and_update();
                    let current_cfg = Settings::load(&state.config().system.data_dir).unwrap_or_else(|_| config.clone());
                    if !current_cfg.enabled {
                        break StreamExit::DisabledOrSwitched;
                    }
                    notify_retry.reset_for_fresh_trigger();
                    match flush_events_if_any(&state, &current_cfg, &mut tracker).await {
                        Ok(sent) => {
                            notify_retry.clear();
                            if sent > 0 {
                                let mut status = state.mobile_status.write().unwrap();
                                status.last_sync_at = Some(Utc::now().to_rfc3339());
                            }
                        }
                        Err(error) => {
                            error.warn("Mobile notification delivery failed; scheduling retry");
                            notify_retry.record_failure(Instant::now());
                        }
                    }
                    // Only send a tiny RTDB poke if a mobile app session was recently active.
                    if active_session_until.is_some_and(|deadline| deadline > Instant::now()) {
                        poke_rev = poke_rev.saturating_add(1);
                        let poke_path = format!("relay/{owner_uid}/{instance_id}/poke");
                        let _ = rtdb_put(
                            &rest_client,
                            &shard_origin,
                            &poke_path,
                            &auth.id_token,
                            &json!({
                                "rev": poke_rev,
                                "updatedAt": Utc::now().to_rfc3339(),
                            }),
                        )
                        .await;
                    }
                }
                chunk_res = tokio::time::timeout(RTDB_SSE_READ_TIMEOUT, response.chunk()) => {
                    match chunk_res {
                        Ok(Ok(Some(bytes))) => {
                            if line_buf.len() + bytes.len() > MAX_SSE_LINE_BYTES {
                                tracing::warn!("Mobile relay SSE buffer exceeded limit; reconnecting");
                                break StreamExit::UnexpectedDisconnect;
                            }
                            line_buf.extend_from_slice(&bytes);
                            let mut frame_exit: Option<StreamExit> = None;
                            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                                let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                                let line = String::from_utf8_lossy(&raw_line)
                                    .trim_end_matches(['\r', '\n'])
                                    .to_string();
                                if line.is_empty() {
                                    if !current_event.is_empty() || !current_data.is_empty() {
                                        if let Some(ev) = parse_rtdb_sse_frame(&current_event, &current_data) {
                                            match ev {
                                                RtdbSseEvent::KeepAlive => {}
                                                RtdbSseEvent::AuthRevoked | RtdbSseEvent::Cancel => {
                                                    frame_exit = Some(StreamExit::UnexpectedDisconnect);
                                                }
                                                RtdbSseEvent::Requests(commands) => {
                                                    active_session_until = Some(Instant::now() + ACTIVE_SESSION_WINDOW);
                                                    let current_cfg = Settings::load(&state.config().system.data_dir)
                                                        .unwrap_or_else(|_| config.clone());
                                                    if !current_cfg.enabled
                                                        || current_cfg.instance_id.as_deref() != Some(instance_id.as_str())
                                                    {
                                                        frame_exit = Some(StreamExit::DisabledOrSwitched);
                                                        break;
                                                    }
                                                    for cmd in commands {
                                                        handle_rtdb_request(
                                                            &state,
                                                            &current_cfg,
                                                            &rest_client,
                                                            &auth.id_token,
                                                            &mut tracker,
                                                            &cmd,
                                                        )
                                                        .await;
                                                    }
                                                    let mut status = state.mobile_status.write().unwrap();
                                                    status.last_sync_at = Some(Utc::now().to_rfc3339());
                                                }
                                            }
                                        }
                                        current_event.clear();
                                        current_data.clear();
                                    }
                                    if frame_exit.is_some() {
                                        break;
                                    }
                                } else if let Some(rest) = line.strip_prefix("event:") {
                                    current_event = rest.trim().to_string();
                                } else if let Some(rest) = line.strip_prefix("data:") {
                                    if !current_data.is_empty() {
                                        current_data.push('\n');
                                    }
                                    current_data.push_str(rest.trim_start());
                                }
                            }
                            if let Some(exit) = frame_exit {
                                break exit;
                            }
                        }
                        Ok(Ok(None)) => {
                            // Stream closed by server; back off before reconnecting.
                            break StreamExit::UnexpectedDisconnect;
                        }
                        Ok(Err(_)) | Err(_) => {
                            // Network error or keep-alive timeout; back off before reconnecting.
                            break StreamExit::UnexpectedDisconnect;
                        }
                    }
                }
            }
        };

        match stream_exit {
            StreamExit::PlannedRefresh | StreamExit::DisabledOrSwitched => {
                backoff = RTDB_RECONNECT_BASE;
            }
            StreamExit::UnexpectedDisconnect => {
                let (delay, next_backoff) = next_reconnect_backoff(backoff, connected_at.elapsed());
                {
                    let mut status = state.mobile_status.write().unwrap();
                    status.connected = false;
                }
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {
                        backoff = next_backoff;
                    }
                    _ = state.mobile_wakeup.notified() => {
                        backoff = RTDB_RECONNECT_BASE;
                    }
                }
            }
        }
    }
}

// -- On-Demand Read RPC Handlers (Zero Continuous Mirroring) --

fn build_agent_catalog(state: &AppState) -> Result<(Vec<Value>, HashMap<String, String>), String> {
    let runtime_config = state.config();
    let agents_list = AgentRegistry::new(state.db.clone())
        .list()
        .map_err(|e| e.to_string())?;
    let mut agent_names = HashMap::new();
    let agents_json = agents_list
        .iter()
        .map(|record| {
            let agent_cfg = runtime_config.agents.iter().find(|a| a.name == record.name);
            let display_name = agent_cfg
                .map(|c| c.context_label())
                .unwrap_or_else(|| record.name.clone());
            agent_names.insert(record.id.clone(), display_name.clone());
            let harness = Some(record.backend.clone());
            let model = agent_cfg.and_then(|c| {
                c.runner
                    .model
                    .clone()
                    .or_else(|| c.llm.as_ref().and_then(|l| l.model.clone()))
            });
            json!({
                "id": record.id,
                "name": display_name,
                "projectId": record.project_id,
                "status": record.status,
                "harness": harness,
                "model": model,
            })
        })
        .collect();
    Ok((agents_json, agent_names))
}

fn encode_task_summary(
    state: &AppState,
    config: &Settings,
    board: &TaskBoard,
    agent_names: &HashMap<String, String>,
    task: &Task,
) -> (Value, &'static str, bool) {
    let activity = board
        .activity_status(task)
        .unwrap_or_else(|_| task.status.as_str().to_string());
    let current_error = board.current_error(task).unwrap_or(None);
    let (mobile_status, mut needs_attention, mut attention_reason) =
        classify_task_status(task, &activity, current_error.as_deref());
    let pending_elicitations = pending_task_elicitations(state, &task.id);
    if !pending_elicitations.is_empty() {
        needs_attention = true;
        if let Some(question) = pending_elicitations[0]
            .get("message")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            attention_reason = Some(truncate_preview(question, MAX_PREVIEW_CHARS));
        }
    }

    let pr_url = latest_task_pr_url(state, &task.id);
    let changed_file_count: usize = {
        let mut agent_ids = std::collections::BTreeSet::new();
        if let Some(agent_id) = task.agent_id.as_deref().filter(|a| !a.is_empty()) {
            agent_ids.insert(agent_id.to_string());
        }
        if let Ok(threads) =
            xpressclaw_core::tasks::threads::TaskThreadManager::new(state.db.clone()).list(&task.id)
        {
            for thread in threads {
                if thread.status != "cancelled" {
                    if let Some(agent_id) = thread.agent_id.filter(|a| !a.is_empty()) {
                        agent_ids.insert(agent_id);
                    }
                }
            }
        }
        agent_ids
            .into_iter()
            .filter_map(|agent_id| {
                xpressclaw_core::tasks::directories::list(&state.db, &task.id, &agent_id).ok()
            })
            .flat_map(|dirs| dirs.into_iter())
            .map(|d| d.files.len())
            .sum()
    };
    let default_thread_id = task.default_thread_id.as_deref().unwrap_or(&task.id);
    let (message_count, last_message_preview) =
        task_message_summary(state, &task.id, default_thread_id);
    let agent_name = task
        .agent_id
        .as_deref()
        .and_then(|id| agent_names.get(id).cloned())
        .or_else(|| task.agent_id.clone());

    let value = json!({
        "id": task.id,
        "instanceId": config.instance_id.as_deref().unwrap_or(""),
        "instanceName": config.name,
        "projectId": task.project_id,
        "agentId": task.agent_id,
        "agentName": agent_name,
        "title": task.title,
        "description": task.description,
        "status": mobile_status,
        "priority": task.priority,
        "needsAttention": needs_attention,
        "attentionReason": attention_reason,
        "pendingElicitations": pending_elicitations,
        "prUrl": pr_url,
        "changedFileCount": changed_file_count,
        "messageCount": message_count,
        "lastMessagePreview": last_message_preview,
        "createdAt": to_iso8601_utc(&task.created_at),
        "updatedAt": to_iso8601_utc(&task.updated_at),
    });
    (value, mobile_status, needs_attention)
}

fn cmd_get_overview(state: &AppState, config: &Settings) -> Result<Value, String> {
    let projects_list = ProjectManager::new(state.db.clone())
        .list()
        .map_err(|e| e.to_string())?;
    let projects_json: Vec<Value> = projects_list
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "description": p.description,
            })
        })
        .collect();
    let (agents_json, agent_names) = build_agent_catalog(state)?;

    let board = TaskBoard::new(state.db.clone());
    let tasks = board
        .list_recent_page(&[], None, &[], None, MAX_LIST_TASKS, 0)
        .map_err(|e| e.to_string())?;
    let mut needs_attention = 0_usize;
    let mut working = 0_usize;
    let mut queued = 0_usize;
    for task in &tasks {
        let (_, status, attn) = encode_task_summary(state, config, &board, &agent_names, task);
        if attn {
            needs_attention += 1;
        }
        if status == "working" {
            working += 1;
        } else if matches!(status, "queued" | "scheduled") {
            queued += 1;
        }
    }
    let conversations_count = ConversationManager::new(state.db.clone())
        .list(MAX_LIST_CONVERSATIONS)
        .map(|v| v.len())
        .unwrap_or(0);
    let workflows_count = WorkflowManager::new(state.db.clone())
        .list()
        .map(|v| v.len())
        .unwrap_or(0);

    Ok(json!({
        "instance": {
            "id": config.instance_id.as_deref().unwrap_or(""),
            "name": config.name,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "projects": projects_json,
        "agents": agents_json,
        "counts": {
            "needsAttention": needs_attention,
            "working": working,
            "queued": queued,
            "totalTasks": tasks.len(),
            "conversations": conversations_count,
            "workflows": workflows_count,
        },
    }))
}

fn cmd_list_tasks(state: &AppState, config: &Settings, payload: &Value) -> Result<Value, String> {
    let filter = optional_str(payload, "filter").unwrap_or("all");
    let search = optional_str(payload, "search")
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);
    let limit = optional_i64(payload, "limit")
        .unwrap_or(MAX_LIST_TASKS)
        .clamp(1, MAX_LIST_TASKS);

    let (_, agent_names) = build_agent_catalog(state)?;
    let board = TaskBoard::new(state.db.clone());
    let page_size = MAX_LIST_TASKS;
    let mut offset: i64 = 0;
    let mut out = Vec::new();

    loop {
        let tasks = board
            .list_recent_page(&[], None, &[], None, page_size, offset)
            .map_err(|e| e.to_string())?;
        let fetched_len = tasks.len();
        if fetched_len == 0 {
            break;
        }
        for task in &tasks {
            if let Some(ref q) = search {
                let agent_label = task
                    .agent_id
                    .as_deref()
                    .and_then(|id| agent_names.get(id).map(String::as_str))
                    .unwrap_or("");
                let haystack = format!(
                    "{} {} {} {}",
                    task.title.to_lowercase(),
                    task.description.as_deref().unwrap_or("").to_lowercase(),
                    task.agent_id.as_deref().unwrap_or("").to_lowercase(),
                    agent_label.to_lowercase(),
                );
                if !haystack.contains(q) {
                    continue;
                }
            }
            let (encoded, status, needs_attention) =
                encode_task_summary(state, config, &board, &agent_names, task);
            let matches_filter = match filter {
                "attention" => needs_attention,
                "active" => matches!(
                    status,
                    "working"
                        | "queued"
                        | "scheduled"
                        | "input"
                        | "blocked"
                        | "review"
                        | "waiting"
                        | "pending"
                ),
                "done" => matches!(status, "done" | "cancelled" | "failed"),
                _ => true,
            };
            if !matches_filter {
                continue;
            }
            out.push(encoded);
            if out.len() >= limit as usize {
                break;
            }
        }
        if out.len() >= limit as usize || (fetched_len as i64) < page_size {
            break;
        }
        offset += fetched_len as i64;
    }

    Ok(json!({ "tasks": out }))
}

fn cmd_get_task_detail(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let task_id = required_str(payload, "taskId")?;
    let after_id = optional_i64(payload, "afterId");
    let (_, agent_names) = build_agent_catalog(state)?;
    let board = TaskBoard::new(state.db.clone());
    let task = board.get(task_id).map_err(|e| e.to_string())?;
    let (task_json, _, _) = encode_task_summary(state, config, &board, &agent_names, &task);
    let pending_elicitations = pending_task_elicitations(state, task_id);

    let messages = TaskConversation::new(state.db.clone())
        .get_messages_after(task_id, after_id)
        .map_err(|e| e.to_string())?;
    let (selected, has_more) =
        select_message_batch(messages, MAX_FETCH_MESSAGES, after_id.is_some());
    let encoded_msgs: Vec<Value> = selected.iter().map(encode_task_message).collect();

    Ok(json!({
        "task": task_json,
        "messages": encoded_msgs,
        "pendingElicitations": pending_elicitations,
        "hasMore": has_more,
        "count": encoded_msgs.len(),
    }))
}

fn cmd_list_conversations(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let limit = optional_i64(payload, "limit")
        .unwrap_or(MAX_LIST_CONVERSATIONS)
        .clamp(1, MAX_LIST_CONVERSATIONS);
    let conv_mgr = ConversationManager::new(state.db.clone());
    let list = conv_mgr.list(limit).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(list.len());
    for conv in &list {
        let participant_ids: Vec<String> = conv
            .participants
            .iter()
            .filter(|p| p.participant_type == "agent")
            .map(|p| p.participant_id.clone())
            .collect();
        let latest_msg = conv_mgr
            .get_messages(&conv.id, 1, None)
            .ok()
            .and_then(|mut v| v.pop());
        let last_preview = latest_msg
            .as_ref()
            .map(|m| truncate_preview(&m.content, MAX_PREVIEW_CHARS));
        out.push(json!({
            "id": conv.id,
            "instanceId": config.instance_id.as_deref().unwrap_or(""),
            "instanceName": config.name,
            "projectId": conv.project_id,
            "title": conv.title,
            "participantIds": participant_ids,
            "lastMessagePreview": last_preview,
            "createdAt": to_iso8601_utc(&conv.created_at),
            "updatedAt": to_iso8601_utc(conv.last_message_at.as_deref().unwrap_or(&conv.updated_at)),
        }));
    }
    Ok(json!({ "conversations": out }))
}

fn cmd_get_conversation_messages(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let conv_id = required_str(payload, "conversationId")?;
    let after_id = optional_i64(payload, "afterId");
    let conv_mgr = ConversationManager::new(state.db.clone());
    let conv = conv_mgr.get(conv_id).map_err(|e| e.to_string())?;
    let participant_ids: Vec<String> = conv
        .participants
        .iter()
        .filter(|p| p.participant_type == "agent")
        .map(|p| p.participant_id.clone())
        .collect();
    let messages = match after_id {
        Some(pivot) => conv_mgr.get_messages_after(conv_id, pivot),
        None => conv_mgr.get_messages(conv_id, MAX_FETCH_MESSAGES as i64, None),
    }
    .map_err(|e| e.to_string())?;
    let (selected, has_more) =
        select_message_batch(messages, MAX_FETCH_MESSAGES, after_id.is_some());
    let encoded: Vec<Value> = selected
        .iter()
        .map(|m| encode_conversation_message(&conv_mgr, m))
        .collect();
    let deleted_ids: Vec<String> = conv_mgr
        .deleted_message_ids(conv_id)
        .unwrap_or_default()
        .into_iter()
        .map(|id| id.to_string())
        .collect();

    Ok(json!({
        "conversation": {
            "id": conv.id,
            "instanceId": config.instance_id.as_deref().unwrap_or(""),
            "instanceName": config.name,
            "projectId": conv.project_id,
            "title": conv.title,
            "participantIds": participant_ids,
            "createdAt": to_iso8601_utc(&conv.created_at),
            "updatedAt": to_iso8601_utc(conv.last_message_at.as_deref().unwrap_or(&conv.updated_at)),
        },
        "messages": encoded,
        "deletedMessageIds": deleted_ids,
        "hasMore": has_more,
        "count": encoded.len(),
    }))
}

fn cmd_list_workflows(state: &AppState) -> Result<Value, String> {
    let wf_mgr = WorkflowManager::new(state.db.clone());
    let inst_mgr = InstanceManager::new(state.db.clone());
    let workflows_list = wf_mgr.list().map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(workflows_list.len());
    for wf in &workflows_list {
        let input_schema = parse_workflow_input_schema(&wf.yaml_content);
        let recent_runs: Vec<Value> = inst_mgr
            .list_instances(&wf.id, MAX_WORKFLOW_RECENT_RUNS)
            .unwrap_or_default()
            .into_iter()
            .map(|run| {
                json!({
                    "id": run.id,
                    "status": run.status,
                    "startedAt": to_iso8601_utc(&run.started_at),
                    "completedAt": run.completed_at.as_deref().map(to_iso8601_utc),
                    "error": run.error_message,
                })
            })
            .collect();
        out.push(json!({
            "id": wf.id,
            "name": wf.name,
            "description": wf.description,
            "enabled": wf.enabled,
            "inputSchema": input_schema,
            "recentRuns": recent_runs,
            "updatedAt": to_iso8601_utc(&wf.updated_at),
        }));
    }
    Ok(json!({ "workflows": out }))
}

fn classify_task_status(
    task: &Task,
    activity_status: &str,
    current_error: Option<&str>,
) -> (&'static str, bool, Option<String>) {
    match activity_status {
        "waiting_for_input" => ("input", true, Some("Waiting for user input".to_string())),
        "blocked" => (
            "blocked",
            true,
            Some(
                current_error
                    .filter(|e| !e.is_empty())
                    .map(|e| truncate_preview(e, MAX_PREVIEW_CHARS))
                    .unwrap_or_else(|| "Task is blocked".to_string()),
            ),
        ),
        "awaiting_review" | "awaiting_parent_review" | "review" => {
            ("review", true, Some("Awaiting review".to_string()))
        }
        "completed" => ("done", false, None),
        "cancelled" => ("cancelled", false, None),
        "in_progress" => ("working", false, None),
        "queued" => ("queued", false, None),
        "backlog" => ("backlog", false, None),
        "scheduled" => ("scheduled", false, None),
        "waiting_for_dependencies" | "waiting_for_subtasks" => ("waiting", false, None),
        _ => {
            if let Some(err) = current_error.filter(|e| !e.is_empty()) {
                (
                    "failed",
                    true,
                    Some(truncate_preview(err, MAX_PREVIEW_CHARS)),
                )
            } else if task.status == TaskStatus::Completed {
                ("done", false, None)
            } else if task.status == TaskStatus::WaitingForInput {
                ("input", true, Some("Waiting for user input".to_string()))
            } else if task.status == TaskStatus::Blocked {
                ("blocked", true, Some("Task is blocked".to_string()))
            } else {
                ("pending", false, None)
            }
        }
    }
}

fn build_task_event(
    prefs: &NotificationPreferences,
    task: &Task,
    mobile_status: &str,
    attention_reason: Option<&str>,
    last_message_preview: Option<&str>,
) -> Option<(&'static str, String, String)> {
    match mobile_status {
        "input" if prefs.needs_input => Some((
            "task_input",
            format!("Input needed: {}", task.title),
            last_message_preview
                .or(attention_reason)
                .unwrap_or("Waiting for your response")
                .to_string(),
        )),
        "blocked" if prefs.blocked => Some((
            "task_blocked",
            format!("Task blocked: {}", task.title),
            attention_reason
                .or(last_message_preview)
                .unwrap_or("Task is blocked")
                .to_string(),
        )),
        "review" if prefs.review => Some((
            "task_review",
            format!("Review ready: {}", task.title),
            last_message_preview
                .or(attention_reason)
                .unwrap_or("Ready for review")
                .to_string(),
        )),
        "done" if prefs.completed => Some((
            "task_completed",
            format!("Task completed: {}", task.title),
            last_message_preview.unwrap_or("Task completed").to_string(),
        )),
        "failed" if prefs.failed => Some((
            "task_failed",
            format!("Task failed: {}", task.title),
            attention_reason
                .or(last_message_preview)
                .unwrap_or("Task execution failed")
                .to_string(),
        )),
        _ => None,
    }
}

fn encode_task_message(msg: &xpressclaw_core::tasks::conversation::TaskMessage) -> Value {
    let attachments: Vec<Value> = msg
        .attachments
        .iter()
        .map(|att| {
            json!({
                "id": att.id,
                "filename": att.name,
                "mimeType": att.mime_type,
                "sizeBytes": att.size,
            })
        })
        .collect();
    json!({
        "id": msg.id.to_string(),
        "seq": msg.id,
        "role": msg.role,
        "content": msg.content,
        "createdAt": to_iso8601_utc(&msg.timestamp),
        "attachments": attachments,
    })
}

fn encode_conversation_message(
    conv_mgr: &ConversationManager,
    msg: &xpressclaw_core::conversations::ConversationMessage,
) -> Value {
    let attachments: Vec<Value> = conv_mgr
        .attachments(msg.id)
        .unwrap_or_default()
        .into_iter()
        .map(|att| {
            json!({
                "id": att.id,
                "filename": att.name,
                "mimeType": att.mime_type,
                "sizeBytes": att.size,
            })
        })
        .collect();
    let role = if msg.sender_type == "user" {
        "user"
    } else {
        "assistant"
    };
    json!({
        "id": msg.id.to_string(),
        "seq": msg.id,
        "role": role,
        "senderName": msg.sender_name.as_deref().unwrap_or(&msg.sender_id),
        "content": msg.content,
        "createdAt": to_iso8601_utc(&msg.created_at),
        "attachments": attachments,
    })
}

fn parse_workflow_input_schema(yaml_content: &str) -> Vec<Value> {
    let Ok(def) = WorkflowDefinition::parse(yaml_content) else {
        return Vec::new();
    };
    let sorted: BTreeMap<_, _> = def.inputs.into_iter().collect();
    sorted
        .into_iter()
        .map(|(name, input)| {
            let type_str = match input.input_type {
                WorkflowInputType::String => "string",
                WorkflowInputType::Number => "number",
                WorkflowInputType::Boolean => "boolean",
                WorkflowInputType::Agent => "agent",
                WorkflowInputType::Json => "json",
            };
            let default_value = match input.default {
                Some(Value::String(s)) => s,
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            json!({
                "name": name,
                "label": title_case_label(&name),
                "type": type_str,
                "required": input.required,
                "defaultValue": default_value,
                "description": input.description,
            })
        })
        .collect()
}

fn title_case_label(name: &str) -> String {
    name.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn latest_task_pr_url(state: &AppState, task_id: &str) -> Option<String> {
    state.db.with_conn(|conn| {
        conn.query_row(
            "SELECT url FROM task_pull_requests
                 WHERE task_id = ?1 AND status != 'cancelled'
                 ORDER BY started_at DESC LIMIT 1",
            [task_id],
            |row| row.get::<_, String>(0),
        )
        .ok()
    })
}

fn pending_task_elicitations(state: &AppState, task_id: &str) -> Vec<Value> {
    let rows: Vec<(String, Option<String>, String)> = state
        .db
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT event_type, payload, created_at FROM session_events
                 WHERE task_id = ?1 AND event_type IN ('elicitation_pending', 'elicitation_resolved')
                 ORDER BY id ASC",
            )?;
            let mapped = stmt
                .query_map([task_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            Ok::<_, xpressclaw_core::error::Error>(mapped)
        })
        .unwrap_or_default();

    let mut order: Vec<String> = Vec::new();
    let mut active: HashMap<String, Value> = HashMap::new();
    for (event_type, payload_raw, created_at) in rows {
        let Some(payload) = payload_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        else {
            continue;
        };
        let Some(elicitation_id) = payload
            .get("elicitationId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if event_type == "elicitation_pending" {
            if !active.contains_key(elicitation_id) {
                order.push(elicitation_id.to_string());
            }
            active.insert(
                elicitation_id.to_string(),
                json!({
                    "id": elicitation_id,
                    "message": payload.get("message").and_then(Value::as_str).unwrap_or(""),
                    "mode": payload.get("mode").and_then(Value::as_str).unwrap_or("form"),
                    "url": payload.get("url").cloned().unwrap_or(Value::Null),
                    "requestedSchema": payload.get("requestedSchema").cloned().unwrap_or(Value::Null),
                    "createdAt": to_iso8601_utc(&created_at),
                }),
            );
        } else if event_type == "elicitation_resolved" {
            active.remove(elicitation_id);
        }
    }

    order
        .into_iter()
        .filter_map(|id| active.remove(&id))
        .collect()
}

fn latest_conversation_assistant_msg_id(state: &AppState, conv_id: &str) -> i64 {
    state.db.with_conn(|conn| {
        conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM conversation_messages
             WHERE conversation_id = ?1 AND sender_type != 'user'",
            [conv_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
    })
}

fn task_message_summary(
    state: &AppState,
    task_id: &str,
    default_thread_id: &str,
) -> (i64, Option<String>) {
    state.db.with_conn(|conn| {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_messages
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2",
                [task_id, default_thread_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let preview: Option<String> = conn
            .query_row(
                "SELECT content FROM task_messages
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                 ORDER BY id DESC LIMIT 1",
                [task_id, default_thread_id],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .map(|c| truncate_preview(&c, MAX_PREVIEW_CHARS));
        (count, preview)
    })
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn to_iso8601_utc(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Utc::now().to_rfc3339();
    }
    if chrono::DateTime::parse_from_rfc3339(trimmed).is_ok() {
        return trimmed.to_string();
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return format!("{}Z", naive.format("%Y-%m-%dT%H:%M:%S"));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
        return format!("{}Z", naive.format("%Y-%m-%dT%H:%M:%S"));
    }
    trimmed.to_string()
}

fn compact_timestamp(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(20)
        .collect()
}

// -- Command Execution --

async fn execute_command(
    state: &AppState,
    config: &Settings,
    command: &PendingCommand,
) -> Result<Value, String> {
    match command.kind.as_str() {
        // On-demand read RPCs (zero continuous mirroring)
        "get_overview" => cmd_get_overview(state, config),
        "list_tasks" => cmd_list_tasks(state, config, &command.payload),
        "get_task_detail" => cmd_get_task_detail(state, config, &command.payload),
        "list_conversations" => cmd_list_conversations(state, config, &command.payload),
        "get_conversation_messages" => {
            cmd_get_conversation_messages(state, config, &command.payload)
        }
        "list_workflows" => cmd_list_workflows(state),
        // Mutation RPCs
        "task_create" => cmd_task_create(state, &command.payload),
        "task_reply" => cmd_task_reply(state, &command.payload).await,
        "task_status" => cmd_task_status(state, &command.payload).await,
        "task_elicitation_respond" => cmd_task_elicitation_respond(state, &command.payload),
        "conversation_create" => cmd_conversation_create(state, &command.payload),
        "conversation_send" => cmd_conversation_send(state, &command.payload),
        "workflow_run" => cmd_workflow_run(state, &command.payload),
        // Backward-compatible message fetch aliases
        "fetch_task_messages" => cmd_get_task_detail(state, config, &command.payload),
        "fetch_conversation_messages" => {
            cmd_get_conversation_messages(state, config, &command.payload)
        }
        // Workspace file, diff, and attachment RPCs
        "fetch_workspace_tree" => cmd_fetch_workspace_tree(state, &command.payload).await,
        "fetch_workspace_file" => cmd_fetch_workspace_file(state, config, &command.payload).await,
        "fetch_workspace_diff" => cmd_fetch_workspace_diff(state, config, &command.payload).await,
        "fetch_attachment" => cmd_fetch_attachment(state, config, &command.payload).await,
        other => Err(format!("unsupported command type: {other}")),
    }
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required field '{key}'"))
}

fn optional_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn optional_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

fn cmd_task_create(state: &AppState, payload: &Value) -> Result<Value, String> {
    let title = required_str(payload, "title")?;
    let agent_id = required_str(payload, "agentId")?;
    let description = optional_str(payload, "description").map(str::to_string);
    let priority = payload
        .get("priority")
        .and_then(Value::as_i64)
        .map(|p| p.clamp(-10, 100) as i32);
    let project_id = optional_str(payload, "projectId");

    let context = Some(json!({
        "origin": "mobile",
        "project_id": project_id,
    }));

    let board = TaskBoard::new(state.db.clone());
    let task = board
        .create(&CreateTask {
            backlog: false,
            start_after: None,
            title: title.to_string(),
            description,
            agent_id: Some(agent_id.to_string()),
            parent_task_id: None,
            sop_id: None,
            conversation_id: None,
            priority,
            context,
        })
        .map_err(|e| e.to_string())?;

    if let Some(assigned) = task.agent_id.as_ref().filter(|_| !task.backlog) {
        let queue = TaskQueue::new(state.db.clone());
        if let Err(e) = queue.enqueue(&task.id, assigned) {
            tracing::warn!(task_id = %task.id, agent_id = %assigned, error = %e, "mobile task enqueue failed");
        }
    }
    let refreshed = board.get(&task.id).map_err(|e| e.to_string())?;
    let activity = board
        .activity_status(&refreshed)
        .unwrap_or_else(|_| refreshed.status.as_str().to_string());
    let (status, _, _) = classify_task_status(&refreshed, &activity, None);
    Ok(json!({
        "taskId": refreshed.id,
        "status": status,
    }))
}

async fn cmd_task_reply(state: &AppState, payload: &Value) -> Result<Value, String> {
    let task_id = required_str(payload, "taskId")?;
    let content = required_str(payload, "content")?;

    let board = TaskBoard::new(state.db.clone());
    let task = board.get(task_id).map_err(|e| e.to_string())?;
    let sessions = SessionManager::new(state.db.clone());

    let default_thread_id = task.default_thread_id.as_deref().unwrap_or(task_id);
    let active_attempt = if let Some(agent_id) = task.agent_id.as_ref().filter(|_| !task.backlog) {
        sessions
            .ensure(agent_id, Some(agent_id))
            .map_err(|e| e.to_string())?;
        sessions
            .thread_activity_feed(task_id, default_thread_id, None, None, 1, 50)
            .map_err(|e| e.to_string())?
            .attempts
            .into_iter()
            .find(|attempt| {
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
    let (msg, _continuation) = conv
        .add_user_message_with_attachments_and_enqueue(
            task_id,
            task.agent_id.as_deref(),
            content,
            &[],
        )
        .map_err(|e| e.to_string())?;

    if let Some(agent_id) = task.agent_id.as_ref().filter(|_| !task.backlog) {
        let _ = sessions.append_event(
            agent_id,
            xpressclaw_core::sessions::NewEvent {
                attempt_id: None,
                task_id: Some(task_id),
                source_type: "user",
                source_id: Some("mobile-user"),
                event_type: "task_message_received",
                summary: &truncate_preview(content, MAX_PREVIEW_CHARS),
                payload: json!({
                    "role": "user",
                    "content": content,
                    "origin": "mobile",
                }),
            },
        );
        if let Some(active_attempt) = active_attempt {
            if waiting_for_input {
                state
                    .interrupt_attempt(&active_attempt.id)
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                state
                    .turn_controls
                    .request_interrupt(&active_attempt.id, AcpInterruptMode::AfterTool);
                state.monitor_guidance_interrupt(active_attempt.id.clone());
            }
        }
    }

    Ok(json!({
        "taskId": task_id,
        "messageId": msg.id.to_string(),
    }))
}

async fn cmd_task_status(state: &AppState, payload: &Value) -> Result<Value, String> {
    let task_id = required_str(payload, "taskId")?;
    let raw_status = required_str(payload, "status")?;
    let target_status = match raw_status {
        "done" | "completed" => "completed",
        "input" | "waiting_for_input" => "waiting_for_input",
        "working" | "in_progress" => "in_progress",
        "pending" => "pending",
        "blocked" => "blocked",
        "cancelled" | "canceled" => "cancelled",
        other => return Err(format!("invalid task status: {other}")),
    };

    let board = TaskBoard::new(state.db.clone());
    board
        .ensure_locally_managed(task_id)
        .map_err(|e| e.to_string())?;

    if target_status == "completed" {
        let task = board.get(task_id).map_err(|e| e.to_string())?;
        if task.parent_review_required {
            return Err(
                "The parent Agent must review and accept this delegated result before completion"
                    .to_string(),
            );
        }
        if !board
            .subtasks_complete(task_id)
            .map_err(|e| e.to_string())?
        {
            return Err("all subtasks must be completed first".to_string());
        }
        let parked_attempts = SessionManager::new(state.db.clone())
            .task_activity(task_id, None, None, 1, 50)
            .map_err(|e| e.to_string())?
            .attempts
            .into_iter()
            .filter(|attempt| attempt.status == "waiting_for_input")
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>();
        for attempt_id in parked_attempts {
            state
                .interrupt_attempt(&attempt_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        let conversation = TaskConversation::new(state.db.clone());
        let workflows = WorkflowEngine::new(state.db.clone());
        board
            .complete_and_roll_up_with(task_id, None, |completed| {
                let output = conversation
                    .get_messages(&completed.id)
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .map(|m| m.content)
                    .unwrap_or_default();
                let _ = workflows.on_task_completed(&completed.id, "completed", &output);
                Ok(())
            })
            .map_err(|e| e.to_string())?;
    } else if target_status == "cancelled" {
        let sessions = SessionManager::new(state.db.clone());
        if let Some(cancelled) = sessions
            .cancel_task_attempts(task_id, "Work cancelled from mobile")
            .map_err(|e| e.to_string())?
        {
            if let Err(error) = WorkflowEngine::new(state.db.clone()).on_task_completed(
                task_id,
                "cancelled",
                "Work cancelled from mobile",
            ) {
                tracing::warn!(
                    task_id = task_id,
                    error = %error,
                    "failed to release workflows attached to mobile-cancelled task"
                );
            }
            state.elicitations.cancel_task(task_id);

            let mut sessions_to_stop = std::collections::BTreeMap::<String, bool>::new();
            for attempt in &cancelled {
                state.elicitations.cancel_attempt(&attempt.id);
                if let Err(error) = state.interrupt_attempt(&attempt.id).await {
                    tracing::warn!(
                        task_id = task_id,
                        attempt_id = %attempt.id,
                        error = %error,
                        "failed to interrupt active ACP attempt during mobile task cancellation"
                    );
                }
                sessions_to_stop
                    .entry(attempt.session_id.clone())
                    .and_modify(|has_container| {
                        *has_container |= attempt.container_id.is_some();
                    })
                    .or_insert(attempt.container_id.is_some());
            }

            // Stop affected container-backed sessions before releasing running
            // queue leases (matching routes/tasks.rs cancellation cleanup).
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

            state
                .db
                .with_conn(|conn| {
                    for queue_id in cancelled.iter().filter_map(|attempt| attempt.queue_id) {
                        conn.execute(
                            "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                                harness_response = 'cancelled from mobile'
                             WHERE id = ?1 AND status = 'running'",
                            [queue_id],
                        )?;
                    }
                    Ok::<_, xpressclaw_core::error::Error>(())
                })
                .map_err(|e| e.to_string())?;
        }
    } else {
        let task = board
            .update_status(task_id, target_status, None)
            .map_err(|e| e.to_string())?;
        if target_status == "in_progress" && !task.backlog {
            if let Some(agent_id) = task.agent_id.as_deref().filter(|id| !id.is_empty()) {
                TaskQueue::new(state.db.clone())
                    .ensure_enqueued(task_id, agent_id)
                    .map_err(|e| e.to_string())?;
            }
        }
    }

    let refreshed = board.get(task_id).map_err(|e| e.to_string())?;
    let activity = board
        .activity_status(&refreshed)
        .unwrap_or_else(|_| refreshed.status.as_str().to_string());
    let (status, _, _) = classify_task_status(&refreshed, &activity, None);
    Ok(json!({
        "taskId": task_id,
        "status": status,
    }))
}

fn cmd_task_elicitation_respond(state: &AppState, payload: &Value) -> Result<Value, String> {
    let task_id = required_str(payload, "taskId")?;
    let elicitation_id = required_str(payload, "elicitationId")?;
    let action = required_str(payload, "action")?;

    TaskBoard::new(state.db.clone())
        .get(task_id)
        .map_err(|e| e.to_string())?;
    if !matches!(action, "accept" | "decline" | "cancel") {
        return Err("action must be accept, decline, or cancel".to_string());
    }
    let mut wire = json!({ "action": action });
    if action == "accept" {
        let content = payload
            .get("content")
            .cloned()
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| json!({}));
        if !content.is_object() {
            return Err("accepted elicitation content must be an object".to_string());
        }
        wire["content"] = content;
    }
    let response: CreateElicitationResponse =
        serde_json::from_value(wire).map_err(|e| format!("invalid elicitation response: {e}"))?;
    let attempt_id = state
        .elicitations
        .respond(task_id, elicitation_id, response)
        .map_err(|err| match err {
            AcpElicitationResponseError::WrongTask => {
                "elicitation does not belong to this task".to_string()
            }
            AcpElicitationResponseError::NotFound | AcpElicitationResponseError::Closed => {
                "this question is no longer awaiting a response".to_string()
            }
        })?;
    state.db.bump_ui_domains(
        xpressclaw_core::db::ui_domains::TASKS | xpressclaw_core::db::ui_domains::SESSIONS,
    );
    if action == "accept" {
        let message = optional_str(payload, "message").unwrap_or("Answered the agent's question");
        let thread_id = SessionManager::new(state.db.clone())
            .get_attempt(&attempt_id)
            .ok()
            .and_then(|attempt| attempt.thread_id);
        let _ = TaskConversation::new(state.db.clone()).add_message_for_thread_with_attempt(
            task_id,
            thread_id.as_deref(),
            Some(&attempt_id),
            "user",
            message,
        );
    }
    Ok(json!({ "ok": true }))
}

fn cmd_conversation_create(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = required_str(payload, "projectId")?;
    let title = optional_str(payload, "title").map(str::to_string);
    let participant_ids: Vec<String> = payload
        .get("participantIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let registry = AgentRegistry::new(state.db.clone());
    for agent_id in &participant_ids {
        let belongs = registry
            .get(agent_id)
            .map(|a| a.project_id.as_deref() == Some(project_id))
            .unwrap_or(false);
        if !belongs {
            return Err(format!(
                "Agent '{agent_id}' does not belong to project '{project_id}'"
            ));
        }
    }

    let conversation = ConversationManager::new(state.db.clone())
        .create_in_project(
            Some(project_id),
            &CreateConversation {
                title,
                icon: None,
                participant_ids,
            },
        )
        .map_err(|e| e.to_string())?;
    Ok(json!({ "conversationId": conversation.id }))
}

fn cmd_conversation_send(state: &AppState, payload: &Value) -> Result<Value, String> {
    let conv_id = required_str(payload, "conversationId")?;
    let content = required_str(payload, "content")?;

    if xpressclaw_core::connect::ConnectJournal::new(state.db.clone())
        .is_linked(conv_id)
        .map_err(|e| e.to_string())?
    {
        return Err("This conversation belongs to Xpress AI Connect".to_string());
    }

    let manager = ConversationManager::new(state.db.clone());
    let (message, attachments, _queued_agents) = manager
        .send_routed_message_with_attachments(
            conv_id,
            &SendMessage {
                sender_type: "user".into(),
                sender_id: "local".into(),
                sender_name: Some("You".into()),
                content: content.to_string(),
                message_type: None,
            },
            None,
            None,
            &[],
        )
        .map_err(|e| e.to_string())?;
    let mut value = json!(message);
    value["attachments"] = json!(attachments);
    state
        .event_bus
        .send(conv_id, ConversationEvent::Message { message: value });

    Ok(json!({
        "conversationId": conv_id,
        "messageId": message.id.to_string(),
    }))
}

fn cmd_workflow_run(state: &AppState, payload: &Value) -> Result<Value, String> {
    let workflow_id = required_str(payload, "workflowId")?;
    let inputs = payload
        .get("inputs")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({}));
    let project_id = optional_str(payload, "projectId").map(str::to_string);

    let wf_mgr = WorkflowManager::new(state.db.clone());
    let record = wf_mgr.get(workflow_id).map_err(|e| e.to_string())?;
    let def = WorkflowDefinition::parse(&record.yaml_content).map_err(|e| e.to_string())?;
    if def.uses_connector_automation() {
        return Err("workflow uses disabled connector triggers or notification sinks".to_string());
    }
    let engine = WorkflowEngine::new(state.db.clone());
    let instance_id = engine
        .start_instance_in_context(
            workflow_id,
            inputs,
            WorkflowContext {
                project_id,
                conversation_id: None,
            },
        )
        .map_err(|e| e.to_string())?;
    let instance = InstanceManager::new(state.db.clone())
        .get_instance(&instance_id)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "workflowId": workflow_id,
        "instanceId": instance.id,
        "status": instance.status,
    }))
}

// -- Workspace & Attachment Helpers (Strict Containment) --

fn normalize_relative_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.contains('\0') {
        return Err("workspace path contains invalid characters".to_string());
    }
    let mut normalized = PathBuf::new();
    for component in FsPath::new(trimmed).components() {
        match component {
            Component::Normal(value) => normalized.push(value),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("workspace paths must be relative and cannot contain '..'".to_string());
            }
        }
    }
    Ok(normalized)
}

fn relative_path_string(path: &FsPath) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn resolve_agent_workspace_root(state: &AppState, agent_id: &str) -> Result<PathBuf, String> {
    let config = state.config();
    let agent = config
        .agents
        .iter()
        .find(|a| a.name == agent_id)
        .ok_or_else(|| format!("agent configuration not found: {agent_id}"))?
        .clone();
    let workspace = native::resolved_workspace(&config, &agent);
    let bootstrap = workspace
        .canonicalize()
        .map_err(|error| format!("workspace is unavailable: {error}"))?;
    let db = state.db.clone();
    let agent_name = agent_id.to_string();
    let bootstrap_clone = bootstrap.clone();
    let inspection = tokio::task::spawn_blocking(move || {
        AgentRepositoryManager::new(db).inspect(&agent_name, &bootstrap_clone)
    })
    .await
    .map_err(|error| format!("workspace inspection failed: {error}"))?;
    match inspection {
        Ok(insp) => Ok(insp.active_root().to_path_buf()),
        Err(_) => Ok(bootstrap),
    }
}

fn open_workspace_dir(root: &FsPath) -> Result<Dir, String> {
    Dir::open_ambient_dir(root, ambient_authority())
        .map_err(|error| format!("workspace is unavailable: {error}"))
}

fn open_regular_file_nonblocking(
    workspace: &Dir,
    relative: &FsPath,
) -> std::io::Result<cap_std::fs::File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        options.custom_flags(O_NONBLOCK);
    }
    workspace.open_with(relative, &options)
}

fn read_workspace_file_safe(
    root: &FsPath,
    relative: &FsPath,
    max_bytes: usize,
) -> Result<(Vec<u8>, u64), String> {
    if relative.as_os_str().is_empty() {
        return Err("a file path is required".to_string());
    }
    let workspace = open_workspace_dir(root)?;
    let symlink_meta = workspace
        .symlink_metadata(relative)
        .map_err(|error| format!("failed to inspect file: {error}"))?;
    if symlink_meta.file_type().is_symlink() {
        return Err("symlinks cannot be read through the mobile relay".to_string());
    }
    if !symlink_meta.file_type().is_file() {
        return Err("path is not a regular file".to_string());
    }
    let mut file = open_regular_file_nonblocking(&workspace, relative)
        .map_err(|error| format!("failed to open file: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect file: {error}"))?;
    if !metadata.is_file() {
        return Err("path is not a regular file".to_string());
    }
    let total_size = metadata.len();
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take((max_bytes as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read file: {error}"))?;
    Ok((bytes, total_size))
}

async fn cmd_fetch_workspace_tree(state: &AppState, payload: &Value) -> Result<Value, String> {
    let agent_id = required_str(payload, "agentId")?.to_string();
    let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let relative = normalize_relative_path(raw_path)?;
    let root = resolve_agent_workspace_root(state, &agent_id).await?;

    let rel_clone = relative.clone();
    let entries = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let workspace = open_workspace_dir(&root)?;
        let cap_target = if rel_clone.as_os_str().is_empty() {
            FsPath::new(".")
        } else {
            rel_clone.as_path()
        };
        let dir_entries = workspace
            .read_dir(cap_target)
            .map_err(|e| format!("failed to list directory: {e}"))?;
        let mut items = Vec::new();
        for (index, entry) in dir_entries.enumerate() {
            if index == MAX_TREE_ENTRIES {
                break;
            }
            let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
            let file_type = entry
                .file_type()
                .map_err(|e| format!("failed to inspect directory entry: {e}"))?;
            let is_symlink = file_type.is_symlink();
            let meta = if is_symlink {
                None
            } else {
                entry.metadata().ok()
            };
            let kind = match meta.as_ref() {
                Some(m) if m.is_dir() => "directory",
                Some(m) if m.is_file() => "file",
                _ if is_symlink => "symlink",
                _ => "other",
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let entry_rel = rel_clone.join(&name);
            let modified_at = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(cap_std::time::SystemTime::into_std)
                .map(chrono::DateTime::<Utc>::from)
                .map(|dt| dt.to_rfc3339());
            let size = meta.as_ref().filter(|m| m.is_file()).map(|m| m.len());
            items.push((
                kind != "directory",
                name.to_lowercase(),
                name.clone(),
                json!({
                    "name": name,
                    "path": relative_path_string(&entry_rel),
                    "kind": kind,
                    "size": size,
                    "modifiedAt": modified_at,
                }),
            ));
        }
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        Ok(items.into_iter().map(|(_, _, _, v)| v).collect())
    })
    .await
    .map_err(|e| format!("workspace tree worker failed: {e}"))??;

    Ok(json!({
        "agentId": agent_id,
        "path": relative_path_string(&relative),
        "entries": entries,
    }))
}

async fn cmd_fetch_workspace_file(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let agent_id = required_str(payload, "agentId")?.to_string();
    let raw_path = required_str(payload, "path")?;
    let relative = normalize_relative_path(raw_path)?;
    if relative.as_os_str().is_empty() {
        return Err("a file path is required".to_string());
    }
    let root = resolve_agent_workspace_root(state, &agent_id).await?;
    let rel_clone = relative.clone();
    let (bytes, total_size) = tokio::task::spawn_blocking(move || {
        read_workspace_file_safe(&root, &rel_clone, MAX_BLOB_BYTES)
    })
    .await
    .map_err(|e| format!("workspace file worker failed: {e}"))??;

    let path_str = relative_path_string(&relative);
    let filename = relative
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let mime_type = guess_mime_type(&relative, &bytes);
    let is_image = mime_type.starts_with("image/");
    let is_utf8 = !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok();
    let is_binary = is_image || !is_utf8;

    if !is_binary && bytes.len() <= INLINE_TEXT_LIMIT && total_size as usize <= INLINE_TEXT_LIMIT {
        let content =
            String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".to_string())?;
        return Ok(json!({
            "agentId": agent_id,
            "path": path_str,
            "mimeType": mime_type,
            "sizeBytes": total_size,
            "isBinary": false,
            "content": content,
            "storagePath": Value::Null,
            "truncated": false,
        }));
    }

    if total_size as usize <= MAX_BLOB_BYTES && bytes.len() <= MAX_BLOB_BYTES {
        let blob = config
            .upload_blob(&filename, mime_type, &bytes)
            .await
            .map_err(|e| e.message)?;
        return Ok(json!({
            "agentId": agent_id,
            "path": path_str,
            "mimeType": blob.mime_type.as_deref().unwrap_or(mime_type),
            "sizeBytes": blob.size_bytes.unwrap_or(bytes.len()),
            "isBinary": is_binary,
            "content": Value::Null,
            "storagePath": blob.storage_path,
            "truncated": false,
        }));
    }

    if !is_binary {
        let truncated_bytes = &bytes[..bytes.len().min(INLINE_TEXT_LIMIT)];
        let content = String::from_utf8_lossy(truncated_bytes).to_string();
        return Ok(json!({
            "agentId": agent_id,
            "path": path_str,
            "mimeType": mime_type,
            "sizeBytes": total_size,
            "isBinary": false,
            "content": content,
            "storagePath": Value::Null,
            "truncated": true,
        }));
    }

    Err("File exceeds the 8 MiB mobile transfer limit".to_string())
}

async fn cmd_fetch_workspace_diff(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let agent_id = required_str(payload, "agentId")?.to_string();
    let task_id = optional_str(payload, "taskId").map(str::to_string);
    let root = resolve_agent_workspace_root(state, &agent_id).await?;
    let git_cwd = path_for_external_tool(&root);

    let is_repo = run_git(&git_cwd, &["rev-parse", "--is-inside-work-tree"]).await?;
    if !is_repo.status.success() {
        return Ok(json!({
            "agentId": agent_id,
            "files": [],
            "diff": "",
            "storagePath": Value::Null,
            "truncated": false,
        }));
    }

    let porcelain = run_git(
        &git_cwd,
        &[
            "-c",
            "core.quotepath=false",
            "-c",
            "status.relativePaths=true",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--",
            ".",
        ],
    )
    .await?;
    if !porcelain.status.success() {
        return Err("git status failed in workspace".to_string());
    }

    let mut file_map: BTreeMap<String, (String, u64, u64)> = BTreeMap::new();
    for (path, status) in parse_porcelain_simple(&porcelain.stdout) {
        file_map.insert(path, (status, 0, 0));
    }

    // Collect numstat for staged and unstaged changes scoped strictly to the resolved workspace
    for args in [
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--cached",
            "--numstat",
            "--no-renames",
            "--relative",
            "--",
            ".",
        ][..],
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--numstat",
            "--no-renames",
            "--relative",
            "--",
            ".",
        ][..],
    ] {
        if let Ok(out) = run_git(&git_cwd, args).await {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let mut parts = line.split('\t');
                    let adds = parts
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let dels = parts
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    if let Some(path) = parts.next().filter(|p| !p.is_empty()) {
                        let entry = file_map
                            .entry(path.to_string())
                            .or_insert_with(|| ("M".to_string(), 0, 0));
                        entry.1 = entry.1.saturating_add(adds);
                        entry.2 = entry.2.saturating_add(dels);
                    }
                }
            }
        }
    }

    // Include any registered task directory files if taskId is supplied
    if let Some(tid) = task_id.as_deref() {
        if let Ok(dirs) = xpressclaw_core::tasks::directories::list(&state.db, tid, &agent_id) {
            for dir in dirs {
                for f in dir.files {
                    file_map.entry(f.path).or_insert_with(|| (f.status, 0, 0));
                }
            }
        }
    }

    let staged = run_git(
        &git_cwd,
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-color",
            "--unified=3",
            "--relative",
            "--",
            ".",
        ],
    )
    .await?;
    let working = run_git(
        &git_cwd,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--unified=3",
            "--relative",
            "--",
            ".",
        ],
    )
    .await?;

    let mut diff_bytes = Vec::new();
    if staged.status.success() && !staged.stdout.is_empty() {
        diff_bytes.extend_from_slice(b"# Staged changes\n\n");
        diff_bytes.extend_from_slice(&staged.stdout);
    }
    if working.status.success() && !working.stdout.is_empty() {
        if !diff_bytes.is_empty() {
            diff_bytes.push(b'\n');
        }
        diff_bytes.extend_from_slice(b"# Working tree changes\n\n");
        diff_bytes.extend_from_slice(&working.stdout);
    }

    let files_json: Vec<Value> = file_map
        .into_iter()
        .map(|(path, (status, additions, deletions))| {
            json!({
                "path": path,
                "status": status,
                "additions": additions,
                "deletions": deletions,
            })
        })
        .collect();

    if diff_bytes.len() <= INLINE_TEXT_LIMIT {
        let diff_str = String::from_utf8_lossy(&diff_bytes).to_string();
        return Ok(json!({
            "agentId": agent_id,
            "files": files_json,
            "diff": diff_str,
            "storagePath": Value::Null,
            "truncated": false,
        }));
    }

    let preview = String::from_utf8_lossy(&diff_bytes[..INLINE_TEXT_LIMIT]).to_string();
    if diff_bytes.len() <= MAX_BLOB_BYTES {
        let blob = config
            .upload_blob("workspace.diff", "text/x-diff", &diff_bytes)
            .await
            .map_err(|e| e.message)?;
        return Ok(json!({
            "agentId": agent_id,
            "files": files_json,
            "diff": preview,
            "storagePath": blob.storage_path,
            "truncated": true,
        }));
    }

    Ok(json!({
        "agentId": agent_id,
        "files": files_json,
        "diff": preview,
        "storagePath": Value::Null,
        "truncated": true,
    }))
}

async fn cmd_fetch_attachment(
    state: &AppState,
    config: &Settings,
    payload: &Value,
) -> Result<Value, String> {
    let kind = required_str(payload, "kind")?;
    let owner_id = required_str(payload, "ownerId")?;

    let (filename, mime_type, bytes): (String, String, Vec<u8>) = match kind {
        "task" | "task_message" => {
            let message_id = optional_i64(payload, "messageId")
                .ok_or_else(|| "missing required field 'messageId'".to_string())?;
            let attachment_id = required_str(payload, "attachmentId")?;
            let attachment = TaskConversation::new(state.db.clone())
                .get_attachment(owner_id, message_id, attachment_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "task attachment not found".to_string())?;
            (attachment.name, attachment.mime_type, attachment.data)
        }
        "conversation" | "conversation_message" => {
            let attachment_id = required_str(payload, "attachmentId")?;
            let (attachment, data) = ConversationManager::new(state.db.clone())
                .attachment_data(owner_id, attachment_id)
                .map_err(|e| e.to_string())?;
            (attachment.name, attachment.mime_type, data)
        }
        "workspace" => {
            let raw_path = required_str(payload, "path")?;
            let relative = normalize_relative_path(raw_path)?;
            let root = resolve_agent_workspace_root(state, owner_id).await?;
            let rel_clone = relative.clone();
            let (data, total_size) = tokio::task::spawn_blocking(move || {
                read_workspace_file_safe(&root, &rel_clone, MAX_BLOB_BYTES)
            })
            .await
            .map_err(|e| format!("workspace attachment worker failed: {e}"))??;
            if total_size as usize > MAX_BLOB_BYTES {
                return Err("File exceeds the 8 MiB mobile transfer limit".to_string());
            }
            let name = relative
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".to_string());
            let mime = guess_mime_type(&relative, &data).to_string();
            (name, mime, data)
        }
        other => return Err(format!("unsupported attachment kind: {other}")),
    };

    if bytes.len() > MAX_BLOB_BYTES {
        return Err("Attachment exceeds the 8 MiB mobile transfer limit".to_string());
    }

    let is_inline_text = (mime_type.starts_with("text/") || mime_type == "application/json")
        && bytes.len() <= INLINE_TEXT_LIMIT
        && !bytes.contains(&0);
    if is_inline_text {
        if let Ok(text) = String::from_utf8(bytes.clone()) {
            return Ok(json!({
                "filename": filename,
                "mimeType": mime_type,
                "sizeBytes": bytes.len(),
                "storagePath": Value::Null,
                "content": text,
            }));
        }
    }

    let blob = config
        .upload_blob(&filename, &mime_type, &bytes)
        .await
        .map_err(|e| e.message)?;
    Ok(json!({
        "filename": filename,
        "mimeType": blob.mime_type.as_deref().unwrap_or(&mime_type),
        "sizeBytes": blob.size_bytes.unwrap_or(bytes.len()),
        "storagePath": blob.storage_path,
        "content": Value::Null,
    }))
}

async fn run_git(cwd: &FsPath, arguments: &[&str]) -> Result<Output, String> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .kill_on_drop(true)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(arguments);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| "git command timed out".to_string())?
        .map_err(|e| format!("failed to run git: {e}"))?;
    if output.stdout.len() > MAX_GIT_OUTPUT_BYTES {
        return Err("git output exceeded safety limit".to_string());
    }
    Ok(output)
}

fn parse_porcelain_simple(output: &[u8]) -> Vec<(String, String)> {
    let fields: Vec<&[u8]> = output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    let mut result = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        if field.len() < 4 || field[2] != b' ' {
            index += 1;
            continue;
        }
        let status = String::from_utf8_lossy(&field[..2]).trim().to_string();
        let path = String::from_utf8_lossy(&field[3..]).to_string();
        let renamed = matches!(field[0], b'R' | b'C') || matches!(field[1], b'R' | b'C');
        if renamed && index + 1 < fields.len() {
            index += 1;
        }
        result.push((
            path,
            if status.is_empty() {
                "M".to_string()
            } else {
                status
            },
        ));
        index += 1;
    }
    result
}

fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(128)
        .collect();
    if clean.is_empty() {
        "file.bin".to_string()
    } else {
        clean
    }
}

fn guess_mime_type(path: &FsPath, bytes: &[u8]) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("avif") => "image/avif",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("md" | "markdown") => "text/markdown",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs" | "cjs") => "text/javascript",
        Some("ts" | "tsx" | "jsx") => "text/typescript",
        Some(
            "rs" | "py" | "go" | "java" | "kt" | "swift" | "c" | "h" | "cpp" | "cc" | "sh" | "bash"
            | "zsh" | "toml" | "yaml" | "yml" | "xml" | "sql" | "txt" | "log" | "csv" | "svelte"
            | "vue" | "diff" | "patch",
        ) => "text/plain",
        _ => {
            if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
                "text/plain"
            } else {
                "application/octet-stream"
            }
        }
    }
}

// -- Error & Sanitized Diagnostics --

#[derive(Debug)]
pub struct MobileError {
    status: StatusCode,
    message: String,
    request: Option<Box<RequestFailure>>,
}

#[derive(Debug)]
struct RequestFailure {
    method: reqwest::Method,
    origin: String,
    path: String,
    elapsed_ms: u64,
    kind: &'static str,
    upstream_status: Option<StatusCode>,
}

impl MobileError {
    fn new(status: StatusCode, message: &str) -> Self {
        Self {
            status,
            message: message.into(),
            request: None,
        }
    }

    fn warn(&self, message: &str) {
        let request = self.request.as_deref();
        tracing::warn!(
            local_status = %self.status,
            error = %self.message,
            failure_kind = request.map(|r| r.kind),
            method = request.map(|r| r.method.as_str()),
            origin = request.map(|r| r.origin.as_str()),
            path = request.map(|r| r.path.as_str()),
            elapsed_ms = request.map(|r| r.elapsed_ms),
            upstream_status = request.and_then(|r| r.upstream_status.map(|s| s.as_u16())),
            "{message}"
        );
    }
}

impl IntoResponse for MobileError {
    fn into_response(self) -> Response {
        if self.request.is_some() {
            self.warn("XpressClaw Mobile request failed");
        }
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn bad(message: &str) -> MobileError {
    MobileError::new(StatusCode::BAD_REQUEST, message)
}

fn internal(message: &str) -> MobileError {
    MobileError::new(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn unavailable(message: &str) -> MobileError {
    MobileError::new(StatusCode::BAD_GATEWAY, message)
}

fn core_error(error: xpressclaw_core::error::Error) -> MobileError {
    bad(&error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::http::HeaderMap;
    use xpressclaw_core::config::{AgentConfig, Config};
    use xpressclaw_core::db::Database;
    use xpressclaw_core::projects::CreateProject;

    fn test_state_with_workspace() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let workspace_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        let db = Arc::new(Database::open_memory().unwrap());
        let project = ProjectManager::new(db.clone())
            .create(&CreateProject {
                name: "Demo Project".into(),
                description: Some("Core repo".into()),
                icon: None,
            })
            .unwrap();
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE agents SET project_id = ?1 WHERE id = 'atlas'",
                [&project.id],
            )
            .map(|_| ())
        })
        .unwrap();

        let mut config = Config::default();
        config.system.data_dir = dir.path().join("data");
        let mut agent = AgentConfig {
            name: "atlas".into(),
            backend: "codex".into(),
            ..AgentConfig::default()
        };
        agent.runner.workspace = Some(workspace_dir.display().to_string());
        config.agents = vec![agent];

        let state = AppState::new(
            Arc::new(config),
            db,
            None,
            dir.path().join("xpressclaw.yaml"),
            true,
        );
        (state, dir)
    }

    #[test]
    fn origin_validation_rejects_insecure_and_malformed_urls() {
        for bad_url in [
            "http://remote.example.com",
            "https://user:pass@mobile.example.com",
            "https://mobile.example.com/api",
            "https://mobile.example.com?token=secret",
            "https://mobile.example.com#frag",
            "file:///tmp/mobile",
            "not-a-url",
        ] {
            assert!(
                validate_origin(bad_url).is_err(),
                "expected error for {bad_url}"
            );
        }
        assert_eq!(
            validate_origin("https://mobile.xpressclaw.app/").unwrap(),
            "https://mobile.xpressclaw.app"
        );
        assert_eq!(
            validate_origin("http://127.0.0.1:5001/").unwrap(),
            "http://127.0.0.1:5001"
        );
        assert!(validate_origin("http://localhost:8080").is_ok());
    }

    #[test]
    fn settings_redaction_and_owner_only_permissions() {
        let (state, _dir) = test_state_with_workspace();
        let data_dir = state.config().system.data_dir.clone();
        let settings = Settings {
            base_url: "https://mobile.example.com".into(),
            name: "Studio".into(),
            instance_id: Some("inst-123".into()),
            credential: "super-secret-instance-token".into(),
            refresh_token: "super-secret-refresh-token".into(),
            firebase_api_key: "super-secret-api-key".into(),
            enabled: true,
            pairing: Some(Pairing {
                pairing_id: "pair-1".into(),
                device_code: "super-secret-device-code".into(),
                user_code: "ABCD-EFGH".into(),
                verification_path: "/pair?code=ABCD-EFGH".into(),
                expires_at: "2099-01-01T00:00:00Z".into(),
                interval: 5,
            }),
            notifications: NotificationPreferences::default(),
            ..Settings::default()
        };
        settings.save(&data_dir).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(data_dir.join(SETTINGS_FILE)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let loaded = Settings::load(&data_dir).unwrap();
        assert_eq!(loaded.credential, "super-secret-instance-token");
        assert!(loaded.notifications.needs_input);

        let public = public_settings(&state, &loaded);
        let serialized = public.to_string();
        assert!(!serialized.contains("super-secret-instance-token"));
        assert!(!serialized.contains("super-secret-device-code"));
        assert!(!serialized.contains("device_code"));
        assert_eq!(public["paired"], true);
        assert_eq!(public["pairing"]["user_code"], "ABCD-EFGH");
        assert_eq!(
            public["pairing"]["verification_url"],
            "https://mobile.example.com/pair?code=ABCD-EFGH"
        );
    }

    #[test]
    fn path_traversal_and_symlinks_are_rejected() {
        for bad_path in [
            "../secret.txt",
            "sub/../../etc/passwd",
            "/etc/passwd",
            "foo\0bar",
        ] {
            assert!(
                normalize_relative_path(bad_path).is_err(),
                "expected rejection for {bad_path}"
            );
        }
        assert_eq!(
            relative_path_string(&normalize_relative_path("./src/main.rs").unwrap()),
            "src/main.rs"
        );

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("ws");
            std::fs::create_dir_all(&root).unwrap();
            let outside = dir.path().join("outside.txt");
            std::fs::write(&outside, b"top-secret").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
            let err = read_workspace_file_safe(&root, FsPath::new("link.txt"), MAX_BLOB_BYTES)
                .unwrap_err();
            assert!(err.contains("symlink"));
        }
    }

    #[test]
    fn event_transitions_do_not_flood_on_initial_sync_and_respect_preferences() {
        let (state, _dir) = test_state_with_workspace();
        let board = TaskBoard::new(state.db.clone());
        let task = board
            .create(&CreateTask {
                title: "Build mobile app".into(),
                description: Some("Native clients".into()),
                agent_id: Some("atlas".into()),
                ..CreateTask::default()
            })
            .unwrap();
        board
            .update_status(&task.id, "waiting_for_input", None)
            .unwrap();

        let mut config = Settings::default();
        let mut tracker = EventTracker::default();

        // First call establishes baseline without emitting historical alerts.
        let batch1 = collect_notification_events(&state, &config, &tracker).unwrap();
        assert!(batch1.events.is_empty());
        commit_event_batch(&mut tracker, batch1);

        // Transitioning to blocked emits a single task_blocked event.
        board.update_status(&task.id, "blocked", None).unwrap();
        let batch2 = collect_notification_events(&state, &config, &tracker).unwrap();
        assert_eq!(batch2.events.len(), 1);
        assert_eq!(batch2.events[0]["kind"], "task_blocked");
        commit_event_batch(&mut tracker, batch2);

        // When no further transition occurs, ZERO events are generated.
        let idle_batch = collect_notification_events(&state, &config, &tracker).unwrap();
        assert!(idle_batch.events.is_empty());

        // Muting completed suppresses task_completed events.
        config.notifications.completed = false;
        board.update_status(&task.id, "completed", None).unwrap();
        let batch3 = collect_notification_events(&state, &config, &tracker).unwrap();
        assert!(batch3.events.is_empty());
    }

    #[test]
    fn rtdb_sse_frame_parser_handles_root_single_keepalive_and_revoked() {
        assert_eq!(
            parse_rtdb_sse_frame("keep-alive", "null"),
            Some(RtdbSseEvent::KeepAlive)
        );
        assert_eq!(
            parse_rtdb_sse_frame("auth_revoked", "\"expired\""),
            Some(RtdbSseEvent::AuthRevoked)
        );
        assert_eq!(
            parse_rtdb_sse_frame("cancel", "null"),
            Some(RtdbSseEvent::Cancel)
        );

        let root_data = json!({
            "path": "/",
            "data": {
                "req-1": { "id": "req-1", "type": "get_overview", "payload": {} },
                "../bad": { "id": "../bad", "type": "get_overview", "payload": {} }
            }
        })
        .to_string();
        match parse_rtdb_sse_frame("put", &root_data) {
            Some(RtdbSseEvent::Requests(cmds)) => {
                assert_eq!(cmds.len(), 1);
                assert_eq!(cmds[0].id, "req-1");
                assert_eq!(cmds[0].kind, "get_overview");
            }
            other => panic!("unexpected SSE parse result: {other:?}"),
        }

        let single_data = json!({
            "path": "/req-2",
            "data": { "type": "list_tasks", "payload": { "filter": "attention" } }
        })
        .to_string();
        match parse_rtdb_sse_frame("put", &single_data) {
            Some(RtdbSseEvent::Requests(cmds)) => {
                assert_eq!(cmds.len(), 1);
                assert_eq!(cmds[0].id, "req-2");
                assert_eq!(cmds[0].kind, "list_tasks");
            }
            other => panic!("unexpected SSE parse result: {other:?}"),
        }

        // Deletion notifications (data: null) produce None.
        assert_eq!(
            parse_rtdb_sse_frame("put", r#"{"path":"/req-2","data":null}"#),
            None
        );
    }

    #[tokio::test]
    async fn pairing_rtdb_rpc_notify_blobs_and_disconnect_round_trip() {
        let (state, dir) = test_state_with_workspace();
        let workspace_dir = dir.path().join("workspace");
        std::fs::write(workspace_dir.join("hello.txt"), "hello mobile\n").unwrap();
        std::fs::write(
            workspace_dir.join("image.png"),
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 1, 2, 3],
        )
        .unwrap();

        let notify_batches: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let rtdb_responses: Arc<Mutex<HashMap<String, Value>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let rtdb_deleted_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let blobs_uploaded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let disconnected_flag = Arc::new(Mutex::new(false));
        let approved = Arc::new(Mutex::new(false));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_origin = format!("http://{addr}");

        let mock_app = Router::new()
            .route(
                "/api/mobile/v1/pair/start",
                post(|| async {
                    Json(json!({
                        "pairingId": "pair-1",
                        "deviceCode": "dev-secret-1234567890",
                        "userCode": "ABCD-EFGH",
                        "verificationPath": "/pair?code=ABCD-EFGH",
                        "expiresAt": "2099-01-01T00:00:00Z",
                        "interval": 5
                    }))
                }),
            )
            .route(
                "/api/mobile/v1/pair/poll",
                post({
                    let approved = approved.clone();
                    let mock_origin = mock_origin.clone();
                    move || {
                        let approved = approved.clone();
                        let mock_origin = mock_origin.clone();
                        async move {
                            if *approved.lock().unwrap() {
                                Json(json!({
                                    "status": "approved",
                                    "instanceId": "inst-42",
                                    "ownerUid": "user-99",
                                    "credential": "cred-secret-xyz",
                                    "customToken": "mock-custom-jwt",
                                    "firebaseApiKey": "AIzaMockKey",
                                    "shardUrl": mock_origin,
                                    "name": "Mac Studio"
                                }))
                            } else {
                                Json(json!({ "status": "pending" }))
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/accounts:signInWithCustomToken",
                post(|| async {
                    Json(json!({
                        "idToken": "mock-id-token-1",
                        "refreshToken": "mock-refresh-token-1",
                        "expiresIn": "3600"
                    }))
                }),
            )
            .route(
                "/v1/token",
                post(|| async {
                    Json(json!({
                        "id_token": "mock-id-token-2",
                        "refresh_token": "mock-refresh-token-1",
                        "expires_in": "3600"
                    }))
                }),
            )
            .route(
                "/api/mobile/v1/notify",
                post({
                    let notify_batches = notify_batches.clone();
                    move |headers: HeaderMap, Json(body): Json<Value>| {
                        let notify_batches = notify_batches.clone();
                        async move {
                            assert_eq!(
                                headers.get(AUTH_HEADER).and_then(|v| v.to_str().ok()),
                                Some("Bearer cred-secret-xyz")
                            );
                            notify_batches.lock().unwrap().push(body);
                            Json(json!({ "ok": true, "accepted": 1, "pushed": 1 }))
                        }
                    }
                }),
            )
            .route(
                "/api/mobile/v1/instance/blobs",
                post({
                    let blobs_uploaded = blobs_uploaded.clone();
                    move |Json(body): Json<Value>| {
                        let blobs_uploaded = blobs_uploaded.clone();
                        async move {
                            let filename = body["filename"].as_str().unwrap_or("blob").to_string();
                            let mime = body["mimeType"]
                                .as_str()
                                .unwrap_or("application/octet-stream")
                                .to_string();
                            blobs_uploaded.lock().unwrap().push(filename.clone());
                            Json(json!({
                                "blobId": "blob-1",
                                "storagePath": format!("users/user-99/instances/inst-42/blobs/blob-1-{filename}"),
                                "mimeType": mime,
                                "sizeBytes": 12
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/mobile/v1/instance/disconnect",
                post({
                    let disconnected_flag = disconnected_flag.clone();
                    move || {
                        let disconnected_flag = disconnected_flag.clone();
                        async move {
                            *disconnected_flag.lock().unwrap() = true;
                            Json(json!({ "ok": true, "revoked": true }))
                        }
                    }
                }),
            )
            .route(
                "/relay/{uid}/{inst}/res/{req_id}",
                put({
                    let rtdb_responses = rtdb_responses.clone();
                    move |axum::extract::Path((_u, _i, req_id)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>,
                          Json(body): Json<Value>| {
                        let rtdb_responses = rtdb_responses.clone();
                        async move {
                            let key = req_id.trim_end_matches(".json").to_string();
                            rtdb_responses.lock().unwrap().insert(key, body);
                            Json(json!({ "ok": true }))
                        }
                    }
                }),
            )
            .route(
                "/relay/{uid}/{inst}/req/{req_id}",
                axum::routing::delete({
                    let rtdb_deleted_reqs = rtdb_deleted_reqs.clone();
                    move |axum::extract::Path((_u, _i, req_id)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>| {
                        let rtdb_deleted_reqs = rtdb_deleted_reqs.clone();
                        async move {
                            let key = req_id.trim_end_matches(".json").to_string();
                            rtdb_deleted_reqs.lock().unwrap().push(key);
                            Json(json!(null))
                        }
                    }
                }),
            );

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        // Pre-configure loopback auth override for mock Identity Toolkit / Secure Token.
        Settings {
            auth_origin_override: Some(mock_origin.clone()),
            ..Settings::default()
        }
        .save(&state.config().system.data_dir)
        .unwrap();

        // 1. Start pairing
        let Json(started) = start_pairing(
            State(state.clone()),
            Json(StartPairingRequest {
                base_url: mock_origin.clone(),
                name: "Studio".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(started["paired"], false);
        assert_eq!(started["pairing"]["user_code"], "ABCD-EFGH");

        // 2. Poll before approval -> pending
        let Json(still_pending) = poll_pairing(State(state.clone())).await.unwrap();
        assert_eq!(still_pending["paired"], false);

        // 3. Approve & poll -> exchanges customToken -> persists refresh_token + shard_url
        *approved.lock().unwrap() = true;
        let Json(paired) = poll_pairing(State(state.clone())).await.unwrap();
        assert_eq!(paired["paired"], true);
        assert_eq!(paired["instance_id"], "inst-42");
        assert!(paired.get("credential").is_none());
        assert!(paired.get("refresh_token").is_none());

        let config = Settings::load(&state.config().system.data_dir).unwrap();
        assert_eq!(config.owner_uid.as_deref(), Some("user-99"));
        assert_eq!(config.refresh_token, "mock-refresh-token-1");
        assert_eq!(config.shard_url, mock_origin);

        // Verify hourly token refresh works via mock Secure Token endpoint.
        let auth_session = RtdbAuthSession::refresh(&config).await.unwrap();
        assert_eq!(auth_session.id_token, "mock-id-token-2");

        // 4. Event-only push: baseline makes ZERO /notify requests!
        let mut tracker = EventTracker::default();
        assert_eq!(
            flush_events_if_any(&state, &config, &mut tracker)
                .await
                .unwrap(),
            0
        );
        assert!(notify_batches.lock().unwrap().is_empty());

        // 5. Execute on-demand RTDB RPCs directly via handle_rtdb_request.
        let rest_client = reqwest::Client::new();
        let project_id = ProjectManager::new(state.db.clone())
            .list()
            .unwrap()
            .into_iter()
            .find(|p| p.name == "Demo Project")
            .unwrap()
            .id;

        let cmds = vec![
            PendingCommand {
                id: "req-overview".into(),
                kind: "get_overview".into(),
                payload: json!({}),
                created_at: None,
            },
            PendingCommand {
                id: "req-task-create".into(),
                kind: "task_create".into(),
                payload: json!({
                    "agentId": "atlas",
                    "title": "From mobile RTDB",
                    "description": "Created on demand"
                }),
                created_at: None,
            },
            PendingCommand {
                id: "req-conv-create".into(),
                kind: "conversation_create".into(),
                payload: json!({
                    "projectId": project_id,
                    "title": "Mobile Chat",
                    "participantIds": ["atlas"]
                }),
                created_at: None,
            },
            PendingCommand {
                id: "req-tree".into(),
                kind: "fetch_workspace_tree".into(),
                payload: json!({ "agentId": "atlas", "path": "" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-file-text".into(),
                kind: "fetch_workspace_file".into(),
                payload: json!({ "agentId": "atlas", "path": "hello.txt" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-file-image".into(),
                kind: "fetch_workspace_file".into(),
                payload: json!({ "agentId": "atlas", "path": "image.png" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-workflows".into(),
                kind: "list_workflows".into(),
                payload: json!({}),
                created_at: None,
            },
        ];

        for cmd in &cmds {
            handle_rtdb_request(
                &state,
                &config,
                &rest_client,
                &auth_session.id_token,
                &mut tracker,
                cmd,
            )
            .await;
        }

        // Redelivering req-task-create must reuse cached outcome without duplicating task!
        handle_rtdb_request(
            &state,
            &config,
            &rest_client,
            &auth_session.id_token,
            &mut tracker,
            &cmds[1],
        )
        .await;

        let (created_task_id, created_conv_id) = {
            let responses = rtdb_responses.lock().unwrap();
            assert_eq!(responses["req-overview"]["status"], "ok");
            assert_eq!(responses["req-task-create"]["status"], "ok");
            assert_eq!(responses["req-conv-create"]["status"], "ok");
            assert_eq!(responses["req-tree"]["status"], "ok");
            assert_eq!(
                responses["req-file-text"]["result"]["content"],
                "hello mobile\n"
            );
            assert_eq!(responses["req-file-image"]["result"]["isBinary"], true);
            assert!(responses["req-file-image"]["result"]["storagePath"]
                .as_str()
                .unwrap()
                .contains("image.png"));
            assert_eq!(responses["req-workflows"]["status"], "ok");
            (
                responses["req-task-create"]["result"]["taskId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                responses["req-conv-create"]["result"]["conversationId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };
        assert_eq!(blobs_uploaded.lock().unwrap().len(), 1);
        assert!(rtdb_deleted_reqs
            .lock()
            .unwrap()
            .contains(&"req-overview".to_string()));
        let matching_tasks = TaskBoard::new(state.db.clone())
            .list_recent_page(&[], None, &[], None, 50, 0)
            .unwrap()
            .into_iter()
            .filter(|t| t.title == "From mobile RTDB")
            .count();
        assert_eq!(
            matching_tasks, 1,
            "redelivered command must not duplicate task"
        );

        // 6. Follow-up detail, reply, status transition -> triggers ONE /notify push!
        let followups = vec![
            PendingCommand {
                id: "req-task-reply".into(),
                kind: "task_reply".into(),
                payload: json!({ "taskId": created_task_id, "content": "Looks good!" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-task-status".into(),
                kind: "task_status".into(),
                payload: json!({ "taskId": created_task_id, "status": "blocked" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-task-detail".into(),
                kind: "get_task_detail".into(),
                payload: json!({ "taskId": created_task_id }),
                created_at: None,
            },
            PendingCommand {
                id: "req-conv-send".into(),
                kind: "conversation_send".into(),
                payload: json!({ "conversationId": created_conv_id, "content": "Hello!" }),
                created_at: None,
            },
            PendingCommand {
                id: "req-conv-msgs".into(),
                kind: "get_conversation_messages".into(),
                payload: json!({ "conversationId": created_conv_id }),
                created_at: None,
            },
        ];
        for cmd in &followups {
            handle_rtdb_request(
                &state,
                &config,
                &rest_client,
                &auth_session.id_token,
                &mut tracker,
                cmd,
            )
            .await;
        }
        {
            let responses = rtdb_responses.lock().unwrap();
            assert_eq!(responses["req-task-detail"]["result"]["count"], 1);
            assert_eq!(responses["req-conv-msgs"]["result"]["count"], 1);
        }

        // Transition to blocked triggers exactly 1 /notify call; second flush sends 0!
        assert_eq!(
            flush_events_if_any(&state, &config, &mut tracker)
                .await
                .unwrap(),
            1
        );
        assert_eq!(notify_batches.lock().unwrap().len(), 1);
        assert_eq!(
            notify_batches.lock().unwrap()[0]["events"][0]["kind"],
            "task_blocked"
        );
        assert_eq!(
            flush_events_if_any(&state, &config, &mut tracker)
                .await
                .unwrap(),
            0
        );
        assert_eq!(notify_batches.lock().unwrap().len(), 1);

        // 7. Disconnect -> revokes remotely and clears local state
        let Json(disc) = disconnect(State(state.clone())).await.unwrap();
        assert_eq!(disc["disconnected"], true);
        assert_eq!(disc["remote_revoked"], true);
        assert!(*disconnected_flag.lock().unwrap());

        server_task.abort();
    }

    #[test]
    fn incremental_message_batch_drains_oldest_first_without_skipping() {
        let items: Vec<i64> = (1..=60).collect();

        let (initial, has_more_initial) = select_message_batch(items.clone(), 20, false);
        assert_eq!(initial, (41..=60).collect::<Vec<_>>());
        assert!(!has_more_initial);

        let mut cursor = 0_i64;
        let mut drained = Vec::new();
        loop {
            let unsynced: Vec<i64> = items.iter().copied().filter(|&id| id > cursor).collect();
            let (batch, has_more) = select_message_batch(unsynced, 25, true);
            assert!(!batch.is_empty());
            cursor = *batch.last().unwrap();
            drained.extend(batch);
            if !has_more {
                break;
            }
        }
        assert_eq!(drained, items);

        let (empty, has_more_zero) = select_message_batch(items, 0, true);
        assert!(empty.is_empty());
        assert!(has_more_zero);
    }

    #[test]
    fn pending_elicitations_are_included_until_resolved() {
        let (state, _dir) = test_state_with_workspace();
        SessionManager::new(state.db.clone())
            .ensure("atlas", None)
            .unwrap();
        let board = TaskBoard::new(state.db.clone());
        let task = board
            .create(&CreateTask {
                title: "Ask confirmation".into(),
                description: Some("Needs approval".into()),
                agent_id: Some("atlas".into()),
                ..CreateTask::default()
            })
            .unwrap();

        let pending_payload = json!({
            "elicitationId": "elic-1",
            "message": "Deploy to production?",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "confirm": { "type": "boolean" } }
            },
            "status": "pending"
        })
        .to_string();
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO session_events (session_id, task_id, source_type, event_type, summary, payload)
                     VALUES ('atlas', ?1, 'acp', 'elicitation_pending', 'The agent needs your input', ?2)",
                    [&task.id, &pending_payload],
                )
            })
            .unwrap();

        let config = Settings::default();
        let listed = cmd_list_tasks(&state, &config, &json!({})).unwrap();
        let synced_task = listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == task.id)
            .unwrap();
        assert_eq!(synced_task["needsAttention"], true);
        assert_eq!(synced_task["attentionReason"], "Deploy to production?");
        assert_eq!(synced_task["pendingElicitations"][0]["id"], "elic-1");

        let resolved_payload = json!({
            "elicitationId": "elic-1",
            "action": "accept",
            "status": "resolved"
        })
        .to_string();
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO session_events (session_id, task_id, source_type, event_type, summary, payload)
                     VALUES ('atlas', ?1, 'acp', 'elicitation_resolved', 'You answered the agent', ?2)",
                    [&task.id, &resolved_payload],
                )
            })
            .unwrap();

        let detail = cmd_get_task_detail(&state, &config, &json!({ "taskId": task.id })).unwrap();
        assert!(detail["pendingElicitations"].as_array().unwrap().is_empty());
    }

    #[test]
    fn conversation_baseline_suppresses_historical_replies_and_returns_deleted_tombstones() {
        let (state, _dir) = test_state_with_workspace();
        let conv_mgr = ConversationManager::new(state.db.clone());
        let project_id = ProjectManager::new(state.db.clone())
            .list()
            .unwrap()
            .into_iter()
            .find(|p| p.name == "Demo Project")
            .unwrap()
            .id;
        let conv = conv_mgr
            .create_in_project(
                Some(&project_id),
                &CreateConversation {
                    title: Some("Historical Chat".into()),
                    icon: None,
                    participant_ids: vec!["atlas".into()],
                },
            )
            .unwrap();
        let old_msg = conv_mgr
            .send_message(
                &conv.id,
                &SendMessage {
                    sender_type: "agent".into(),
                    sender_id: "atlas".into(),
                    sender_name: Some("Atlas".into()),
                    content: "Old reply".into(),
                    message_type: None,
                },
            )
            .unwrap();

        let config = Settings::default();
        let mut tracker = EventTracker::default();
        let b1 = collect_notification_events(&state, &config, &tracker).unwrap();
        assert!(b1.events.is_empty());
        commit_event_batch(&mut tracker, b1);

        // New assistant reply emits exactly one conversation_reply notification.
        conv_mgr
            .send_message(
                &conv.id,
                &SendMessage {
                    sender_type: "agent".into(),
                    sender_id: "atlas".into(),
                    sender_name: Some("Atlas".into()),
                    content: "Fresh reply".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let b2 = collect_notification_events(&state, &config, &tracker).unwrap();
        assert_eq!(b2.events.len(), 1);
        assert_eq!(b2.events[0]["kind"], "conversation_reply");
        assert_eq!(b2.events[0]["body"], "Fresh reply");
        commit_event_batch(&mut tracker, b2);

        // Soft-deleting a message exposes its ID in get_conversation_messages deletedMessageIds.
        conv_mgr.delete_message(&conv.id, old_msg.id).unwrap();
        let res =
            cmd_get_conversation_messages(&state, &config, &json!({ "conversationId": conv.id }))
                .unwrap();
        assert_eq!(
            res["deletedMessageIds"].as_array().unwrap(),
            &[json!(old_msg.id.to_string())]
        );
    }

    #[tokio::test]
    async fn workspace_diff_is_scoped_to_resolved_workspace_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("enclosing-repo");
        let sub_workspace = repo_root.join("pkg");
        std::fs::create_dir_all(&sub_workspace).unwrap();

        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo_root)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };

        git(&["init"]);
        std::fs::write(repo_root.join("sibling-secret.txt"), "base-secret\n").unwrap();
        std::fs::write(sub_workspace.join("inside.txt"), "base-inside\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "initial"]);

        // Modify & stage a sibling file OUTSIDE the agent's workspace, plus an inside file.
        std::fs::write(repo_root.join("sibling-secret.txt"), "LEAKED-SECRET\n").unwrap();
        git(&["add", "sibling-secret.txt"]);
        std::fs::write(sub_workspace.join("inside.txt"), "updated-inside\n").unwrap();

        let db = Arc::new(Database::open_memory().unwrap());
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        let mut config = Config::default();
        config.system.data_dir = dir.path().join("data");
        let mut agent = AgentConfig {
            name: "atlas".into(),
            backend: "codex".into(),
            ..AgentConfig::default()
        };
        agent.runner.workspace = Some(sub_workspace.display().to_string());
        config.agents = vec![agent];

        let state = AppState::new(
            Arc::new(config),
            db,
            None,
            dir.path().join("xpressclaw.yaml"),
            true,
        );
        let settings = Settings::default();
        let result = cmd_fetch_workspace_diff(&state, &settings, &json!({ "agentId": "atlas" }))
            .await
            .unwrap();

        let diff_text = result["diff"].as_str().unwrap();
        assert!(diff_text.contains("updated-inside"));
        assert!(
            !diff_text.contains("LEAKED-SECRET") && !diff_text.contains("sibling-secret.txt"),
            "workspace diff leaked sibling checkout file: {diff_text}"
        );
        let files = result["files"].as_array().unwrap();
        assert!(files.iter().any(|f| f["path"] == "inside.txt"));
        assert!(
            !files
                .iter()
                .any(|f| f["path"].as_str().unwrap_or("").contains("sibling-secret")),
            "workspace diff file list leaked sibling file: {files:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_fifo_is_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo_path = dir.path().join("blocked.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let err = read_workspace_file_safe(dir.path(), FsPath::new("blocked.fifo"), 1024)
            .expect_err("FIFO must be rejected without blocking");
        assert!(err.contains("regular file"), "unexpected error: {err}");
    }

    #[test]
    fn notify_retry_state_schedules_bounded_backoff_and_clears() {
        let mut retry = NotifyRetryState::default();
        assert!(!retry.pending);
        assert!(retry.next_attempt_at.is_none());

        let base = Instant::now();
        let expected_delays = [5u64, 10, 20, 40, 80, 120];
        for (idx, secs) in expected_delays.iter().enumerate() {
            retry.record_failure(base);
            assert!(retry.pending);
            assert_eq!(retry.attempts as usize, idx + 1);
            assert_eq!(
                retry.next_attempt_at,
                Some(base + Duration::from_secs(*secs))
            );
        }

        // Once max attempts are reached, keep pending=true (for reconnect retry)
        // but stop arming local timers.
        retry.record_failure(base);
        assert!(retry.pending);
        assert_eq!(retry.attempts, NOTIFY_RETRY_MAX_ATTEMPTS);
        assert!(retry.next_attempt_at.is_none());

        // Fresh trigger (e.g. reconnect or new UI mutation) resets attempts while preserving pending until flushed.
        retry.reset_for_fresh_trigger();
        assert!(retry.pending);
        assert_eq!(retry.attempts, 0);

        retry.clear();
        assert!(!retry.pending);
        assert_eq!(retry.attempts, 0);
        assert!(retry.next_attempt_at.is_none());
    }

    #[test]
    fn list_tasks_scans_past_first_page_for_filtered_and_searched_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("xpressclaw.db")).unwrap());
        let mut config = xpressclaw_core::config::Config::default();
        config.system.data_dir = dir.path().to_path_buf();
        let state = AppState::new(
            Arc::new(config),
            db.clone(),
            None,
            dir.path().join("xpressclaw.yaml"),
            true,
        );
        let board = TaskBoard::new(db.clone());
        let older = board
            .create(&CreateTask {
                title: "Needle older waiting task".into(),
                description: Some("Needs user decision".into()),
                priority: Some(1),
                ..CreateTask::default()
            })
            .unwrap();
        board
            .update_status(&older.id, "waiting_for_input", None)
            .unwrap();
        // Backdate older task so 105 newer completed tasks precede it in recent order.
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE tasks SET updated_at = '2020-01-01 00:00:00' WHERE id = ?1",
                    [&older.id],
                )
            })
            .unwrap();
        for idx in 0..105 {
            let t = board
                .create(&CreateTask {
                    title: format!("Completed filler task {idx}"),
                    ..CreateTask::default()
                })
                .unwrap();
            board.update_status(&t.id, "completed", None).unwrap();
        }

        let settings = Settings::default();
        let attn = cmd_list_tasks(&state, &settings, &json!({ "filter": "attention" })).unwrap();
        let attn_tasks = attn["tasks"].as_array().unwrap();
        assert!(
            attn_tasks.iter().any(|t| t["id"] == older.id),
            "older attention task should be found past first 100 rows: {attn_tasks:?}"
        );

        let searched = cmd_list_tasks(
            &state,
            &settings,
            &json!({ "filter": "all", "search": "needle older" }),
        )
        .unwrap();
        let search_tasks = searched["tasks"].as_array().unwrap();
        assert_eq!(search_tasks.len(), 1);
        assert_eq!(search_tasks[0]["id"], older.id);
    }

    #[test]
    fn reconnect_backoff_escalates_on_short_streams_and_resets_after_healthy_uptime() {
        let mut backoff = RTDB_RECONNECT_BASE;
        let (delay1, next1) = next_reconnect_backoff(backoff, Duration::from_millis(50));
        assert_eq!(delay1, RTDB_RECONNECT_BASE);
        assert_eq!(next1, RTDB_RECONNECT_BASE * 2);
        backoff = next1;

        let (delay2, next2) = next_reconnect_backoff(backoff, Duration::from_secs(2));
        assert_eq!(delay2, RTDB_RECONNECT_BASE * 2);
        assert_eq!(next2, RTDB_RECONNECT_BASE * 4);
        backoff = next2;

        // After staying healthy for >= RTDB_HEALTHY_STREAM_THRESHOLD, delay resets to base.
        let (delay_healthy, next_healthy) =
            next_reconnect_backoff(backoff, RTDB_HEALTHY_STREAM_THRESHOLD);
        assert_eq!(delay_healthy, RTDB_RECONNECT_BASE);
        assert_eq!(next_healthy, RTDB_RECONNECT_BASE * 2);
    }
}
