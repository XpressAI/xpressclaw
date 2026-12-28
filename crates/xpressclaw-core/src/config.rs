use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::tools::policy::ToolPolicyRule;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BudgetConfig {
    pub daily: Option<String>,
    pub monthly: Option<String>,
    pub per_task: Option<String>,
    pub on_exceeded: OnExceeded,
    pub fallback_model: String,
    pub warn_at_percent: u8,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            daily: None,
            monthly: None,
            per_task: None,
            on_exceeded: OnExceeded::Pause,
            fallback_model: "local".to_string(),
            warn_at_percent: 80,
        }
    }
}

impl BudgetConfig {
    /// Parse a dollar string like "$20.00" into cents as f64.
    pub fn daily_amount(&self) -> Option<f64> {
        self.daily.as_ref().and_then(|s| parse_dollar_amount(s))
    }

    pub fn monthly_amount(&self) -> Option<f64> {
        self.monthly.as_ref().and_then(|s| parse_dollar_amount(s))
    }

    pub fn per_task_amount(&self) -> Option<f64> {
        self.per_task.as_ref().and_then(|s| parse_dollar_amount(s))
    }
}

fn parse_dollar_amount(s: &str) -> Option<f64> {
    let cleaned = s.trim().trim_start_matches('$');
    cleaned.parse().ok()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OnExceeded {
    Pause,
    Alert,
    Degrade,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub requests_per_minute: u32,
    pub tokens_per_minute: u32,
    pub concurrent_requests: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: 60,
            tokens_per_minute: 100_000,
            concurrent_requests: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolConfig {
    pub enabled: bool,
    #[serde(default)]
    pub config: HashMap<String, serde_yaml::Value>,
    #[serde(default)]
    pub allowed_commands: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    pub confirmation_required: bool,
}

impl Default for ToolConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            config: HashMap::new(),
            allowed_commands: Vec::new(),
            paths: Vec::new(),
            confirmation_required: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    #[serde(rename = "type")]
    pub server_type: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            server_type: "stdio".to_string(),
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
        }
    }
}

/// MCP servers that every agent gets regardless of configuration.
/// Shell and filesystem are always available inside the container.
pub fn default_mcp_servers() -> HashMap<String, McpServerConfig> {
    let mut servers = HashMap::new();
    servers.insert(
        "shell".to_string(),
        McpServerConfig {
            server_type: "stdio".to_string(),
            command: Some("npx".to_string()),
            args: vec!["-y".into(), "@mako10k/mcp-shell-server".into()],
            ..Default::default()
        },
    );
    servers.insert(
        "filesystem".to_string(),
        McpServerConfig {
            server_type: "stdio".to_string(),
            command: Some("npx".to_string()),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-filesystem".into(),
                "/workspace".into(),
            ],
            ..Default::default()
        },
    );
    // Unified MCP server for all xpressclaw tools (tasks, memory, skills, apps).
    servers.insert(
        "xpressclaw".to_string(),
        McpServerConfig {
            server_type: "stdio".to_string(),
            command: Some("python3".to_string()),
            args: vec!["-u".into(), "/app/mcp_xpressclaw.py".into()],
            ..Default::default()
        },
    );
    servers
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WakeOnConfig {
    pub schedule: Option<String>,
    pub event: Option<String>,
    pub condition: Option<String>,
}

/// Hook configuration for pre/post message processing.
///
/// Hooks allow agents to configure custom processing steps that run
/// before or after each message (e.g. linting, secret obfuscation,
/// access checks). Deserialization is skipped so YAML values are
/// ignored — defaults always apply. Serialization is kept so the
/// API can report which hooks are active.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(skip_deserializing, default = "default_before_hooks")]
    pub before_message: Vec<String>,
    #[serde(skip_deserializing, default = "default_after_hooks")]
    pub after_message: Vec<String>,
}

fn default_before_hooks() -> Vec<String> {
    Vec::new()
}

fn default_after_hooks() -> Vec<String> {
    Vec::new()
}

/// Per-agent LLM configuration. Each agent declares the model, provider,
/// API key, and base URL it uses. There is no global LLM config — the router
/// is built from the union of agents' declared configs (deduplicated by
/// provider/key/base_url).
///
/// Supported providers: "openai", "anthropic", "ollama". For local inference
/// run Ollama (or another OpenAI-compatible HTTP server like vLLM /
/// llama-server) and set `provider: ollama` with the model tag and base_url.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentLlmConfig {
    /// Provider name: "openai", "anthropic", or "ollama".
    pub provider: Option<String>,
    /// Real model name passed to the provider (e.g. "gpt-4o",
    /// "claude-sonnet-4-20250514", "qwen3.5:latest").
    pub model: Option<String>,
    /// API key for this agent.
    pub api_key: Option<String>,
    /// Base URL for this agent (e.g. for Ollama or OpenAI-compatible proxies).
    pub base_url: Option<String>,
}

/// Configuration for an Agent Client Protocol worker.
///
/// The ACP agent owns its reasoning loop, tools, subagents, and model
/// authentication. XpressClaw acts as the client: it supplies a task and an
/// isolated workspace, then records the agent's standard protocol events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerEngineAccess {
    /// Do not expose the host container engine to the worker.
    #[default]
    None,
    /// Mount the control plane's Docker-compatible Unix socket. This is a
    /// trusted mode: the worker can control host containers, images, volumes,
    /// and any host paths the engine is allowed to mount.
    Host,
}

/// Default memory limit for native ACP agent containers (2 GiB).
/// Fits comfortably inside a default Podman Machine VM (~3.78 GiB) so a
/// runaway process OOM-kills inside its container instead of locking up the VM.
pub const DEFAULT_NATIVE_MEMORY_LIMIT_MB: u64 = 2048;

/// Minimum explicit non-zero memory limit for a native ACP agent container (512 MiB).
pub const MIN_NATIVE_MEMORY_LIMIT_MB: u64 = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NativeRunnerConfig {
    /// ACP agent catalog ID to invoke, or `auto`/`custom`.
    pub kind: String,
    /// Image containing one ACP-compatible agent server. When empty, the
    /// runner kind selects the matching xpressclaw-runner-* image.
    pub image: String,
    /// Host project directory mounted at /workspace for this session. Falls
    /// back to system.workspace_dir for existing configurations.
    pub workspace: Option<String>,
    /// User-facing project name. This is especially useful for managed empty
    /// workspaces whose generated directory name is intentionally opaque.
    pub project_name: Option<String>,
    /// Preferred ACP model value ID. When unset, the agent chooses its own
    /// default. The value is applied through `session/set_config_option`.
    pub model: Option<String>,
    /// Default ACP session configuration values keyed by the option IDs
    /// advertised by the native agent. This covers modes, reasoning levels,
    /// model-related toggles, and adapter-specific selectors without teaching
    /// XpressClaw provider-specific option names.
    #[serde(default)]
    pub session_config: HashMap<String, serde_json::Value>,
    /// Names from the top-level MCP server catalog to attach to this harness.
    /// ACP stdio servers run inside the worker container; remote HTTP/SSE
    /// servers are connected to by the native agent.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Environment supplied to the harness container. This is the escape
    /// hatch for native product configuration that ACP does not standardize,
    /// such as adapter flags or an alternate harness configuration root.
    #[serde(default)]
    pub environment: HashMap<String, String>,
    /// Optional shell commands run in the mounted workspace before each
    /// short-lived ACP server starts. They are intentionally explicit and
    /// opt-in; detected project files only suggest commands.
    #[serde(default)]
    pub startup_commands: Vec<String>,
    /// Optional ACP server argv override. `{workspace}` is expanded.
    pub command: Vec<String>,
    /// Reuse the host agent login from its standard config directory.
    pub subscription_auth: bool,
    /// Share the host SSH directory and forward an available SSH agent into
    /// the retained Agent container. This is intentionally opt-in.
    pub ssh_agent_forwarding: bool,
    /// Optional access to the same Docker-compatible engine used by the
    /// control plane. Built-in agents select a separate CLI-enabled image.
    pub container_engine: ContainerEngineAccess,
    pub proxy: crate::proxy::AgentProxyMode,
    /// Container memory limit in MiB. `None` uses `DEFAULT_NATIVE_MEMORY_LIMIT_MB`
    /// (2048 MiB). `Some(0)` removes the per-container limit (bounded only by
    /// the container runtime / host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mb: Option<u64>,
}

impl NativeRunnerConfig {
    /// Validate `memory_limit_mb` before saving or building a container spec.
    pub fn validate_memory_limit(&self) -> std::result::Result<(), String> {
        let Some(mb) = self.memory_limit_mb else {
            return Ok(());
        };
        if mb == 0 {
            return Ok(());
        }
        if mb < MIN_NATIVE_MEMORY_LIMIT_MB {
            return Err(format!(
                "container memory limit must be at least {MIN_NATIVE_MEMORY_LIMIT_MB} MiB (or 0 for unlimited)"
            ));
        }
        if mb
            .checked_mul(1024 * 1024)
            .and_then(|bytes| i64::try_from(bytes).ok())
            .is_none()
        {
            return Err("container memory limit is too large".to_string());
        }
        Ok(())
    }

    /// Resolve the Docker/Podman `HostConfig.memory` byte limit for this runner.
    /// `None` in the returned `Option` means unlimited (no cgroup memory cap).
    pub fn effective_memory_limit_bytes(&self) -> std::result::Result<Option<i64>, String> {
        self.validate_memory_limit()?;
        match self.memory_limit_mb {
            None => Ok(Some((DEFAULT_NATIVE_MEMORY_LIMIT_MB * 1024 * 1024) as i64)),
            Some(0) => Ok(None),
            Some(mb) => Ok(Some((mb * 1024 * 1024) as i64)),
        }
    }
}

impl Default for NativeRunnerConfig {
    fn default() -> Self {
        Self {
            kind: "auto".to_string(),
            image: String::new(),
            workspace: None,
            project_name: None,
            model: None,
            session_config: HashMap::new(),
            mcp_servers: Vec::new(),
            environment: HashMap::new(),
            startup_commands: Vec::new(),
            command: Vec::new(),
            subscription_auth: true,
            ssh_agent_forwarding: false,
            container_engine: ContainerEngineAccess::None,
            proxy: crate::proxy::AgentProxyMode::Inherit,
            memory_limit_mb: None,
        }
    }
}

/// Built-in image for a resolved ACP agent. Keeping this mapping in the
/// control plane lets each image contain only its own server while custom ACP
/// agents continue to require an explicit image.
pub fn default_native_runner_image(
    kind: &str,
    container_engine: ContainerEngineAccess,
) -> Option<&'static str> {
    crate::acp::default_runner_image(kind, container_engine)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Stable internal identifier for the session. The UI derives this from
    /// project context and runner kind; it is not a persona or agent name.
    pub name: String,
    pub backend: String,
    /// Legacy field — agents now store the model name in `llm.model`.
    /// Kept for backward-compatible loading of old YAMLs; migrated into
    /// `llm.model` on first load. Skipped on serialization once empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-agent LLM configuration (provider, model, api_key, base_url).
    #[serde(default)]
    pub llm: Option<AgentLlmConfig>,
    /// ACP runner and retained project-environment configuration. This
    /// supersedes the old in-house harness for task execution.
    #[serde(default)]
    pub runner: NativeRunnerConfig,
    #[serde(default)]
    pub tools: Vec<String>,
    /// Skills available to this agent (names matching templates/skills/{name}/).
    #[serde(default)]
    pub skills: Vec<String>,
    pub budget: Option<BudgetConfig>,
    pub rate_limit: Option<RateLimitConfig>,
    #[serde(default)]
    pub wake_on: Vec<WakeOnConfig>,
    #[serde(default)]
    pub container: HashMap<String, serde_yaml::Value>,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Idle-task prompt. When set, the agent self-activates during idle
    /// periods with exponential backoff. The agent reads/writes a scratch
    /// pad at {data_dir}/{agent_id}/idle.md between cycles.
    pub idle_prompt: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            backend: "claude-sdk".to_string(),
            model: None,
            llm: None,
            runner: NativeRunnerConfig::default(),
            tools: Vec::new(),
            skills: Vec::new(),
            budget: None,
            rate_limit: None,
            wake_on: Vec::new(),
            container: HashMap::new(),
            hooks: HooksConfig::default(),
            volumes: Vec::new(),
            idle_prompt: None,
        }
    }
}

impl AgentConfig {
    /// The model this agent uses. Reads from `llm.model`, falling back to the
    /// legacy top-level `model` field if `llm.model` is unset.
    pub fn effective_model(&self) -> Option<&str> {
        self.llm
            .as_ref()
            .and_then(|l| l.model.as_deref())
            .or(self.model.as_deref())
    }

    /// Migrate the legacy top-level `model` field into `llm.model`.
    /// No-op if `llm.model` is already set or if there's no legacy `model`.
    /// Called after loading config from YAML so the rest of the code only
    /// has to look at `llm.model`.
    pub fn migrate_legacy_model(&mut self) -> bool {
        let Some(legacy) = self.model.take() else {
            return false;
        };
        let llm = self.llm.get_or_insert_with(AgentLlmConfig::default);
        if llm.model.is_none() {
            llm.model = Some(legacy);
        }
        // self.model is now None — won't be re-serialized.
        true
    }

    /// Replace the retired all-in-one native runner with the image for the
    /// configured product. Exact matches only so custom images are untouched.
    pub fn migrate_legacy_runner_image(&mut self) -> bool {
        if !matches!(
            self.runner.image.as_str(),
            "xpressclaw-native-runner:latest" | "ghcr.io/xpressai/xpressclaw-native-runner:latest"
        ) {
            return false;
        }

        let configured_kind = self.runner.kind.trim().to_lowercase();
        let kind = if configured_kind.is_empty() || configured_kind == "auto" {
            let backend = self.backend.to_lowercase();
            let Some(kind) = crate::acp::infer_agent_kind_from_backend(&backend) else {
                return false;
            };
            kind
        } else {
            crate::acp::canonical_agent_kind(&configured_kind).unwrap_or(configured_kind.as_str())
        };

        if let Some(image) = default_native_runner_image(kind, ContainerEngineAccess::None) {
            self.runner.kind = kind.to_string();
            self.runner.image = image.to_string();
            true
        } else {
            false
        }
    }

    /// Remove the exact tool/skill bundle injected by the old setup wizard.
    /// Custom configurations are left alone; this marker requires the complete
    /// retired developer bundle.
    pub fn migrate_legacy_tool_bundle(&mut self) -> bool {
        let legacy_tools = ["filesystem", "shell", "memory"];
        let legacy_skills = ["memory-system", "task-management", "build-app"];
        let is_injected_bundle = legacy_tools
            .iter()
            .all(|tool| self.tools.iter().any(|configured| configured == tool))
            && legacy_skills
                .iter()
                .all(|skill| self.skills.iter().any(|configured| configured == skill));
        if !is_injected_bundle {
            return false;
        }

        self.tools.clear();
        self.skills.clear();
        true
    }

    /// User-facing context label. Native harnesses own identity and any
    /// subagents; XpressClaw labels a session by its project instead.
    pub fn context_label(&self) -> String {
        self.runner
            .project_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| context_label(self.runner.workspace.as_deref(), &self.runner.kind))
    }
}

/// Derive a user-facing session label from project context.
pub fn context_label(workspace: Option<&str>, runner_kind: &str) -> String {
    workspace
        .map(Path::new)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let kind = runner_kind.trim();
            if kind.is_empty() || kind == "auto" {
                "session".to_string()
            } else {
                kind.to_string()
            }
        })
}

/// Generate a URL-safe slug from a project context label.
///
/// Handles Unicode (including Japanese) by:
/// 1. Lowercasing ASCII characters
/// 2. Replacing spaces/punctuation with hyphens
/// 3. Keeping alphanumeric ASCII and Unicode letters/numbers
/// 4. Collapsing multiple hyphens
/// 5. Trimming leading/trailing hyphens
///
/// If the result is empty (e.g. all emoji), falls back to "session".
pub fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_was_hyphen = true; // prevent leading hyphen

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_hyphen = false;
        } else if ch.is_alphanumeric() {
            // Keep non-ASCII letters/numbers (Japanese, etc.)
            slug.push(ch);
            last_was_hyphen = false;
        } else if !last_was_hyphen {
            slug.push('-');
            last_was_hyphen = true;
        }
    }

    // Trim trailing hyphen
    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.is_empty() {
        "session".to_string()
    } else {
        slug
    }
}

/// Generate a unique internal session ID from project context and harness.
/// Avoids duplicating the harness suffix when the context already ends with it,
/// and appends a numeric suffix if the slug already exists.
pub fn unique_session_id(context: &str, runner_kind: &str, existing_ids: &[&str]) -> String {
    let context_slug = slugify(context);
    let kind_slug = slugify(runner_kind);
    let base = if context_slug == kind_slug || context_slug.ends_with(&format!("-{kind_slug}")) {
        context_slug
    } else {
        slugify(&format!("{context}-{runner_kind}"))
    };

    if !existing_ids.contains(&base.as_str()) {
        return base;
    }

    // Append numeric suffix
    for i in 2.. {
        let candidate = format!("{base}-{i}");
        if !existing_ids.contains(&candidate.as_str()) {
            return candidate;
        }
    }
    unreachable!()
}

/// Default access settings applied to newly created Agents on this instance.
///
/// Operators running on a personal laptop typically keep containers guarded
/// (managed proxy on, host Docker/SSH off by default), while operators running
/// inside a dedicated VM or trusted private network can choose permissive
/// defaults and still tighten or relax individual Agents later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentAccessDefaults {
    pub proxy: crate::proxy::AgentProxyMode,
    pub container_engine: ContainerEngineAccess,
    pub ssh_agent_forwarding: bool,
}

impl Default for AgentAccessDefaults {
    fn default() -> Self {
        Self {
            proxy: crate::proxy::AgentProxyMode::Inherit,
            container_engine: ContainerEngineAccess::None,
            ssh_agent_forwarding: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemConfig {
    pub isolation: String,
    pub budget: BudgetConfig,
    pub rate_limit: RateLimitConfig,
    pub data_dir: PathBuf,
    pub workspace_dir: PathBuf,
    /// Automatically update a built-in harness runtime in the shared Docker
    /// volume when a newer host CLI version is detected for an Agent using
    /// host subscription auth/config. Never deletes or rebuilds containers.
    pub auto_update_harnesses: bool,
    /// Explicitly marks first-run onboarding as completed even when no Agents
    /// are configured yet (for example after skipping starter-Agent creation
    /// or deleting the last Agent).
    pub onboarding_completed: bool,
    /// Default access capabilities inherited by newly created Agents.
    pub agent_defaults: AgentAccessDefaults,
}

/// Transport encryption policy for the public browser/API listener.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// Serve plain HTTP on loopback (`127.0.0.1` / `::1`) so `localhost` stays
    /// warning-free, and automatically enable HTTPS with a persistent local CA
    /// whenever bound to a non-loopback address.
    #[default]
    Auto,
    /// Always serve HTTPS (including on loopback).
    Enabled,
    /// Always serve plain HTTP (for example behind an operator-managed TLS
    /// reverse proxy).
    Disabled,
}

impl TlsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// Instance-local listener and browser authentication settings.
///
/// These values belong to the control plane, not to a portable Project, and
/// are deliberately kept separate from password verifiers and session state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceConfig {
    /// Address exposed to browser clients.
    pub bind: IpAddr,
    /// Browser/API listener port.
    pub port: u16,
    /// Require a password or per-start token before serving instance data.
    pub authentication_enabled: bool,
    /// Explicit operator acknowledgement for non-loopback access without app
    /// authentication.
    pub allow_unauthenticated_remote: bool,
    /// Transport encryption policy for the public listener.
    pub tls: TlsMode,
    /// Optional path to a PEM-encoded TLS certificate chain (paired with `tls_key_path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_cert_path: Option<PathBuf>,
    /// Optional path to a PEM-encoded TLS private key (paired with `tls_cert_path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_key_path: Option<PathBuf>,
}

impl InstanceConfig {
    /// Returns whether this listener configuration serves HTTPS natively.
    pub fn uses_tls(&self) -> bool {
        match self.tls {
            TlsMode::Auto => !self.bind.is_loopback(),
            TlsMode::Enabled => true,
            TlsMode::Disabled => false,
        }
    }

    /// Returns whether explicit custom TLS certificate and key paths are configured.
    pub fn has_custom_tls_paths(&self) -> bool {
        self.tls_cert_path.is_some() && self.tls_key_path.is_some()
    }
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 8935,
            authentication_enabled: false,
            allow_unauthenticated_remote: false,
            tls: TlsMode::Auto,
            tls_cert_path: None,
            tls_key_path: None,
        }
    }
}

impl Default for SystemConfig {
    fn default() -> Self {
        let home = dirs_home();
        Self {
            isolation: "docker".to_string(),
            budget: BudgetConfig::default(),
            rate_limit: RateLimitConfig::default(),
            data_dir: home.join(".xpressclaw"),
            workspace_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            auto_update_harnesses: true,
            onboarding_completed: false,
            agent_defaults: AgentAccessDefaults::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub near_term_slots: u8,
    pub eviction: String,
    pub retention: String,
    pub embedding_model: String,
    pub embedding_dim: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            near_term_slots: 8,
            eviction: "least-recently-relevant".to_string(),
            retention: "none".to_string(),
            embedding_model: "all-MiniLM-L6-v2".to_string(),
            embedding_dim: 384,
        }
    }
}

/// System-wide LLM concerns shared across agents.
///
/// Per-agent provider/model/key/base_url live on each `AgentConfig.llm`. The
/// only thing that's genuinely shared is custom pricing for proxy services.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Custom per-model pricing (per 1M tokens). Overrides built-in pricing.
    /// Useful for proxy services (relay, OpenRouter) with different rates.
    /// Example: `{ "xpress-qwen-3.5-27b": { "input": 0.50, "output": 2.00 } }`
    pub custom_pricing: HashMap<String, crate::llm::pricing::ModelPricing>,
}

/// Root configuration for xpressclaw.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub system: SystemConfig,
    /// Local connection policy for this control-plane instance.
    pub instance: InstanceConfig,
    /// Optional instance-local GitBucket/Jenkins services. Disabled by
    /// default and never started as a side effect of loading configuration.
    pub collaboration: crate::collaboration::CollaborationConfig,
    #[serde(default = "crate::proxy::ProxyConfig::legacy_default")]
    pub proxy: crate::proxy::ProxyConfig,
    #[serde(default)]
    pub agents: Vec<AgentConfig>,
    #[serde(default)]
    pub tools: HashMap<String, ToolConfig>,
    #[serde(default)]
    pub mcp_servers: HashMap<String, McpServerConfig>,
    /// Pattern-based tool policy rules. Evaluated in order — first match wins.
    /// If no rule matches, the tool call is allowed by default.
    #[serde(default)]
    pub tool_policies: Vec<ToolPolicyRule>,
    pub memory: MemoryConfig,
    pub llm: LlmConfig,
}

impl Config {
    /// Load config from a YAML file.
    ///
    /// If the YAML is corrupt, attempts to load from the `.yaml.bak` backup.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(Error::ConfigNotFound {
                path: path.display().to_string(),
            });
        }

        let contents = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("failed to read config: {e}")))?;

        match serde_yaml::from_str::<Config>(&contents) {
            Ok(mut config) => {
                // Profile fields are intentionally no longer represented by
                // AgentConfig. Detect them in the source document so the
                // normal migration save removes them from disk as well.
                let migrated =
                    contains_legacy_profile_fields(&contents) || config.migrate_legacy_fields();
                config.validate()?;
                // Save a backup of the known-good config
                let backup = path.with_extension("yaml.bak");
                let _ = std::fs::copy(path, backup);
                if migrated {
                    config.save(path)?;
                }
                Ok(config)
            }
            Err(e) => {
                // Try backup
                let backup = path.with_extension("yaml.bak");
                if backup.exists() {
                    tracing::warn!(
                        error = %e,
                        "config file is corrupt, loading from backup"
                    );
                    let backup_contents = std::fs::read_to_string(&backup)
                        .map_err(|e2| Error::Config(format!("failed to read backup: {e2}")))?;
                    let mut config: Config = serde_yaml::from_str(&backup_contents)?;
                    let migrated = contains_legacy_profile_fields(&backup_contents)
                        || config.migrate_legacy_fields();
                    config.validate()?;
                    if migrated {
                        config.save(path)?;
                    } else {
                        // Restore the good config
                        let _ = std::fs::copy(&backup, path);
                    }
                    Ok(config)
                } else {
                    Err(Error::Config(format!("failed to parse config: {e}")))
                }
            }
        }
    }

    /// Migrate legacy fields after loading. Safe to call repeatedly.
    pub fn migrate_legacy_fields(&mut self) -> bool {
        let mut migrated = false;
        let mut removed_legacy_bundle = false;
        for agent in &mut self.agents {
            migrated |= agent.migrate_legacy_model();
            migrated |= agent.migrate_legacy_runner_image();
            removed_legacy_bundle |= agent.migrate_legacy_tool_bundle();
        }
        if removed_legacy_bundle {
            for name in ["xpressclaw", "shell", "filesystem"] {
                migrated |= self.mcp_servers.remove(name).is_some();
            }
        }
        migrated || removed_legacy_bundle
    }

    /// Load config from the default location (./xpressclaw.yaml).
    pub fn load_default() -> Result<Self> {
        let path = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("xpressclaw.yaml");

        if path.exists() {
            Self::load(&path)
        } else {
            Ok(Self::default())
        }
    }

    /// Save config to a YAML file.
    ///
    /// Validates the round-trip: serializes to YAML, parses it back, and only
    /// writes to disk if the parse succeeds. This prevents corrupted YAML from
    /// being written (e.g. if a prompt contains unescaped YAML symbols).
    /// Writes to a temp file first and renames atomically to avoid partial writes.
    pub fn save(&self, path: &Path) -> Result<()> {
        let yaml = serde_yaml::to_string(self)?;

        // Verify round-trip before writing to disk
        serde_yaml::from_str::<Config>(&yaml).map_err(|e| {
            Error::Config(format!(
                "config would produce invalid YAML (not saving): {e}"
            ))
        })?;

        // Atomic write: temp file + rename
        let tmp = path.with_extension("yaml.tmp");
        std::fs::write(&tmp, &yaml)
            .map_err(|e| Error::Config(format!("failed to write config: {e}")))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| Error::Config(format!("failed to rename config: {e}")))?;
        Ok(())
    }

    /// Validate the config.
    fn validate(&self) -> Result<()> {
        let valid_isolation = ["docker", "none"];
        if !valid_isolation.contains(&self.system.isolation.as_str()) {
            return Err(Error::ConfigValidation(format!(
                "invalid isolation mode: {}. Valid: docker, none.",
                self.system.isolation
            )));
        }

        if self.memory.near_term_slots < 1 || self.memory.near_term_slots > 16 {
            return Err(Error::ConfigValidation(
                "near_term_slots must be between 1 and 16".to_string(),
            ));
        }

        if self.instance.port == 0 {
            return Err(Error::ConfigValidation(
                "instance.port must be between 1 and 65535".to_string(),
            ));
        }
        if !self.instance.bind.is_loopback()
            && !self.instance.authentication_enabled
            && !self.instance.allow_unauthenticated_remote
        {
            return Err(Error::ConfigValidation(format!(
                "instance.bind {} exposes an unauthenticated control plane; set instance.allow_unauthenticated_remote only after acknowledging that another trusted network boundary protects access",
                self.instance.bind
            )));
        }

        if self.instance.tls_cert_path.is_some() != self.instance.tls_key_path.is_some() {
            return Err(Error::ConfigValidation(
                "instance.tls_cert_path and instance.tls_key_path must both be set or both omitted"
                    .to_string(),
            ));
        }
        if self
            .instance
            .tls_cert_path
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
            || self
                .instance
                .tls_key_path
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(Error::ConfigValidation(
                "instance.tls_cert_path and instance.tls_key_path cannot be empty".to_string(),
            ));
        }

        self.proxy.validate().map_err(Error::ConfigValidation)?;
        self.collaboration
            .validate()
            .map_err(Error::ConfigValidation)?;

        Ok(())
    }
}

fn contains_legacy_profile_fields(contents: &str) -> bool {
    const PROFILE_KEYS: [&str; 5] = [
        "display_name",
        "role_title",
        "responsibilities",
        "avatar",
        "role",
    ];
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(contents) else {
        return false;
    };
    value
        .as_mapping()
        .and_then(|root| root.get(serde_yaml::Value::String("agents".to_string())))
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|agents| {
            agents.iter().any(|agent| {
                agent.as_mapping().is_some_and(|mapping| {
                    PROFILE_KEYS.iter().any(|key| {
                        mapping.contains_key(serde_yaml::Value::String((*key).to_string()))
                    })
                })
            })
        })
}

/// Apply environment variable overrides to per-agent LLM configs.
///
/// For each agent, if its api_key/base_url isn't set, fall back to the
/// matching env var based on the agent's declared provider:
///   - `anthropic` → `ANTHROPIC_API_KEY`
///   - `openai`    → `OPENAI_API_KEY`, `OPENAI_BASE_URL`
///
/// This lets operators set keys via env without editing the YAML.
pub fn env_overrides(config: &mut Config) {
    let anthropic_env = std::env::var("ANTHROPIC_API_KEY").ok();
    let openai_env_key = std::env::var("OPENAI_API_KEY").ok();
    let openai_env_url = std::env::var("OPENAI_BASE_URL").ok();

    for agent in &mut config.agents {
        let Some(llm) = agent.llm.as_mut() else {
            continue;
        };
        match llm.provider.as_deref() {
            Some("anthropic") => {
                if llm.api_key.is_none() {
                    llm.api_key = anthropic_env.clone();
                }
            }
            Some("openai") => {
                if llm.api_key.is_none() {
                    llm.api_key = openai_env_key.clone();
                }
                if llm.base_url.is_none() {
                    llm.base_url = openai_env_url.clone();
                }
            }
            _ => {}
        }
    }
}

fn dirs_home() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Legacy minimal config template retained for downstream API compatibility.
///
/// The CLI now renders instance-local paths when it initializes a new instance
/// and therefore does not use this constant.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r#"# xpressclaw Configuration
# Generated by `xpressclaw init`
# Docs: https://xpressclaw.ai

system:
  isolation: docker
  workspace_dir: .

instance:
  bind: 127.0.0.1
  port: 8935
  authentication_enabled: false
  allow_unauthenticated_remote: false

# Sessions are created in the web UI. Each one selects its own native runner
# image and project workspace.
agents: []
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.system.isolation, "docker");
        assert!(config.instance.bind.is_loopback());
        assert_eq!(config.instance.port, 8935);
        assert!(!config.instance.authentication_enabled);
        assert!(!config.instance.allow_unauthenticated_remote);
        assert!(config.agents.is_empty());
        assert_eq!(config.memory.near_term_slots, 8);
    }

    #[test]
    fn test_parse_dollar_amount() {
        assert_eq!(parse_dollar_amount("$20.00"), Some(20.0));
        assert_eq!(parse_dollar_amount("20.00"), Some(20.0));
        assert_eq!(parse_dollar_amount("$0.50"), Some(0.50));
        assert_eq!(parse_dollar_amount("invalid"), None);
    }

    #[test]
    fn test_config_from_yaml() {
        let yaml = r#"
system:
  isolation: docker
  budget:
    daily: "$10.00"
agents:
  - name: test-agent
    backend: claude-sdk
memory:
  near_term_slots: 4
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.agents[0].name, "test-agent");
        assert_eq!(config.memory.near_term_slots, 4);
        assert_eq!(config.system.budget.daily_amount(), Some(10.0));
    }

    #[test]
    fn test_validation_accepts_none_isolation() {
        let mut config = Config::default();
        config.system.isolation = "none".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validation_rejects_invalid_isolation() {
        let mut config = Config::default();
        config.system.isolation = "podman".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn instance_remote_no_auth_requires_persisted_acknowledgement() {
        let mut config = Config::default();
        config.instance.bind = "0.0.0.0".parse().unwrap();
        assert!(config.validate().is_err());

        config.instance.allow_unauthenticated_remote = true;
        assert!(config.validate().is_ok());

        config.instance.allow_unauthenticated_remote = false;
        config.instance.authentication_enabled = true;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn old_configuration_gets_safe_instance_defaults() {
        let config: Config = serde_yaml::from_str("system:\n  isolation: docker\n").unwrap();
        assert_eq!(config.instance, InstanceConfig::default());
        assert_eq!(config.instance.tls, TlsMode::Auto);
        assert!(!config.instance.uses_tls());
    }

    #[test]
    fn instance_tls_mode_resolves_based_on_bind_address() {
        let mut instance = InstanceConfig::default();
        assert!(!instance.uses_tls());

        instance.bind = "0.0.0.0".parse().unwrap();
        assert!(instance.uses_tls());

        instance.bind = "::".parse().unwrap();
        assert!(instance.uses_tls());

        instance.bind = "::1".parse().unwrap();
        assert!(!instance.uses_tls());

        instance.tls = TlsMode::Enabled;
        assert!(instance.uses_tls());

        instance.bind = "0.0.0.0".parse().unwrap();
        instance.tls = TlsMode::Disabled;
        assert!(!instance.uses_tls());
    }

    #[test]
    fn instance_custom_tls_paths_must_be_paired_and_non_empty() {
        let mut config = Config::default();
        config.instance.tls_cert_path = Some(PathBuf::from("/tmp/cert.pem"));
        assert!(config.validate().is_err());

        config.instance.tls_key_path = Some(PathBuf::from(""));
        assert!(config.validate().is_err());

        config.instance.tls_key_path = Some(PathBuf::from("/tmp/key.pem"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_slugify_ascii() {
        assert_eq!(slugify("My Agent"), "my-agent");
        assert_eq!(slugify("Code Reviewer"), "code-reviewer");
        assert_eq!(slugify("  hello  world  "), "hello-world");
        assert_eq!(slugify("agent!@#$%name"), "agent-name");
    }

    #[test]
    fn test_slugify_japanese() {
        assert_eq!(slugify("エリ"), "エリ");
        assert_eq!(slugify("パーソナルアシスタント"), "パーソナルアシスタント");
        assert_eq!(slugify("My エージェント"), "my-エージェント");
    }

    #[test]
    fn test_slugify_empty() {
        assert_eq!(slugify(""), "session");
        assert_eq!(slugify("!!!"), "session");
        assert_eq!(slugify("   "), "session");
    }

    #[test]
    fn test_unique_session_id() {
        assert_eq!(unique_session_id("Website", "codex", &[]), "website-codex");
        assert_eq!(
            unique_session_id("Website", "codex", &["website-codex"]),
            "website-codex-2"
        );
        assert_eq!(unique_session_id("OpenCode", "opencode", &[]), "opencode");
        assert_eq!(
            unique_session_id("Sandbox Claude", "claude", &[]),
            "sandbox-claude"
        );
    }

    #[test]
    fn context_label_uses_the_project_folder() {
        assert_eq!(
            context_label(Some("/home/me/projects/website"), "codex"),
            "website"
        );
        assert_eq!(context_label(None, "claude"), "claude");
    }

    #[test]
    fn test_migrate_legacy_top_level_model() {
        // Old YAML: model lives at the top level of the agent.
        let yaml = r#"
agents:
  - name: legacy
    backend: claude-sdk
    model: gpt-4o
    role: "test"
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        config.migrate_legacy_fields();
        let agent = &config.agents[0];
        assert_eq!(agent.model, None, "legacy field should be cleared");
        assert_eq!(
            agent.llm.as_ref().and_then(|l| l.model.as_deref()),
            Some("gpt-4o"),
            "model should have moved into llm.model"
        );
    }

    #[test]
    fn test_migrate_does_not_overwrite_explicit_llm_model() {
        // If both old and new fields are set, the new one wins.
        let yaml = r#"
agents:
  - name: dual
    backend: claude-sdk
    model: legacy-model
    llm:
      provider: openai
      model: explicit-model
    role: "test"
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        config.migrate_legacy_fields();
        let agent = &config.agents[0];
        assert_eq!(
            agent.llm.as_ref().and_then(|l| l.model.as_deref()),
            Some("explicit-model")
        );
        assert_eq!(agent.model, None);
    }

    #[test]
    fn default_template_defers_session_creation_to_the_ui() {
        let config: Config = serde_yaml::from_str(DEFAULT_CONFIG_TEMPLATE).unwrap();
        assert!(config.agents.is_empty());
        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn retired_shared_runner_image_migrates_to_the_selected_product() {
        let yaml = r#"
agents:
  - name: developer
    backend: codex
    runner:
      kind: codex
      image: xpressclaw-native-runner:latest
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        config.migrate_legacy_fields();
        assert_eq!(config.agents[0].runner.kind, "codex");
        assert_eq!(
            config.agents[0].runner.image,
            default_native_runner_image("codex", ContainerEngineAccess::None).unwrap()
        );
    }

    #[test]
    fn retired_shared_runner_image_recognizes_a_dsh_backend_alias() {
        let yaml = r#"
agents:
  - name: deepseek
    backend: dsh-acp
    runner:
      kind: auto
      image: xpressclaw-native-runner:latest
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.migrate_legacy_fields());
        assert_eq!(config.agents[0].runner.kind, "deepseek-harness");
        assert_eq!(
            config.agents[0].runner.image,
            default_native_runner_image("deepseek-harness", ContainerEngineAccess::None).unwrap()
        );
    }

    #[test]
    fn retired_shared_runner_image_does_not_reclassify_an_explicit_custom_kind() {
        let yaml = r#"
agents:
  - name: proxy
    backend: codex
    runner:
      kind: codex-proxy
      image: xpressclaw-native-runner:latest
      command: [codex-proxy, acp]
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(!config.agents[0].migrate_legacy_runner_image());
        assert_eq!(config.agents[0].runner.kind, "codex-proxy");
        assert_eq!(
            config.agents[0].runner.image,
            "xpressclaw-native-runner:latest"
        );
    }

    #[test]
    fn loading_persists_the_product_runner_migration() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("xpressclaw.yaml");
        std::fs::write(
            &path,
            r#"
agents:
  - name: reviewer
    backend: claude
    runner:
      kind: auto
      image: xpressclaw-native-runner:latest
"#,
        )
        .unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.agents[0].runner.kind, "claude");
        assert_eq!(
            loaded.agents[0].runner.image,
            default_native_runner_image("claude", ContainerEngineAccess::None).unwrap()
        );
        let saved = std::fs::read_to_string(path).unwrap();
        assert!(saved
            .contains(default_native_runner_image("claude", ContainerEngineAccess::None).unwrap()));
        assert!(!saved.contains("xpressclaw-native-runner:latest"));
    }

    #[test]
    fn injected_agent_layer_bundle_is_removed_during_migration() {
        let yaml = r#"
agents:
  - name: developer
    role: Always search memory before starting.
    tools: [filesystem, shell, memory]
    skills: [memory-system, task-management, build-app]
mcp_servers:
  xpressclaw:
    type: stdio
    command: python3
  shell:
    type: stdio
    command: npx
  filesystem:
    type: stdio
    command: npx
"#;
        let mut config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.migrate_legacy_fields());
        let session = &config.agents[0];
        assert!(session.tools.is_empty());
        assert!(session.skills.is_empty());
        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn loading_removes_legacy_profile_fields_from_disk() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("xpressclaw.yaml");
        std::fs::write(
            &path,
            r#"
agents:
  - name: website-codex
    backend: codex
    display_name: Avery
    role_title: Developer
    responsibilities: Maintain the website
    avatar: /tmp/avery.png
    role: Always act as Avery.
    runner:
      kind: codex
      workspace: /home/me/projects/website
"#,
        )
        .unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.agents[0].context_label(), "website");
        let saved = std::fs::read_to_string(path).unwrap();
        for retired in [
            "display_name:",
            "role_title:",
            "responsibilities:",
            "avatar:",
            "role:",
        ] {
            assert!(
                !saved.contains(retired),
                "retired field remained: {retired}"
            );
        }
    }

    #[test]
    fn test_effective_model() {
        let mut a = AgentConfig {
            llm: Some(AgentLlmConfig {
                model: Some("from-llm".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(a.effective_model(), Some("from-llm"));

        a.llm = None;
        a.model = Some("from-top".into());
        assert_eq!(a.effective_model(), Some("from-top"));

        a.model = None;
        assert_eq!(a.effective_model(), None);
    }

    #[test]
    fn native_runner_memory_limit_resolution_and_validation() {
        let mut runner = NativeRunnerConfig::default();
        assert_eq!(
            runner.effective_memory_limit_bytes().unwrap(),
            Some(2 * 1024 * 1024 * 1024)
        );

        runner.memory_limit_mb = Some(8192);
        assert_eq!(
            runner.effective_memory_limit_bytes().unwrap(),
            Some(8 * 1024 * 1024 * 1024)
        );

        runner.memory_limit_mb = Some(0);
        assert_eq!(runner.effective_memory_limit_bytes().unwrap(), None);

        runner.memory_limit_mb = Some(256);
        assert!(runner.effective_memory_limit_bytes().is_err());

        runner.memory_limit_mb = Some(u64::MAX);
        assert!(runner.effective_memory_limit_bytes().is_err());
    }
}
