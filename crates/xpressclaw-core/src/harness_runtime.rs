//! Decoupled, live-updatable ACP harness runtimes.
//!
//! Container images provide the stable Linux base environment and XpressClaw's
//! MCP/presentation shims, while volatile ACP harness binaries/packages live in
//! a shared named Docker volume (`xpressclaw-harnesses`) mounted read-only at
//! `/opt/xpressclaw/harnesses`. Updating or rolling back a harness swaps an
//! atomic symlink inside that volume and recycles idle ACP processes — no
//! container deletion or rebuild required.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use bollard::container::{
    Config as ContainerConfig, CreateContainerOptions, LogsOptions, RemoveContainerOptions,
    StartContainerOptions, WaitContainerOptions,
};
use bollard::models::{HostConfig, Mount, MountTypeEnum};
use futures_util::StreamExt;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::acp::{agent_definition, ACP_AGENTS};
use crate::db::Database;
use crate::docker::manager::{DockerManager, SelinuxRelabel, VolumeMount};
use crate::error::{Error, Result};

/// Shared named Docker volume holding live-updated harness binaries/packages.
pub const HARNESS_RUNTIME_VOLUME: &str = "xpressclaw-harnesses";

/// Read-only mount path inside every built-in ACP agent container.
pub const HARNESS_RUNTIME_MOUNT: &str = "/opt/xpressclaw/harnesses";

const DB_STATE_KEY: &str = "harness_runtime_state:v1";
const RESULT_MARKER: &str = "__XPRESSCLAW_HARNESS_RESULT__:";
const UPSTREAM_CACHE_TTL: Duration = Duration::from_secs(300);
const UPSTREAM_FAILURE_COOLDOWN: Duration = Duration::from_secs(600);
const HOST_VERSION_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_RETAINED_VERSIONS: usize = 4;

const EMBEDDED_MANIFEST_JSON: &str = include_str!("../../../harnesses/runner-versions.json");
const EMBEDDED_PI_WITH_MCP: &str = include_str!("../../../harnesses/native/common/pi-with-mcp");

#[derive(Debug, Clone, Deserialize)]
pub struct RunnerVersionsManifest {
    pub schema_version: u32,
    pub registry_url: String,
    pub runners: HashMap<String, ManifestRunner>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestRunner {
    pub auto_update: bool,
    #[serde(default)]
    pub pin_reason: Option<String>,
    pub version: String,
    pub acp_command: Vec<String>,
    pub dockerfile: String,
    pub sources: Vec<ManifestSource>,
    #[serde(default)]
    pub build_args: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestSource {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    pub target: String,
    #[serde(default)]
    pub arg: Option<String>,
    #[serde(default)]
    pub primary: Option<bool>,
    #[serde(default)]
    pub assets: Option<HashMap<String, String>>,
}

static MANIFEST: OnceLock<RunnerVersionsManifest> = OnceLock::new();

pub fn runner_versions_manifest() -> &'static RunnerVersionsManifest {
    MANIFEST.get_or_init(|| {
        serde_json::from_str(EMBEDDED_MANIFEST_JSON)
            .expect("embedded harnesses/runner-versions.json must be valid")
    })
}

/// Whether `kind` is a built-in harness that supports live overlay updates via
/// the shared `/opt/xpressclaw/harnesses` volume.
pub fn supports_live_update(kind: &str) -> bool {
    if kind == "custom" || kind == "deepseek-harness" {
        return false;
    }
    runner_versions_manifest()
        .runners
        .get(kind)
        .is_some_and(|runner| {
            matches!(
                runner.dockerfile.as_str(),
                "codex" | "claude" | "npm" | "binary"
            )
        })
}

/// Whether an agent running `image` for `kind` participates in the shared
/// live harness overlay volume (`/opt/xpressclaw/harnesses`).
///
/// Custom or derivative images (and non-builtin tags) are excluded so updating
/// built-in harnesses never overrides a user's pinned or customized image.
pub fn uses_live_harness_overlay(image: &str, kind: &str) -> bool {
    supports_live_update(kind) && crate::acp::is_builtin_runner_image_for_kind(image, kind)
}

/// Container-side directory containing the active overlay executables for `kind`.
pub fn harness_current_bin_dir(kind: &str) -> String {
    format!("{HARNESS_RUNTIME_MOUNT}/{kind}/current/bin")
}

/// Read-only named Docker volume mount attached to built-in agent containers.
pub fn harness_runtime_mount() -> VolumeMount {
    VolumeMount {
        source: HARNESS_RUNTIME_VOLUME.to_string(),
        target: HARNESS_RUNTIME_MOUNT.to_string(),
        read_only: true,
        selinux_relabel: SelinuxRelabel::None,
    }
}

/// Wrap an ACP command so that when a live harness overlay is installed in the
/// shared volume for `kind`, its `bin/` directory takes precedence on `PATH`
/// without rebuilding or modifying the container image. Falls back seamlessly
/// to the baked-in image binary when no overlay is present.
pub fn wrap_command_with_harness_runtime(command: Vec<String>, kind: &str) -> Vec<String> {
    if command.is_empty() || !supports_live_update(kind) {
        return command;
    }
    let current_dir = format!("{HARNESS_RUNTIME_MOUNT}/{kind}/current");
    let bin_dir = format!("{current_dir}/bin");
    let mut script =
        format!("if [ -d \"{bin_dir}\" ]; then PATH=\"{bin_dir}:$PATH\"; export PATH; fi\n");
    if kind == "jouzu" {
        script.push_str(&format!(
            "if [ -f \"{current_dir}/lib/node_modules/jouzu/dist/cli.js\" ]; then XPRESSCLAW_JOUZU_CLI=\"{current_dir}/lib/node_modules/jouzu/dist/cli.js\"; export XPRESSCLAW_JOUZU_CLI; fi\n"
        ));
    } else if kind == "pi" {
        script.push_str(&format!(
            "if [ -d \"{current_dir}\" ]; then XPRESSCLAW_PI_HARNESS_DIR=\"{current_dir}\"; export XPRESSCLAW_PI_HARNESS_DIR; fi\n\
             if [ \"${{PI_ACP_PI_COMMAND:-}}\" = \"/opt/xpressclaw/pi-with-mcp\" ] && [ -x \"{bin_dir}/pi-with-mcp\" ]; then PI_ACP_PI_COMMAND=\"{bin_dir}/pi-with-mcp\"; export PI_ACP_PI_COMMAND; fi\n"
        ));
    }
    script.push_str("exec \"$@\"");
    let mut wrapped = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        script,
        "xpressclaw-harness".to_string(),
    ];
    wrapped.extend(command);
    wrapped
}

/// Validate a version string before using it in directory names, npm specs, or
/// shell/JSON payloads.
pub fn is_safe_version_segment(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 64
        && !trimmed.contains("..")
        && trimmed.as_bytes()[0].is_ascii_alphanumeric()
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

/// Compare two dotted version strings (semver or calendar/build versions like
/// `2026.12.10` and `4289.3.0`). Returns `None` if either cannot be parsed.
pub fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    let parse = |raw: &str| -> Option<(Vec<u64>, Option<String>)> {
        let stripped = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let without_build = stripped.split('+').next()?;
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (without_build, None),
        };
        let parts = core
            .split('.')
            .map(|segment| segment.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>()?;
        if parts.len() < 2 {
            return None;
        }
        Some((parts, prerelease))
    };

    let (left_nums, left_pre) = parse(left)?;
    let (right_nums, right_pre) = parse(right)?;
    let max_len = left_nums.len().max(right_nums.len());
    for index in 0..max_len {
        let l = *left_nums.get(index).unwrap_or(&0);
        let r = *right_nums.get(index).unwrap_or(&0);
        match l.cmp(&r) {
            Ordering::Equal => continue,
            other => return Some(other),
        }
    }
    match (left_pre, right_pre) {
        (None, None) => Some(Ordering::Equal),
        (None, Some(_)) => Some(Ordering::Greater),
        (Some(_), None) => Some(Ordering::Less),
        (Some(l), Some(r)) => Some(l.cmp(&r)),
    }
}

pub fn version_is_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == Some(Ordering::Greater)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledHarnessVersion {
    pub version: String,
    #[serde(default)]
    pub install_id: Option<String>,
    #[serde(default)]
    pub bundled_cli_version: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub installed_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HarnessKindState {
    pub active_version: Option<String>,
    #[serde(default)]
    pub active_install_id: Option<String>,
    #[serde(default)]
    pub package_fingerprint: Option<String>,
    #[serde(default)]
    pub bundled_cli_version: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub installed_versions: Vec<InstalledHarnessVersion>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedHarnessState {
    #[serde(default)]
    harnesses: HashMap<String, HarnessKindState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessInstallSpec {
    Npm {
        packages: Vec<String>,
        binary: String,
        #[serde(default)]
        extra_binary: Option<String>,
        acp_command: Vec<String>,
    },
    Binary {
        binary: String,
        path: String,
        #[serde(default)]
        raw_binary: bool,
        archive_amd64: String,
        #[serde(default)]
        sha256_amd64: String,
        archive_arm64: String,
        #[serde(default)]
        sha256_arm64: String,
        acp_command: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedUpstreamHarness {
    pub kind: String,
    pub version: String,
    pub bundled_cli_version: Option<String>,
    pub install_spec: HarnessInstallSpec,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostCliInfo {
    pub version: Option<String>,
    pub configured_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessStatusSummary {
    pub kind: String,
    pub name: String,
    pub supports_live_update: bool,
    pub auto_update: bool,
    pub pin_reason: Option<String>,
    pub manifest_version: String,
    pub active_version: Option<String>,
    pub effective_version: Option<String>,
    pub bundled_cli_version: Option<String>,
    pub installed_versions: Vec<InstalledHarnessVersion>,
    pub latest_version: Option<String>,
    pub latest_bundled_cli_version: Option<String>,
    pub update_available: bool,
    pub host_version: Option<String>,
    pub host_configured_model: Option<String>,
    pub host_mismatch: bool,
    pub mismatch_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessUpdateOutcome {
    pub kind: String,
    pub previous_version: Option<String>,
    pub version: String,
    pub bundled_cli_version: Option<String>,
    pub changed: bool,
    pub environment_preserved: bool,
    pub rebuild_required: bool,
    pub installed_versions: Vec<InstalledHarnessVersion>,
}

struct CachedUpstream {
    fetched_at: Instant,
    resolved: ResolvedUpstreamHarness,
}

struct CachedRegistry {
    fetched_at: Instant,
    value: Value,
}

struct CachedHostCli {
    fetched_at: Instant,
    info: HostCliInfo,
}

/// Manages live, non-destructive harness runtime installations in the shared
/// `xpressclaw-harnesses` Docker volume and tracks upstream/host versions.
pub struct HarnessRuntimeManager {
    db: Option<Arc<Database>>,
    state: RwLock<PersistedHarnessState>,
    kind_locks: std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    upstream_cache: AsyncMutex<HashMap<String, CachedUpstream>>,
    registry_cache: AsyncMutex<Option<CachedRegistry>>,
    host_cache: AsyncMutex<HashMap<String, CachedHostCli>>,
    /// Tracks `(kind, target_version)` auto-update attempts that already ran
    /// during this process lifetime so a broken or offline upstream never
    /// causes repeated stalls before every turn.
    auto_update_attempts: std::sync::Mutex<HashMap<String, String>>,
    /// Cooldown timestamps after failed upstream version resolution in
    /// `maybe_auto_update_for_host_mismatch` so offline/unreachable upstreams
    /// do not stall every subsequent turn before `auto_update_attempts` can be
    /// populated.
    upstream_failure_cooldown: std::sync::Mutex<HashMap<String, Instant>>,
    http: reqwest::Client,
}

impl Default for HarnessRuntimeManager {
    fn default() -> Self {
        Self::new_ephemeral()
    }
}

impl HarnessRuntimeManager {
    pub fn new(db: Arc<Database>) -> Self {
        let persisted = load_state(&db).unwrap_or_default();
        Self {
            db: Some(db),
            state: RwLock::new(persisted),
            kind_locks: std::sync::Mutex::new(HashMap::new()),
            upstream_cache: AsyncMutex::new(HashMap::new()),
            registry_cache: AsyncMutex::new(None),
            host_cache: AsyncMutex::new(HashMap::new()),
            auto_update_attempts: std::sync::Mutex::new(HashMap::new()),
            upstream_failure_cooldown: std::sync::Mutex::new(HashMap::new()),
            http: build_http_client(),
        }
    }

    pub fn new_ephemeral() -> Self {
        Self {
            db: None,
            state: RwLock::new(PersistedHarnessState::default()),
            kind_locks: std::sync::Mutex::new(HashMap::new()),
            upstream_cache: AsyncMutex::new(HashMap::new()),
            registry_cache: AsyncMutex::new(None),
            host_cache: AsyncMutex::new(HashMap::new()),
            auto_update_attempts: std::sync::Mutex::new(HashMap::new()),
            upstream_failure_cooldown: std::sync::Mutex::new(HashMap::new()),
            http: build_http_client(),
        }
    }

    fn is_in_upstream_failure_cooldown(&self, kind: &str) -> bool {
        self.is_in_upstream_failure_cooldown_with_ttl(kind, UPSTREAM_FAILURE_COOLDOWN)
    }

    fn is_in_upstream_failure_cooldown_with_ttl(&self, kind: &str, ttl: Duration) -> bool {
        let mut failures = self.upstream_failure_cooldown.lock().unwrap();
        match failures.get(kind) {
            Some(failed_at) if failed_at.elapsed() < ttl => true,
            Some(_) => {
                failures.remove(kind);
                false
            }
            None => false,
        }
    }

    fn record_upstream_failure(&self, kind: &str) {
        self.upstream_failure_cooldown
            .lock()
            .unwrap()
            .insert(kind.to_string(), Instant::now());
    }

    fn clear_upstream_failure(&self, kind: &str) {
        self.upstream_failure_cooldown.lock().unwrap().remove(kind);
    }

    fn kind_lock(&self, kind: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.kind_locks.lock().unwrap();
        locks
            .entry(kind.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Return the currently active overlay version in `xpressclaw-harnesses`
    /// for `kind`, if one has been installed.
    pub fn active_version(&self, kind: &str) -> Option<String> {
        self.state
            .read()
            .unwrap()
            .harnesses
            .get(kind)
            .and_then(|entry| entry.active_version.clone())
    }

    /// Return a fingerprint uniquely identifying the active overlay
    /// installation for `kind` (combining adapter version with installation
    /// generation/timestamp) so updating companion packages under the same
    /// adapter version (e.g. Pi CLI or `pi-mcp-adapter`) still invalidates
    /// running ACP process fingerprints on the next turn.
    pub fn active_overlay_fingerprint(&self, kind: &str) -> Option<String> {
        let state = self.state.read().unwrap();
        let entry = state.harnesses.get(kind)?;
        let version = entry.active_version.as_deref()?;
        match entry
            .active_install_id
            .as_deref()
            .or(entry.updated_at.as_deref())
        {
            Some(generation) if !generation.is_empty() => Some(format!("{version}@{generation}")),
            _ => Some(version.to_string()),
        }
    }

    pub fn kind_state(&self, kind: &str) -> HarnessKindState {
        self.state
            .read()
            .unwrap()
            .harnesses
            .get(kind)
            .cloned()
            .unwrap_or_default()
    }

    fn record_kind_state(&self, kind: &str, next: HarnessKindState) {
        let snapshot = {
            let mut guard = self.state.write().unwrap();
            guard.harnesses.insert(kind.to_string(), next);
            guard.clone()
        };
        if let Some(db) = self.db.as_ref() {
            if let Err(error) = save_state(db, &snapshot) {
                warn!(kind, %error, "could not persist harness runtime state");
            }
        }
    }

    /// Fast, cached detection of the user's host CLI version for `kind`.
    pub async fn detect_host_cli(&self, kind: &str) -> HostCliInfo {
        {
            let cache = self.host_cache.lock().await;
            if let Some(entry) = cache.get(kind) {
                if entry.fetched_at.elapsed() < HOST_VERSION_CACHE_TTL {
                    return entry.info.clone();
                }
            }
        }
        let kind_owned = kind.to_string();
        let info = tokio::task::spawn_blocking(move || detect_host_cli_blocking(&kind_owned))
            .await
            .unwrap_or_default();
        self.host_cache.lock().await.insert(
            kind.to_string(),
            CachedHostCli {
                fetched_at: Instant::now(),
                info: info.clone(),
            },
        );
        info
    }

    /// Resolve the latest upstream harness version directly from npm, ACP
    /// Registry, or official GitHub Releases (never waiting on XpressClaw PRs
    /// or GHCR image builds).
    pub async fn resolve_upstream(
        &self,
        kind: &str,
        force_refresh: bool,
    ) -> Result<ResolvedUpstreamHarness> {
        if !supports_live_update(kind) {
            return Err(Error::Backend(format!(
                "Harness '{kind}' does not support live runtime updates"
            )));
        }
        if !force_refresh {
            let cache = self.upstream_cache.lock().await;
            if let Some(entry) = cache.get(kind) {
                if entry.fetched_at.elapsed() < UPSTREAM_CACHE_TTL {
                    return Ok(entry.resolved.clone());
                }
            }
        }
        let runner = runner_versions_manifest()
            .runners
            .get(kind)
            .ok_or_else(|| Error::Backend(format!("Unknown built-in harness '{kind}'")))?;
        let resolved = self
            .resolve_runner_sources(kind, runner, force_refresh, None)
            .await?;
        self.upstream_cache.lock().await.insert(
            kind.to_string(),
            CachedUpstream {
                fetched_at: Instant::now(),
                resolved: resolved.clone(),
            },
        );
        self.clear_upstream_failure(kind);
        Ok(resolved)
    }

    async fn resolve_specific_or_latest(
        &self,
        kind: &str,
        requested_version: Option<&str>,
    ) -> Result<ResolvedUpstreamHarness> {
        if let Some(version) = requested_version {
            let version = version.trim();
            if !is_safe_version_segment(version) {
                return Err(Error::Backend(format!(
                    "Invalid harness version '{version}'"
                )));
            }
            let runner = runner_versions_manifest()
                .runners
                .get(kind)
                .ok_or_else(|| Error::Backend(format!("Unknown built-in harness '{kind}'")))?;
            return self
                .resolve_runner_sources(kind, runner, true, Some(version))
                .await;
        }
        self.resolve_upstream(kind, true).await
    }

    async fn fetch_acp_registry(&self, force_refresh: bool) -> Result<Value> {
        if !force_refresh {
            let cache = self.registry_cache.lock().await;
            if let Some(entry) = cache.as_ref() {
                if entry.fetched_at.elapsed() < UPSTREAM_CACHE_TTL {
                    return Ok(entry.value.clone());
                }
            }
        }
        let url = &runner_versions_manifest().registry_url;
        let value = self.fetch_json(url, "ACP Registry").await?;
        *self.registry_cache.lock().await = Some(CachedRegistry {
            fetched_at: Instant::now(),
            value: value.clone(),
        });
        Ok(value)
    }

    async fn fetch_json(&self, url: &str, label: &str) -> Result<Value> {
        let response = self
            .http
            .get(url)
            .header(
                reqwest::header::USER_AGENT,
                "xpressclaw-harness-runtime-updater",
            )
            .send()
            .await
            .map_err(|error| Error::Backend(format!("Could not reach {label}: {error}")))?;
        if !response.status().is_success() {
            return Err(Error::Backend(format!(
                "{label} returned HTTP {}",
                response.status()
            )));
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| Error::Backend(format!("Invalid JSON from {label}: {error}")))
    }

    async fn fetch_npm_metadata(&self, package: &str, version_or_tag: &str) -> Result<Value> {
        let encoded = package.replace('/', "%2f");
        let url = format!("https://registry.npmjs.org/{encoded}/{version_or_tag}");
        self.fetch_json(&url, package).await
    }

    async fn resolve_runner_sources(
        &self,
        kind: &str,
        runner: &ManifestRunner,
        force_refresh: bool,
        version_override: Option<&str>,
    ) -> Result<ResolvedUpstreamHarness> {
        let mut registry_opt: Option<Value> = None;
        let mut build_args = runner.build_args.clone();
        let mut primary_version: Option<String> = None;
        let mut bundled_cli_version: Option<String> = None;

        for source in &runner.sources {
            let is_primary = source.primary != Some(false);
            match source.kind.as_str() {
                "acp-registry" => {
                    let id = source.id.as_deref().ok_or_else(|| {
                        Error::Backend(format!("{kind} manifest source missing ACP Registry id"))
                    })?;
                    if source.target == "binary" {
                        if version_override.is_some() {
                            return Err(Error::Backend(format!(
                                "Installing an arbitrary version is not supported for ACP Registry binary harness '{kind}'; update to latest or roll back to an installed version."
                            )));
                        }
                        if registry_opt.is_none() {
                            registry_opt = Some(self.fetch_acp_registry(force_refresh).await?);
                        }
                        let agent = registry_agent(registry_opt.as_ref().unwrap(), id)?;
                        let version = agent["version"].as_str().unwrap_or_default().to_string();
                        if !is_safe_version_segment(&version) {
                            return Err(Error::Backend(format!(
                                "ACP Registry returned invalid version for {kind}"
                            )));
                        }
                        let amd64 = registry_binary(agent, "linux-x86_64")?;
                        let arm64 = registry_binary(agent, "linux-aarch64")?;
                        let expected_path =
                            build_args.get("AGENT_PATH").cloned().unwrap_or_default();
                        let amd64_path = amd64.cmd.trim_start_matches("./");
                        let arm64_path = arm64.cmd.trim_start_matches("./");
                        if amd64_path != expected_path || arm64_path != expected_path {
                            return Err(Error::Backend(format!(
                                "{kind} binary layout changed upstream (expected {expected_path}; got {} / {})",
                                amd64.cmd, arm64.cmd
                            )));
                        }
                        build_args.insert("AGENT_ARCHIVE_AMD64".into(), amd64.archive);
                        build_args.insert("AGENT_ARCHIVE_ARM64".into(), arm64.archive);
                        build_args.insert("AGENT_SHA256_AMD64".into(), amd64.sha256);
                        build_args.insert("AGENT_SHA256_ARM64".into(), arm64.sha256);
                        if is_primary && primary_version.is_none() {
                            primary_version = Some(version);
                        }
                    } else {
                        // npm-distributed ACP adapter (codex, claude, github-copilot, etc.):
                        // resolve directly from npm as well so we never lag behind the ACP
                        // Registry CDN when a fresh fix (like codex-acp 2.14.1) publishes.
                        let npm_pkg = npm_package_for_source(kind, runner, source)?;
                        let (version, npm_meta) = if let Some(requested) =
                            version_override.filter(|_| is_primary)
                        {
                            let meta = self.fetch_npm_metadata(&npm_pkg, requested).await?;
                            let resolved_ver =
                                meta["version"].as_str().unwrap_or(requested).to_string();
                            (resolved_ver, Some(meta))
                        } else {
                            let npm_latest = self.fetch_npm_metadata(&npm_pkg, "latest").await.ok();
                            let npm_ver = npm_latest
                                .as_ref()
                                .and_then(|meta| meta["version"].as_str())
                                .map(str::to_string);
                            let reg_ver = match self.fetch_acp_registry(force_refresh).await {
                                Ok(registry) => {
                                    registry_opt = Some(registry);
                                    registry_agent(registry_opt.as_ref().unwrap(), id)
                                        .ok()
                                        .and_then(|agent| agent["version"].as_str())
                                        .map(str::to_string)
                                }
                                Err(_) => None,
                            };
                            let chosen = match (npm_ver.as_deref(), reg_ver.as_deref()) {
                                (Some(n), Some(r)) => {
                                    if version_is_newer(n, r) {
                                        n.to_string()
                                    } else {
                                        r.to_string()
                                    }
                                }
                                (Some(n), None) => n.to_string(),
                                (None, Some(r)) => r.to_string(),
                                (None, None) => {
                                    return Err(Error::Backend(format!(
                                        "Could not resolve latest version for {kind} from npm or ACP Registry"
                                    )));
                                }
                            };
                            let meta = if npm_ver.as_deref() == Some(chosen.as_str()) {
                                npm_latest
                            } else {
                                self.fetch_npm_metadata(&npm_pkg, &chosen).await.ok()
                            };
                            (chosen, meta)
                        };
                        if !is_safe_version_segment(&version) {
                            return Err(Error::Backend(format!(
                                "Upstream returned invalid version '{version}' for {kind}"
                            )));
                        }
                        if kind == "codex" {
                            if let Some(range) = npm_meta
                                .as_ref()
                                .and_then(|meta| meta["dependencies"]["@openai/codex"].as_str())
                            {
                                bundled_cli_version = extract_semver_from_range(range);
                            }
                        } else if kind == "claude" {
                            if let Some(range) = npm_meta.as_ref().and_then(|meta| {
                                meta["dependencies"]["@anthropic-ai/claude-agent-sdk"]
                                    .as_str()
                                    .or_else(|| {
                                        meta["dependencies"]["@anthropic-ai/claude-code"].as_str()
                                    })
                            }) {
                                bundled_cli_version = extract_semver_from_range(range);
                            }
                        }
                        if let Some(arg) = source.arg.as_deref() {
                            if source.target == "version" {
                                build_args.insert(arg.to_string(), version.clone());
                            } else {
                                build_args.insert(arg.to_string(), format!("{npm_pkg}@{version}"));
                            }
                        }
                        if is_primary && primary_version.is_none() {
                            primary_version = Some(version);
                        }
                    }
                }
                "npm" => {
                    let package = source.package.as_deref().ok_or_else(|| {
                        Error::Backend(format!("{kind} npm source missing package name"))
                    })?;
                    let requested = version_override.filter(|_| is_primary).unwrap_or("latest");
                    let meta = self.fetch_npm_metadata(package, requested).await?;
                    let version = meta["version"]
                        .as_str()
                        .ok_or_else(|| {
                            Error::Backend(format!("npm returned no version for {package}"))
                        })?
                        .to_string();
                    if !is_safe_version_segment(&version) {
                        return Err(Error::Backend(format!(
                            "npm returned invalid version '{version}' for {package}"
                        )));
                    }
                    if let Some(arg) = source.arg.as_deref() {
                        build_args.insert(arg.to_string(), format!("{package}@{version}"));
                    }
                    if is_primary && primary_version.is_none() {
                        primary_version = Some(version);
                    }
                }
                "github-release" => {
                    let repo = source.repo.as_deref().ok_or_else(|| {
                        Error::Backend(format!("{kind} github-release source missing repo"))
                    })?;
                    let url = if let Some(requested) = version_override.filter(|_| is_primary) {
                        format!("https://api.github.com/repos/{repo}/releases/tags/{requested}")
                    } else {
                        format!("https://api.github.com/repos/{repo}/releases/latest")
                    };
                    let release = self.fetch_json(&url, repo).await?;
                    if release["draft"].as_bool() == Some(true)
                        || release["prerelease"].as_bool() == Some(true)
                    {
                        return Err(Error::Backend(format!(
                            "{repo} latest release is draft or prerelease"
                        )));
                    }
                    let tag_name = release["tag_name"].as_str().ok_or_else(|| {
                        Error::Backend(format!("{repo} release missing tag_name"))
                    })?;
                    let version = tag_name.strip_prefix('v').unwrap_or(tag_name).to_string();
                    if !is_safe_version_segment(&version) {
                        return Err(Error::Backend(format!(
                            "{repo} release tag '{tag_name}' is not a valid version"
                        )));
                    }
                    let assets_cfg = source.assets.as_ref().ok_or_else(|| {
                        Error::Backend(format!("{kind} github-release source missing assets map"))
                    })?;
                    let amd64 =
                        github_release_asset(&release, repo, tag_name, assets_cfg, "linux-x86_64")?;
                    let arm64 = github_release_asset(
                        &release,
                        repo,
                        tag_name,
                        assets_cfg,
                        "linux-aarch64",
                    )?;
                    build_args.insert("AGENT_ARCHIVE_AMD64".into(), amd64.0);
                    build_args.insert("AGENT_SHA256_AMD64".into(), amd64.1);
                    build_args.insert("AGENT_ARCHIVE_ARM64".into(), arm64.0);
                    build_args.insert("AGENT_SHA256_ARM64".into(), arm64.1);
                    if is_primary && primary_version.is_none() {
                        primary_version = Some(version);
                    }
                }
                other => {
                    return Err(Error::Backend(format!(
                        "Unsupported harness source kind '{other}' for '{kind}'"
                    )));
                }
            }
        }

        let version = primary_version
            .ok_or_else(|| Error::Backend(format!("{kind} has no primary version source")))?;
        let install_spec = build_install_spec(kind, runner, &build_args, &version)?;

        Ok(ResolvedUpstreamHarness {
            kind: kind.to_string(),
            version,
            bundled_cli_version,
            install_spec,
        })
    }

    /// Build a full status summary for `kind`, combining persisted overlay
    /// state, optional base image version, cached upstream version, and host
    /// CLI version mismatch detection.
    pub async fn status_for(
        &self,
        kind: &str,
        image_version: Option<&str>,
        check_upstream: bool,
        force_refresh: bool,
    ) -> Option<HarnessStatusSummary> {
        let def = agent_definition(kind)?;
        let manifest_runner = runner_versions_manifest().runners.get(kind)?;
        let live_supported = supports_live_update(kind);
        let state = self.kind_state(kind);
        let effective_version = state
            .active_version
            .clone()
            .or_else(|| image_version.map(str::to_string));

        let upstream = if live_supported {
            if check_upstream {
                self.resolve_upstream(kind, force_refresh).await.ok()
            } else {
                let cache = self.upstream_cache.lock().await;
                cache.get(kind).and_then(|entry| {
                    (entry.fetched_at.elapsed() < UPSTREAM_CACHE_TTL)
                        .then(|| entry.resolved.clone())
                })
            }
        } else {
            None
        };
        let latest_version = upstream.as_ref().map(|item| item.version.clone());
        let latest_bundled_cli_version = upstream
            .as_ref()
            .and_then(|item| item.bundled_cli_version.clone());
        let update_available = match (latest_version.as_deref(), effective_version.as_deref()) {
            (Some(latest), Some(current)) => version_is_newer(latest, current),
            (Some(_), None) => true,
            _ => false,
        };

        let host = self.detect_host_cli(kind).await;
        let bundled_cli_version = state.bundled_cli_version.clone().or_else(|| {
            effective_version
                .as_deref()
                .and_then(|ver| known_bundled_cli_version(kind, ver))
        });
        let (host_mismatch, mismatch_reason) = compute_host_mismatch(
            kind,
            effective_version.as_deref(),
            bundled_cli_version.as_deref(),
            &host,
        );

        Some(HarnessStatusSummary {
            kind: kind.to_string(),
            name: def.name.to_string(),
            supports_live_update: live_supported,
            auto_update: manifest_runner.auto_update,
            pin_reason: manifest_runner.pin_reason.clone(),
            manifest_version: manifest_runner.version.clone(),
            active_version: state.active_version,
            effective_version,
            bundled_cli_version,
            installed_versions: state.installed_versions,
            latest_version,
            latest_bundled_cli_version,
            update_available,
            host_version: host.version,
            host_configured_model: host.configured_model,
            host_mismatch,
            mismatch_reason,
        })
    }

    /// Install the latest (or requested) upstream harness version directly into
    /// the shared `xpressclaw-harnesses` Docker volume using an ephemeral
    /// Linux container matching the Docker engine's architecture. Smoke-tests
    /// the binary BEFORE atomically activating it.
    pub async fn install_or_update(
        &self,
        docker: &DockerManager,
        kind: &str,
        requested_version: Option<&str>,
        installer_image_hint: Option<&str>,
    ) -> Result<HarnessUpdateOutcome> {
        if !supports_live_update(kind) {
            return Err(Error::Backend(format!(
                "Harness '{kind}' does not support live runtime updates"
            )));
        }
        let lock = self.kind_lock(kind);
        let _guard = lock.lock().await;

        let resolved = self
            .resolve_specific_or_latest(kind, requested_version)
            .await?;
        self.install_resolved_locked(docker, resolved, installer_image_hint)
            .await
    }

    /// Install an already-resolved upstream harness spec into the shared
    /// `xpressclaw-harnesses` volume under the per-kind lock. Reusing the
    /// resolved spec avoids re-querying upstream and works for ACP Registry
    /// binary harnesses that do not accept an arbitrary version override.
    pub async fn install_resolved(
        &self,
        docker: &DockerManager,
        resolved: ResolvedUpstreamHarness,
        installer_image_hint: Option<&str>,
    ) -> Result<HarnessUpdateOutcome> {
        if !supports_live_update(&resolved.kind) {
            return Err(Error::Backend(format!(
                "Harness '{}' does not support live runtime updates",
                resolved.kind
            )));
        }
        let lock = self.kind_lock(&resolved.kind);
        let _guard = lock.lock().await;
        self.install_resolved_locked(docker, resolved, installer_image_hint)
            .await
    }

    async fn install_resolved_locked(
        &self,
        docker: &DockerManager,
        resolved: ResolvedUpstreamHarness,
        installer_image_hint: Option<&str>,
    ) -> Result<HarnessUpdateOutcome> {
        let kind = resolved.kind.as_str();
        let installer_image = self
            .select_installer_image(
                docker,
                kind,
                installer_image_hint,
                spec_needs_zip(&resolved.install_spec),
            )
            .await?;
        let previous_state = self.kind_state(kind);
        let previous = previous_state.active_version.clone();
        let package_fingerprint =
            install_spec_fingerprint(&resolved.version, &resolved.install_spec);

        info!(
            kind,
            version = %resolved.version,
            installer_image = %installer_image,
            "installing live harness runtime into shared volume"
        );

        let pi_wrapper = (kind == "pi").then(|| EMBEDDED_PI_WITH_MCP.replace("\r\n", "\n"));
        let payload = json!({
            "kind": kind,
            "version": resolved.version,
            "packageFingerprint": package_fingerprint,
            "maxRetained": MAX_RETAINED_VERSIONS,
            "spec": resolved.install_spec,
            "piWrapper": pi_wrapper,
        });
        let output = self
            .run_volume_helper(
                docker,
                &installer_image,
                &format!("install-{kind}"),
                INSTALLER_JS,
                &payload.to_string(),
                false,
                Duration::from_secs(300),
            )
            .await?;
        let parsed = parse_helper_result(&output)?;
        let next_state = apply_helper_result_to_state(&parsed)?;
        let active_version = next_state
            .active_version
            .clone()
            .unwrap_or_else(|| resolved.version.clone());
        let bundled = next_state
            .bundled_cli_version
            .clone()
            .or(resolved.bundled_cli_version);
        let mut final_state = next_state;
        final_state.bundled_cli_version = bundled.clone();
        if final_state.package_fingerprint.is_none() {
            final_state.package_fingerprint = Some(package_fingerprint.clone());
        }
        self.record_kind_state(kind, final_state.clone());

        let changed = previous.as_deref() != Some(active_version.as_str())
            || previous_state.package_fingerprint.as_deref()
                != final_state.package_fingerprint.as_deref();
        info!(
            kind,
            previous = previous.as_deref().unwrap_or("none"),
            version = %active_version,
            bundled_cli = bundled.as_deref().unwrap_or("n/a"),
            "live harness runtime activated (no container rebuild required)"
        );

        Ok(HarnessUpdateOutcome {
            kind: kind.to_string(),
            previous_version: previous,
            version: active_version,
            bundled_cli_version: bundled,
            changed,
            environment_preserved: true,
            rebuild_required: false,
            installed_versions: final_state.installed_versions,
        })
    }

    /// Atomically roll back `kind` to a previously installed version inside
    /// `xpressclaw-harnesses`.
    pub async fn rollback(
        &self,
        docker: &DockerManager,
        kind: &str,
        target_version: &str,
        installer_image_hint: Option<&str>,
    ) -> Result<HarnessUpdateOutcome> {
        if !supports_live_update(kind) {
            return Err(Error::Backend(format!(
                "Harness '{kind}' does not support live runtime rollback"
            )));
        }
        let target_version = target_version.trim();
        if !is_safe_version_segment(target_version) {
            return Err(Error::Backend(format!(
                "Invalid harness version '{target_version}'"
            )));
        }
        let lock = self.kind_lock(kind);
        let _guard = lock.lock().await;

        let installer_image = self
            .select_installer_image(docker, kind, installer_image_hint, false)
            .await?;
        let previous = self.active_version(kind);
        let payload = json!({
            "kind": kind,
            "version": target_version,
        });
        let output = self
            .run_volume_helper(
                docker,
                &installer_image,
                &format!("rollback-{kind}"),
                ROLLBACK_JS,
                &payload.to_string(),
                false,
                Duration::from_secs(30),
            )
            .await?;
        let parsed = parse_helper_result(&output)?;
        let next_state = apply_helper_result_to_state(&parsed)?;
        let active_version = next_state
            .active_version
            .clone()
            .unwrap_or_else(|| target_version.to_string());
        let bundled = next_state.bundled_cli_version.clone();
        self.record_kind_state(kind, next_state.clone());

        Ok(HarnessUpdateOutcome {
            kind: kind.to_string(),
            previous_version: previous.clone(),
            version: active_version.clone(),
            bundled_cli_version: bundled,
            changed: previous.as_deref() != Some(active_version.as_str()),
            environment_preserved: true,
            rebuild_required: false,
            installed_versions: next_state.installed_versions,
        })
    }

    /// If `auto_update_enabled` is true and the user's host CLI is newer than
    /// the container's active harness/bundled CLI, attempt a non-destructive
    /// live update into `xpressclaw-harnesses` before starting the turn.
    ///
    /// Never fails the turn on network/upstream errors and never retries the
    /// same target version repeatedly within one server lifetime.
    pub async fn maybe_auto_update_for_host_mismatch(
        &self,
        docker: &DockerManager,
        kind: &str,
        image_version: Option<&str>,
        installer_image_hint: Option<&str>,
        auto_update_enabled: bool,
    ) -> Option<HarnessUpdateOutcome> {
        if !auto_update_enabled || !supports_live_update(kind) {
            return None;
        }
        let manifest_runner = runner_versions_manifest().runners.get(kind)?;
        if !manifest_runner.auto_update {
            return None;
        }
        let state = self.kind_state(kind);
        let effective_version = state
            .active_version
            .clone()
            .or_else(|| image_version.map(str::to_string));
        let bundled_cli = state.bundled_cli_version.clone().or_else(|| {
            effective_version
                .as_deref()
                .and_then(|ver| known_bundled_cli_version(kind, ver))
        });
        let host = self.detect_host_cli(kind).await;
        let (mismatch, reason) = compute_host_mismatch(
            kind,
            effective_version.as_deref(),
            bundled_cli.as_deref(),
            &host,
        );
        if !mismatch {
            return None;
        }
        if self.is_in_upstream_failure_cooldown(kind) {
            debug!(
                kind,
                "auto-update skipped: upstream resolution is in failure cooldown"
            );
            return None;
        }

        let upstream = match self.resolve_upstream(kind, false).await {
            Ok(upstream) => upstream,
            Err(error) => {
                self.record_upstream_failure(kind);
                debug!(kind, %error, "auto-update skipped: could not resolve upstream");
                return None;
            }
        };
        if let Some(current) = effective_version.as_deref() {
            if !version_is_newer(&upstream.version, current) {
                debug!(
                    kind,
                    current,
                    upstream = %upstream.version,
                    reason = reason.as_deref().unwrap_or(""),
                    "host CLI is newer than upstream harness; skipping auto-update"
                );
                return None;
            }
        }
        {
            let mut attempted = self.auto_update_attempts.lock().unwrap();
            if attempted.get(kind).map(String::as_str) == Some(upstream.version.as_str()) {
                return None;
            }
            attempted.insert(kind.to_string(), upstream.version.clone());
        }

        let target_version = upstream.version.clone();
        info!(
            kind,
            target = %target_version,
            reason = reason.as_deref().unwrap_or("host CLI newer than container"),
            "auto-updating live harness runtime to match host CLI"
        );
        match self
            .install_resolved(docker, upstream, installer_image_hint)
            .await
        {
            Ok(outcome) => Some(outcome),
            Err(error) => {
                warn!(
                    kind,
                    target = %target_version,
                    %error,
                    "automatic live harness update failed; continuing with existing harness"
                );
                None
            }
        }
    }

    async fn select_installer_image(
        &self,
        docker: &DockerManager,
        kind: &str,
        hint: Option<&str>,
        prefer_unzip: bool,
    ) -> Result<String> {
        for candidate in installer_image_candidates(kind, hint, prefer_unzip) {
            if docker.has_image(&candidate).await {
                return Ok(candidate);
            }
        }
        Err(Error::Backend(format!(
            "No local XpressClaw runner image is available for '{kind}'. Prepare the runner first so the base container image is downloaded."
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_volume_helper(
        &self,
        docker: &DockerManager,
        image: &str,
        label_suffix: &str,
        script: &str,
        payload_json: &str,
        read_only: bool,
        timeout: Duration,
    ) -> Result<String> {
        let container_name = format!(
            "xpressclaw-harness-{}-{}",
            label_suffix,
            &Uuid::new_v4().simple().to_string()[..12]
        );
        let client = docker.client();
        let host_config = HostConfig {
            mounts: Some(vec![Mount {
                target: Some(HARNESS_RUNTIME_MOUNT.to_string()),
                source: Some(HARNESS_RUNTIME_VOLUME.to_string()),
                typ: Some(MountTypeEnum::VOLUME),
                read_only: Some(read_only),
                ..Default::default()
            }]),
            network_mode: Some("bridge".to_string()),
            ..Default::default()
        };
        let config = ContainerConfig {
            image: Some(image.to_string()),
            user: Some("0:0".to_string()),
            entrypoint: Some(vec![]),
            cmd: Some(vec![
                "node".to_string(),
                "-e".to_string(),
                script.to_string(),
                payload_json.to_string(),
            ]),
            env: Some(vec![
                "CI=1".to_string(),
                "NO_COLOR=1".to_string(),
                "NO_BROWSER=1".to_string(),
            ]),
            host_config: Some(host_config),
            ..Default::default()
        };

        let created = client
            .create_container(
                Some(CreateContainerOptions {
                    name: container_name.as_str(),
                    platform: None,
                }),
                config,
            )
            .await
            .map_err(|error| {
                Error::Container(format!(
                    "Could not create harness installer container: {error}"
                ))
            })?;
        let id = created.id;

        let outcome = async {
            client
                .start_container(&id, None::<StartContainerOptions<String>>)
                .await
                .map_err(|error| {
                    Error::Container(format!(
                        "Could not start harness installer container: {error}"
                    ))
                })?;

            let mut wait_stream = client.wait_container(
                &id,
                Some(WaitContainerOptions {
                    condition: "not-running",
                }),
            );
            let wait_res = tokio::time::timeout(timeout, wait_stream.next())
                .await
                .map_err(|_| {
                    Error::Container(format!(
                        "Harness installer timed out after {}s",
                        timeout.as_secs()
                    ))
                })?
                .ok_or_else(|| {
                    Error::Container("Harness installer wait ended without status".into())
                })?
                .map_err(|error| {
                    Error::Container(format!("Harness installer wait failed: {error}"))
                })?;

            let mut log_stream = client.logs(
                &id,
                Some(LogsOptions::<String> {
                    stdout: true,
                    stderr: true,
                    ..Default::default()
                }),
            );
            let mut logs = String::new();
            while let Some(chunk) = log_stream.next().await {
                if let Ok(line) = chunk {
                    logs.push_str(&line.to_string());
                }
            }

            if wait_res.status_code != 0 {
                let tail: String = logs
                    .lines()
                    .rev()
                    .take(25)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(Error::Backend(format!(
                    "Harness update failed (exit {}):\n{}",
                    wait_res.status_code, tail
                )));
            }
            Ok(logs)
        }
        .await;

        let _ = client
            .remove_container(
                &id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        outcome
    }
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn load_state(db: &Database) -> Result<PersistedHarnessState> {
    db.with_conn(|conn| {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM config WHERE key = ?1",
                [DB_STATE_KEY],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default())
    })
}

fn save_state(db: &Database, state: &PersistedHarnessState) -> Result<()> {
    let encoded = serde_json::to_string(state)
        .map_err(|error| Error::Backend(format!("Failed to serialize harness state: {error}")))?;
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO config (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [DB_STATE_KEY, &encoded],
        )?;
        Ok(())
    })
}

fn parse_helper_result(output: &str) -> Result<Value> {
    let line = output
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(RESULT_MARKER))
        .ok_or_else(|| {
            Error::Backend(format!(
                "Harness helper did not emit a structured result:\n{}",
                output.chars().take(1200).collect::<String>()
            ))
        })?;
    serde_json::from_str(line)
        .map_err(|error| Error::Backend(format!("Invalid harness helper JSON result: {error}")))
}

fn apply_helper_result_to_state(value: &Value) -> Result<HarnessKindState> {
    let active_version = value["active_version"].as_str().map(str::to_string);
    let active_install_id = value["install_id"].as_str().map(str::to_string);
    let package_fingerprint = value["package_fingerprint"].as_str().map(str::to_string);
    let bundled_cli_version = value["bundled_cli_version"].as_str().map(str::to_string);
    let arch = value["arch"].as_str().map(str::to_string);
    let updated_at = value["installed_at"].as_str().map(str::to_string);
    let installed_versions: Vec<InstalledHarnessVersion> =
        serde_json::from_value(value["installed_versions"].clone()).unwrap_or_default();
    Ok(HarnessKindState {
        active_version,
        active_install_id,
        package_fingerprint,
        bundled_cli_version,
        arch,
        updated_at,
        installed_versions,
    })
}

fn install_spec_fingerprint(version: &str, spec: &HarnessInstallSpec) -> String {
    match spec {
        HarnessInstallSpec::Npm { packages, .. } => {
            let mut sorted = packages.clone();
            sorted.sort();
            format!("npm:{version}:{}", sorted.join(","))
        }
        HarnessInstallSpec::Binary {
            archive_amd64,
            sha256_amd64,
            archive_arm64,
            sha256_arm64,
            ..
        } => format!(
            "binary:{version}:{archive_amd64}:{sha256_amd64}:{archive_arm64}:{sha256_arm64}"
        ),
    }
}

fn registry_agent<'a>(registry: &'a Value, id: &str) -> Result<&'a Value> {
    registry["agents"]
        .as_array()
        .ok_or_else(|| Error::Backend("ACP Registry response has no agents array".into()))?
        .iter()
        .find(|agent| agent["id"].as_str() == Some(id))
        .ok_or_else(|| Error::Backend(format!("ACP Registry has no '{id}' entry")))
}

struct BinaryTarget {
    archive: String,
    cmd: String,
    sha256: String,
}

fn registry_binary(agent: &Value, platform: &str) -> Result<BinaryTarget> {
    let target = &agent["distribution"]["binary"][platform];
    let archive = target["archive"]
        .as_str()
        .filter(|url| url.starts_with("https://"))
        .ok_or_else(|| {
            Error::Backend(format!(
                "ACP Registry entry missing HTTPS {platform} binary archive"
            ))
        })?;
    let cmd = target["cmd"].as_str().ok_or_else(|| {
        Error::Backend(format!(
            "ACP Registry entry missing {platform} binary command path"
        ))
    })?;
    let sha256 = target["sha256"].as_str().unwrap_or_default().to_string();
    Ok(BinaryTarget {
        archive: archive.to_string(),
        cmd: cmd.to_string(),
        sha256,
    })
}

fn github_release_asset(
    release: &Value,
    repo: &str,
    tag_name: &str,
    assets_cfg: &HashMap<String, String>,
    platform: &str,
) -> Result<(String, String)> {
    let expected_name = assets_cfg
        .get(platform)
        .ok_or_else(|| Error::Backend(format!("{repo} manifest missing {platform} asset name")))?;
    let asset = release["assets"]
        .as_array()
        .ok_or_else(|| Error::Backend(format!("{repo} release has no assets array")))?
        .iter()
        .find(|candidate| candidate["name"].as_str() == Some(expected_name.as_str()))
        .ok_or_else(|| {
            Error::Backend(format!(
                "{repo} release {tag_name} missing asset {expected_name}"
            ))
        })?;
    let expected_url =
        format!("https://github.com/{repo}/releases/download/{tag_name}/{expected_name}");
    let download_url = asset["browser_download_url"].as_str().unwrap_or_default();
    if download_url != expected_url {
        return Err(Error::Backend(format!(
            "{repo} release asset URL mismatch for {expected_name}"
        )));
    }
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            Error::Backend(format!(
                "{repo} release {tag_name} asset {expected_name} is missing a verified SHA-256 digest"
            ))
        })?;
    Ok((download_url.to_string(), sha256.to_ascii_lowercase()))
}

fn npm_package_for_source(
    kind: &str,
    runner: &ManifestRunner,
    source: &ManifestSource,
) -> Result<String> {
    if kind == "codex" && source.arg.as_deref() == Some("CODEX_ACP_VERSION") {
        return Ok("@agentclientprotocol/codex-acp".to_string());
    }
    if kind == "claude" && source.arg.as_deref() == Some("CLAUDE_ACP_VERSION") {
        return Ok("@agentclientprotocol/claude-agent-acp".to_string());
    }
    if let Some(pkg) = source.package.as_deref() {
        return Ok(pkg.to_string());
    }
    if let Some(arg) = source.arg.as_deref() {
        if let Some(spec) = runner.build_args.get(arg) {
            if let Some(idx) = spec.rfind('@') {
                if idx > 0 {
                    return Ok(spec[..idx].to_string());
                }
            }
        }
    }
    Err(Error::Backend(format!(
        "Cannot determine npm package name for harness '{kind}'"
    )))
}

fn build_install_spec(
    kind: &str,
    runner: &ManifestRunner,
    build_args: &HashMap<String, String>,
    version: &str,
) -> Result<HarnessInstallSpec> {
    match runner.dockerfile.as_str() {
        "codex" => Ok(HarnessInstallSpec::Npm {
            packages: vec![format!("@agentclientprotocol/codex-acp@{version}")],
            binary: "codex-acp".to_string(),
            extra_binary: None,
            acp_command: runner.acp_command.clone(),
        }),
        "claude" => Ok(HarnessInstallSpec::Npm {
            packages: vec![format!("@agentclientprotocol/claude-agent-acp@{version}")],
            binary: "claude-agent-acp".to_string(),
            extra_binary: None,
            acp_command: runner.acp_command.clone(),
        }),
        "npm" => {
            let mut packages = Vec::new();
            let main_pkg = build_args
                .get("AGENT_PACKAGE")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_PACKAGE")))?;
            packages.push(main_pkg);
            if let Some(extra) = build_args
                .get("AGENT_EXTRA_PACKAGES")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                for pkg in extra.split_whitespace() {
                    packages.push(pkg.to_string());
                }
            }
            if kind == "pi" {
                if let Some(pi_mcp) = build_args
                    .get("PI_MCP_PACKAGE")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    packages.push(pi_mcp.to_string());
                }
            }
            let binary = build_args
                .get("AGENT_BINARY")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_BINARY")))?;
            let extra_binary = build_args
                .get("AGENT_EXTRA_BINARY")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Ok(HarnessInstallSpec::Npm {
                packages,
                binary,
                extra_binary,
                acp_command: runner.acp_command.clone(),
            })
        }
        "binary" => Ok(HarnessInstallSpec::Binary {
            // Only the checked-in manifest can opt in to installing a download
            // directly. Registry URLs can be opaque and may change on update.
            raw_binary: build_args.get("AGENT_FORMAT").is_some_and(|v| v == "raw"),
            binary: build_args
                .get("AGENT_BINARY")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_BINARY")))?,
            path: build_args
                .get("AGENT_PATH")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_PATH")))?,
            archive_amd64: build_args
                .get("AGENT_ARCHIVE_AMD64")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_ARCHIVE_AMD64")))?,
            sha256_amd64: build_args
                .get("AGENT_SHA256_AMD64")
                .cloned()
                .unwrap_or_default(),
            archive_arm64: build_args
                .get("AGENT_ARCHIVE_ARM64")
                .cloned()
                .ok_or_else(|| Error::Backend(format!("{kind} missing AGENT_ARCHIVE_ARM64")))?,
            sha256_arm64: build_args
                .get("AGENT_SHA256_ARM64")
                .cloned()
                .unwrap_or_default(),
            acp_command: runner.acp_command.clone(),
        }),
        other => Err(Error::Backend(format!(
            "Unsupported harness dockerfile type '{other}' for '{kind}'"
        ))),
    }
}

/// Extract a leading semver token from an npm range or CLI `--version` string.
pub fn extract_semver_from_range(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            let mut dots = 0;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'.' | b'-'))
            {
                if bytes[index] == b'.' {
                    dots += 1;
                }
                index += 1;
            }
            if dots >= 1 {
                let candidate = raw[start..index].trim_end_matches('.');
                if compare_versions(candidate, candidate).is_some() {
                    return Some(candidate.to_string());
                }
            }
        } else {
            index += 1;
        }
    }
    None
}

/// Known bundled CLI versions for historical base image versions where the
/// harness adapter version differs from the underlying CLI version (used only
/// before a live overlay records the exact installed `package.json` version).
pub fn known_bundled_cli_version(kind: &str, harness_version: &str) -> Option<String> {
    if kind != "codex" {
        return None;
    }
    match harness_version {
        "2.7.0" => Some("0.169.0".to_string()),
        "2.8.0" => Some("0.170.0".to_string()),
        "2.10.0" => Some("0.171.0".to_string()),
        "2.13.0" => Some("0.172.0".to_string()),
        "2.14.0" => Some("0.176.1".to_string()),
        "2.14.1" => Some("0.177.3".to_string()),
        _ => None,
    }
}

/// Compute whether the user's host CLI is newer than the active container
/// harness/bundled CLI and return a human-readable explanation.
pub fn compute_host_mismatch(
    kind: &str,
    effective_harness_version: Option<&str>,
    bundled_cli_version: Option<&str>,
    host: &HostCliInfo,
) -> (bool, Option<String>) {
    let Some(host_version) = host.version.as_deref() else {
        return (false, None);
    };
    let model_note = host
        .configured_model
        .as_deref()
        .map(|model| format!(" (host model: {model})"))
        .unwrap_or_default();

    if kind == "codex" {
        let Some(container_cli) = bundled_cli_version else {
            return (false, None);
        };
        if version_is_newer(host_version, container_cli) {
            return (
                true,
                Some(format!(
                    "Host Codex CLI is {host_version}{model_note}, while the active container harness bundles Codex {container_cli}."
                )),
            );
        }
        return (false, None);
    }

    // For harnesses where the host CLI version tracks the harness version
    // directly (antigravity, opencode, github-copilot, cursor, etc.).
    if matches!(
        kind,
        "antigravity"
            | "opencode"
            | "github-copilot"
            | "kimi"
            | "cline"
            | "cursor"
            | "grok"
            | "kilo"
            | "mistral-vibe"
            | "muse"
            | "jouzu"
            | "qwen"
    ) {
        if let Some(current) = effective_harness_version {
            if version_is_newer(host_version, current) {
                return (
                    true,
                    Some(format!(
                        "Host {kind} CLI is {host_version}{model_note}, while the active container harness is {current}."
                    )),
                );
            }
        }
    }

    (false, None)
}

fn host_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn detect_host_cli_blocking(kind: &str) -> HostCliInfo {
    let mut info = HostCliInfo::default();
    if kind == "codex" {
        if let Some(home) = host_home() {
            let codex_dir = home.join(".codex");
            if let Ok(raw) = std::fs::read_to_string(codex_dir.join("config.toml")) {
                info.configured_model = parse_toml_top_level_string(&raw, "model");
            }
            if let Ok(raw) = std::fs::read_to_string(codex_dir.join("version.json")) {
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                    if let Some(ver) = parsed["latest_version"].as_str() {
                        info.version = extract_semver_from_range(ver);
                    }
                }
            }
        }
        if let Some(cli_ver) = probe_executable_version(&["codex"]) {
            info.version = Some(cli_ver);
        }
        return info;
    }

    if let Some(def) = agent_definition(kind) {
        if let Some(cli_ver) = probe_executable_version(def.host_executables) {
            info.version = Some(cli_ver);
        }
    }
    info
}

fn parse_toml_top_level_string(content: &str, key: &str) -> Option<String> {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // Stop at the first table header; `model = ...` lives at top level.
            break;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if lhs.trim() != key {
            continue;
        }
        let value = rhs.split('#').next().unwrap_or(rhs).trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

fn probe_executable_version(executables: &[&str]) -> Option<String> {
    for executable in executables {
        let Some(path) = find_on_path(executable) else {
            continue;
        };
        let mut child = match std::process::Command::new(path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => continue,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        if let Ok(output) = child.wait_with_output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some(version) =
                extract_semver_from_range(&stdout).or_else(|| extract_semver_from_range(&stderr))
            {
                return Some(version);
            }
        }
    }
    None
}

fn find_in_dir(
    dir: &std::path::Path,
    executable: &str,
    prefer_windows_shims: bool,
) -> Option<PathBuf> {
    if prefer_windows_shims {
        for ext in ["exe", "cmd", "bat"] {
            let with_ext = dir.join(format!("{executable}.{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    let candidate = dir.join(executable);
    if candidate.is_file() {
        return Some(candidate);
    }
    None
}

fn find_on_path(executable: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = find_in_dir(&dir, executable, cfg!(windows)) {
            return Some(found);
        }
    }
    None
}

fn spec_needs_zip(spec: &HarnessInstallSpec) -> bool {
    match spec {
        HarnessInstallSpec::Binary {
            archive_amd64,
            archive_arm64,
            ..
        } => {
            archive_amd64.to_ascii_lowercase().ends_with(".zip")
                || archive_arm64.to_ascii_lowercase().ends_with(".zip")
        }
        HarnessInstallSpec::Npm { .. } => false,
    }
}

fn runner_image_has_native_unzip(kind: &str) -> bool {
    runner_versions_manifest()
        .runners
        .get(kind)
        .is_some_and(|runner| matches!(runner.dockerfile.as_str(), "binary" | "codex"))
}

fn push_unique(list: &mut Vec<String>, candidate: String) {
    if !list.iter().any(|existing| existing == &candidate) {
        list.push(candidate);
    }
}

fn push_agent_images(list: &mut Vec<String>, def: &crate::acp::AcpAgentDefinition) {
    for candidate in [
        def.minimal_image,
        def.host_image,
        def.local_minimal_image,
        def.local_host_image,
    ] {
        push_unique(list, candidate.to_string());
    }
    if let Some((repo, _)) = def.minimal_image.rsplit_once(':') {
        push_unique(list, format!("{repo}:latest"));
    }
    if let Some((repo, _)) = def.host_image.rsplit_once(':') {
        push_unique(list, format!("{repo}:latest"));
    }
}

fn installer_image_candidates(kind: &str, hint: Option<&str>, prefer_unzip: bool) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(hint) = hint.map(str::trim).filter(|value| !value.is_empty()) {
        push_unique(&mut candidates, hint.to_string());
    }
    if let Some(def) = agent_definition(kind) {
        push_agent_images(&mut candidates, def);
    }
    // Prefer fallback runner images that install native `unzip` (`binary` and
    // `codex` Dockerfiles) before falling back to other Node-based runner
    // images (which still work for ZIPs via the built-in Node zlib extractor).
    if prefer_unzip {
        for agent in ACP_AGENTS
            .iter()
            .filter(|agent| runner_image_has_native_unzip(agent.kind))
        {
            push_agent_images(&mut candidates, agent);
        }
    }
    for agent in ACP_AGENTS {
        push_agent_images(&mut candidates, agent);
    }
    candidates
}

/// Encode `command` as base64 JSON for `verify-acp-initialize.mjs`.
pub fn encode_smoke_command_b64(command: &[String]) -> String {
    let encoded = serde_json::to_string(command).unwrap_or_else(|_| "[]".to_string());
    STANDARD.encode(encoded.as_bytes())
}

// Ephemeral Node.js script executed inside a Linux helper container mounting
// `xpressclaw-harnesses` read-write at `/opt/xpressclaw/harnesses`.
const INSTALLER_JS: &str = r#"
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const zlib = require('node:zlib');
const { pipeline } = require('node:stream/promises');
const { execFileSync, spawnSync } = require('node:child_process');

const ROOT = '/opt/xpressclaw/harnesses';
const RESULT_MARKER = '__XPRESSCLAW_HARNESS_RESULT__:';

function safeReadJson(file) {
  try { return JSON.parse(fs.readFileSync(file, 'utf8')); } catch { return null; }
}

function listInstalledEntries(kindDir) {
  const versionsDir = path.join(kindDir, 'versions');
  if (!fs.existsSync(versionsDir)) return [];
  const entries = fs.readdirSync(versionsDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory() && !entry.name.startsWith('.staging-'));
  const items = entries.map((entry) => {
    const meta = safeReadJson(path.join(versionsDir, entry.name, '.xpressclaw-harness.json')) || {};
    return {
      dirName: entry.name,
      version: meta.version || entry.name,
      install_id: meta.install_id || null,
      bundled_cli_version: meta.bundled_cli_version || null,
      arch: meta.arch || null,
      installed_at: meta.installed_at || null,
    };
  });
  items.sort((a, b) => (b.installed_at || '').localeCompare(a.installed_at || ''));
  return items;
}

function summarizeInstalled(entries) {
  const seen = new Set();
  const list = [];
  for (const item of entries) {
    if (seen.has(item.version)) continue;
    seen.add(item.version);
    list.push({
      version: item.version,
      install_id: item.install_id,
      bundled_cli_version: item.bundled_cli_version,
      arch: item.arch,
      installed_at: item.installed_at,
    });
  }
  return list;
}

function detectBundledCli(kind, stagingDir) {
  if (kind === 'codex') {
    const candidates = [
      path.join(stagingDir, 'lib/node_modules/@agentclientprotocol/codex-acp/node_modules/@openai/codex/package.json'),
      path.join(stagingDir, 'lib/node_modules/@openai/codex/package.json'),
    ];
    for (const candidate of candidates) {
      const pkg = safeReadJson(candidate);
      if (pkg && typeof pkg.version === 'string') return pkg.version;
    }
  } else if (kind === 'claude') {
    const candidates = [
      path.join(stagingDir, 'lib/node_modules/@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-code/package.json'),
      path.join(stagingDir, 'lib/node_modules/@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk/package.json'),
    ];
    for (const candidate of candidates) {
      const pkg = safeReadJson(candidate);
      if (pkg && typeof pkg.version === 'string') return pkg.version;
    }
  }
  return null;
}

function atomicSymlink(target, linkPath) {
  const tmpLink = `${linkPath}.tmp-${process.pid}-${Date.now()}`;
  try { fs.unlinkSync(tmpLink); } catch {}
  fs.symlinkSync(target, tmpLink);
  fs.renameSync(tmpLink, linkPath);
}

async function downloadFile(url, destPath, expectedSha256) {
  const response = await fetch(url, { redirect: 'follow', headers: { 'user-agent': 'xpressclaw-harness-installer' } });
  if (!response.ok || !response.body) throw new Error(`Download failed (${response.status}): ${url}`);
  // Muse is hundreds of MB. Hash each chunk as it goes into the staging directory.
  const hash = expectedSha256 ? crypto.createHash('sha256') : null;
  await pipeline(response.body, async function* (chunks) {
    for await (const chunk of chunks) {
      hash?.update(chunk);
      yield chunk;
    }
  }, fs.createWriteStream(destPath, { flags: 'wx' }));
  if (hash) {
    const actual = hash.digest('hex');
    if (actual !== expectedSha256.toLowerCase()) {
      throw new Error(`SHA-256 mismatch for ${url}: expected ${expectedSha256}, got ${actual}`);
    }
  }
}

function extractZipWithNode(archivePath, destDir) {
  const buf = fs.readFileSync(archivePath);
  const destRoot = path.resolve(destDir);
  const minEocd = Math.max(0, buf.length - 65557);
  let eocd = -1;
  for (let i = buf.length - 22; i >= minEocd; i--) {
    if (buf.readUInt32LE(i) === 0x06054b50) {
      eocd = i;
      break;
    }
  }
  if (eocd < 0) throw new Error('Invalid ZIP archive: missing end of central directory');
  const entryCount = buf.readUInt16LE(eocd + 10);
  const cdOffset = buf.readUInt32LE(eocd + 16);
  if (entryCount === 0xffff || cdOffset === 0xffffffff) {
    throw new Error('ZIP64 archives require the unzip binary');
  }
  let offset = cdOffset;
  for (let idx = 0; idx < entryCount; idx++) {
    if (offset + 46 > buf.length || buf.readUInt32LE(offset) !== 0x02014b50) {
      throw new Error('Invalid ZIP central directory header');
    }
    const method = buf.readUInt16LE(offset + 10);
    const compSize = buf.readUInt32LE(offset + 20);
    const uncompSize = buf.readUInt32LE(offset + 24);
    const nameLen = buf.readUInt16LE(offset + 28);
    const extraLen = buf.readUInt16LE(offset + 30);
    const commentLen = buf.readUInt16LE(offset + 32);
    const externalAttr = buf.readUInt32LE(offset + 38);
    const localHeaderOffset = buf.readUInt32LE(offset + 42);
    if (compSize === 0xffffffff || uncompSize === 0xffffffff || localHeaderOffset === 0xffffffff) {
      throw new Error('ZIP64 entries require the unzip binary');
    }
    const entryName = buf.subarray(offset + 46, offset + 46 + nameLen).toString('utf8');
    offset += 46 + nameLen + extraLen + commentLen;

    const outPath = path.resolve(destRoot, entryName);
    if (outPath !== destRoot && !outPath.startsWith(destRoot + path.sep)) {
      throw new Error(`Refusing ZIP path traversal entry: ${entryName}`);
    }
    if (entryName.endsWith('/')) {
      fs.mkdirSync(outPath, { recursive: true });
      continue;
    }
    if (localHeaderOffset + 30 > buf.length || buf.readUInt32LE(localHeaderOffset) !== 0x04034b50) {
      throw new Error(`Invalid ZIP local header for ${entryName}`);
    }
    const localNameLen = buf.readUInt16LE(localHeaderOffset + 26);
    const localExtraLen = buf.readUInt16LE(localHeaderOffset + 28);
    const dataStart = localHeaderOffset + 30 + localNameLen + localExtraLen;
    const compressed = buf.subarray(dataStart, dataStart + compSize);
    let data;
    if (method === 0) {
      data = compressed;
    } else if (method === 8) {
      data = zlib.inflateRawSync(compressed);
    } else {
      throw new Error(`Unsupported ZIP compression method ${method} for ${entryName}`);
    }
    fs.mkdirSync(path.dirname(outPath), { recursive: true });
    const unixMode = (externalAttr >>> 16) & 0xffff;
    if ((unixMode & 0o170000) === 0o120000) {
      const linkTarget = data.toString('utf8');
      const resolvedTarget = path.resolve(path.dirname(outPath), linkTarget);
      if (resolvedTarget !== destRoot && !resolvedTarget.startsWith(destRoot + path.sep)) {
        throw new Error(`Refusing ZIP symlink outside destination: ${entryName} -> ${linkTarget}`);
      }
      try { fs.unlinkSync(outPath); } catch {}
      fs.symlinkSync(linkTarget, outPath);
    } else {
      fs.writeFileSync(outPath, data);
      const perms = unixMode & 0o777;
      if (perms) fs.chmodSync(outPath, perms);
    }
  }
}

function extractZip(archivePath, destDir) {
  const res = spawnSync('unzip', ['-q', archivePath, '-d', destDir], { stdio: 'inherit' });
  if (!res.error && res.status === 0) return;
  if (res.error && res.error.code === 'ENOENT') {
    extractZipWithNode(archivePath, destDir);
    return;
  }
  throw new Error(`unzip failed with status ${res.status ?? res.error}`);
}

async function main() {
  const payload = JSON.parse(process.argv[1]);
  const { kind, version, packageFingerprint = null, maxRetained = 4, spec, piWrapper } = payload;
  const kindDir = path.join(ROOT, kind);
  const versionsDir = path.join(kindDir, 'versions');
  fs.mkdirSync(versionsDir, { recursive: true });
  fs.chmodSync(ROOT, 0o755);
  fs.chmodSync(kindDir, 0o755);
  fs.chmodSync(versionsDir, 0o755);

  const staging = path.join(versionsDir, `.staging-${version}-${process.pid}-${Date.now()}`);
  fs.mkdirSync(staging, { recursive: true });

  try {
    if (spec.type === 'npm') {
      execFileSync(
        'npm',
        ['install', '--global', '--omit=dev', '--no-audit', '--no-fund', '--prefix', staging, ...spec.packages],
        { stdio: 'inherit', env: { ...process.env, HOME: '/tmp' } }
      );
      const binPath = path.join(staging, 'bin', spec.binary);
      if (!fs.existsSync(binPath)) {
        throw new Error(`Expected binary ${spec.binary} was not installed in ${staging}/bin`);
      }
      if (spec.extra_binary) {
        const extraPath = path.join(staging, 'bin', spec.extra_binary);
        if (!fs.existsSync(extraPath)) {
          throw new Error(`Expected companion binary ${spec.extra_binary} was not installed`);
        }
      }
      if (kind === 'pi' && typeof piWrapper === 'string' && piWrapper.length > 0) {
        const piWrapperPath = path.join(staging, 'bin', 'pi-with-mcp');
        fs.writeFileSync(piWrapperPath, piWrapper, { mode: 0o755 });
        fs.chmodSync(piWrapperPath, 0o755);
      }
    } else if (spec.type === 'binary') {
      const arch = process.arch === 'arm64' ? 'arm64' : process.arch === 'x64' ? 'amd64' : null;
      if (!arch) throw new Error(`Unsupported Linux container architecture: ${process.arch}`);
      const url = arch === 'arm64' ? spec.archive_arm64 : spec.archive_amd64;
      const sha256 = arch === 'arm64' ? spec.sha256_arm64 : spec.sha256_amd64;
      if (spec.raw_binary && !sha256) throw new Error(`Missing SHA-256 for ${kind} ${arch}`);
      const archivePath = path.join(staging, '.download');
      await downloadFile(url, archivePath, sha256);
      const optDir = path.join(staging, 'opt');
      const binDir = path.join(staging, 'bin');
      fs.mkdirSync(optDir, { recursive: true });
      fs.mkdirSync(binDir, { recursive: true });
      const extractedBin = path.join(optDir, spec.path);
      if (spec.raw_binary) {
        fs.mkdirSync(path.dirname(extractedBin), { recursive: true });
        fs.renameSync(archivePath, extractedBin);
      } else if (url.endsWith('.zip')) {
        extractZip(archivePath, optDir);
      } else if (url.endsWith('.tar.gz') || url.endsWith('.tgz')) {
        execFileSync('tar', ['-xzf', archivePath, '-C', optDir], { stdio: 'inherit' });
      } else {
        throw new Error(`Unsupported binary archive format: ${url}`);
      }
      if (!spec.raw_binary) fs.unlinkSync(archivePath);
      if (!fs.existsSync(extractedBin)) {
        throw new Error(`Archive did not contain expected binary path: ${spec.path}`);
      }
      fs.chmodSync(extractedBin, 0o755);
      fs.symlinkSync(path.join('..', 'opt', spec.path), path.join(binDir, spec.binary));
    } else {
      throw new Error(`Unsupported install spec type: ${spec.type}`);
    }

    execFileSync('chmod', ['-R', 'a+rX', staging], { stdio: 'inherit' });

    const smokeScript = '/opt/xpressclaw/verify-acp-initialize.mjs';
    const canSmoke = fs.existsSync(smokeScript) && Array.isArray(spec.acp_command) && spec.acp_command.length > 0;
    if (spec.raw_binary && !canSmoke) {
      throw new Error(`Installer image cannot smoke-test the ${kind} binary`);
    }
    if (canSmoke) {
      const smokeHome = `/tmp/xpressclaw-smoke-${process.pid}-${Date.now()}`;
      fs.mkdirSync(smokeHome, { recursive: true });
      const encoded = Buffer.from(JSON.stringify(spec.acp_command)).toString('base64');
      const smoke = spawnSync('node', [smokeScript, encoded], {
        stdio: 'inherit',
        env: {
          ...process.env,
          // The installer may be a different runner image (e.g. Codex).
          ...(kind === 'muse' ? { MUSE_EXPERIMENTAL_ACP: 'on' } : {}),
          HOME: smokeHome,
          PATH: `${path.join(staging, 'bin')}:${process.env.PATH || '/usr/local/bin:/usr/bin:/bin'}`,
        },
      });
      fs.rmSync(smokeHome, { recursive: true, force: true });
      if (smoke.status !== 0) {
        throw new Error(`ACP initialize smoke test failed for ${kind} ${version} (exit ${smoke.status})`);
      }
    }

    const bundledCli = detectBundledCli(kind, staging);
    const installId = crypto.randomBytes(12).toString('hex');
    const meta = {
      kind,
      version,
      install_id: installId,
      package_fingerprint: packageFingerprint,
      bundled_cli_version: bundledCli,
      arch: process.arch,
      installed_at: new Date().toISOString(),
    };
    fs.writeFileSync(path.join(staging, '.xpressclaw-harness.json'), JSON.stringify(meta, null, 2));
    fs.chmodSync(path.join(staging, '.xpressclaw-harness.json'), 0o644);

    let previousDirName = null;
    try {
      previousDirName = path.basename(fs.readlinkSync(path.join(kindDir, 'current')));
    } catch {}

    const dirName = `${version}--${installId}`;
    const finalDir = path.join(versionsDir, dirName);
    fs.renameSync(staging, finalDir);
    atomicSymlink(path.join('versions', dirName), path.join(kindDir, 'current'));

    const allEntries = listInstalledEntries(kindDir);
    const keepDirs = new Set([dirName]);
    if (previousDirName) keepDirs.add(previousDirName);
    const keptVersions = new Set();
    for (const entry of allEntries) {
      if (!keptVersions.has(entry.version) && keptVersions.size < maxRetained) {
        keptVersions.add(entry.version);
        keepDirs.add(entry.dirName);
      }
    }
    for (const entry of allEntries) {
      if (!keepDirs.has(entry.dirName)) {
        fs.rmSync(path.join(versionsDir, entry.dirName), { recursive: true, force: true });
      }
    }

    const finalList = summarizeInstalled(listInstalledEntries(kindDir));
    console.log(RESULT_MARKER + JSON.stringify({
      active_version: version,
      install_id: installId,
      package_fingerprint: packageFingerprint,
      bundled_cli_version: bundledCli,
      arch: process.arch,
      installed_at: meta.installed_at,
      installed_versions: finalList,
    }));
  } catch (err) {
    fs.rmSync(staging, { recursive: true, force: true });
    throw err;
  }
}

main().catch((err) => {
  console.error(err && err.stack ? err.stack : String(err));
  process.exit(1);
});
"#;

const ROLLBACK_JS: &str = r#"
const fs = require('node:fs');
const path = require('node:path');

const ROOT = '/opt/xpressclaw/harnesses';
const RESULT_MARKER = '__XPRESSCLAW_HARNESS_RESULT__:';

function safeReadJson(file) {
  try { return JSON.parse(fs.readFileSync(file, 'utf8')); } catch { return null; }
}

function listInstalledEntries(kindDir) {
  const versionsDir = path.join(kindDir, 'versions');
  if (!fs.existsSync(versionsDir)) return [];
  const items = fs.readdirSync(versionsDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory() && !entry.name.startsWith('.staging-'))
    .map((entry) => {
      const meta = safeReadJson(path.join(versionsDir, entry.name, '.xpressclaw-harness.json')) || {};
      return {
        dirName: entry.name,
        version: meta.version || entry.name,
        install_id: meta.install_id || null,
        bundled_cli_version: meta.bundled_cli_version || null,
        arch: meta.arch || null,
        installed_at: meta.installed_at || null,
      };
    });
  items.sort((a, b) => (b.installed_at || '').localeCompare(a.installed_at || ''));
  return items;
}

function summarizeInstalled(entries) {
  const seen = new Set();
  const list = [];
  for (const item of entries) {
    if (seen.has(item.version)) continue;
    seen.add(item.version);
    list.push({
      version: item.version,
      install_id: item.install_id,
      bundled_cli_version: item.bundled_cli_version,
      arch: item.arch,
      installed_at: item.installed_at,
    });
  }
  return list;
}

const payload = JSON.parse(process.argv[1]);
const { kind, version } = payload;
const kindDir = path.join(ROOT, kind);
const entries = listInstalledEntries(kindDir);
const matched = entries.find((entry) => entry.version === version || entry.dirName === version);
if (!matched) {
  console.error(`Installed version ${version} not found for ${kind}`);
  process.exit(1);
}
const targetDir = path.join(kindDir, 'versions', matched.dirName);
const tmpLink = path.join(kindDir, `current.tmp-${process.pid}-${Date.now()}`);
fs.symlinkSync(path.join('versions', matched.dirName), tmpLink);
fs.renameSync(tmpLink, path.join(kindDir, 'current'));

const meta = safeReadJson(path.join(targetDir, '.xpressclaw-harness.json')) || {};
console.log(RESULT_MARKER + JSON.stringify({
  active_version: matched.version,
  install_id: meta.install_id || null,
  package_fingerprint: meta.package_fingerprint || null,
  bundled_cli_version: meta.bundled_cli_version || null,
  arch: meta.arch || process.arch,
  installed_at: meta.installed_at || new Date().toISOString(),
  installed_versions: summarizeInstalled(entries),
}));
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifest_loads_all_builtin_runners() {
        let manifest = runner_versions_manifest();
        assert_eq!(manifest.schema_version, 1);
        assert!(manifest.runners.contains_key("codex"));
        assert!(manifest.runners.contains_key("claude"));
        assert!(manifest.runners.contains_key("antigravity"));
        assert!(supports_live_update("codex"));
        assert!(supports_live_update("claude"));
        assert!(supports_live_update("antigravity"));
        assert!(supports_live_update("muse"));
        assert!(!supports_live_update("custom"));
        assert!(!supports_live_update("deepseek-harness"));
    }

    #[test]
    fn version_comparison_handles_semver_prerelease_and_calendar_versions() {
        assert!(version_is_newer("2.14.1", "2.14.0"));
        assert!(version_is_newer("0.177.3", "0.176.1"));
        assert!(version_is_newer("1.5.30", "1.5.16"));
        assert!(version_is_newer("2026.12.10", "2026.11.22"));
        assert!(version_is_newer("2.14.0", "2.14.0-preview.1"));
        assert!(!version_is_newer("2.14.0", "2.14.0"));
        assert!(!version_is_newer("2.13.0", "2.14.0"));
        assert_eq!(compare_versions("v2.14.1", "2.14.1"), Some(Ordering::Equal));
    }

    #[test]
    fn safe_version_segment_rejects_traversal_and_shell_chars() {
        assert!(is_safe_version_segment("2.14.1"));
        assert!(is_safe_version_segment("2.13.1-preview.20"));
        assert!(is_safe_version_segment("2026.12.10"));
        assert!(!is_safe_version_segment(""));
        assert!(!is_safe_version_segment("../etc"));
        assert!(!is_safe_version_segment("2.14.1;rm -rf /"));
        assert!(!is_safe_version_segment("2.14.1/foo"));
        assert!(!is_safe_version_segment("2.14.1 foo"));
    }

    #[test]
    fn extract_semver_parses_ranges_and_cli_banners() {
        assert_eq!(
            extract_semver_from_range("^0.177.3").as_deref(),
            Some("0.177.3")
        );
        assert_eq!(
            extract_semver_from_range("codex-cli 0.177.3\n").as_deref(),
            Some("0.177.3")
        );
        assert_eq!(
            extract_semver_from_range("2.1.290 (Claude Code)").as_deref(),
            Some("2.1.290")
        );
        assert_eq!(extract_semver_from_range("no-version"), None);
    }

    #[test]
    fn muse_host_mismatch_uses_the_release_version_from_the_cli_banner() {
        let host = HostCliInfo {
            version: extract_semver_from_range("Muse Code 1.5.1 (1.5.1-R11278.1)"),
            ..Default::default()
        };
        assert!(compute_host_mismatch("muse", Some("1.5.0"), None, &host).0);
        assert!(!compute_host_mismatch("muse", Some("1.5.1"), None, &host).0);
    }

    #[test]
    fn wrap_command_prepends_harness_bin_and_preserves_custom_commands() {
        let wrapped = wrap_command_with_harness_runtime(vec!["codex-acp".into()], "codex");
        assert_eq!(&wrapped[..2], ["/bin/sh", "-c"]);
        assert!(wrapped[2].contains("/opt/xpressclaw/harnesses/codex/current/bin"));
        assert!(wrapped[2].ends_with("exec \"$@\""));
        assert_eq!(&wrapped[4..], ["codex-acp"]);

        let custom = wrap_command_with_harness_runtime(vec!["my-agent".into()], "custom");
        assert_eq!(custom, vec!["my-agent"]);

        let pi = wrap_command_with_harness_runtime(vec!["pi-acp".into()], "pi");
        assert!(
            pi[2].contains("XPRESSCLAW_PI_HARNESS_DIR=\"/opt/xpressclaw/harnesses/pi/current\"")
        );
        assert!(pi[2].contains(
            "PI_ACP_PI_COMMAND=\"/opt/xpressclaw/harnesses/pi/current/bin/pi-with-mcp\""
        ));
        assert!(EMBEDDED_PI_WITH_MCP.contains("XPRESSCLAW_PI_HARNESS_DIR"));
    }

    #[test]
    fn host_mismatch_detects_codex_bundled_cli_lag() {
        let host = HostCliInfo {
            version: Some("0.177.3".into()),
            configured_model: Some("gpt-6.3-astra".into()),
        };
        let (mismatch, reason) =
            compute_host_mismatch("codex", Some("2.14.0"), Some("0.176.1"), &host);
        assert!(mismatch);
        let reason = reason.unwrap();
        assert!(reason.contains("0.177.3"));
        assert!(reason.contains("0.176.1"));
        assert!(reason.contains("gpt-6.3-astra"));

        let (matched, _) = compute_host_mismatch("codex", Some("2.14.1"), Some("0.177.3"), &host);
        assert!(!matched);
    }

    #[test]
    fn parses_top_level_toml_model_without_matching_nested_tables() {
        let sample = r#"
# comment
model = "gpt-6.3-astra"
model_reasoning_effort = "xhigh"

[profiles.other]
model = "gpt-6.2-sol"
"#;
        assert_eq!(
            parse_toml_top_level_string(sample, "model").as_deref(),
            Some("gpt-6.3-astra")
        );
    }

    #[test]
    fn upstream_failure_cooldown_tracks_and_clears_per_kind() {
        let manager = HarnessRuntimeManager::new_ephemeral();
        assert!(!manager.is_in_upstream_failure_cooldown("codex"));

        manager.record_upstream_failure("codex");
        assert!(manager.is_in_upstream_failure_cooldown("codex"));
        assert!(!manager.is_in_upstream_failure_cooldown("claude"));

        manager.clear_upstream_failure("codex");
        assert!(!manager.is_in_upstream_failure_cooldown("codex"));

        // An expired cooldown entry should auto-clear on check (avoiding
        // `Instant::now() - Duration` subtraction, which underflows on
        // freshly-booted Windows VMs).
        manager.record_upstream_failure("codex");
        assert!(!manager.is_in_upstream_failure_cooldown_with_ttl("codex", Duration::ZERO));
        assert!(!manager
            .upstream_failure_cooldown
            .lock()
            .unwrap()
            .contains_key("codex"));
    }

    #[tokio::test]
    async fn acp_registry_binary_resolution_works_without_version_override() {
        let manager = HarnessRuntimeManager::new_ephemeral();
        *manager.registry_cache.lock().await = Some(CachedRegistry {
            fetched_at: Instant::now(),
            value: json!({
                "agents": [{
                    "id": "opencode",
                    "version": "2.6.0",
                    "distribution": {
                        "binary": {
                            "linux-x86_64": {
                                "archive": "https://example.invalid/opencode-amd64.tar.gz",
                                "cmd": "./opencode",
                                "sha256": "aaa"
                            },
                            "linux-aarch64": {
                                "archive": "https://example.invalid/opencode-arm64.tar.gz",
                                "cmd": "./opencode",
                                "sha256": "bbb"
                            }
                        }
                    }
                }]
            }),
        });

        let resolved = manager
            .resolve_upstream("opencode", false)
            .await
            .expect("cached ACP Registry binary should resolve");
        assert_eq!(resolved.kind, "opencode");
        assert_eq!(resolved.version, "2.6.0");
        assert!(matches!(
            resolved.install_spec,
            HarnessInstallSpec::Binary { .. }
        ));

        // Passing an explicit version override still rejects ACP Registry binary harnesses,
        // which is why auto-update must install the resolved spec directly via `install_resolved`.
        let err = manager
            .resolve_specific_or_latest("opencode", Some("2.6.0"))
            .await
            .expect_err("version override must be rejected for ACP Registry binary");
        assert!(err
            .to_string()
            .contains("not supported for ACP Registry binary"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn muse_live_install_smokes_the_verified_binary_before_activation() {
        use sha2::{Digest, Sha256};
        use std::fs;

        // Use the real installer and ACP probe in a temporary volume. The fake
        // download refuses to start without Muse's registry environment.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("verify-acp-initialize.mjs"),
            include_str!("../../../harnesses/native/common/verify-acp-initialize.mjs"),
        )
        .unwrap();
        let installer = format!(
            "globalThis.fetch = async () => new Response(process.env.TEST_DOWNLOAD);\n{}",
            INSTALLER_JS.replace("/opt/xpressclaw/", "./")
        );
        let runner = &runner_versions_manifest().runners["muse"];
        let install = |download: &str, checksum: &str| {
            let mut args = runner.build_args.clone();
            for arch in ["AMD64", "ARM64"] {
                args.insert(format!("AGENT_SHA256_{arch}"), checksum.into());
            }
            let spec = build_install_spec("muse", runner, &args, &runner.version).unwrap();
            let payload = json!({"kind": "muse", "version": runner.version, "spec": spec});
            std::process::Command::new("node")
                .current_dir(dir.path())
                .env_remove("MUSE_EXPERIMENTAL_ACP")
                .env("TEST_DOWNLOAD", download)
                .args(["-e", &installer, &payload.to_string()])
                .output()
                .unwrap()
        };
        let binary = r#"#!/bin/sh
test "$1" = acp && test "$MUSE_EXPERIMENTAL_ACP" = on || exit 1
read -r request
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
"#;
        let sha = format!("{:x}", Sha256::digest(binary));
        let installed = install(binary, &sha);
        assert!(
            installed.status.success(),
            "{}",
            String::from_utf8_lossy(&installed.stderr)
        );
        assert!(String::from_utf8_lossy(&installed.stderr).contains("initialize succeeded"));
        let current = dir.path().join("harnesses/muse/current");
        let active = fs::read_link(&current).unwrap();
        assert_eq!(
            fs::read_to_string(current.join("bin/muse")).unwrap(),
            binary
        );

        let broken = "#!/bin/sh\nexit 1\n";
        let broken_sha = format!("{:x}", Sha256::digest(broken));
        for (data, digest, expected) in [
            (binary, "", "Missing SHA-256"),
            (binary, broken_sha.as_str(), "SHA-256 mismatch"),
            (
                broken,
                broken_sha.as_str(),
                "ACP initialize smoke test failed",
            ),
        ] {
            let failed = install(data, digest);
            assert!(!failed.status.success());
            let stderr = String::from_utf8_lossy(&failed.stderr);
            assert!(stderr.contains(expected), "{stderr}");
            assert_eq!(fs::read_link(&current).unwrap(), active);
        }
        fs::remove_file(dir.path().join("verify-acp-initialize.mjs")).unwrap();
        let missing_probe = install(binary, &sha);
        assert!(!missing_probe.status.success());
        assert!(String::from_utf8_lossy(&missing_probe.stderr).contains("cannot smoke-test"));
        assert_eq!(fs::read_link(&current).unwrap(), active);
        assert_eq!(
            fs::read_dir(dir.path().join("harnesses/muse/versions"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn installer_image_candidates_prioritize_native_unzip_images_for_zip_harnesses() {
        let zip_spec = HarnessInstallSpec::Binary {
            binary: "junie".into(),
            path: "junie".into(),
            raw_binary: false,
            archive_amd64: "https://example.invalid/junie-amd64.zip".into(),
            sha256_amd64: String::new(),
            archive_arm64: "https://example.invalid/junie-arm64.zip".into(),
            sha256_arm64: String::new(),
            acp_command: vec!["junie".into()],
        };
        assert!(spec_needs_zip(&zip_spec));

        let tgz_spec = HarnessInstallSpec::Binary {
            binary: "opencode".into(),
            path: "opencode".into(),
            raw_binary: false,
            archive_amd64: "https://example.invalid/opencode-amd64.tar.gz".into(),
            sha256_amd64: String::new(),
            archive_arm64: "https://example.invalid/opencode-arm64.tar.gz".into(),
            sha256_arm64: String::new(),
            acp_command: vec!["opencode".into()],
        };
        assert!(!spec_needs_zip(&tgz_spec));

        let candidates = installer_image_candidates("junie", None, true);
        let junie_pos = candidates
            .iter()
            .position(|img| img.contains("xpressclaw-runner-junie"))
            .unwrap();
        let codex_pos = candidates
            .iter()
            .position(|img| img.contains("xpressclaw-runner-codex"))
            .unwrap();
        let claude_pos = candidates
            .iter()
            .position(|img| img.contains("xpressclaw-runner-claude"))
            .unwrap();
        assert!(junie_pos < codex_pos);
        assert!(codex_pos < claude_pos);
    }

    #[test]
    fn uses_live_harness_overlay_excludes_custom_and_derivative_images() {
        let codex = agent_definition("codex").unwrap();
        assert!(uses_live_harness_overlay(codex.minimal_image, "codex"));
        assert!(uses_live_harness_overlay(codex.host_image, "codex"));
        assert!(uses_live_harness_overlay(
            "ghcr.io/xpressai/xpressclaw-runner-codex:latest",
            "codex"
        ));
        assert!(!uses_live_harness_overlay(
            "myorg/custom-codex:latest",
            "codex"
        ));
        assert!(!uses_live_harness_overlay(
            "ghcr.io/xpressai/xpressclaw-runner-codex:my-pin",
            "codex"
        ));
        assert!(!uses_live_harness_overlay(
            "ghcr.io/xpressai/xpressclaw-runner-deepseek-harness:latest",
            "deepseek-harness"
        ));
    }

    #[test]
    fn active_overlay_fingerprint_distinguishes_companion_reinstalls_under_same_adapter_version() {
        let manager = HarnessRuntimeManager::new_ephemeral();
        assert_eq!(manager.active_overlay_fingerprint("pi"), None);

        let first = apply_helper_result_to_state(&json!({
            "active_version": "0.0.36",
            "install_id": "gen-1",
            "package_fingerprint": "npm:0.0.36:@mariozechner/pi-coding-agent@0.53.0,pi-acp@0.0.36,pi-mcp-adapter@1.0.0",
            "installed_at": "2026-12-14T00:00:00Z",
            "installed_versions": []
        }))
        .unwrap();
        manager.record_kind_state("pi", first);
        let fp1 = manager.active_overlay_fingerprint("pi").unwrap();

        let second = apply_helper_result_to_state(&json!({
            "active_version": "0.0.36",
            "install_id": "gen-2",
            "package_fingerprint": "npm:0.0.36:@mariozechner/pi-coding-agent@0.54.0,pi-acp@0.0.36,pi-mcp-adapter@1.1.0",
            "installed_at": "2026-12-14T00:05:00Z",
            "installed_versions": []
        }))
        .unwrap();
        manager.record_kind_state("pi", second);
        let fp2 = manager.active_overlay_fingerprint("pi").unwrap();

        assert_eq!(manager.active_version("pi").as_deref(), Some("0.0.36"));
        assert_ne!(fp1, fp2);
        assert_eq!(fp1, "0.0.36@gen-1");
        assert_eq!(fp2, "0.0.36@gen-2");

        // Verify install_spec_fingerprint changes when companion npm packages change.
        let spec_a = HarnessInstallSpec::Npm {
            packages: vec![
                "pi-acp@0.0.36".into(),
                "@mariozechner/pi-coding-agent@0.53.0".into(),
                "pi-mcp-adapter@1.0.0".into(),
            ],
            binary: "pi-acp".into(),
            extra_binary: Some("pi".into()),
            acp_command: vec!["pi-acp".into()],
        };
        let spec_b = HarnessInstallSpec::Npm {
            packages: vec![
                "pi-acp@0.0.36".into(),
                "@mariozechner/pi-coding-agent@0.54.0".into(),
                "pi-mcp-adapter@1.1.0".into(),
            ],
            binary: "pi-acp".into(),
            extra_binary: Some("pi".into()),
            acp_command: vec!["pi-acp".into()],
        };
        assert_ne!(
            install_spec_fingerprint("0.0.36", &spec_a),
            install_spec_fingerprint("0.0.36", &spec_b)
        );
    }

    #[test]
    fn find_in_dir_prefers_windows_shims_over_extensionless_npm_launchers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("codex"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("codex.cmd"), "@echo off\n").unwrap();

        let windows_pick = find_in_dir(dir.path(), "codex", true).unwrap();
        assert_eq!(windows_pick.file_name().unwrap(), "codex.cmd");

        let posix_pick = find_in_dir(dir.path(), "codex", false).unwrap();
        assert_eq!(posix_pick.file_name().unwrap(), "codex");

        // .exe takes priority over .cmd when both exist on Windows.
        std::fs::write(dir.path().join("codex.exe"), b"MZ").unwrap();
        let exe_pick = find_in_dir(dir.path(), "codex", true).unwrap();
        assert_eq!(exe_pick.file_name().unwrap(), "codex.exe");
    }
}
