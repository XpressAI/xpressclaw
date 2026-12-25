//! Agent Client Protocol transport and event normalization for isolated runners.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::v1::{
    AuthCapabilities, AuthenticateRequest, BooleanConfigOptionCapabilities, CancelNotification,
    ClientCapabilities, ClientSessionCapabilities, ContentBlock, CreateElicitationRequest,
    ElicitationAction, ElicitationCapabilities, ElicitationFormCapabilities,
    ElicitationUrlCapabilities, ForkSessionRequest, ImageContent, InitializeRequest,
    InitializeResponse, LoadSessionRequest, McpServer, NewSessionRequest, PermissionOptionKind,
    PlanEntryStatus, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, ResumeSessionRequest, SelectedPermissionOutcome, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigOptionsCapabilities, SessionConfigSelectOptions, SessionMode, SessionModeState,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest,
    TextContent, ToolCallStatus, ToolKind,
};
pub use agent_client_protocol::schema::v1::{AuthMethod, CreateElicitationResponse};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectionTo};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bollard::container::LogOutput;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex, Notify};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::warn;
use uuid::Uuid;

use crate::dashboard::DashboardManager;
use crate::db::Database;
use crate::docker::manager::AttachedContainer;
use crate::error::{Error, Result};
use crate::sessions::{NewEvent, SessionManager};
use crate::tasks::board::{ReportedSubtask, TaskBoard, TaskStatus};
use crate::tasks::conversation::PromptImageAttachment;
use crate::workers::antigravity;

const MAX_TRANSCRIPT_UPDATES: usize = 500;

#[path = "acp_retry.rs"]
mod provider_retry;
pub(crate) use provider_retry::{DispatchPermit, RetryCapacity};

#[path = "acp_auth.rs"]
pub mod authentication;
use authentication::AuthenticationBroker;

/// These libraries log complete protocol payloads at debug/trace levels,
/// including authentication keys, codes, and form responses.
pub fn allow_log_metadata(metadata: &tracing::Metadata<'_>) -> bool {
    !["agent_client_protocol", "tungstenite", "tokio_tungstenite"]
        .iter()
        .any(|target| metadata.target().starts_with(target))
}

const MAX_DIAGNOSTIC_BYTES: usize = 200_000;
const CONFIG_UPDATE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
const CLAUDE_OAUTH_REFRESH_RETRIES: usize = 3;
const CLAUDE_OAUTH_REFRESH_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
const CLAUDE_OAUTH_REFRESH_CONFLICT: &str = "failed to refresh oauth token: another claude code process is refreshing it or exited mid-refresh";

fn is_claude_oauth_refresh_conflict(runner: &str, error: &agent_client_protocol::Error) -> bool {
    runner == "claude"
        && error
            .to_string()
            .to_ascii_lowercase()
            .contains(CLAUDE_OAUTH_REFRESH_CONFLICT)
}

fn is_claude_oauth_refresh_notice(runner: &str, text: &str) -> bool {
    if runner != "claude" {
        return false;
    }
    let text = text.trim().to_ascii_lowercase();
    let text = text.strip_prefix("api error: ").unwrap_or(&text);
    text.starts_with(CLAUDE_OAUTH_REFRESH_CONFLICT)
}

fn is_prompt_error_notice(runner: &str, text: &str, codex_system_error: bool) -> bool {
    is_claude_oauth_refresh_notice(runner, text)
        || provider_retry::is_notice(text)
        || (runner == "codex"
            && codex_system_error
            && provider_retry::classify(&agent_client_protocol::Error::internal_error().data(text))
                .is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpInterruptMode {
    /// Finish any tool that is already in flight, then start the queued turn.
    AfterTool,
    /// Stop the current prompt turn as soon as the ACP agent can cancel it.
    Immediate,
}

struct PendingTurnControl {
    sender: Option<mpsc::UnboundedSender<()>>,
    active_tools: HashSet<String>,
    requested: Option<AcpInterruptMode>,
    sent: bool,
    delivery: watch::Sender<InterruptDelivery>,
    timeout_registered: bool,
}

#[derive(Clone, Copy)]
enum InterruptDelivery {
    Pending,
    Sent(tokio::time::Instant),
    Acknowledged,
}

impl Default for PendingTurnControl {
    fn default() -> Self {
        Self {
            sender: None,
            active_tools: HashSet::new(),
            requested: None,
            sent: false,
            delivery: watch::channel(InterruptDelivery::Pending).0,
            timeout_registered: false,
        }
    }
}

/// Routes task-page guidance into an active ACP prompt turn.
///
/// Messages themselves remain durable in task chat and the queue. This broker
/// only owns the short-lived signal that ends the current prompt either now or
/// after its in-flight tool finishes, allowing the queued turn to start early.
#[derive(Default)]
pub struct AcpTurnControlBroker {
    turns: Mutex<HashMap<String, PendingTurnControl>>,
}

impl AcpTurnControlBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a claimed worker before it enters preparation. This lets
    /// guidance received during image setup wait for the ACP turn to connect.
    pub fn begin_attempt(&self, attempt_id: &str) {
        self.turns
            .lock()
            .unwrap()
            .entry(attempt_id.to_string())
            .or_default();
    }

    /// Request that an active attempt yield to its queued continuation.
    /// Returns false when the worker already finished or was already signalled.
    pub fn request_interrupt(&self, attempt_id: &str, mode: AcpInterruptMode) -> bool {
        let mut turns = self.turns.lock().unwrap();
        let Some(control) = turns.get_mut(attempt_id) else {
            return false;
        };
        if control.sent {
            return false;
        }
        if mode == AcpInterruptMode::Immediate
            || control.requested != Some(AcpInterruptMode::Immediate)
        {
            control.requested = Some(mode);
        }
        Self::send_if_ready(control);
        true
    }

    /// Wait only after cancellation was delivered, so preparation and active
    /// tools keep their normal lifetime. One monitor owns each attempt.
    pub async fn interruption_timed_out(
        &self,
        attempt_id: &str,
        grace: std::time::Duration,
    ) -> bool {
        let mut delivery = {
            let mut turns = self.turns.lock().unwrap();
            let Some(control) = turns.get_mut(attempt_id) else {
                return false;
            };
            if control.timeout_registered {
                return false;
            }
            control.timeout_registered = true;
            control.delivery.subscribe()
        };
        let sent_at = loop {
            let progress = *delivery.borrow_and_update();
            match progress {
                InterruptDelivery::Sent(at) => break at,
                InterruptDelivery::Acknowledged => return false,
                InterruptDelivery::Pending => {}
            }
            if delivery.changed().await.is_err() {
                return false;
            }
        };
        tokio::select! {
            biased;
            _ = delivery.changed() => false,
            _ = tokio::time::sleep_until(sent_at + grace) => true,
        }
    }

    fn acknowledge_interrupt(&self, attempt_id: &str) {
        if let Some(control) = self.turns.lock().unwrap().get_mut(attempt_id) {
            if control.sent {
                control
                    .delivery
                    .send_replace(InterruptDelivery::Acknowledged);
            }
        }
    }

    fn register(&self, attempt_id: &str) -> mpsc::UnboundedReceiver<()> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut turns = self.turns.lock().unwrap();
        let control = turns.entry(attempt_id.to_string()).or_default();
        control.sender = Some(sender);
        Self::send_if_ready(control);
        receiver
    }

    fn observe_update(&self, attempt_id: &str, update: &SessionUpdate) {
        let mut turns = self.turns.lock().unwrap();
        let control = turns.entry(attempt_id.to_string()).or_default();
        match update {
            SessionUpdate::ToolCall(call) => {
                Self::set_tool_status(control, call.tool_call_id.to_string(), &call.status)
            }
            SessionUpdate::ToolCallUpdate(update) => {
                if let Some(status) = update.fields.status.as_ref() {
                    Self::set_tool_status(control, update.tool_call_id.to_string(), status);
                }
            }
            _ => {}
        }
        Self::send_if_ready(control);
    }

    fn set_tool_status(
        control: &mut PendingTurnControl,
        tool_call_id: String,
        status: &ToolCallStatus,
    ) {
        if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
            control.active_tools.remove(&tool_call_id);
        } else {
            control.active_tools.insert(tool_call_id);
        }
    }

    fn send_if_ready(control: &mut PendingTurnControl) {
        let ready = match control.requested {
            Some(AcpInterruptMode::Immediate) => true,
            Some(AcpInterruptMode::AfterTool) => control.active_tools.is_empty(),
            None => false,
        };
        if !ready {
            return;
        }
        let Some(sender) = control.sender.as_ref() else {
            return;
        };
        if sender.send(()).is_ok() {
            control.requested = None;
            control.sent = true;
            control
                .delivery
                .send_replace(InterruptDelivery::Sent(tokio::time::Instant::now()));
        } else {
            control.sender = None;
        }
    }

    pub fn finish_attempt(&self, attempt_id: &str) {
        self.turns.lock().unwrap().remove(attempt_id);
    }
}

struct PendingElicitation {
    task_id: String,
    attempt_id: String,
    responder: oneshot::Sender<CreateElicitationResponse>,
}

/// Coordinates agent-initiated forms with the task HTTP API while the ACP
/// prompt remains in flight. The durable session event owns presentation and
/// recovery; this broker only owns the live response channel to the container.
#[derive(Default)]
pub struct AcpElicitationBroker {
    pending: Mutex<HashMap<String, PendingElicitation>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpElicitationResponseError {
    NotFound,
    WrongTask,
    Closed,
}

impl AcpElicitationBroker {
    pub fn new() -> Self {
        Self::default()
    }

    fn begin(
        &self,
        task_id: &str,
        attempt_id: &str,
    ) -> (String, oneshot::Receiver<CreateElicitationResponse>) {
        let id = Uuid::new_v4().to_string();
        let (responder, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            id.clone(),
            PendingElicitation {
                task_id: task_id.to_string(),
                attempt_id: attempt_id.to_string(),
                responder,
            },
        );
        (id, receiver)
    }

    fn abandon(&self, elicitation_id: &str) {
        self.pending.lock().unwrap().remove(elicitation_id);
    }

    pub fn respond(
        &self,
        task_id: &str,
        elicitation_id: &str,
        response: CreateElicitationResponse,
    ) -> std::result::Result<String, AcpElicitationResponseError> {
        let pending = {
            let mut entries = self.pending.lock().unwrap();
            let Some(entry) = entries.get(elicitation_id) else {
                return Err(AcpElicitationResponseError::NotFound);
            };
            if entry.task_id != task_id {
                return Err(AcpElicitationResponseError::WrongTask);
            }
            entries.remove(elicitation_id).unwrap()
        };
        let attempt_id = pending.attempt_id;
        pending
            .responder
            .send(response)
            .map_err(|_| AcpElicitationResponseError::Closed)?;
        Ok(attempt_id)
    }

    /// Cancel live questions for an attempt before its container is stopped.
    /// Returning an ACP cancellation releases any adapter waiting inside a
    /// tool call instead of leaving the dispatcher future parked forever.
    pub fn cancel_attempt(&self, attempt_id: &str) -> usize {
        self.cancel_matching(|entry| entry.attempt_id == attempt_id)
    }

    pub fn cancel_task(&self, task_id: &str) -> usize {
        self.cancel_matching(|entry| entry.task_id == task_id)
    }

    fn cancel_matching(&self, matches: impl Fn(&PendingElicitation) -> bool) -> usize {
        let pending = {
            let mut entries = self.pending.lock().unwrap();
            let ids = entries
                .iter()
                .filter(|(_, entry)| matches(entry))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| entries.remove(&id))
                .collect::<Vec<_>>()
        };
        let count = pending.len();
        for entry in pending {
            let _ = entry
                .responder
                .send(CreateElicitationResponse::new(ElicitationAction::Cancel));
        }
        count
    }
}

/// Result of one ACP prompt turn. ACP session IDs remain opaque and are only
/// used with ACP session lifecycle methods on later attempts.
#[derive(Debug)]
pub struct AcpTurnResult {
    pub session_id: String,
    pub summary: String,
    pub stop_reason: String,
    pub diagnostic: String,
    /// True when XpressClaw asked this turn to yield to newer user guidance.
    pub interrupted: bool,
}

/// How a task should establish its ACP conversation before sending a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpSessionStart {
    /// Create a conversation without inherited agent context.
    New,
    /// Continue a conversation already owned by this task.
    Resume(String),
    /// Branch from another task's conversation when the agent supports it; may
    /// fall back to resuming the source session for opportunistic inheritance.
    Fork(String),
    /// Branch from a source conversation while strictly preserving isolation:
    /// if the agent cannot fork, start a brand-new session rather than mutating
    /// the source conversation.
    IsolatedFork(String),
}

/// Per-turn client choices applied after ACP session setup and before its
/// prompt is sent.
#[derive(Debug, Default)]
pub struct AcpTurnOptions {
    pub model: Option<String>,
    pub session_config: HashMap<String, Value>,
    /// Stored preferences may be unavailable for the model selected in this
    /// session. Explicit workflow and message controls are intentionally not
    /// included here so unsupported required configuration still fails.
    pub optional_session_config_ids: HashSet<String>,
    pub mcp_servers: Vec<McpServer>,
    /// Extra workspace roots advertised through ACP. Codex ACP maps a root's
    /// `.agents/skills` directory into its session-scoped skill discovery.
    pub additional_directories: Vec<PathBuf>,
    /// Optional fingerprint for an out-of-band MCP bridge. ACP agents normally
    /// receive their MCP configuration in `session/*`; adapters such as Pi's
    /// load it in the underlying agent process instead. The fingerprint still
    /// makes a changed configuration reload the native session.
    pub mcp_signature: Option<String>,
    pub image_attachments: Vec<PromptImageAttachment>,
}

/// Live services associated with one ACP prompt turn.
pub struct AcpTurnRuntime {
    recorder: AcpEventRecorder,
    elicitation_broker: Arc<AcpElicitationBroker>,
    turn_controls: Arc<AcpTurnControlBroker>,
    allow_elicitation: bool,
    retry_capacity: Option<Arc<RetryCapacity>>,
}

/// A live, initialized ACP process. One handle is retained for each project so
/// ordinary prompt turns reuse both the container process and its protocol
/// connection instead of repeating startup and authentication work.
#[derive(Clone)]
pub struct AcpProcess {
    sender: mpsc::Sender<AcpProcessCommand>,
    operation: Arc<AsyncMutex<()>>,
    shutdown: watch::Sender<bool>,
    alive: Arc<AtomicBool>,
    stopped: Arc<Notify>,
    authentication: Arc<Mutex<AcpAuthentication>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpAuthenticationStatus {
    #[default]
    Unknown,
    Required,
    Authenticated,
}

#[derive(Clone, Default)]
pub struct AcpAuthentication {
    pub status: AcpAuthenticationStatus,
    pub methods: Vec<AuthMethod>,
    sensitive: bool,
    broker: Option<Arc<AuthenticationBroker>>,
}

enum AcpProcessCommand {
    Authenticate {
        request: AuthenticateRequest,
        broker: Arc<AuthenticationBroker>,
        response: oneshot::Sender<Result<()>>,
    },
    Turn(Box<AcpProcessTurn>),
    Configure {
        session_id: String,
        change: Option<(String, Value)>,
        recorder: Option<Box<AcpEventRecorder>>,
        response: oneshot::Sender<Result<AcpSessionControls>>,
    },
}

/// Agent-owned choices, including dependent controls refreshed after a change.
#[derive(Clone, serde::Deserialize, Serialize)]
pub struct AcpSessionControls {
    pub config_options: Vec<SessionConfigOption>,
    pub modes: Option<SessionModeState>,
}

impl AcpSessionControls {
    /// Validate a picker edit using exactly the adapter rules used for live
    /// configuration. Return its model classification and canonical value so
    /// accepted case/name aliases cannot remain perpetually pending.
    pub fn validate_edit(&self, id: &str, value: &Value) -> Result<(bool, Value)> {
        if let Some(option) = self
            .config_options
            .iter()
            .find(|option| option.id.to_string() == id)
        {
            let value =
                match resolve_config_value(option, value).map_err(Error::ConfigValidation)? {
                    SessionConfigOptionValue::Boolean { value } => json!(value),
                    SessionConfigOptionValue::ValueId { value } => json!(value.to_string()),
                    _ => {
                        return Err(Error::ConfigValidation(
                            "Unsupported session control value".into(),
                        ))
                    }
                };
            return Ok((is_model_option(option), value));
        }
        if id == "mode"
            && self.modes.as_ref().is_some_and(|modes| {
                value
                    .as_str()
                    .is_some_and(|v| modes.available_modes.iter().any(|m| m.id.to_string() == v))
            })
        {
            return Ok((false, value.clone()));
        }
        Err(Error::ConfigValidation(format!(
            "Unknown or invalid session option '{id}'"
        )))
    }

    pub fn dependent_ids(&self) -> HashSet<String> {
        let mut ids = self
            .config_options
            .iter()
            .filter(|option| is_model_dependent_option(option))
            .map(|option| option.id.to_string())
            .collect::<HashSet<_>>();
        if self
            .modes
            .as_ref()
            .is_some_and(|modes| modes_duplicate_reasoning(modes, &self.config_options))
        {
            ids.insert("mode".into());
        }
        ids
    }

    pub fn model_id(&self) -> Option<String> {
        advertised_model_choices(&self.config_options).map(|(id, _)| id)
    }
}

type ConnectedSessions = Arc<Mutex<HashMap<String, ConnectedSession>>>;

struct AcpProcessTurn {
    runtime: AcpTurnRuntime,
    session_start: AcpSessionStart,
    cwd: std::path::PathBuf,
    prompt: String,
    options: AcpTurnOptions,
    response: oneshot::Sender<Result<AcpTurnResult>>,
}

#[derive(Clone)]
struct ActiveTurn {
    recorder: AcpEventRecorder,
    elicitation_broker: Arc<AcpElicitationBroker>,
    turn_controls: Arc<AcpTurnControlBroker>,
    allow_elicitation: bool,
}

#[derive(Clone)]
struct ConnectedSession {
    config_updates: watch::Sender<u64>,
    config_options: Vec<SessionConfigOption>,
    modes: Option<SessionModeState>,
    mcp_signature: String,
    controls_recorder: AcpEventRecorder,
}

impl AcpTurnRuntime {
    pub fn new(
        recorder: AcpEventRecorder,
        elicitation_broker: Arc<AcpElicitationBroker>,
        turn_controls: Arc<AcpTurnControlBroker>,
    ) -> Self {
        Self {
            recorder,
            elicitation_broker,
            turn_controls,
            allow_elicitation: true,
            retry_capacity: None,
        }
    }

    pub fn for_conversation(
        recorder: AcpEventRecorder,
        elicitation_broker: Arc<AcpElicitationBroker>,
        turn_controls: Arc<AcpTurnControlBroker>,
    ) -> Self {
        Self {
            recorder,
            elicitation_broker,
            turn_controls,
            allow_elicitation: false,
            retry_capacity: None,
        }
    }

    pub(crate) fn with_retry_capacity(mut self, capacity: Arc<RetryCapacity>) -> Self {
        self.retry_capacity = Some(capacity);
        self
    }
}

#[derive(Debug, Default)]
struct TurnState {
    assistant_text: String,
    last_assistant_text: String,
    current_message_id: Option<String>,
    deferred_agent_messages: Vec<(Option<String>, String)>,
    pending_thought: String,
    tool_titles: HashMap<String, String>,
    transcript: Vec<Value>,
    capture_prompt_output: bool,
    prompt_activity_seen: bool,
    codex_system_error: bool,
    prompt_session_id: Option<String>,
}

impl TurnState {
    fn has_prompt_activity(&self, runner: &str) -> bool {
        self.prompt_activity_seen
            || (!self.assistant_text.trim().is_empty()
                && !is_prompt_error_notice(runner, &self.assistant_text, self.codex_system_error))
    }
}

/// Persists standardized ACP updates as the semantic activity shown on task
/// pages. The recorder deliberately knows nothing about Codex, Claude, or any
/// other provider-specific event schema.
#[derive(Clone)]
pub struct AcpEventRecorder {
    db: Arc<Database>,
    logical_session_id: String,
    attempt_id: String,
    task_id: String,
    runner: String,
    conversation_id: Option<String>,
    state: Arc<Mutex<TurnState>>,
}

impl AcpEventRecorder {
    pub fn new(
        db: Arc<Database>,
        logical_session_id: impl Into<String>,
        attempt_id: impl Into<String>,
        task_id: impl Into<String>,
        runner: impl Into<String>,
    ) -> Self {
        Self {
            db,
            logical_session_id: logical_session_id.into(),
            attempt_id: attempt_id.into(),
            task_id: task_id.into(),
            runner: runner.into(),
            conversation_id: None,
            state: Arc::new(Mutex::new(TurnState::default())),
        }
    }

    pub fn for_conversation(
        db: Arc<Database>,
        conversation_id: impl Into<String>,
        agent_id: impl Into<String>,
        turn_id: impl Into<String>,
        runner: impl Into<String>,
    ) -> Self {
        let conversation_id = conversation_id.into();
        Self {
            db,
            logical_session_id: agent_id.into(),
            attempt_id: turn_id.into(),
            task_id: format!("conversation:{conversation_id}"),
            runner: runner.into(),
            conversation_id: Some(conversation_id),
            state: Arc::new(Mutex::new(TurnState::default())),
        }
    }

    // Retain native-session ownership without retaining a finished prompt's
    // transcript or letting idle updates publish prompt output.
    fn controls_only(&self) -> Self {
        Self {
            state: Default::default(),
            ..self.clone()
        }
    }

    fn reset_prompt_output(&self) {
        let mut state = self.state.lock().unwrap();
        state.assistant_text.clear();
        state.last_assistant_text.clear();
        state.current_message_id = None;
        state.deferred_agent_messages.clear();
        state.pending_thought.clear();
        state.capture_prompt_output = true;
        state.prompt_activity_seen = false;
        state.codex_system_error = false;
        state.prompt_session_id = None;
    }

    fn has_prompt_activity(&self) -> bool {
        self.state.lock().unwrap().has_prompt_activity(&self.runner)
    }

    fn prepare_prompt_retry(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.has_prompt_activity(&self.runner) {
            return false;
        }
        // Called only after a matching JSON-RPC error. Atomically recheck and
        // discard its synthetic notices, never work received during backoff.
        state.assistant_text.clear();
        state.current_message_id = None;
        state.deferred_agent_messages.clear();
        state.codex_system_error = false;
        true
    }

    fn codex_response_error(&self) -> Option<agent_client_protocol::Error> {
        let state = self.state.lock().unwrap();
        if self.runner != "codex" || !state.codex_system_error {
            return None;
        }
        let message = if !state.assistant_text.trim().is_empty() {
            state.assistant_text.trim()
        } else if let Some((_, message)) = state.deferred_agent_messages.last() {
            message.as_str()
        } else {
            "Codex reported a system error"
        };
        Some(agent_client_protocol::Error::internal_error().data(json!({
            "message":message, "codex_thread_status":"systemError",
        })))
    }

    fn mark_prompt_activity(&self) {
        let mut state = self.state.lock().unwrap();
        if state.capture_prompt_output {
            state.prompt_activity_seen = true;
        }
    }

    fn persist_native_session(&self, native_session_id: &str) -> Result<()> {
        self.state.lock().unwrap().prompt_session_id = Some(native_session_id.to_string());
        if self.conversation_id.is_some() {
            return Ok(());
        }
        SessionManager::new(self.db.clone()).set_native_session(&self.attempt_id, native_session_id)
    }

    fn record_notification(&self, notification: SessionNotification) -> Result<()> {
        self.record_notification_with_modes(notification, None)
    }

    fn record_notification_with_modes(
        &self,
        notification: SessionNotification,
        modes: Option<&SessionModeState>,
    ) -> Result<()> {
        let payload = serde_json::to_value(&notification.update)
            .map_err(|error| Error::Backend(format!("failed to serialize ACP update: {error}")))?;
        {
            let mut state = self.state.lock().unwrap();
            if state.transcript.len() < MAX_TRANSCRIPT_UPDATES {
                state.transcript.push(payload.clone());
            }
            // A failed prompt is safe to replay only before any work or output.
            // Session metadata and echoed user input are not agent work; replayed
            // history during session setup is excluded by capture_prompt_output.
            if state.capture_prompt_output
                && matches!(
                    &notification.update,
                    SessionUpdate::AgentThoughtChunk(_)
                        | SessionUpdate::ToolCall(_)
                        | SessionUpdate::ToolCallUpdate(_)
                        | SessionUpdate::Plan(_)
                )
            {
                state.prompt_activity_seen = true;
            }
        }

        match notification.update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let ContentBlock::Text(text) = chunk.content {
                    let message_id = chunk.message_id.map(|id| id.to_string());
                    let starts_new_message = {
                        let state = self.state.lock().unwrap();
                        if !state.capture_prompt_output
                            || (self.runner == "antigravity"
                                && state
                                    .prompt_session_id
                                    .as_deref()
                                    .is_some_and(|id| id != notification.session_id.0.as_ref()))
                        {
                            return Ok(());
                        }
                        message_id.is_some()
                            && state.current_message_id.is_some()
                            && message_id != state.current_message_id
                    };
                    if starts_new_message {
                        self.flush_agent_message()?;
                    }
                    self.flush_thought()?;
                    let mut state = self.state.lock().unwrap();
                    if message_id.is_some() {
                        state.current_message_id = message_id;
                    }
                    state.assistant_text.push_str(&text.text);
                } else {
                    self.mark_prompt_activity();
                }
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                if let ContentBlock::Text(text) = chunk.content {
                    let capture = self.state.lock().unwrap().capture_prompt_output;
                    if capture {
                        self.flush_agent_message()?;
                        self.state
                            .lock()
                            .unwrap()
                            .pending_thought
                            .push_str(&text.text);
                    }
                }
            }
            SessionUpdate::ToolCall(call) => {
                self.flush_prompt_output()?;
                self.state
                    .lock()
                    .unwrap()
                    .tool_titles
                    .insert(call.tool_call_id.to_string(), call.title.clone());
                let summary = tool_summary(&call.title, call.status);
                self.append_event("tool_call", &summary, payload)?;
                let dashboard_summary = dashboard_tool_summary(call.kind);
                let dashboard = DashboardManager::new(self.db.clone());
                let telemetry = if let Some(conversation_id) = self.conversation_id.as_deref() {
                    dashboard.record_conversation_tool_call(
                        &self.attempt_id,
                        conversation_id,
                        &self.logical_session_id,
                        dashboard_summary,
                    )
                } else {
                    dashboard.record_task_tool_call(
                        &self.attempt_id,
                        &self.task_id,
                        dashboard_summary,
                    )
                };
                if let Err(error) = telemetry {
                    warn!(%error, "failed to record dashboard tool-call telemetry");
                }
                let work_kind = if self.conversation_id.is_some() {
                    "conversation_turn"
                } else {
                    "attempt"
                };
                if let Err(error) =
                    dashboard.record_git_snapshot(work_kind, &self.attempt_id, false)
                {
                    warn!(%error, "failed to record dashboard Git metric boundary");
                }
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.flush_prompt_output()?;
                let id = update.tool_call_id.to_string();
                let title = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(title) = update.fields.title.as_ref() {
                        state.tool_titles.insert(id.clone(), title.clone());
                    }
                    state
                        .tool_titles
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| "Tool call".to_string())
                };
                if let Some(status) = update.fields.status {
                    let summary = tool_summary(&title, status);
                    self.append_event("tool_call_update", &summary, payload)?;
                }
            }
            SessionUpdate::Plan(plan) => {
                self.flush_prompt_output()?;
                let reported: Vec<ReportedSubtask> = plan
                    .entries
                    .iter()
                    .map(|entry| ReportedSubtask {
                        title: entry.content.clone(),
                        status: match entry.status {
                            PlanEntryStatus::Pending => TaskStatus::Pending,
                            PlanEntryStatus::InProgress => TaskStatus::InProgress,
                            PlanEntryStatus::Completed => TaskStatus::Completed,
                            _ => TaskStatus::Pending,
                        },
                    })
                    .collect();
                if self.conversation_id.is_none() {
                    TaskBoard::new(self.db.clone()).sync_reported_subtasks(
                        &self.task_id,
                        &self.attempt_id,
                        &reported,
                    )?;
                }
                let completed = reported
                    .iter()
                    .filter(|entry| entry.status == TaskStatus::Completed)
                    .count();
                self.append_event(
                    "plan",
                    &format!("Updated plan: {completed}/{} complete", reported.len()),
                    payload,
                )?;
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                self.flush_prompt_output()?;
                self.append_event(
                    "session_mode",
                    &format!("Switched to {} mode", update.current_mode_id),
                    payload,
                )?;
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                self.flush_prompt_output()?;
                if self.runner == "codex" {
                    if let Some(status) = payload
                        .pointer("/_meta/codex/threadStatus/type")
                        .and_then(Value::as_str)
                    {
                        let mut state = self.state.lock().unwrap();
                        if state.capture_prompt_output
                            && state.prompt_session_id.as_deref()
                                == Some(notification.session_id.0.as_ref())
                        {
                            state.codex_system_error = status == "systemError";
                        }
                    }
                }
                if let Some(title) = update.title.take() {
                    self.append_event("session_info", &format!("Session title: {title}"), payload)?;
                }
            }
            SessionUpdate::UsageUpdate(update) => {
                self.flush_prompt_output()?;
                if self.conversation_id.is_some() {
                    crate::conversations::runtime::ConversationTurnQueue::new(self.db.clone())
                        .set_context_usage(&self.attempt_id, update.used, update.size)?;
                } else {
                    SessionManager::new(self.db.clone()).set_context_usage(
                        &self.attempt_id,
                        update.used,
                        update.size,
                    )?;
                }
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                self.flush_prompt_output()?;
                self.record_native_controls(
                    &update.config_options,
                    modes,
                    Some(&notification.session_id.to_string()),
                )?;
            }
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.flush_prompt_output()?;
                self.append_event(
                    "available_commands",
                    &format!(
                        "Agent advertised {} commands",
                        update.available_commands.len()
                    ),
                    json!({ "available_commands": update.available_commands }),
                )?;
            }
            SessionUpdate::UserMessageChunk(_) => {}
            _ => {}
        }
        Ok(())
    }

    fn record_permission(&self, request: &RequestPermissionRequest, choice: Option<&str>) {
        self.mark_prompt_activity();
        let _ = self.flush_prompt_output();
        let title = request
            .tool_call
            .fields
            .title
            .as_deref()
            .unwrap_or("tool call");
        let summary = choice.map_or_else(
            || format!("Could not approve {title}"),
            |choice| format!("Approved {title}: {choice}"),
        );
        let payload = serde_json::to_value(request).unwrap_or_else(|_| json!({}));
        let _ = self.append_event("permission", &summary, payload);
    }

    fn record_elicitation_pending(
        &self,
        elicitation_id: &str,
        request: &CreateElicitationRequest,
    ) -> Result<()> {
        self.mark_prompt_activity();
        self.flush_prompt_output()?;
        SessionManager::new(self.db.clone()).transition_attempt(
            &self.attempt_id,
            "waiting_for_input",
            "Waiting for your answer",
            None,
            None,
        )?;
        TaskBoard::new(self.db.clone())
            .refresh_execution_status(&self.task_id, TaskStatus::InProgress)?;
        let mut payload = serde_json::to_value(request).map_err(|error| {
            Error::Backend(format!("failed to serialize ACP elicitation: {error}"))
        })?;
        if let Some(object) = payload.as_object_mut() {
            object.insert("elicitationId".into(), json!(elicitation_id));
            object.insert("status".into(), json!("pending"));
        }
        self.append_event("elicitation_pending", "The agent needs your input", payload)
    }

    fn record_elicitation_response(
        &self,
        elicitation_id: &str,
        response: &CreateElicitationResponse,
    ) -> Result<()> {
        let mut payload = serde_json::to_value(response).map_err(|error| {
            Error::Backend(format!(
                "failed to serialize ACP elicitation response: {error}"
            ))
        })?;
        let action = payload
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("cancel")
            .to_string();
        if let Some(object) = payload.as_object_mut() {
            object.insert("elicitationId".into(), json!(elicitation_id));
            object.insert("status".into(), json!("resolved"));
        }
        self.append_event(
            "elicitation_resolved",
            match action.as_str() {
                "accept" => "You answered the agent",
                "decline" => "You skipped the agent's question",
                _ => "The agent's question was cancelled",
            },
            payload,
        )?;

        let sessions = SessionManager::new(self.db.clone());
        let attempt = sessions.get_attempt(&self.attempt_id)?;
        if !matches!(
            attempt.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) {
            sessions.transition_attempt(
                &self.attempt_id,
                "running",
                "Continuing with your answer",
                None,
                None,
            )?;
            TaskBoard::new(self.db.clone())
                .refresh_execution_status(&self.task_id, TaskStatus::InProgress)?;
        }
        Ok(())
    }

    fn record_model_selection(&self, model: &str) -> Result<()> {
        self.append_event(
            "session_config",
            &format!("Using model {model}"),
            json!({ "category": "model", "value": model }),
        )
    }

    fn record_session_controls(
        &self,
        options: &[SessionConfigOption],
        modes: Option<&SessionModeState>,
    ) -> Result<()> {
        self.record_native_controls(options, modes, None)
    }

    fn record_native_controls(
        &self,
        options: &[SessionConfigOption],
        modes: Option<&SessionModeState>,
        native_session_id: Option<&str>,
    ) -> Result<()> {
        let models = advertised_model_choices(options)
            .map(|(_, choices)| choices)
            .unwrap_or_default();
        self.append_event(
            "session_config_options",
            &format!(
                "Agent advertised {} session controls",
                options.len() + usize::from(modes.is_some())
            ),
            json!({
                "config_options": options,
                "modes": modes,
                "native_session_id": native_session_id,
                // Retained for older frontends that only understood model
                // choices before generic ACP controls were exposed.
                "models": models
                    .iter()
                    .map(|(value, name)| json!({ "value": value, "name": name }))
                    .collect::<Vec<_>>()
            }),
        )
    }

    fn flush_thought(&self) -> Result<()> {
        let thought = {
            let mut state = self.state.lock().unwrap();
            std::mem::take(&mut state.pending_thought)
        };
        let thought = thought.trim();
        if !thought.is_empty() {
            self.append_event(
                "agent_thought",
                &truncate_chars(thought, 1_000),
                json!({ "text": thought }),
            )?;
        }
        Ok(())
    }

    fn flush_agent_message(&self) -> Result<()> {
        let (message_id, message) = {
            let mut state = self.state.lock().unwrap();
            if !state.capture_prompt_output {
                return Ok(());
            }
            let message = std::mem::take(&mut state.assistant_text).trim().to_string();
            let message_id = state.current_message_id.take();
            if message.is_empty() {
                return Ok(());
            }
            let retry_notice =
                is_prompt_error_notice(&self.runner, &message, state.codex_system_error);
            if !retry_notice {
                state.prompt_activity_seen = true;
            }
            // The same text can be a legitimate quote in a successful response.
            // Keep it, and subsequent messages in order, until the JSON-RPC
            // response confirms a retryable provider failure.
            if retry_notice || !state.deferred_agent_messages.is_empty() {
                state.deferred_agent_messages.push((message_id, message));
                return Ok(());
            }
            (message_id, message)
        };
        self.publish_agent_message(message_id, message)
    }

    fn publish_agent_message(&self, message_id: Option<String>, message: String) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            state.prompt_activity_seen = true;
            state.last_assistant_text = message.clone();
        }
        if self.conversation_id.is_some() {
            if let Err(error) = DashboardManager::new(self.db.clone())
                .record_conversation_agent_update(&self.attempt_id, &message)
            {
                tracing::warn!(%error, "Could not index Conversation update for dashboard");
            }
            return Ok(());
        }
        self.append_event(
            "runner_progress",
            &message,
            json!({
                "item_type": "agent_message",
                "message_id": message_id,
            }),
        )
    }

    fn resolve_prompt_output(&self, retryable_error: bool) -> Result<()> {
        let (deferred, codex_system_error) = {
            let mut state = self.state.lock().unwrap();
            if retryable_error
                && is_prompt_error_notice(
                    &self.runner,
                    &state.assistant_text,
                    state.codex_system_error,
                )
            {
                state.assistant_text.clear();
                state.current_message_id = None;
            }
            (
                std::mem::take(&mut state.deferred_agent_messages),
                state.codex_system_error,
            )
        };
        for (message_id, message) in deferred {
            if !retryable_error
                || !is_prompt_error_notice(&self.runner, &message, codex_system_error)
            {
                self.publish_agent_message(message_id, message)?;
            }
        }
        Ok(())
    }

    fn flush_prompt_output(&self) -> Result<()> {
        self.flush_agent_message()?;
        self.flush_thought()
    }

    fn append_event(&self, event_type: &str, summary: &str, payload: Value) -> Result<()> {
        if self.conversation_id.is_some() {
            return Ok(());
        }
        SessionManager::new(self.db.clone()).append_event(
            &self.logical_session_id,
            NewEvent {
                attempt_id: Some(&self.attempt_id),
                task_id: Some(&self.task_id),
                source_type: "acp",
                source_id: Some(&self.runner),
                event_type,
                summary,
                payload,
            },
        )?;
        Ok(())
    }

    fn finish(&self, stop_reason: &str, interrupted: bool) -> Result<(String, String)> {
        self.flush_thought()?;
        let state = self.state.lock().unwrap();
        let current_message = state.assistant_text.trim();
        let summary = if current_message.is_empty() {
            state.last_assistant_text.clone()
        } else {
            current_message.to_string()
        };
        // A usage update can flush the last message before the prompt response.
        // Only classify the assembled reply after the harness ends the turn.
        if self.runner == "antigravity"
            && !interrupted
            && stop_reason == "end_turn"
            && antigravity::is_terminal_error(&summary)
        {
            // Conversations resume a single saved ID directly, bypassing task
            // session selection. Detach only the session that rejected media.
            if summary == antigravity::INVALID_MEDIA {
                if let (Some(conversation), Some(native)) =
                    (&self.conversation_id, state.prompt_session_id.clone())
                {
                    drop(state);
                    self.db.with_conn(|conn| {
                        conn.execute(
                            "UPDATE conversation_agent_sessions SET native_session_id = NULL,
                                 updated_at = CURRENT_TIMESTAMP
                             WHERE conversation_id = ?1 AND agent_id = ?2 AND native_session_id = ?3",
                            rusqlite::params![conversation, self.logical_session_id, native],
                        )
                    })?;
                }
            }
            return Err(antigravity::failure(&summary));
        }
        let diagnostic =
            serde_json::to_string_pretty(&state.transcript).unwrap_or_else(|_| "[]".to_string());
        Ok((summary, truncate_bytes(&diagnostic, MAX_DIAGNOSTIC_BYTES)))
    }
}

impl AcpProcess {
    /// Start and initialize one ACP process over an attached Agent container.
    pub async fn start(attached: AttachedContainer) -> Result<Self> {
        let (sender, receiver) = mpsc::channel(1);
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let (ready_sender, ready_receiver) = oneshot::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let stopped = Arc::new(Notify::new());
        let authentication = Arc::new(Mutex::new(AcpAuthentication::default()));
        tokio::spawn(serve_process(
            attached,
            receiver,
            shutdown_receiver,
            ready_sender,
            alive.clone(),
            stopped.clone(),
            authentication.clone(),
        ));

        ready_receiver.await.map_err(|_| {
            Error::Backend("ACP process exited before initialization completed".to_string())
        })??;

        Ok(Self {
            sender,
            operation: Arc::new(AsyncMutex::new(())),
            shutdown,
            alive,
            stopped,
            authentication,
        })
    }

    pub fn authentication(&self) -> AcpAuthentication {
        self.authentication.lock().unwrap().clone()
    }

    pub async fn authenticate(
        &self,
        method_id: &str,
        meta: Option<serde_json::Map<String, Value>>,
        broker: Arc<AuthenticationBroker>,
    ) -> Result<()> {
        let _operation = self
            .operation
            .try_lock()
            .map_err(|_| Error::Agent("The Agent is busy".into()))?;
        if !self.authentication().methods.iter().any(|method| {
            matches!(method, AuthMethod::Agent(_)) && method.id().to_string() == method_id
        }) {
            return Err(Error::Agent(
                "The Agent does not advertise that authentication method".into(),
            ));
        }
        let (response, receiver) = oneshot::channel();
        self.sender
            .send(AcpProcessCommand::Authenticate {
                request: AuthenticateRequest::new(method_id.to_owned()).meta(meta),
                broker,
                response,
            })
            .await
            .map_err(|_| Error::Agent("The Agent disconnected during sign-in".into()))?;
        receiver
            .await
            .map_err(|_| Error::Agent("The Agent disconnected during sign-in".into()))?
    }

    /// Record success reported by the runner's authentication flow.
    pub fn authenticated(&self) {
        self.authentication.lock().unwrap().status = AcpAuthenticationStatus::Authenticated;
    }

    /// Whether the underlying protocol connection is still available.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.sender.is_closed()
    }

    /// Whether two handles refer to the same underlying process.
    pub fn same_process(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.alive, &other.alive)
    }

    /// Close this ACP connection without stopping its shared project
    /// container. Conversation lanes use this when their conversation or
    /// participant is deleted while the base project process remains alive.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Wait until the stdio connection and its process actor have exited.
    pub async fn wait_for_exit(&self) {
        while self.alive.load(Ordering::SeqCst) {
            self.stopped.notified().await;
        }
    }

    /// Inspect or change an idle session without sending a model prompt. Never
    /// queue a picker click behind a running turn or change its model mid-run.
    pub async fn configure(
        &self,
        session_id: &str,
        change: Option<(String, Value)>,
    ) -> Result<AcpSessionControls> {
        self.configure_with_recorder(session_id, change, None).await
    }

    /// Bind an explicit edit to its task's native-session owner. Persistence
    /// happens in the connection actor, never from a potentially stale HTTP
    /// response after a newer notification has already been recorded.
    pub async fn configure_with_recorder(
        &self,
        session_id: &str,
        change: Option<(String, Value)>,
        recorder: Option<AcpEventRecorder>,
    ) -> Result<AcpSessionControls> {
        let _operation = self.operation.try_lock().map_err(|_| {
            Error::Agent("Agent is busy; configuration is staged for the next message".into())
        })?;
        if !self.is_alive() {
            return Err(Error::Agent("Agent is not connected".into()));
        }
        let (response, receiver) = oneshot::channel();
        self.sender
            .send(AcpProcessCommand::Configure {
                session_id: session_id.to_string(),
                change,
                recorder: recorder.map(Box::new),
                response,
            })
            .await
            .map_err(|_| Error::Agent("ACP connection closed".into()))?;
        receiver
            .await
            .map_err(|_| Error::Agent("ACP connection closed".into()))?
    }

    /// Run one serialized prompt through this already initialized process.
    pub async fn run_turn(
        &self,
        runtime: AcpTurnRuntime,
        session_start: AcpSessionStart,
        cwd: &Path,
        prompt: &str,
        options: AcpTurnOptions,
    ) -> Result<AcpTurnResult> {
        let _operation = self.operation.lock().await;
        if !self.is_alive() {
            return Err(Error::Backend(
                "ACP process is no longer running".to_string(),
            ));
        }
        let (response, receiver) = oneshot::channel();
        self.sender
            .send(AcpProcessCommand::Turn(Box::new(AcpProcessTurn {
                runtime,
                session_start,
                cwd: cwd.to_path_buf(),
                prompt: prompt.to_string(),
                options,
                response,
            })))
            .await
            .map_err(|_| {
                Error::Backend("ACP process stopped before the turn started".to_string())
            })?;
        receiver
            .await
            .map_err(|_| Error::Backend("ACP process stopped during the turn".to_string()))?
    }
}

async fn serve_process(
    attached: AttachedContainer,
    mut turns: mpsc::Receiver<AcpProcessCommand>,
    mut shutdown: watch::Receiver<bool>,
    ready_sender: oneshot::Sender<Result<()>>,
    alive: Arc<AtomicBool>,
    stopped: Arc<Notify>,
    authentication: Arc<Mutex<AcpAuthentication>>,
) {
    let AttachedContainer {
        input, mut output, ..
    } = attached;
    let (mut stdout_writer, stdout_reader) = tokio::io::duplex(256 * 1024);
    let stderr = Arc::new(Mutex::new(String::new()));
    let stderr_for_task = stderr.clone();
    let (output_closed_sender, mut output_closed_receiver) = oneshot::channel();
    let output_task = tokio::spawn(async move {
        while let Some(frame) = output.next().await {
            match frame {
                Ok(LogOutput::StdOut { message }) | Ok(LogOutput::Console { message }) => {
                    if stdout_writer.write_all(&message).await.is_err() {
                        break;
                    }
                }
                Ok(LogOutput::StdErr { message }) => {
                    let mut captured = stderr_for_task.lock().unwrap();
                    if captured.len() < MAX_DIAGNOSTIC_BYTES {
                        captured.push_str(&String::from_utf8_lossy(&message));
                    }
                }
                Ok(LogOutput::StdIn { .. }) => {}
                Err(error) => {
                    let mut captured = stderr_for_task.lock().unwrap();
                    captured.push_str(&format!("\ncontainer stream error: {error}"));
                    break;
                }
            }
        }
        let _ = output_closed_sender.send(());
    });

    let transport = ByteStreams::new(input.compat_write(), stdout_reader.compat());
    let active_turn = Arc::new(Mutex::new(None::<ActiveTurn>));
    let sessions = ConnectedSessions::default();
    let notification_sessions = sessions.clone();
    let notification_turn = active_turn.clone();
    let permission_turn = active_turn.clone();
    let elicitation_turn = active_turn.clone();
    let elicitation_authentication = authentication.clone();
    let ready = Arc::new(Mutex::new(Some(ready_sender)));
    let ready_for_connection = ready.clone();
    let stderr_for_connection = stderr.clone();
    let authentication_log_state = authentication.clone();

    let protocol_result = Client
        .builder()
        .name("xpressclaw")
        .on_receive_notification(
            async move |notification: SessionNotification, _connection| {
                let active = notification_turn.lock().unwrap().clone();
                let recorded_controls = if let Some(session) = notification_sessions
                    .lock()
                    .unwrap()
                    .get_mut(&notification.session_id.to_string())
                {
                    let is_control = match &notification.update {
                        SessionUpdate::ConfigOptionUpdate(update) => {
                            update_session_options(session, update.config_options.clone());
                            true
                        }
                        SessionUpdate::CurrentModeUpdate(update) => {
                            if let Some(modes) = session.modes.as_mut() {
                                modes.current_mode_id = update.current_mode_id.clone();
                            }
                            true
                        }
                        _ => false,
                    };
                    if is_control {
                        // Serialize the durable snapshot with cache updates,
                        // including notifications after the idle RPC grace.
                        // Ownership follows this native session, not whichever
                        // task happens to have an active prompt on the process.
                        let result = if let Some(active) = active.as_ref().filter(|active| {
                            active.recorder.attempt_id == session.controls_recorder.attempt_id
                        }) {
                            // Preserve active-turn transcript/flush behavior,
                            // but never publish output from an idle recorder.
                            active.recorder.record_notification_with_modes(
                                notification.clone(),
                                session.modes.as_ref(),
                            )
                        } else {
                            session.controls_recorder.record_native_controls(
                                &session.config_options,
                                session.modes.as_ref(),
                                Some(&notification.session_id.to_string()),
                            )
                        };
                        result.map_err(agent_client_protocol::Error::into_internal_error)?;
                    }
                    is_control
                } else {
                    false
                };
                if let Some(active) = active {
                    active
                        .turn_controls
                        .observe_update(&active.recorder.attempt_id, &notification.update);
                    if !recorded_controls {
                        active
                            .recorder
                            .record_notification(notification)
                            .map_err(agent_client_protocol::Error::into_internal_error)?;
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _connection| {
                let selected = request
                    .options
                    .iter()
                    .find(|option| option.kind == PermissionOptionKind::AllowAlways)
                    .or_else(|| {
                        request
                            .options
                            .iter()
                            .find(|option| option.kind == PermissionOptionKind::AllowOnce)
                    });
                if let Some(active) = permission_turn.lock().unwrap().clone() {
                    active
                        .recorder
                        .record_permission(&request, selected.map(|option| option.name.as_str()));
                }
                if let Some(option) = selected {
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            option.option_id.clone(),
                        )),
                    ))
                } else {
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest, responder, _connection| {
                let broker = elicitation_authentication.lock().unwrap().broker.clone();
                if let Some(broker) = broker {
                    return responder.respond(broker.prompt(request).await);
                }
                let active = elicitation_turn.lock().unwrap().clone();
                let Some(active) = active else {
                    return responder
                        .respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
                };
                if !active.allow_elicitation {
                    active.recorder.mark_prompt_activity();
                    return responder
                        .respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
                }
                let elicitation_task_id = active.recorder.task_id.clone();
                let elicitation_attempt_id = active.recorder.attempt_id.clone();
                let (elicitation_id, receiver) = active
                    .elicitation_broker
                    .begin(&elicitation_task_id, &elicitation_attempt_id);
                if let Err(error) = active
                    .recorder
                    .record_elicitation_pending(&elicitation_id, &request)
                {
                    active.elicitation_broker.abandon(&elicitation_id);
                    return Err(agent_client_protocol::Error::into_internal_error(error));
                }

                let response = receiver
                    .await
                    .unwrap_or_else(|_| CreateElicitationResponse::new(ElicitationAction::Cancel));
                active
                    .recorder
                    .record_elicitation_response(&elicitation_id, &response)
                    .map_err(agent_client_protocol::Error::into_internal_error)?;
                responder.respond(response)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, |connection: ConnectionTo<Agent>| async move {
            let initialized = connection
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
                        ClientCapabilities::new()
                            .auth(AuthCapabilities::new().terminal(true))
                            .session(
                                ClientSessionCapabilities::new().config_options(
                                    SessionConfigOptionsCapabilities::new()
                                        .boolean(BooleanConfigOptionCapabilities::new()),
                                ),
                            )
                            .elicitation(
                                ElicitationCapabilities::new()
                                    .form(ElicitationFormCapabilities::new())
                                    .url(ElicitationUrlCapabilities::new()),
                            ),
                    ),
                )
                .block_task()
                .await?;

            authentication.lock().unwrap().methods = initialized.auth_methods.clone();

            if let Some(sender) = ready_for_connection.lock().unwrap().take() {
                let _ = sender.send(Ok(()));
            }

            loop {
                if *shutdown.borrow() {
                    break;
                }
                let turn = tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                        continue;
                    },
                    _ = &mut output_closed_receiver => break,
                    turn = turns.recv() => {
                        let Some(turn) = turn else {
                            break;
                        };
                        turn
                    }
                };
                let turn = match turn {
                    AcpProcessCommand::Authenticate { request, broker, response } => {
                        authentication.lock().unwrap().broker = Some(broker.clone());
                        authentication.lock().unwrap().sensitive = true;
                        let (result, disconnected) = tokio::select! {
                            result = connection.send_request(request).block_task() => (result.map(|_| ()).map_err(|error| Error::Backend(format!("Sign-in failed: {error}"))), false),
                            _ = broker.cancelled() => (Err(Error::Agent("Sign-in cancelled".into())), false),
                            _ = shutdown.changed() => (Err(Error::Agent("The Agent disconnected during sign-in".into())), true),
                            _ = &mut output_closed_receiver => (Err(Error::Agent("The Agent disconnected during sign-in".into())), true),
                        };
                        authentication.lock().unwrap().broker = None;
                        if result.is_ok() {
                            authentication.lock().unwrap().status = AcpAuthenticationStatus::Authenticated;
                            sessions.lock().unwrap().clear();
                        }
                        broker.cancel();
                        let _ = response.send(result);
                        if disconnected { break; }
                        continue;
                    }
                    AcpProcessCommand::Configure {
                        session_id,
                        change,
                        recorder,
                        response,
                    } => {
                        let result = configure_connected_session(
                            &connection,
                            &sessions,
                            &session_id,
                            change,
                            recorder.map(|recorder| *recorder),
                        )
                        .await;
                        // A rejected configuration is recoverable. Keep the
                        // connection available so another model can be chosen.
                        let _ = response.send(result);
                        continue;
                    }
                    AcpProcessCommand::Turn(turn) => *turn,
                };
                let AcpProcessTurn {
                    runtime,
                    session_start,
                    cwd,
                    prompt,
                    options,
                    response,
                } = turn;
                let AcpTurnRuntime {
                    recorder,
                    elicitation_broker,
                    turn_controls,
                    allow_elicitation,
                    retry_capacity,
                } = runtime;
                *active_turn.lock().unwrap() = Some(ActiveTurn {
                    recorder: recorder.clone(),
                    elicitation_broker,
                    turn_controls: turn_controls.clone(),
                    allow_elicitation,
                });
                stderr_for_connection.lock().unwrap().clear();

                let (result, disconnected) = {
                    let turn = run_connected_turn(
                        &connection,
                        &initialized,
                        &sessions,
                        &recorder,
                        &turn_controls,
                        session_start,
                        cwd,
                        prompt,
                        options,
                        &mut shutdown,
                        retry_capacity.as_deref(),
                    );
                    tokio::pin!(turn);
                    tokio::select! {
                        biased;
                        result = &mut turn => (result, false),
                        _ = &mut output_closed_receiver => {
                            // Let a final response already buffered in stdout drain.
                            // A missing response must not hold the worker forever.
                            let result = tokio::time::timeout(std::time::Duration::from_secs(1), &mut turn)
                                .await.unwrap_or_else(|_| Err(agent_client_protocol::util::internal_error(
                                    "ACP process output closed before the prompt completed"
                                )));
                            (result, true)
                        }
                    }
                };
                if disconnected {
                    turns.close();
                }
                *active_turn.lock().unwrap() = None;
                let turn_stderr = std::mem::take(&mut *stderr_for_connection.lock().unwrap());

                match result {
                    Ok((session_id, stop_reason, interrupted)) => {
                        authentication.lock().unwrap().status = AcpAuthenticationStatus::Authenticated;
                        let result = recorder.finish(&stop_reason, interrupted).map(|(summary, transcript)| {
                            let summary = if summary.is_empty() {
                                format!("ACP turn finished ({stop_reason})")
                            } else {
                                summary
                            };
                            let diagnostic = if turn_stderr.trim().is_empty() {
                                transcript
                            } else {
                                format!(
                                    "{transcript}\n\nACP stderr:\n{}",
                                    truncate_bytes(turn_stderr.trim(), 20_000)
                                )
                            };
                            AcpTurnResult {
                                session_id,
                                summary,
                                stop_reason,
                                diagnostic,
                                interrupted,
                            }
                        });
                        let _ = response.send(result);
                    }
                    Err(error) => {
                        if error.code == agent_client_protocol::ErrorCode::AuthRequired {
                            authentication.lock().unwrap().status = AcpAuthenticationStatus::Required;
                            let _ = recorder.append_event(
                                "authentication_required",
                                "Sign in to the Agent to continue",
                                json!({ "runner": recorder.runner }),
                            );
                        }
                        let turn_stderr = failure_stderr(&recorder.runner, &turn_stderr);
                        let detail = if turn_stderr.trim().is_empty() {
                            error.to_string()
                        } else {
                            format!("{error}\nRunner stderr:\n{}", turn_stderr.trim())
                        };
                        let _ = response
                            .send(Err(Error::Backend(format!("ACP turn failed: {detail}"))));
                        // Request/provider failures do not imply a broken
                        // transport. The stream watcher handles actual exits.
                    }
                }
                if disconnected {
                    break;
                }
            }

            Ok(())
        })
        .await;

    output_task.abort();
    alive.store(false, Ordering::SeqCst);
    stopped.notify_one();
    if let Some(sender) = ready.lock().unwrap().take() {
        let stderr = stderr.lock().unwrap().trim().to_string();
        let detail = match protocol_result.as_ref() {
            Ok(_) if stderr.is_empty() => "ACP process exited during initialization".to_string(),
            Ok(_) => format!("ACP process exited during initialization: {stderr}"),
            Err(error) if stderr.is_empty() => error.to_string(),
            Err(error) => format!("{error}: {stderr}"),
        };
        let _ = sender.send(Err(Error::Backend(detail)));
    }
    if let Err(error) = protocol_result {
        if authentication_log_state.lock().unwrap().sensitive {
            warn!("ACP authentication connection stopped");
        } else {
            warn!(%error, "persistent ACP process connection stopped");
        }
    }
}

fn is_model_option(option: &SessionConfigOption) -> bool {
    matches!(option.category, Some(SessionConfigOptionCategory::Model))
        || option.id.to_string().eq_ignore_ascii_case("model")
        || option.name.eq_ignore_ascii_case("model")
}

fn is_reasoning_option(option: &SessionConfigOption) -> bool {
    // Keep canonical ID fallbacks aligned with the task composer's detection;
    // category is optional in ACP, including for custom agents.
    matches!(
        option.category,
        Some(SessionConfigOptionCategory::ThoughtLevel)
    ) || matches!(
        option.id.to_string().as_str(),
        "reasoning_effort" | "thought_level" | "thinking_level"
    )
}

fn is_model_dependent_option(option: &SessionConfigOption) -> bool {
    !is_model_option(option)
        && (is_reasoning_option(option)
            || matches!(
                option.category,
                Some(SessionConfigOptionCategory::ModelConfig)
            ))
}

fn modes_duplicate_reasoning(modes: &SessionModeState, options: &[SessionConfigOption]) -> bool {
    options.iter().any(|option| {
            is_reasoning_option(option)
                && matches!(&option.kind, SessionConfigKind::Select(select) if {
                    let values = match &select.options {
                        SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().map(|choice| choice.value.to_string()).collect::<Vec<_>>(),
                        SessionConfigSelectOptions::Grouped(groups) => groups.iter().flat_map(|group| &group.options).map(|choice| choice.value.to_string()).collect(),
                        _ => Vec::new(),
                    };
                    values.len() == modes.available_modes.len() && modes.available_modes.iter().all(|mode| values.contains(&mode.id.to_string()))
                })
        })
}

fn update_session_options(session: &mut ConnectedSession, options: Vec<SessionConfigOption>) {
    // Pi exposes the same reasoning selector through legacy modes as well.
    // Keep that alias aligned, while preserving independent mode selectors.
    let duplicate_modes = session
        .modes
        .as_ref()
        .is_some_and(|modes| modes_duplicate_reasoning(modes, &session.config_options));
    if duplicate_modes {
        session.modes = options.iter().find_map(|option| {
            if !is_reasoning_option(option) {
                return None;
            }
            let SessionConfigKind::Select(select) = &option.kind else {
                return None;
            };
            let choices = match &select.options {
                SessionConfigSelectOptions::Ungrouped(choices) => {
                    choices.iter().collect::<Vec<_>>()
                }
                SessionConfigSelectOptions::Grouped(groups) => {
                    groups.iter().flat_map(|group| &group.options).collect()
                }
                _ => Vec::new(),
            };
            Some(SessionModeState::new(
                select.current_value.to_string(),
                choices
                    .into_iter()
                    .map(|choice| SessionMode::new(choice.value.to_string(), choice.name.clone()))
                    .collect(),
            ))
        });
    }
    session.config_options = options;
    session
        .config_updates
        .send_modify(|revision| *revision += 1);
}

async fn cache_config_response(
    sessions: &ConnectedSessions,
    session_id: &str,
    options: Vec<SessionConfigOption>,
    config_id: &str,
    value: &SessionConfigOptionValue,
    mut updates: watch::Receiver<u64>,
) -> Vec<SessionConfigOption> {
    // Subscribe before the RPC: adapters can notify before OR after an empty
    // response. Give response-late schemas a bounded chance to settle.
    let notified = options.is_empty()
        && (updates.has_changed().unwrap_or(false)
            || tokio::time::timeout(CONFIG_UPDATE_GRACE, updates.changed())
                .await
                .is_ok_and(|result| result.is_ok()));
    let mut sessions = sessions.lock().unwrap();
    let session = sessions.get_mut(session_id).expect("connected ACP session");
    if options.is_empty() && (notified || updates.has_changed().unwrap_or(false)) {
        // The notification is authoritative, including any clamped value.
        return session.config_options.clone();
    }
    let options_were_empty = options.is_empty();
    let changing_model = advertised_model_choices(&session.config_options)
        .is_some_and(|(id, _)| id == config_id)
        && session.config_options.iter().any(|option| option.id.to_string() == config_id
            && matches!((&option.kind, value), (SessionConfigKind::Select(select), SessionConfigOptionValue::ValueId { value }) if select.current_value != *value));
    if !options.is_empty() {
        update_session_options(session, options);
    } else if let Some(option) = session
        .config_options
        .iter_mut()
        .find(|option| option.id.to_string() == config_id)
    {
        match (&mut option.kind, value) {
            (SessionConfigKind::Select(select), SessionConfigOptionValue::ValueId { value }) => {
                select.current_value = value.clone();
            }
            (SessionConfigKind::Boolean(boolean), SessionConfigOptionValue::Boolean { value }) => {
                boolean.current_value = *value;
            }
            _ => {}
        }
    }
    if options_were_empty && changing_model {
        // No replacement schema arrived yet. Never advertise reasoning/model
        // settings from the old model as though they belong to the new one.
        // A later notification restores the complete schema in this cache.
        let options = session
            .config_options
            .iter()
            .filter(|option| !is_model_dependent_option(option))
            .cloned()
            .collect();
        update_session_options(session, options);
    }
    session.config_options.clone()
}

async fn configure_connected_session(
    connection: &ConnectionTo<Agent>,
    sessions: &ConnectedSessions,
    session_id: &str,
    change: Option<(String, Value)>,
    recorder: Option<AcpEventRecorder>,
) -> Result<AcpSessionControls> {
    let changing = change.is_some();
    let session = {
        let mut sessions = sessions.lock().unwrap();
        let session = sessions.get_mut(session_id).ok_or_else(|| {
            Error::Agent(
                "This conversation is not connected; choices will apply on the next message".into(),
            )
        })?;
        if changing {
            if let Some(recorder) = recorder {
                session.controls_recorder = recorder.controls_only();
            }
        }
        session.clone()
    };
    if let Some((config_id, requested)) = change {
        if let Some(option) = session
            .config_options
            .iter()
            .find(|option| option.id.to_string() == config_id)
        {
            let value =
                resolve_config_value(option, &requested).map_err(Error::ConfigValidation)?;
            let updates = session.config_updates.subscribe();
            let response = connection
                .send_request(SetSessionConfigOptionRequest::new(
                    session_id.to_string(),
                    config_id.clone(),
                    value.clone(),
                ))
                .block_task()
                .await
                .map_err(|error| Error::ConfigValidation(error.to_string()))?;
            cache_config_response(
                sessions,
                session_id,
                response.config_options,
                &config_id,
                &value,
                updates,
            )
            .await;
        } else if config_id == "mode" && session.modes.is_some() {
            let mode = requested
                .as_str()
                .filter(|value| {
                    session
                        .modes
                        .as_ref()
                        .unwrap()
                        .available_modes
                        .iter()
                        .any(|mode| mode.id.to_string() == *value)
                })
                .ok_or_else(|| Error::ConfigValidation("Unsupported legacy mode".into()))?;
            connection
                .send_request(SetSessionModeRequest::new(
                    session_id.to_string(),
                    mode.to_string(),
                ))
                .block_task()
                .await
                .map_err(|error| Error::ConfigValidation(error.to_string()))?;
            if let Some(modes) = sessions
                .lock()
                .unwrap()
                .get_mut(session_id)
                .and_then(|session| session.modes.as_mut())
            {
                modes.current_mode_id = mode.to_string().into();
            }
        } else {
            return Err(Error::ConfigValidation(format!(
                "Unknown session option '{config_id}'"
            )));
        }
    }
    let sessions = sessions.lock().unwrap();
    let session = sessions
        .get(session_id)
        .ok_or_else(|| Error::Agent("ACP session disconnected".into()))?;
    if changing {
        session.controls_recorder.record_native_controls(
            &session.config_options,
            session.modes.as_ref(),
            Some(session_id),
        )?;
    }
    Ok(AcpSessionControls {
        config_options: session.config_options.clone(),
        modes: session.modes.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_connected_turn(
    connection: &ConnectionTo<Agent>,
    initialized: &InitializeResponse,
    sessions: &ConnectedSessions,
    recorder: &AcpEventRecorder,
    turn_controls: &Arc<AcpTurnControlBroker>,
    session_start: AcpSessionStart,
    cwd: std::path::PathBuf,
    mut prompt: String,
    options: AcpTurnOptions,
    shutdown: &mut watch::Receiver<bool>,
    retry_capacity: Option<&RetryCapacity>,
) -> std::result::Result<(String, String, bool), agent_client_protocol::Error> {
    let AcpTurnOptions {
        model,
        session_config: requested_config,
        optional_session_config_ids,
        mcp_servers,
        mcp_signature,
        additional_directories,
        image_attachments,
    } = options;

    if !image_attachments.is_empty() && !initialized.agent_capabilities.prompt_capabilities.image {
        return Err(agent_client_protocol::util::internal_error(
            "the selected ACP agent does not support image prompts",
        ));
    }

    for server in &mcp_servers {
        match server {
            McpServer::Http(server) if !initialized.agent_capabilities.mcp_capabilities.http => {
                return Err(agent_client_protocol::util::internal_error(format!(
                    "ACP agent does not support HTTP MCP server '{}'",
                    server.name
                )));
            }
            McpServer::Sse(server) if !initialized.agent_capabilities.mcp_capabilities.sse => {
                return Err(agent_client_protocol::util::internal_error(format!(
                    "ACP agent does not support SSE MCP server '{}'",
                    server.name
                )));
            }
            _ => {}
        }
    }

    let mcp_signature = match mcp_signature {
        Some(signature) => signature,
        None => serde_json::to_string(&mcp_servers).map_err(|error| {
            agent_client_protocol::util::internal_error(format!(
                "failed to fingerprint ACP MCP configuration: {error}"
            ))
        })?,
    };
    let mcp_signature =
        serde_json::to_string(&(mcp_signature, &additional_directories)).map_err(|error| {
            agent_client_protocol::util::internal_error(format!(
                "failed to fingerprint ACP session roots: {error}"
            ))
        })?;
    let isolated_fork = matches!(session_start, AcpSessionStart::IsolatedFork(_));
    let (prepared_session, session_to_resume) = match session_start {
        AcpSessionStart::New => {
            let response = connection
                .send_request(
                    NewSessionRequest::new(cwd.clone())
                        .mcp_servers(mcp_servers.clone())
                        .additional_directories(additional_directories.clone()),
                )
                .block_task()
                .await?;
            (
                Some((
                    response.session_id.to_string(),
                    response.config_options.unwrap_or_default(),
                    response.modes,
                )),
                None,
            )
        }
        AcpSessionStart::Resume(session_id) => (None, Some(session_id)),
        AcpSessionStart::Fork(source_session_id)
        | AcpSessionStart::IsolatedFork(source_session_id) => {
            let isolated = isolated_fork;
            if initialized
                .agent_capabilities
                .session_capabilities
                .fork
                .is_some()
            {
                match connection
                    .send_request(
                        ForkSessionRequest::new(source_session_id.clone(), cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .additional_directories(additional_directories.clone()),
                    )
                    .block_task()
                    .await
                {
                    Ok(response) => {
                        let forked_session_id = response.session_id.to_string();
                        recorder
                            .persist_native_session(&forked_session_id)
                            .map_err(agent_client_protocol::Error::into_internal_error)?;
                        recorder
                            .append_event(
                                "session_fork",
                                "Forked the inherited agent conversation for this task",
                                json!({
                                    "source_session_id": source_session_id,
                                    "session_id": forked_session_id,
                                }),
                            )
                            .map_err(agent_client_protocol::Error::into_internal_error)?;
                        if initialized
                            .agent_capabilities
                            .session_capabilities
                            .resume
                            .is_some()
                            || initialized.agent_capabilities.load_session
                        {
                            // A fork can be detached: Codex ACP unsubscribes it
                            // before returning. Activate it before configuration
                            // requests or the first prompt, using the controls
                            // returned by resume/load rather than fork metadata.
                            (None, Some(forked_session_id))
                        } else {
                            // Older agents without resume/load return a live fork.
                            (
                                Some((
                                    forked_session_id,
                                    response.config_options.unwrap_or_default(),
                                    response.modes,
                                )),
                                None,
                            )
                        }
                    }
                    Err(error) => {
                        if isolated {
                            warn!(
                                %error,
                                "ACP agent rejected isolated session fork; starting a fresh session to keep source thread isolated"
                            );
                            recorder
                                .append_event(
                                    "session_fork_fallback",
                                    "The agent could not fork this thread; started a fresh isolated session instead",
                                    json!({
                                        "source_session_id": source_session_id,
                                        "reason": "fork_failed_isolated_new",
                                    }),
                                )
                                .map_err(agent_client_protocol::Error::into_internal_error)?;
                            let response = connection
                                .send_request(
                                    NewSessionRequest::new(cwd.clone())
                                        .mcp_servers(mcp_servers.clone())
                                        .additional_directories(additional_directories.clone()),
                                )
                                .block_task()
                                .await?;
                            (
                                Some((
                                    response.session_id.to_string(),
                                    response.config_options.unwrap_or_default(),
                                    response.modes,
                                )),
                                None,
                            )
                        } else {
                            warn!(
                                %error,
                                "ACP agent rejected session fork; continuing the source conversation"
                            );
                            recorder
                                .append_event(
                                    "session_fork_fallback",
                                    "The agent could not fork this conversation; continued it instead",
                                    json!({
                                        "source_session_id": source_session_id,
                                        "reason": "fork_failed",
                                    }),
                                )
                                .map_err(agent_client_protocol::Error::into_internal_error)?;
                            (None, Some(source_session_id))
                        }
                    }
                }
            } else if isolated {
                recorder
                    .append_event(
                        "session_fork_fallback",
                        "This agent does not support conversation forks; started a fresh isolated session instead",
                        json!({
                            "source_session_id": source_session_id,
                            "reason": "unsupported_isolated_new",
                        }),
                    )
                    .map_err(agent_client_protocol::Error::into_internal_error)?;
                let response = connection
                    .send_request(
                        NewSessionRequest::new(cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .additional_directories(additional_directories.clone()),
                    )
                    .block_task()
                    .await?;
                (
                    Some((
                        response.session_id.to_string(),
                        response.config_options.unwrap_or_default(),
                        response.modes,
                    )),
                    None,
                )
            } else {
                recorder
                    .append_event(
                        "session_fork_fallback",
                        "This agent does not support conversation forks; continued it instead",
                        json!({
                            "source_session_id": source_session_id,
                            "reason": "unsupported",
                        }),
                    )
                    .map_err(agent_client_protocol::Error::into_internal_error)?;
                (None, Some(source_session_id))
            }
        }
    };

    let (session_id, mut config_options, mut modes) =
        if let Some(prepared_session) = prepared_session {
            prepared_session
        } else {
            let Some(session_id) = session_to_resume else {
                return Err(agent_client_protocol::util::internal_error(
                    "ACP session setup did not create or select a session",
                ));
            };
            let cached = sessions.lock().unwrap().get(&session_id).cloned();
            if let Some(session) = cached.filter(|session| session.mcp_signature == mcp_signature) {
                (session_id, session.config_options, session.modes)
            } else if initialized
                .agent_capabilities
                .session_capabilities
                .resume
                .is_some()
            {
                let response = connection
                    .send_request(
                        ResumeSessionRequest::new(session_id.clone(), cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .additional_directories(additional_directories.clone()),
                    )
                    .block_task()
                    .await?;
                (
                    session_id,
                    response.config_options.unwrap_or_default(),
                    response.modes,
                )
            } else if initialized.agent_capabilities.load_session {
                let response = connection
                    .send_request(
                        LoadSessionRequest::new(session_id.clone(), cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .additional_directories(additional_directories.clone()),
                    )
                    .block_task()
                    .await?;
                (
                    session_id,
                    response.config_options.unwrap_or_default(),
                    response.modes,
                )
            } else {
                return Err(agent_client_protocol::util::internal_error(
                    "ACP agent cannot resume or load an existing session",
                ));
            }
        };

    let native_session_id = session_id.to_string();
    sessions.lock().unwrap().insert(
        native_session_id.clone(),
        ConnectedSession {
            config_updates: watch::channel(0).0,
            config_options: config_options.clone(),
            modes: modes.clone(),
            mcp_signature,
            controls_recorder: recorder.controls_only(),
        },
    );
    recorder
        .persist_native_session(&native_session_id)
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    recorder
        .record_session_controls(&config_options, modes.as_ref())
        .map_err(agent_client_protocol::Error::into_internal_error)?;

    let mut model_changed = false;
    // Task/workflow/message controls take precedence over the runner default.
    // Do not even resolve or set a default that the picker supersedes: it may
    // have disappeared from the catalog or belong to the broken backend that
    // the user is trying to leave.
    let has_model_override = advertised_model_choices(&config_options)
        .is_some_and(|(config_id, _)| requested_config.contains_key(&config_id));
    if let Some(requested_model) = model.as_deref().filter(|_| !has_model_override) {
        let (config_id, model_id) = resolve_model_selection(&config_options, requested_model)
            .map_err(agent_client_protocol::util::internal_error)?;
        model_changed |= config_options.iter().find(|option| option.id.to_string() == config_id)
            .is_some_and(|option| matches!(&option.kind, SessionConfigKind::Select(select) if select.current_value.to_string() != model_id));
        let updates = sessions
            .lock()
            .unwrap()
            .get(&native_session_id)
            .unwrap()
            .config_updates
            .subscribe();
        let response = connection
            .send_request(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                config_id.clone(),
                model_id.as_str(),
            ))
            .block_task()
            .await?;
        config_options = cache_config_response(
            sessions,
            &session_id,
            response.config_options,
            &config_id,
            &SessionConfigOptionValue::value_id(model_id.clone()),
            updates,
        )
        .await;
        modes = sessions
            .lock()
            .unwrap()
            .get(&native_session_id)
            .and_then(|session| session.modes.clone());
        recorder
            .record_model_selection(&model_id)
            .map_err(agent_client_protocol::Error::into_internal_error)?;
    }

    let mut requested_config = requested_config.into_iter().collect::<Vec<_>>();
    // Apply the model before dependent settings, regardless of opaque IDs.
    let model_config_id = advertised_model_choices(&config_options).map(|(id, _)| id);
    requested_config.sort_by_key(|(id, _)| (Some(id) != model_config_id.as_ref(), id.clone()));
    loop {
        let mut deferred_config = Vec::new();
        let mut made_progress = false;
        for (config_id, value) in std::mem::take(&mut requested_config) {
            if let Some(option) = config_options
                .iter()
                .find(|option| option.id.to_string() == config_id)
            {
                let option_name = option.name.clone();
                // Stored preferences can become invalid after a model switch.
                // Explicit choices still fail validation rather than being ignored.
                let value = match resolve_config_value(option, &value) {
                    Ok(value) => value,
                    Err(_)
                        if (model_changed || has_model_override)
                            && optional_session_config_ids.contains(&config_id)
                            && is_model_dependent_option(option) =>
                    {
                        continue
                    }
                    Err(error) => return Err(agent_client_protocol::util::internal_error(error)),
                };
                if Some(&config_id) == model_config_id.as_ref() {
                    model_changed |= matches!((&option.kind, &value),
                        (SessionConfigKind::Select(select), SessionConfigOptionValue::ValueId { value }) if select.current_value != *value);
                }
                let display_value = match &value {
                    SessionConfigOptionValue::Boolean { value } => value.to_string(),
                    SessionConfigOptionValue::ValueId { value } => value.to_string(),
                    _ => "updated".to_string(),
                };
                let updates = sessions
                    .lock()
                    .unwrap()
                    .get(&native_session_id)
                    .unwrap()
                    .config_updates
                    .subscribe();
                let response = connection
                    .send_request(SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        config_id.clone(),
                        value.clone(),
                    ))
                    .block_task()
                    .await?;
                config_options = cache_config_response(
                    sessions,
                    &session_id,
                    response.config_options,
                    &config_id,
                    &value,
                    updates,
                )
                .await;
                modes = sessions
                    .lock()
                    .unwrap()
                    .get(&native_session_id)
                    .and_then(|session| session.modes.clone());
                recorder
                    .append_event(
                        "session_config",
                        &format!("Set {option_name} to {display_value}"),
                        json!({ "config_id": config_id, "value": value }),
                    )
                    .map_err(agent_client_protocol::Error::into_internal_error)?;
                made_progress = true;
                continue;
            }

            if config_id == "mode"
                && modes.is_none()
                && optional_session_config_ids.contains(&config_id)
            {
                deferred_config.push((config_id, value));
                continue;
            }
            if config_id == "mode" {
                let requested_mode = value.as_str().ok_or_else(|| {
                    agent_client_protocol::util::internal_error(
                        "legacy ACP mode values must be strings",
                    )
                })?;
                let available = modes.as_ref().ok_or_else(|| {
                    agent_client_protocol::util::internal_error(format!(
                        "ACP agent does not advertise a session config option or legacy mode named '{config_id}'"
                    ))
                })?;
                if !available
                    .available_modes
                    .iter()
                    .any(|mode| mode.id.to_string() == requested_mode)
                {
                    if (model_changed || has_model_override)
                        && optional_session_config_ids.contains(&config_id)
                    {
                        continue;
                    }
                    return Err(agent_client_protocol::util::internal_error(format!(
                        "ACP agent does not offer mode '{requested_mode}'"
                    )));
                }
                connection
                    .send_request(SetSessionModeRequest::new(
                        session_id.clone(),
                        requested_mode.to_string(),
                    ))
                    .block_task()
                    .await?;
                if let Some(modes) = modes.as_mut() {
                    modes.current_mode_id = requested_mode.to_string().into();
                }
                if let Some(session) = sessions.lock().unwrap().get_mut(&native_session_id) {
                    session.modes = modes.clone();
                }
                recorder
                    .append_event(
                        "session_mode",
                        &format!("Switched to {requested_mode} mode"),
                        json!({ "mode_id": requested_mode }),
                    )
                    .map_err(agent_client_protocol::Error::into_internal_error)?;
                made_progress = true;
                continue;
            }

            deferred_config.push((config_id, value));
        }

        requested_config = deferred_config;
        if requested_config.is_empty() || !made_progress {
            break;
        }
    }

    for (config_id, _) in requested_config {
        if optional_session_config_ids.contains(&config_id) {
            // Session controls can change with the selected model. Stored
            // preferences should not block a turn when no requested model or
            // config mutation makes them available.
            warn!(
                config_id = %config_id,
                "skipping stored ACP session preference not advertised for this session"
            );
            continue;
        }

        return Err(agent_client_protocol::util::internal_error(format!(
            "ACP agent does not advertise session configuration '{config_id}'"
        )));
    }

    if let Some(session) = sessions.lock().unwrap().get(&native_session_id) {
        // Notifications may have advanced the cache while configuration RPCs
        // were in flight. Read that snapshot; never replace it with a local copy.
        config_options = session.config_options.clone();
        modes = session.modes.clone();
    }
    recorder
        .record_session_controls(&config_options, modes.as_ref())
        .map_err(agent_client_protocol::Error::into_internal_error)?;

    recorder.reset_prompt_output();
    let mut prompt_blocks = Vec::with_capacity(1 + image_attachments.len());
    if recorder.runner == "antigravity" {
        antigravity::prepare_prompt(&mut prompt);
    }
    if !prompt.trim().is_empty() {
        prompt_blocks.push(ContentBlock::Text(TextContent::new(prompt)));
    }
    prompt_blocks.extend(image_attachments.into_iter().map(|attachment| {
        ContentBlock::Image(ImageContent::new(
            STANDARD.encode(attachment.data),
            attachment.mime_type,
        ))
    }));
    recorder
        .persist_native_session(&native_session_id)
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    let mut interrupt_receiver = turn_controls.register(&recorder.attempt_id);
    let interrupt_sent = Arc::new(AtomicBool::new(false));
    let interrupt_sent_for_turn = interrupt_sent.clone();
    let mut controls_open = true;
    let mut retries = 0;
    let retry_started = tokio::time::Instant::now();
    let response = loop {
        let prompt_id = uuid::Uuid::new_v4().to_string();
        let prompt_request = connection.send_request(PromptRequest::new(
            session_id.clone(),
            prompt_blocks.clone(),
        ));
        let mut prompt_response = Box::pin(prompt_request.block_task());
        let response = loop {
            tokio::select! {
                response = &mut prompt_response => break response,
                interrupt = interrupt_receiver.recv(), if controls_open => {
                    match interrupt {
                        Some(()) => {
                            interrupt_sent_for_turn.store(true, Ordering::SeqCst);
                            connection.send_notification(CancelNotification::new(
                                session_id.clone(),
                            ))?;
                            controls_open = false;
                        }
                        None => controls_open = false,
                    }
                }
                _ = shutdown.changed() => {
                    interrupt_sent_for_turn.store(true, Ordering::SeqCst);
                    break Err(agent_client_protocol::Error::request_cancelled());
                }
            }
        };
        turn_controls.acknowledge_interrupt(&recorder.attempt_id);
        if let Err(error) = DashboardManager::new(recorder.db.clone()).record_prompt_usage(
            &prompt_id,
            if recorder.conversation_id.is_some() {
                "conversation_turn"
            } else {
                "attempt"
            },
            &recorder.attempt_id,
            &recorder.runner,
            response
                .as_ref()
                .ok()
                .and_then(|response| response.usage.as_ref()),
        ) {
            tracing::warn!(%error, "Could not record ACP token usage");
        }
        // Codex can return end_turn after its typed thread status reports a
        // system error. Preserve that failure instead of completing the task.
        let response = match response {
            Ok(response)
                if response.stop_reason
                    == agent_client_protocol::schema::v1::StopReason::EndTurn =>
            {
                match recorder.codex_response_error() {
                    Some(error) => Err(error),
                    None => Ok(response),
                }
            }
            other => other,
        };
        let retry = response.as_ref().err().and_then(|error| {
            if is_claude_oauth_refresh_conflict(&recorder.runner, error) {
                (retries < CLAUDE_OAUTH_REFRESH_RETRIES).then_some((
                    CLAUDE_OAUTH_REFRESH_RETRY_DELAY,
                    "Sign-in refresh is busy",
                    CLAUDE_OAUTH_REFRESH_RETRIES,
                ))
            } else {
                let advice = provider_retry::classify(error)?;
                Some((
                    advice.delay(&recorder.attempt_id, retries)?,
                    advice.reason,
                    provider_retry::MAX_RETRIES,
                ))
            }
        });
        let Some((delay, reason, retry_limit)) = retry else {
            break response;
        };
        if recorder.has_prompt_activity()
            || interrupt_sent.load(Ordering::SeqCst)
            || !controls_open
            || retry_started.elapsed() + delay > provider_retry::RETRY_WINDOW
        {
            break response;
        }
        retries += 1;
        recorder.append_event(
            "provider_retry",
            &format!("{reason}; retry {retries}/{retry_limit} in {} seconds", delay.as_secs_f64().ceil()),
            json!({
                "retry": retries,
                "retry_limit": retry_limit,
                "delay_ms": delay.as_millis(),
                "retry_at": (chrono::Utc::now() + chrono::Duration::from_std(delay).unwrap()).to_rfc3339(),
            }),
        ).map_err(agent_client_protocol::Error::into_internal_error)?;
        warn!(
            attempt_id = %recorder.attempt_id,
            retry = retries,
            delay_seconds = delay.as_secs_f64(),
            reason,
            "temporary provider failure; retrying the ACP prompt"
        );
        // Remain within the same task/conversation attempt and native session.
        // No failed lifecycle event or chat error escapes while recovery is pending.
        if let Some(capacity) = retry_capacity {
            capacity.release();
        }
        let cancelled = if *shutdown.borrow() {
            true
        } else {
            tokio::select! {
                biased;
                _ = shutdown.changed() => true,
                _ = interrupt_receiver.recv() => true,
                _ = tokio::time::sleep(delay) => false,
            }
        };
        if cancelled {
            interrupt_sent.store(true, Ordering::SeqCst);
            break response;
        }
        if let Some(capacity) = retry_capacity {
            let acquired = tokio::select! {
                biased;
                _ = shutdown.changed() => { interrupt_sent.store(true, Ordering::SeqCst); false },
                _ = interrupt_receiver.recv() => { interrupt_sent.store(true, Ordering::SeqCst); false },
                _ = tokio::time::sleep_until(retry_started + provider_retry::RETRY_WINDOW) => false,
                acquired = capacity.reacquire() => {
                    if !acquired { interrupt_sent.store(true, Ordering::SeqCst); }
                    acquired
                },
            };
            if !acquired {
                break response;
            }
        }
        // An update can arrive after the error response while we're backing off.
        if !recorder.prepare_prompt_retry() {
            break response;
        }
    };
    recorder
        .resolve_prompt_output(response.as_ref().err().is_some_and(|error| {
            is_claude_oauth_refresh_conflict(&recorder.runner, error)
                || provider_retry::classify(error).is_some()
        }))
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    turn_controls.acknowledge_interrupt(&recorder.attempt_id);
    let interrupted = interrupt_sent.load(Ordering::SeqCst);
    let response = match response {
        Ok(response) => response,
        Err(_) if interrupted => {
            return Ok((native_session_id, "cancelled".to_string(), true));
        }
        Err(error) => return Err(error),
    };
    let stop_reason = serde_json::to_value(response.stop_reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string());

    Ok((native_session_id, stop_reason, interrupted))
}

/// Run one prompt against a newly attached ACP process.
///
/// Native project workers retain an AcpProcess and call its method directly;
/// this convenience wrapper remains useful for isolated protocol tests.
pub async fn run_turn(
    attached: AttachedContainer,
    runtime: AcpTurnRuntime,
    session_start: AcpSessionStart,
    cwd: &Path,
    prompt: &str,
    options: AcpTurnOptions,
) -> Result<AcpTurnResult> {
    AcpProcess::start(attached)
        .await?
        .run_turn(runtime, session_start, cwd, prompt, options)
        .await
}

fn resolve_model_selection(
    config_options: &[SessionConfigOption],
    requested: &str,
) -> std::result::Result<(String, String), String> {
    let Some((config_id, choices)) = advertised_model_choices(config_options) else {
        return Err(format!(
            "ACP agent does not advertise a model configuration option; remove runner.model ({requested}) or choose the model in the agent"
        ));
    };
    let selected = choices.iter().find(|(value, name)| {
        value == requested
            || value.eq_ignore_ascii_case(requested)
            || name.eq_ignore_ascii_case(requested)
    });
    let Some((value, _)) = selected else {
        let available = choices
            .iter()
            .map(|(value, name)| {
                if value == name {
                    value.clone()
                } else {
                    format!("{name} ({value})")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "model '{requested}' is not offered by this ACP agent; available models: {available}"
        ));
    };
    Ok((config_id, value.clone()))
}

fn resolve_config_value(
    option: &SessionConfigOption,
    requested: &Value,
) -> std::result::Result<SessionConfigOptionValue, String> {
    match &option.kind {
        SessionConfigKind::Boolean(_) => requested
            .as_bool()
            .map(SessionConfigOptionValue::boolean)
            .ok_or_else(|| format!("session option '{}' requires a boolean", option.name)),
        SessionConfigKind::Select(select) => {
            let requested = requested.as_str().ok_or_else(|| {
                format!("session option '{}' requires a string value", option.name)
            })?;
            let choices = match &select.options {
                SessionConfigSelectOptions::Ungrouped(options) => options
                    .iter()
                    .map(|option| (option.value.to_string(), option.name.as_str()))
                    .collect::<Vec<_>>(),
                SessionConfigSelectOptions::Grouped(groups) => groups
                    .iter()
                    .flat_map(|group| group.options.iter())
                    .map(|option| (option.value.to_string(), option.name.as_str()))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            let selected = choices
                .iter()
                .find(|(value, name)| {
                    value == requested
                        || value.eq_ignore_ascii_case(requested)
                        || name.eq_ignore_ascii_case(requested)
                })
                .map(|(value, _)| value.clone())
                .ok_or_else(|| {
                    format!(
                        "session option '{}' does not offer value '{requested}'",
                        option.name
                    )
                })?;
            Ok(SessionConfigOptionValue::value_id(selected))
        }
        _ => Err(format!(
            "session option '{}' has an unsupported type",
            option.name
        )),
    }
}

fn advertised_model_choices(
    config_options: &[SessionConfigOption],
) -> Option<(String, Vec<(String, String)>)> {
    let model = config_options
        .iter()
        .find(|option| is_model_option(option))?;
    let SessionConfigKind::Select(select) = &model.kind else {
        return None;
    };
    let choices: Vec<(String, String)> = match &select.options {
        SessionConfigSelectOptions::Ungrouped(options) => options
            .iter()
            .map(|option| (option.value.to_string(), option.name.clone()))
            .collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .map(|option| (option.value.to_string(), option.name.clone()))
            .collect(),
        _ => return None,
    };
    Some((model.id.to_string(), choices))
}

fn tool_summary(title: &str, status: ToolCallStatus) -> String {
    match status {
        ToolCallStatus::Pending => format!("Preparing {title}"),
        ToolCallStatus::InProgress => title.to_string(),
        ToolCallStatus::Completed => title.to_string(),
        ToolCallStatus::Failed => format!("Failed {title}"),
        _ => title.to_string(),
    }
}

fn dashboard_tool_summary(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "Reading workspace data",
        ToolKind::Edit => "Editing workspace files",
        ToolKind::Delete => "Removing workspace content",
        ToolKind::Move => "Moving workspace content",
        ToolKind::Search => "Searching workspace data",
        ToolKind::Execute => "Running a command",
        ToolKind::Think => "Using an internal planning tool",
        ToolKind::Fetch => "Fetching external data",
        ToolKind::SwitchMode => "Switching Agent mode",
        ToolKind::Other => "Using an Agent tool",
        _ => "Using an Agent tool",
    }
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        format!("{}…", value.chars().take(max).collect::<String>())
    }
}

/// Claude ACP logs these SDK progress frames through its unknown-case logger.
fn failure_stderr(runner: &str, stderr: &str) -> String {
    if runner != "claude" {
        return stderr.to_owned();
    }
    stderr
        .lines()
        .filter(|line| {
            let Some(frame) = line.trim().strip_prefix("Unexpected case: ") else {
                return true;
            };
            let Ok(frame) = serde_json::from_str::<Value>(frame) else {
                return true;
            };
            !(frame["type"] == "system"
                && frame["subtype"] == "permission_check_status"
                && matches!(frame["status"].as_str(), Some("checking" | "done")))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_bytes(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… truncated …", &value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::{
        AvailableCommand, AvailableCommandsUpdate, ContentChunk, EnvVariable, ForkSessionResponse,
        InitializeResponse, McpServerStdio, NewSessionResponse, Plan, PlanEntry, PlanEntryPriority,
        PromptResponse, ResumeSessionResponse, SessionConfigSelectOption, SessionMode,
        SessionModeState, SetSessionConfigOptionResponse, StopReason, ToolCall, ToolCallUpdate,
        ToolCallUpdateFields,
    };
    use bytes::Bytes;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio_stream::wrappers::ReceiverStream;

    use crate::docker::manager::ContainerInfo;
    use crate::workers::antigravity::INVALID_MEDIA as MEDIA_WARNING;

    #[test]
    fn claude_permission_progress_does_not_mask_runner_failures() {
        let frame = |status| {
            format!(
                "Unexpected case: {}",
                json!({"type":"system", "subtype":"permission_check_status", "status":status})
            )
        };
        let stderr = format!(
            "{}\n{}\n{}",
            frame("checking"),
            frame("done"),
            "connection reset"
        );
        assert_eq!(failure_stderr("claude", &stderr), "connection reset");
        assert_eq!(failure_stderr("codex", &stderr), stderr);
        assert_eq!(failure_stderr("claude", &frame("failed")), frame("failed"));
    }

    const OAUTH_REFRESH_CONFLICT: &str = "Failed to refresh OAuth token: another Claude Code process is refreshing it or exited mid-refresh. This is usually transient; retry in a minute, and if it persists close other Claude Code processes or sign in again";

    #[tokio::test]
    async fn authentication_required_exposes_sign_in_without_sending_the_task_prompt() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let session = recorder.logical_session_id.clone();
        let (client_input, server_input) = tokio::io::duplex(4096);
        let (output, input) = mpsc::channel(8);
        let mock = tokio::spawn(async move {
            let mut lines = BufReader::new(server_input).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                if request["method"] == "initialize" {
                    assert_eq!(
                        request["params"]["clientCapabilities"]["auth"]["terminal"],
                        true
                    );
                    assert!(
                        request["params"]["clientCapabilities"]["elicitation"]["url"].is_object()
                    );
                    send_json(&output,json!({"jsonrpc":"2.0","id":request["id"],"result":InitializeResponse::new(ProtocolVersion::V1)})).await;
                } else if request["method"] == "session/new" {
                    send_json(&output,json!({"jsonrpc":"2.0","id":request["id"],"error":agent_client_protocol::Error::auth_required()})).await;
                } else {
                    assert_ne!(request["method"], "session/prompt");
                }
            }
        });
        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "auth-test".into(),
                agent_id: "test-agent".into(),
                status: "running".into(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(input)),
        })
        .await
        .unwrap();
        let result = process
            .run_turn(
                AcpTurnRuntime::new(
                    recorder,
                    Arc::new(AcpElicitationBroker::new()),
                    Arc::new(AcpTurnControlBroker::new()),
                ),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Do the task",
                AcpTurnOptions::default(),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            process.authentication().status,
            AcpAuthenticationStatus::Required
        );
        assert!(SessionManager::new(db)
            .list_events(&session, None, 100)
            .unwrap()
            .iter()
            .any(|event| event.event_type == "authentication_required"));
        process.shutdown();
        mock.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn codex_system_error_metadata_prevents_false_success_and_retries_only_before_work() {
        const CAPACITY: &str = "Selected model is at capacity. Please try a different model.";
        for (runner, system_error, did_work, foreign_session) in [
            ("codex", true, false, false),
            ("codex", true, true, false),
            ("codex", false, false, false),
            ("codex", true, false, true),
            ("claude", true, false, false),
        ] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (mut recorder, _) = test_recorder(db);
            recorder.runner = runner.into();
            let controls = Arc::new(AcpTurnControlBroker::new());
            controls.begin_attempt(&recorder.attempt_id);
            let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
            let (output, input) = tokio::sync::mpsc::channel(8);
            let mock = tokio::spawn(async move {
                let mut lines = BufReader::new(agent_input).lines();
                let mut prompts = 0;
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                        "session/new" => {
                            send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                "sessionId":"capacity-session","update":{"sessionUpdate":"tool_call","toolCallId":"mcp_startup.example","title":"MCP startup notice","status":"failed"}
                            }})).await;
                            json!(NewSessionResponse::new("capacity-session"))
                        }
                        "session/prompt" => {
                            prompts += 1;
                            send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                "sessionId":"capacity-session","update":{"sessionUpdate":"session_info_update","_meta":{"codex":{"threadStatus":{"type":"active","activeFlags":[]}}}}
                            }})).await;
                            if did_work {
                                send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                    "sessionId":"capacity-session","update":{"sessionUpdate":"tool_call","toolCallId":"work","title":"Run a command","status":"completed"}
                                }})).await;
                            }
                            if system_error && prompts <= 2 {
                                send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                    "sessionId":if foreign_session {"different-session"} else {"capacity-session"},"update":{"sessionUpdate":"session_info_update","_meta":{"codex":{"threadStatus":{"type":"systemError"}}}}
                                }})).await;
                            }
                            send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                "sessionId":"capacity-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":if prompts <= 2 {CAPACITY} else {"Work complete"}}}
                            }})).await;
                            send_json(&output, json!({"jsonrpc":"2.0","method":"session/update","params":SessionNotification::new(
                                "capacity-session", SessionUpdate::UsageUpdate(agent_client_protocol::schema::v1::UsageUpdate::new(1,100))
                            )})).await;
                            json!(PromptResponse::new(StopReason::EndTurn))
                        }
                        method => panic!("unexpected method: {method}"),
                    };
                    send_json(
                        &output,
                        json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                    )
                    .await;
                }
                prompts
            });
            let process = AcpProcess::start(AttachedContainer {
                info: ContainerInfo {
                    container_id: "test-container".into(),
                    agent_id: "test-agent".into(),
                    status: "running".into(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(input)),
            })
            .await
            .unwrap();
            let result = process
                .run_turn(
                    AcpTurnRuntime::new(recorder, Arc::new(AcpElicitationBroker::new()), controls),
                    AcpSessionStart::New,
                    Path::new("/workspace"),
                    "Continue the task",
                    AcpTurnOptions::default(),
                )
                .await;
            process.shutdown();
            let prompts = mock.await.unwrap();
            if runner == "codex" && system_error && !foreign_session {
                if did_work {
                    assert!(
                        result.is_err(),
                        "a provider failure after work is still a failure"
                    );
                    assert_eq!(prompts, 1, "never replay tool work");
                } else {
                    assert_eq!(result.unwrap().summary, "Work complete");
                    assert_eq!(prompts, 3);
                }
            } else {
                assert_eq!(
                    result.unwrap().summary,
                    CAPACITY,
                    "text alone is not a provider failure"
                );
                assert_eq!(prompts, 1);
            }
        }
    }

    #[test]
    fn antigravity_checks_only_the_active_sessions_final_uninterrupted_reply() {
        let (mut recorder, _) = test_recorder(Arc::new(Database::open_memory().unwrap()));
        recorder.runner = "antigravity".into();
        recorder.persist_native_session("active").unwrap();
        let chunk = |session: &str, id: &str, text: &str| {
            recorder
                .record_notification(SessionNotification::new(
                    session.to_string(),
                    SessionUpdate::AgentMessageChunk(
                        ContentChunk::new(ContentBlock::Text(TextContent::new(text.to_string())))
                            .message_id(id),
                    ),
                ))
                .unwrap();
        };
        recorder
            .record_notification(SessionNotification::new(
                "active",
                SessionUpdate::ToolCall(
                    ToolCall::new("read", "Read document").status(ToolCallStatus::Completed),
                ),
            ))
            .unwrap();
        let (first, last) = MEDIA_WARNING.split_at(12);
        chunk("active", "step-16", first);
        chunk("active", "step-16", last);
        assert!(recorder.finish("end_turn", false).is_err());
        assert!(recorder.finish("end_turn", true).is_ok());
        assert!(recorder.finish("cancelled", false).is_ok());
        chunk("active", "step-17", "Recovered");
        chunk("other", "step-18", MEDIA_WARNING);
        assert_eq!(recorder.finish("end_turn", false).unwrap().0, "Recovered");
    }

    #[tokio::test(start_paused = true)]
    async fn antigravity_error_followed_by_usage_and_end_turn_fails_in_both_lanes() {
        for conversation in [false, true] {
            let warning = SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new(format!(
                    "\n{MEDIA_WARNING}\n"
                ))))
                .message_id("step-16"),
            );
            let (result, prompts) = oauth_retry_scenario_in_lane(
                "antigravity",
                "",
                0,
                Some(warning),
                RetryTestAction::None,
                conversation,
            )
            .await;
            assert_eq!(prompts.len(), 1);
            let error = result.unwrap_err().to_string();
            assert!(error.contains(MEDIA_WARNING), "{error}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn antigravity_warnings_in_normal_replies_and_other_harnesses_are_preserved() {
        for (runner, text) in [
            ("codex", MEDIA_WARNING.to_string()),
            (
                "antigravity",
                format!("The previous error was {MEDIA_WARNING}"),
            ),
            (
                "antigravity",
                format!("{MEDIA_WARNING}\nI extracted the text instead."),
            ),
            ("antigravity", "⚠ Use the existing output directory.".into()),
        ] {
            let reply = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text.clone()),
            )));
            let (result, _) =
                oauth_retry_scenario(runner, "", 0, Some(reply), RetryTestAction::None).await;
            assert_eq!(result.unwrap().summary, text);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn temporary_model_capacity_errors_retry_across_harnesses() {
        for runner in ["codex", "claude", "opencode"] {
            let (result, times) = oauth_retry_scenario(
                runner,
                "The model is currently at capacity. Please try again later.",
                3,
                None,
                RetryTestAction::None,
            )
            .await;
            assert_eq!(result.unwrap().summary, "Work complete", "{runner}");
            assert_eq!(times.len(), 4);
            for (pair, delay) in times.windows(2).zip([15, 30, 60]) {
                let elapsed = pair[1] - pair[0];
                let base = std::time::Duration::from_secs(delay);
                assert!(elapsed >= base && elapsed <= base.mul_f64(1.25));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_notices_retry_only_with_a_failed_provider_rpc() {
        let notice = "API Error: The model is currently at capacity. Please try again later.";
        for failures in [0, 2] {
            let (result, times) = oauth_retry_scenario(
                "opencode",
                "Model is at capacity",
                failures,
                Some(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(notice)),
                ))),
                RetryTestAction::None,
            )
            .await;
            assert_eq!(
                result.unwrap().summary,
                if failures == 0 {
                    notice
                } else {
                    "Work complete"
                }
            );
            assert_eq!(times.len(), failures + 1);
        }
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db);
        recorder.reset_prompt_output();
        recorder
            .record_notification(SessionNotification::new(
                "session",
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(notice),
                ))),
            ))
            .unwrap();
        recorder.flush_prompt_output().unwrap();
        recorder.resolve_prompt_output(false).unwrap();
        assert_eq!(
            recorder.finish("end_turn", false).unwrap().0,
            notice,
            "successful quotes and unrelated errors preserve the text"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn user_guidance_interrupts_capacity_backoff_without_another_prompt() {
        let (result, times) = oauth_retry_scenario(
            "codex",
            "The model is currently at capacity. Please try again later.",
            10,
            None,
            RetryTestAction::Interrupt,
        )
        .await;
        assert!(result.unwrap().interrupted);
        assert_eq!(times.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn provider_retries_are_bounded_and_honor_reported_retry_delays() {
        let (result, times) = oauth_retry_scenario(
            "codex",
            "Model is at capacity",
            100,
            None,
            RetryTestAction::None,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(times.len(), provider_retry::MAX_RETRIES + 1);

        let (result, times) = oauth_retry_scenario(
            "opencode",
            r#"{"status":429,"retry_after":300}"#,
            100,
            None,
            RetryTestAction::None,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            times.len(),
            3,
            "total retry window also bounds long provider hints"
        );
        assert_eq!(times[2] - times[0], std::time::Duration::from_secs(600));
    }

    #[tokio::test(start_paused = true)]
    async fn provider_failure_never_replays_partial_work_or_permanent_quota_failures() {
        for update in [
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Deployed the service"),
            ))),
            SessionUpdate::ToolCall(
                ToolCall::new("deploy", "Deploy service").status(ToolCallStatus::Completed),
            ),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Preparing the change"),
            ))),
        ] {
            let (result, times) = oauth_retry_scenario(
                "codex",
                "Model is at capacity",
                1,
                Some(update),
                RetryTestAction::None,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(times.len(), 1);
        }
        let (result, times) = oauth_retry_scenario(
            "claude",
            r#"{"status":429,"error":{"code":"insufficient_quota"}}"#,
            1,
            None,
            RetryTestAction::None,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(times.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn provider_backoff_releases_shared_dispatch_capacity_until_the_retry() {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let owner = DispatchPermit::new(
            semaphore.clone(),
            semaphore.clone().acquire_owned().await.unwrap(),
        );
        let request = retry_scenario_in_lane_with_capacity(
            "codex",
            "Model is at capacity",
            1,
            None,
            RetryTestAction::None,
            false,
            Some(owner.retry_capacity()),
        );
        let other_agent = async {
            let _permit = semaphore.clone().acquire_owned().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(90)).await;
        };
        let ((result, times), ()) = tokio::join!(request, other_agent);
        assert_eq!(result.unwrap().summary, "Work complete");
        assert_eq!(times.len(), 2);
        assert!(times[1] - times[0] >= std::time::Duration::from_secs(90));
        assert_eq!(
            semaphore.available_permits(),
            0,
            "retry reacquires its dispatch slot"
        );
        drop(owner);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_retry_keeps_the_same_conversation_turn() {
        let (result, times) = oauth_retry_scenario_in_lane(
            "opencode",
            "Model is at capacity",
            2,
            None,
            RetryTestAction::None,
            true,
        )
        .await;
        assert_eq!(result.unwrap().summary, "Work complete");
        assert_eq!(times.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_refresh_conflict_retries_the_same_prompt_and_session() {
        let (result, prompt_times) = oauth_retry_scenario(
            "claude",
            OAUTH_REFRESH_CONFLICT,
            2,
            None,
            RetryTestAction::None,
        )
        .await;
        assert_eq!(result.unwrap().summary, "Work complete");
        assert_eq!(prompt_times.len(), 3);
        for times in prompt_times.windows(2) {
            assert_eq!(times[1] - times[0], std::time::Duration::from_secs(60));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_refresh_conflict_stops_after_three_retries() {
        let (result, times) = oauth_retry_scenario(
            "claude",
            OAUTH_REFRESH_CONFLICT,
            usize::MAX,
            None,
            RetryTestAction::None,
        )
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains(OAUTH_REFRESH_CONFLICT));
        assert_eq!(times.len(), 4);
        assert_eq!(times[3] - times[0], std::time::Duration::from_secs(180));
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_does_not_hide_other_auth_or_provider_errors() {
        for (runner, error) in [
            (
                "claude",
                "Failed to refresh OAuth token: invalid_grant; sign in again",
            ),
            ("claude", "Internal error: server_error"),
            ("codex", OAUTH_REFRESH_CONFLICT),
        ] {
            let (result, times) =
                oauth_retry_scenario(runner, error, 1, None, RetryTestAction::None).await;
            assert!(result.unwrap_err().to_string().contains(error));
            assert_eq!(times.len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_never_replays_output_tools_or_plans() {
        for update in [
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Partial answer"),
            ))),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Working"),
            ))),
            SessionUpdate::ToolCall(
                ToolCall::new("tool-1", "Write file").status(ToolCallStatus::Completed),
            ),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "tool-1",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )),
            SessionUpdate::Plan(Plan::new(vec![])),
        ] {
            let (result, times) = oauth_retry_scenario(
                "claude",
                OAUTH_REFRESH_CONFLICT,
                1,
                Some(update),
                RetryTestAction::None,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(times.len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_allows_metadata_and_user_echo_updates() {
        for update in [
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![])),
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Do the work"),
            ))),
        ] {
            let (result, times) = oauth_retry_scenario(
                "claude",
                OAUTH_REFRESH_CONFLICT,
                1,
                Some(update),
                RetryTestAction::None,
            )
            .await;
            assert_eq!(result.unwrap().summary, "Work complete");
            assert_eq!(times.len(), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_wait_is_interruptible_without_another_prompt() {
        for action in [RetryTestAction::Interrupt, RetryTestAction::Shutdown] {
            let started = tokio::time::Instant::now();
            let (result, times) = oauth_retry_scenario(
                "claude",
                OAUTH_REFRESH_CONFLICT,
                1,
                Some(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(format!(
                        "API Error: {OAUTH_REFRESH_CONFLICT}"
                    ))),
                ))),
                action,
            )
            .await;
            let result = result.unwrap();
            assert!(result.interrupted);
            assert_eq!(result.stop_reason, "cancelled");
            assert!(!result.summary.contains("OAuth"));
            assert_eq!(times.len(), 1);
            assert!(started.elapsed() < CLAUDE_OAUTH_REFRESH_RETRY_DELAY);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_rechecks_for_work_received_during_backoff() {
        let (result, times) = oauth_retry_scenario(
            "claude",
            OAUTH_REFRESH_CONFLICT,
            1,
            None,
            RetryTestAction::LateUpdate(Box::new(SessionUpdate::ToolCall(ToolCall::new(
                "late-tool",
                "Write file",
            )))),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(times.len(), 1);
    }

    enum RetryTestAction {
        None,
        Interrupt,
        Shutdown,
        LateUpdate(Box<SessionUpdate>),
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_suppresses_the_adapters_synthetic_error_notice() {
        let (result, times) = oauth_retry_scenario(
            "claude",
            OAUTH_REFRESH_CONFLICT,
            1,
            Some(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(format!(
                    "API Error: {OAUTH_REFRESH_CONFLICT}"
                ))),
            ))),
            RetryTestAction::None,
        )
        .await;
        assert_eq!(result.unwrap().summary, "Work complete");
        assert_eq!(times.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_quote_in_a_successful_reply_survives_metadata_flushes() {
        for conversation_lane in [false, true] {
            let quote = format!("{OAUTH_REFRESH_CONFLICT}\nThis message means another process holds the refresh lock.");
            let (result, times) = oauth_retry_scenario_in_lane(
                "claude",
                "unused error",
                0,
                Some(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(quote.clone())),
                ))),
                RetryTestAction::None,
                conversation_lane,
            )
            .await;
            assert_eq!(result.unwrap().summary, quote);
            assert_eq!(times.len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_quote_is_preserved_when_the_request_fails_for_another_reason() {
        let (result, times) = oauth_retry_scenario(
            "claude",
            "Internal error: connection lost",
            1,
            Some(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(OAUTH_REFRESH_CONFLICT)),
            ))),
            RetryTestAction::None,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("connection lost"));
        assert_eq!(times.len(), 1);
        // The scenario also checks that the flushed quote remains visible.
    }

    #[test]
    fn claude_oauth_candidates_preserve_message_order_until_the_response() {
        for refresh_conflict in [false, true] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (mut recorder, _) = test_recorder(db.clone());
            recorder.runner = "claude".into();
            for (message_id, text) in [
                ("quoted-error", OAUTH_REFRESH_CONFLICT),
                (
                    "explanation",
                    "This is the explanation, not an auth failure.",
                ),
            ] {
                recorder
                    .record_notification(SessionNotification::new(
                        "native-1",
                        SessionUpdate::AgentMessageChunk(
                            ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
                                .message_id(message_id),
                        ),
                    ))
                    .unwrap();
            }
            recorder.flush_prompt_output().unwrap();
            assert!(recorder.has_prompt_activity());
            assert!(!recorder.prepare_prompt_retry(), "must retain real output");
            let manager = SessionManager::new(db);
            assert!(!manager
                .list_events("session-1", None, 100)
                .unwrap()
                .iter()
                .any(|event| event.payload["item_type"] == "agent_message"));

            recorder.resolve_prompt_output(refresh_conflict).unwrap();
            let messages = manager
                .list_events("session-1", None, 100)
                .unwrap()
                .into_iter()
                .filter(|event| event.payload["item_type"] == "agent_message")
                .collect::<Vec<_>>();
            assert_eq!(messages.len(), if refresh_conflict { 1 } else { 2 });
            if !refresh_conflict {
                assert_eq!(messages[0].payload["message_id"], "quoted-error");
                assert_eq!(messages[0].summary, OAUTH_REFRESH_CONFLICT);
            }
            assert_eq!(
                messages.last().unwrap().payload["message_id"],
                "explanation"
            );
            assert_eq!(
                recorder.finish("end_turn", false).unwrap().0,
                messages.last().unwrap().summary
            );
            assert!(recorder.has_prompt_activity());
        }
    }

    #[test]
    fn claude_oauth_notice_is_buffered_across_chunks_without_hiding_real_work() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (mut recorder, _) = test_recorder(db.clone());
        recorder.runner = "claude".into();
        for text in [
            "API Error: Failed to refresh OAuth token: ",
            "another Claude Code process is refreshing it or exited mid-refresh",
        ] {
            recorder
                .record_notification(SessionNotification::new(
                    "native-1",
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(text),
                    ))),
                ))
                .unwrap();
        }
        assert!(!recorder.has_prompt_activity());
        recorder.flush_prompt_output().unwrap();
        assert!(!recorder.has_prompt_activity());
        assert!(!SessionManager::new(db)
            .list_events("session-1", None, 100)
            .unwrap()
            .iter()
            .any(|event| event.payload["item_type"] == "agent_message"));

        // Real output that has already been flushed still prevents replay even
        // when the most recent message is the synthetic error notice.
        recorder
            .record_notification(SessionNotification::new(
                "native-1",
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("Changed the file"),
                ))),
            ))
            .unwrap();
        recorder.flush_prompt_output().unwrap();
        recorder
            .record_notification(SessionNotification::new(
                "native-1",
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(OAUTH_REFRESH_CONFLICT),
                ))),
            ))
            .unwrap();
        assert!(recorder.has_prompt_activity());
    }

    async fn oauth_retry_scenario(
        runner: &str,
        error: &str,
        failures: usize,
        update: Option<SessionUpdate>,
        action: RetryTestAction,
    ) -> (Result<AcpTurnResult>, Vec<tokio::time::Instant>) {
        oauth_retry_scenario_in_lane(runner, error, failures, update, action, false).await
    }

    #[tokio::test(start_paused = true)]
    async fn claude_oauth_retry_keeps_the_same_running_conversation_turn() {
        let (result, times) = oauth_retry_scenario_in_lane(
            "claude",
            OAUTH_REFRESH_CONFLICT,
            2,
            None,
            RetryTestAction::None,
            true,
        )
        .await;
        assert_eq!(result.unwrap().summary, "Work complete");
        assert_eq!(times.len(), 3);
    }

    async fn oauth_retry_scenario_in_lane(
        runner: &str,
        error: &str,
        failures: usize,
        update: Option<SessionUpdate>,
        action: RetryTestAction,
        conversation_lane: bool,
    ) -> (Result<AcpTurnResult>, Vec<tokio::time::Instant>) {
        retry_scenario_in_lane_with_capacity(
            runner,
            error,
            failures,
            update,
            action,
            conversation_lane,
            None,
        )
        .await
    }

    async fn retry_scenario_in_lane_with_capacity(
        runner: &str,
        error: &str,
        failures: usize,
        update: Option<SessionUpdate>,
        action: RetryTestAction,
        conversation_lane: bool,
        retry_capacity: Option<Arc<RetryCapacity>>,
    ) -> (Result<AcpTurnResult>, Vec<tokio::time::Instant>) {
        let db = Arc::new(Database::open_memory().unwrap());
        let (mut recorder, _) = test_recorder(db.clone());
        recorder.runner = runner.to_string();
        if conversation_lane {
            let manager = crate::conversations::ConversationManager::new(db.clone());
            let conversation = manager
                .create(&crate::conversations::CreateConversation {
                    title: Some("OAuth recovery".into()),
                    icon: None,
                    participant_ids: vec!["session-1".into()],
                })
                .unwrap();
            let message = manager
                .send_message(
                    &conversation.id,
                    &crate::conversations::SendMessage {
                        sender_type: "user".into(),
                        sender_id: "local".into(),
                        sender_name: None,
                        content: "Do the work".into(),
                        message_type: None,
                    },
                )
                .unwrap();
            let queue = crate::conversations::runtime::ConversationTurnQueue::new(db.clone());
            queue
                .enqueue_for_message(&conversation.id, message.id, "user", "local", "Do the work")
                .unwrap();
            let turn = queue.claim_next().unwrap().unwrap();
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE conversation_agent_sessions SET native_session_id = 'oauth-session'
                     WHERE agent_id = 'session-1' AND conversation_id = ?1",
                    [&conversation.id],
                )
            })
            .unwrap();
            recorder = AcpEventRecorder::for_conversation(
                db.clone(),
                conversation.id,
                "session-1",
                turn.id,
                runner,
            );
        }
        let conversation_id = recorder.conversation_id.clone();
        let attempt_id = recorder.attempt_id.clone();
        let controls = Arc::new(AcpTurnControlBroker::new());
        controls.begin_attempt(&attempt_id);
        let agent_controls = controls.clone();
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
        let delayed_output = output_tx.clone();
        let (first_error_tx, first_error_rx) = oneshot::channel();
        let refresh_conflict = runner == "claude"
            && error
                .to_ascii_lowercase()
                .contains(CLAUDE_OAUTH_REFRESH_CONFLICT);
        let sends_quote = matches!(&update, Some(SessionUpdate::AgentMessageChunk(chunk))
            if matches!(&chunk.content, ContentBlock::Text(text)
                if text.text.contains(OAUTH_REFRESH_CONFLICT)));
        let error = error.to_string();
        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let mut prompt_times = Vec::new();
            let mut first_prompt = None;
            let mut new_count = 0;
            let mut first_error_tx = Some(first_error_tx);
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                    "session/new" => {
                        new_count += 1;
                        assert_eq!(
                            new_count, 1,
                            "retry must not create or fork another session"
                        );
                        json!(NewSessionResponse::new("oauth-session"))
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "oauth-session");
                        if let Some(first_prompt) = first_prompt.as_ref() {
                            assert_eq!(&request["params"], first_prompt);
                        } else {
                            first_prompt = Some(request["params"].clone());
                        }
                        prompt_times.push(tokio::time::Instant::now());
                        if prompt_times.len() <= failures || failures == 0 {
                            if let Some(update) = update.clone() {
                                send_json(
                                    &output_tx,
                                    json!({
                                        "jsonrpc": "2.0", "method": "session/update",
                                        "params": SessionNotification::new("oauth-session", update),
                                    }),
                                )
                                .await;
                                send_json(
                                    &output_tx,
                                    json!({
                                        "jsonrpc": "2.0", "method": "session/update",
                                        "params": SessionNotification::new("oauth-session",
                                            SessionUpdate::UsageUpdate(agent_client_protocol::schema::v1::UsageUpdate::new(10, 100))),
                                    }),
                                )
                                .await;
                            }
                        }
                        if prompt_times.len() <= failures {
                            send_json(&output_tx, json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32603, "message": error, "data": {"errorKind": "server_error"}},
                            })).await;
                            if let Some(sender) = first_error_tx.take() {
                                let _ = sender.send(());
                            }
                            continue;
                        }
                        if failures == 0 && update.is_some() {
                            json!(PromptResponse::new(StopReason::EndTurn))
                        } else {
                            send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": SessionNotification::new("oauth-session",
                                    SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                        ContentBlock::Text(TextContent::new("Work complete"))))),
                            }),
                        )
                        .await;
                            json!(PromptResponse::new(StopReason::EndTurn))
                        }
                    }
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(
                    &output_tx,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                )
                .await;
            }
            prompt_times
        });
        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".into(),
                agent_id: "test-agent".into(),
                status: "running".into(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();
        let process_for_stop = process.clone();
        let delayed_action = tokio::spawn(async move {
            if matches!(action, RetryTestAction::None) {
                return;
            }
            first_error_rx.await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            match action {
                RetryTestAction::None => unreachable!(),
                RetryTestAction::Interrupt => {
                    assert!(
                        agent_controls.request_interrupt(&attempt_id, AcpInterruptMode::Immediate)
                    );
                }
                RetryTestAction::Shutdown => process_for_stop.shutdown(),
                RetryTestAction::LateUpdate(update) => {
                    send_json(
                        &delayed_output,
                        json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": SessionNotification::new("oauth-session", *update),
                        }),
                    )
                    .await
                }
            }
        });
        let mut runtime = if conversation_lane {
            AcpTurnRuntime::for_conversation(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                controls,
            )
        } else {
            AcpTurnRuntime::new(recorder, Arc::new(AcpElicitationBroker::new()), controls)
        };
        runtime.retry_capacity = retry_capacity;
        let result = process
            .run_turn(
                runtime,
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Do the work",
                AcpTurnOptions::default(),
            )
            .await;
        process.shutdown();
        delayed_action.await.unwrap();
        if let Some(conversation_id) = conversation_id {
            let queue = crate::conversations::runtime::ConversationTurnQueue::new(db.clone());
            let session = queue.session(&conversation_id, "session-1").unwrap();
            let rejected = runner == "antigravity"
                && result
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains(MEDIA_WARNING));
            assert_eq!(
                session.native_session_id.as_deref(),
                (!rejected).then_some("oauth-session")
            );
            let turns = queue.list_for_conversation(&conversation_id, 100).unwrap();
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].status, "running");
            assert!(turns[0].error_message.is_none());
            assert_eq!(
                crate::conversations::ConversationManager::new(db.clone())
                    .get_messages(&conversation_id, 100, None)
                    .unwrap()
                    .len(),
                1
            );
        }
        let events = SessionManager::new(db)
            .list_events("session-1", None, 100)
            .unwrap();
        if failures > 0 && refresh_conflict {
            assert!(!events
                .iter()
                .any(|event| event.summary.contains("Failed to refresh OAuth")));
        } else if sends_quote && !conversation_lane {
            assert!(events
                .iter()
                .any(|event| event.payload["item_type"] == "agent_message"
                    && event.summary.contains(OAUTH_REFRESH_CONFLICT)));
        }
        (result, mock_agent.await.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn interruption_deadline_starts_after_tools_finish_and_is_deduplicated() {
        let broker = AcpTurnControlBroker::new();
        broker.begin_attempt("attempt");
        let mut receiver = broker.register("attempt");
        broker.observe_update(
            "attempt",
            &SessionUpdate::ToolCall(
                ToolCall::new("tool", "Run tests").status(ToolCallStatus::InProgress),
            ),
        );
        broker.request_interrupt("attempt", AcpInterruptMode::AfterTool);
        let monitor = broker.interruption_timed_out("attempt", std::time::Duration::from_secs(30));
        tokio::pin!(monitor);
        tokio::select! {
            result = &mut monitor => panic!("active tool must not be interrupted: {result}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(120)) => {},
        }
        assert!(
            !broker
                .interruption_timed_out("attempt", std::time::Duration::from_secs(30))
                .await
        );
        assert!(receiver.try_recv().is_err());
        broker.observe_update(
            "attempt",
            &SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "tool",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )),
        );
        receiver.recv().await.unwrap();
        let sent = tokio::time::Instant::now();
        assert!(monitor.await);
        assert_eq!(sent.elapsed(), std::time::Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledged_or_finished_attempts_do_not_trigger_forced_interruption() {
        for acknowledge in [false, true] {
            let broker = AcpTurnControlBroker::new();
            broker.begin_attempt("attempt");
            let mut receiver = broker.register("attempt");
            broker.request_interrupt("attempt", AcpInterruptMode::AfterTool);
            receiver.recv().await.unwrap();
            let monitor =
                broker.interruption_timed_out("attempt", std::time::Duration::from_secs(30));
            tokio::pin!(monitor);
            tokio::select! {
                result = &mut monitor => panic!("deadline fired early: {result}"),
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {},
            }
            if acknowledge {
                broker.acknowledge_interrupt("attempt");
            } else {
                broker.finish_attempt("attempt");
            }
            assert!(!monitor.await);
        }
    }

    #[test]
    fn queued_guidance_interrupts_after_the_active_tool_finishes() {
        let broker = AcpTurnControlBroker::new();
        broker.begin_attempt("attempt-1");
        let mut receiver = broker.register("attempt-1");
        broker.observe_update(
            "attempt-1",
            &SessionUpdate::ToolCall(
                ToolCall::new("tool-1", "Run tests").status(ToolCallStatus::InProgress),
            ),
        );

        assert!(broker.request_interrupt("attempt-1", AcpInterruptMode::AfterTool));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        broker.observe_update(
            "attempt-1",
            &SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "tool-1",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )),
        );
        assert_eq!(receiver.try_recv(), Ok(()));
        assert!(!broker.request_interrupt("attempt-1", AcpInterruptMode::Immediate));
    }

    #[test]
    fn immediate_interrupt_is_retained_until_the_turn_connects() {
        let broker = AcpTurnControlBroker::new();
        broker.begin_attempt("attempt-1");
        assert!(broker.request_interrupt("attempt-1", AcpInterruptMode::Immediate));
        let mut receiver = broker.register("attempt-1");
        assert_eq!(receiver.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn explicitly_shutting_down_an_idle_acp_process_closes_its_actor() {
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let initialize = requests.next_line().await.unwrap().unwrap();
            let initialize: Value = serde_json::from_str(&initialize).unwrap();
            assert_eq!(initialize["method"], "initialize");
            send_json(
                &output_tx,
                json!({
                    "jsonrpc": "2.0",
                    "id": initialize["id"],
                    "result": InitializeResponse::new(ProtocolVersion::V1),
                }),
            )
            .await;
            assert!(requests.next_line().await.unwrap().is_none());
        });
        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".into(),
                agent_id: "test-project".into(),
                status: "running".into(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();

        process.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(1), process.wait_for_exit())
            .await
            .expect("explicit shutdown should stop an idle ACP actor");
        assert!(!process.is_alive());
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn active_prompts_release_the_process_on_exit_or_shutdown() {
        for mode in ["eof", "final_reply", "shutdown"] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (recorder, _) = test_recorder(db);
            let controls = Arc::new(AcpTurnControlBroker::new());
            controls.begin_attempt(&recorder.attempt_id);
            let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
            let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
            let (prompt_tx, prompt_rx) = oneshot::channel();
            let mock = tokio::spawn(async move {
                let mut lines = BufReader::new(agent_input).lines();
                let mut prompt_tx = Some(prompt_tx);
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                        "session/new" => json!(NewSessionResponse::new("exit-session")),
                        "session/prompt" => {
                            prompt_tx.take().unwrap().send(()).unwrap();
                            if mode == "eof" {
                                break;
                            }
                            if mode == "shutdown" {
                                continue;
                            }
                            send_json(&output_tx, json!({
                                "jsonrpc":"2.0", "method":"session/update",
                                "params":SessionNotification::new("exit-session", SessionUpdate::AgentMessageChunk(
                                    ContentChunk::new(ContentBlock::Text(TextContent::new("Finished before exit")))
                                )),
                            })).await;
                            json!(PromptResponse::new(StopReason::EndTurn))
                        }
                        method => panic!("unexpected method: {method}"),
                    };
                    send_json(
                        &output_tx,
                        json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                    )
                    .await;
                    if request["method"] == "session/prompt" {
                        break;
                    }
                }
            });
            let process = AcpProcess::start(AttachedContainer {
                info: ContainerInfo {
                    container_id: "test-container".into(),
                    agent_id: "test-agent".into(),
                    status: "running".into(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            })
            .await
            .unwrap();
            let turn = process.run_turn(
                AcpTurnRuntime::new(recorder, Arc::new(AcpElicitationBroker::new()), controls),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Do the work",
                AcpTurnOptions::default(),
            );
            let stop = async {
                prompt_rx.await.unwrap();
                if mode == "shutdown" {
                    process.shutdown();
                }
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(turn, stop)
            })
            .await
            .expect("a disconnected or stopped prompt must release the process");
            match mode {
                "eof" => assert!(result.is_err()),
                "final_reply" => assert_eq!(result.unwrap().summary, "Finished before exit"),
                _ => assert!(result.unwrap().interrupted),
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), process.wait_for_exit())
                .await
                .unwrap();
            assert!(!process.is_alive());
            mock.await.unwrap();
        }
    }

    #[tokio::test]
    async fn acp_turn_sends_the_standard_cancel_notification() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let attempt_id = recorder.attempt_id.clone();
        let controls = Arc::new(AcpTurnControlBroker::new());
        controls.begin_attempt(&attempt_id);
        assert!(controls.request_interrupt(&attempt_id, AcpInterruptMode::Immediate));
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": InitializeResponse::new(ProtocolVersion::V1),
                            }),
                        )
                        .await;
                    }
                    "session/new" => {
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": NewSessionResponse::new("acp-session-cancel"),
                            }),
                        )
                        .await;
                    }
                    "session/prompt" => {
                        let line = requests.next_line().await.unwrap().unwrap();
                        let cancellation: Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(cancellation["method"], "session/cancel");
                        assert_eq!(cancellation["params"]["sessionId"], "acp-session-cancel");
                        assert!(cancellation.get("id").is_none());
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": PromptResponse::new(StopReason::Cancelled),
                            }),
                        )
                        .await;
                        break;
                    }
                    other => panic!("unexpected ACP method: {other}"),
                }
            }
        });

        let result = run_turn(
            AttachedContainer {
                info: ContainerInfo {
                    container_id: "test-container".to_string(),
                    agent_id: "test-attempt".to_string(),
                    status: "running".to_string(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            },
            AcpTurnRuntime::new(recorder, Arc::new(AcpElicitationBroker::new()), controls),
            AcpSessionStart::New,
            Path::new("/workspace"),
            "Do the work",
            AcpTurnOptions::default(),
        )
        .await
        .unwrap();

        assert!(result.interrupted);
        assert_eq!(result.stop_reason, "cancelled");
        assert_eq!(
            SessionManager::new(db)
                .get_attempt(&attempt_id)
                .unwrap()
                .native_session_id
                .as_deref(),
            Some("acp-session-cancel")
        );
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_turn_uses_the_standard_handshake_and_prompt() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap();
                let response = match method {
                    "initialize" => {
                        assert!(
                            request["params"]["clientCapabilities"]["elicitation"]["form"]
                                .is_object()
                        );
                        let mut result =
                            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1))
                                .unwrap();
                        result["agentCapabilities"] = json!({
                            "promptCapabilities": { "image": true }
                        });
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result,
                        })
                    }
                    "session/new" => {
                        assert_eq!(request["params"]["mcpServers"][0]["name"], "github");
                        assert_eq!(
                            request["params"]["mcpServers"][0]["command"],
                            "/opt/xpressclaw/mcp-github.mjs"
                        );
                        assert_eq!(
                            request["params"]["additionalDirectories"],
                            json!(["/opt/xpressclaw/presentation-runtime"])
                        );
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": NewSessionResponse::new("acp-session-1").config_options(vec![
                                SessionConfigOption::select(
                                    "model",
                                    "Model",
                                    "model-default",
                                    vec![
                                        SessionConfigSelectOption::new("model-default", "Default"),
                                        SessionConfigSelectOption::new("model-test", "Test Model"),
                                    ],
                                ).category(SessionConfigOptionCategory::Model),
                                SessionConfigOption::boolean(
                                    "use_fast_tools",
                                    "Use fast tools",
                                    false,
                                ),
                            ]).modes(SessionModeState::new(
                                "plan",
                                vec![
                                    SessionMode::new("plan", "Plan"),
                                    SessionMode::new("build", "Build"),
                                ],
                            )),
                        })
                    }
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["sessionId"], "acp-session-1");
                        let config_options = match request["params"]["configId"].as_str().unwrap() {
                            "model" => {
                                assert_eq!(request["params"]["value"], "model-test");
                                vec![
                                    SessionConfigOption::select(
                                        "analysis_depth",
                                        "Analysis depth",
                                        "shallow",
                                        vec![
                                            SessionConfigSelectOption::new("shallow", "Shallow"),
                                            SessionConfigSelectOption::new("deep", "Deep"),
                                        ],
                                    ),
                                    SessionConfigOption::boolean(
                                        "use_fast_tools",
                                        "Use fast tools",
                                        false,
                                    ),
                                ]
                            }
                            "analysis_depth" => {
                                assert_eq!(request["params"]["value"], "deep");
                                vec![]
                            }
                            "use_fast_tools" => {
                                assert_eq!(request["params"]["type"], "boolean");
                                assert_eq!(request["params"]["value"], true);
                                vec![]
                            }
                            other => panic!("unexpected config option: {other}"),
                        };
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": SetSessionConfigOptionResponse::new(config_options),
                        })
                    }
                    "session/set_mode" => {
                        assert_eq!(request["params"]["sessionId"], "acp-session-1");
                        assert_eq!(request["params"]["modeId"], "build");
                        json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "acp-session-1");
                        assert_eq!(request["params"]["prompt"][0]["text"], "Do the work");
                        assert_eq!(request["params"]["prompt"][1]["type"], "image");
                        assert_eq!(request["params"]["prompt"][1]["mimeType"], "image/png");
                        assert_eq!(
                            request["params"]["prompt"][1]["data"],
                            STANDARD.encode(b"image bytes")
                        );
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": SessionNotification::new(
                                    "acp-session-1",
                                    SessionUpdate::AvailableCommandsUpdate(
                                        AvailableCommandsUpdate::new(vec![
                                            AvailableCommand::new("loop", "Keep working toward a goal"),
                                        ]),
                                    ),
                                ),
                            }),
                        )
                        .await;
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": SessionNotification::new(
                                    "acp-session-1",
                                    SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                        ContentBlock::Text(TextContent::new("Work complete")),
                                    )),
                                ),
                            }),
                        )
                        .await;
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": PromptResponse::new(StopReason::EndTurn).usage(agent_client_protocol::schema::v1::Usage::new(1234, 1000, 234)),
                        })
                    }
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(&output_tx, response).await;
                if method == "session/prompt" {
                    break;
                }
            }
        });

        let attached = AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".to_string(),
                agent_id: "test-attempt".to_string(),
                status: "running".to_string(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        };
        let result = run_turn(
            attached,
            AcpTurnRuntime::new(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                Arc::new(AcpTurnControlBroker::new()),
            ),
            AcpSessionStart::New,
            Path::new("/workspace"),
            "Do the work",
            AcpTurnOptions {
                model: None,
                session_config: [
                    // The current model does not expose analysis depth, but
                    // choosing the stored model does. It must be retried,
                    // while stale effort remains safe to skip.
                    ("analysis_depth".into(), json!("deep")),
                    ("effort".into(), json!("low")),
                    ("model".into(), json!("Test Model")),
                    ("mode".into(), json!("build")),
                    ("use_fast_tools".into(), json!(true)),
                ]
                .into_iter()
                .collect(),
                optional_session_config_ids: [
                    "analysis_depth".into(),
                    "effort".into(),
                    "model".into(),
                ]
                .into_iter()
                .collect(),
                mcp_servers: vec![McpServer::Stdio(
                    McpServerStdio::new("github", "/opt/xpressclaw/mcp-github.mjs")
                        .env(vec![EnvVariable::new("GH_REPO", "owner/repo")]),
                )],
                additional_directories: vec![PathBuf::from("/opt/xpressclaw/presentation-runtime")],
                mcp_signature: None,
                image_attachments: vec![PromptImageAttachment {
                    name: "screen.png".into(),
                    mime_type: "image/png".into(),
                    data: b"image bytes".to_vec(),
                }],
            },
        )
        .await
        .unwrap();

        assert_eq!(result.session_id, "acp-session-1");
        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(result.summary, "Work complete");
        let usage = DashboardManager::new(db.clone())
            .snapshot(
                &crate::dashboard::DashboardFilter {
                    project_id: None,
                    range: crate::dashboard::DashboardRange::Hour,
                },
                20,
            )
            .unwrap()
            .token_usage;
        assert_eq!(usage.total_tokens, Some(1234));
        assert_eq!(usage.reported_responses, 1);
        let events = SessionManager::new(db)
            .list_events("session-1", None, 20)
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "session_config_options"));
        assert!(events
            .iter()
            .any(|event| event.summary == "Set Model to model-test"));
        assert!(events
            .iter()
            .any(|event| event.summary == "Set Analysis depth to deep"));
        assert!(!events
            .iter()
            .any(|event| event.summary.starts_with("Set Effort")));
        assert!(events
            .iter()
            .any(|event| event.summary == "Set Use fast tools to true"));
        assert!(events
            .iter()
            .any(|event| event.summary == "Switched to build mode"));
        assert!(events
            .iter()
            .any(|event| event.event_type == "available_commands"));
        mock_agent.await.unwrap();
    }

    fn dynamic_controls(model: &str) -> Vec<SessionConfigOption> {
        let levels = if model == "plain" {
            vec!["off"]
        } else {
            vec!["high", "max"]
        };
        vec![
            SessionConfigOption::select(
                "z_model",
                "Model",
                model.to_string(),
                vec![
                    SessionConfigSelectOption::new("reasoner", "Reasoner"),
                    SessionConfigSelectOption::new("plain", "Plain"),
                    SessionConfigSelectOption::new("broken", "Broken"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "a_effort",
                "Thinking",
                levels[0],
                levels
                    .into_iter()
                    .map(|level| SessionConfigSelectOption::new(level, level))
                    .collect::<Vec<_>>(),
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ]
    }

    #[tokio::test]
    async fn empty_config_responses_accept_response_late_schemas() {
        for after_grace in [true, false] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (recorder, task_id) = test_recorder(db.clone());
            let attempt_id = recorder.attempt_id.clone();
            let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
            let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
            let (response_sent, received_response) = oneshot::channel();
            let (release_update, update_released) = oneshot::channel();
            let mock_agent = tokio::spawn(async move {
                let mut requests = BufReader::new(agent_input).lines();
                let mut response_sent = Some(response_sent);
                let mut update_released = Some(update_released);
                while let Some(line) = requests.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                        "session/new" => {
                            let mut options = dynamic_controls("reasoner");
                            options[0].category = Some(SessionConfigOptionCategory::ModelConfig);
                            options.push(
                                SessionConfigOption::boolean("fast", "Fast", true)
                                    .category(SessionConfigOptionCategory::ModelConfig),
                            );
                            options.push(SessionConfigOption::boolean("safe", "Safe", true));
                            json!(NewSessionResponse::new("late-session")
                                .config_options(options)
                                .modes(SessionModeState::new(
                                    "high",
                                    vec![
                                        SessionMode::new("high", "High"),
                                        SessionMode::new("max", "Max")
                                    ]
                                )))
                        }
                        "session/prompt" => json!(PromptResponse::new(StopReason::EndTurn)),
                        "session/set_config_option" => {
                            assert_eq!(request["params"]["configId"], "z_model");
                            assert_eq!(request["params"]["value"], "plain");
                            send_json(&output_tx, json!({ "jsonrpc":"2.0", "id":request["id"], "result":SetSessionConfigOptionResponse::new(vec![]) })).await;
                            response_sent.take().unwrap().send(()).unwrap();
                            update_released.take().unwrap().await.unwrap();
                            send_json(&output_tx, json!({ "jsonrpc":"2.0", "method":"session/update", "params": {
                                "sessionId":"late-session", "update": { "sessionUpdate":"config_option_update", "configOptions":dynamic_controls("plain") }
                            }})).await;
                            continue;
                        }
                        other => panic!("unexpected ACP method: {other}"),
                    };
                    send_json(
                        &output_tx,
                        json!({ "jsonrpc":"2.0", "id":request["id"], "result":result }),
                    )
                    .await;
                }
            });
            let process = AcpProcess::start(AttachedContainer {
                info: ContainerInfo {
                    container_id: "late-container".into(),
                    agent_id: "session-1".into(),
                    status: "running".into(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            })
            .await
            .unwrap();
            process
                .run_turn(
                    AcpTurnRuntime::new(
                        recorder.clone(),
                        Arc::new(AcpElicitationBroker::new()),
                        Arc::new(AcpTurnControlBroker::new()),
                    ),
                    AcpSessionStart::New,
                    Path::new("/workspace"),
                    "Initialize",
                    AcpTurnOptions::default(),
                )
                .await
                .unwrap();
            // A second task can have continued the same native conversation.
            // The explicit edit must bind later idle observations back to its
            // own task, not the process's most recently finished prompt.
            let (other_recorder, other_task) = test_recorder(db.clone());
            process
                .run_turn(
                    AcpTurnRuntime::new(
                        other_recorder,
                        Arc::new(AcpElicitationBroker::new()),
                        Arc::new(AcpTurnControlBroker::new()),
                    ),
                    AcpSessionStart::Resume("late-session".into()),
                    Path::new("/workspace"),
                    "Other task",
                    AcpTurnOptions::default(),
                )
                .await
                .unwrap();
            let mut change = tokio::spawn({
                let process = process.clone();
                async move {
                    process
                        .configure_with_recorder(
                            "late-session",
                            Some(("z_model".into(), json!("plain"))),
                            Some(recorder),
                        )
                        .await
                }
            });
            received_response.await.unwrap();
            if after_grace {
                let controls = (&mut change).await.unwrap().unwrap();
                assert!(!controls
                    .config_options
                    .iter()
                    .any(is_model_dependent_option));
                assert!(
                    controls.config_options.iter().any(is_model_option),
                    "the model selector itself must remain available"
                );
                assert!(controls
                    .config_options
                    .iter()
                    .any(|option| option.id.to_string() == "safe"));
                assert!(
                    controls.modes.is_none(),
                    "old mirrored reasoning modes must also disappear"
                );
                let before_late = SessionManager::new(db.clone())
                    .task_control_event(
                        &task_id,
                        "session-1",
                        "codex",
                        "late-session",
                        "session_config_options",
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    before_late.payload["config_options"],
                    json!(controls.config_options),
                    "the conservative reply is durable before the late update"
                );
                release_update.send(()).unwrap();
                // The late notification is cached while idle; a subsequent
                // picker read must expose it, not the conservative fallback.
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    loop {
                        let controls = process.configure("late-session", None).await.unwrap();
                        if controls.config_options.iter().any(is_reasoning_option) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            } else {
                assert!(
                    tokio::time::timeout(CONFIG_UPDATE_GRACE / 4, &mut change)
                        .await
                        .is_err(),
                    "an empty response alone must not return stale reasoning controls"
                );
                release_update.send(()).unwrap();
                let controls = change.await.unwrap().unwrap();
                let effort = controls
                    .config_options
                    .iter()
                    .find(|option| is_reasoning_option(option))
                    .unwrap();
                assert!(resolve_config_value(effort, &json!("off")).is_ok());
                assert!(resolve_config_value(effort, &json!("high")).is_err());
            }
            let sessions = SessionManager::new(db.clone());
            let before_get = sessions
                .task_control_event(
                    &task_id,
                    "session-1",
                    "codex",
                    "late-session",
                    "session_config_options",
                )
                .unwrap()
                .unwrap();
            let controls = process.configure("late-session", None).await.unwrap();
            let after_get = sessions
                .task_control_event(
                    &task_id,
                    "session-1",
                    "codex",
                    "late-session",
                    "session_config_options",
                )
                .unwrap()
                .unwrap();
            assert_eq!(before_get.id, after_get.id, "GET stays read-only");
            let effort = controls
                .config_options
                .iter()
                .find(|option| is_reasoning_option(option))
                .unwrap();
            assert!(resolve_config_value(effort, &json!("off")).is_ok());
            process.shutdown();
            tokio::time::timeout(std::time::Duration::from_secs(1), process.wait_for_exit())
                .await
                .unwrap();
            assert!(!process.is_alive());
            assert!(process.configure("late-session", None).await.is_err());
            // Once disconnected, HTTP GET uses this durable lookup, not the
            // live cache. Merely displaying a late schema must not lose it.
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE work_attempts SET runner='codex',status='completed' WHERE id=?1",
                    [&attempt_id],
                )
            })
            .unwrap();
            let sessions = SessionManager::new(db.clone());
            let owner = sessions
                .task_control_attempt(&task_id, "session-1", "codex", false)
                .unwrap()
                .unwrap();
            let cached = sessions
                .task_control_event(
                    &task_id,
                    "session-1",
                    "codex",
                    owner.native_session_id.as_deref().unwrap(),
                    "session_config_options",
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                cached.payload["config_options"],
                json!(controls.config_options),
                "late schema must survive disconnect (after_grace={after_grace})"
            );
            assert_eq!(cached.payload["modes"], json!(controls.modes));
            assert_eq!(cached.attempt_id.as_deref(), Some(attempt_id.as_str()));
            assert_eq!(cached.payload["native_session_id"], "late-session");
            let other = sessions
                .task_control_event(
                    &other_task,
                    "session-1",
                    "codex",
                    "late-session",
                    "session_config_options",
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                other.payload["config_options"][0]["currentValue"], "reasoner",
                "idle edits must not be attributed to a different task"
            );
            tokio::time::timeout(std::time::Duration::from_secs(1), mock_agent)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn unconfirmed_model_schemas_do_not_send_stale_optional_controls() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db);
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap();
                let result = match method {
                    "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                    "session/new" => json!(NewSessionResponse::new("unconfirmed-session")
                        .config_options(dynamic_controls("reasoner"))
                        .modes(SessionModeState::new(
                            "high",
                            vec![
                                SessionMode::new("high", "High"),
                                SessionMode::new("max", "Max")
                            ]
                        ))),
                    "session/set_config_option" => {
                        assert_eq!(
                            request["params"]["configId"], "z_model",
                            "stale reasoning must not be sent without a new schema"
                        );
                        assert_eq!(request["params"]["value"], "plain");
                        json!(SetSessionConfigOptionResponse::new(vec![]))
                    }
                    "session/prompt" => json!(PromptResponse::new(StopReason::EndTurn)),
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(
                    &output_tx,
                    json!({ "jsonrpc":"2.0", "id":request["id"], "result":result }),
                )
                .await;
                if method == "session/prompt" {
                    break;
                }
            }
        });
        run_turn(
            AttachedContainer {
                info: ContainerInfo {
                    container_id: "unconfirmed-container".into(),
                    agent_id: "session-1".into(),
                    status: "running".into(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            },
            AcpTurnRuntime::new(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                Arc::new(AcpTurnControlBroker::new()),
            ),
            AcpSessionStart::New,
            Path::new("/workspace"),
            "Use the new model defaults",
            AcpTurnOptions {
                model: Some("plain".into()),
                session_config: [
                    ("a_effort".into(), json!("high")),
                    ("mode".into(), json!("high")),
                ]
                .into(),
                optional_session_config_ids: HashSet::from(["a_effort".into(), "mode".into()]),
                ..AcpTurnOptions::default()
            },
        )
        .await
        .unwrap();
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn categoryless_reasoning_preferences_follow_model_capabilities() {
        fn controls(model: &str, reasoning_id: &str) -> Vec<SessionConfigOption> {
            let mut options = dynamic_controls(model);
            options[1].id = reasoning_id.to_string().into();
            options[1].category = None;
            options
        }
        for reasoning_id in ["reasoning_effort", "thought_level", "thinking_level"] {
            // A prompt-free picker edit may already have selected the model.
            // Old optional defaults must still yield on the following turn.
            for (optional, initial_model) in [
                (true, "reasoner"),
                (false, "reasoner"),
                (true, "plain"),
                (false, "plain"),
            ] {
                let db = Arc::new(Database::open_memory().unwrap());
                let (recorder, _) = test_recorder(db.clone());
                let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
                let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
                let mock_agent = tokio::spawn(async move {
                    let mut requests = BufReader::new(agent_input).lines();
                    let mut model_requests = 0;
                    let mut prompts = 0;
                    while let Some(line) = requests.next_line().await.unwrap() {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let method = request["method"].as_str().unwrap();
                        let result = match method {
                            "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                            "session/new" => json!(NewSessionResponse::new("categoryless-session")
                                .config_options(controls(initial_model, reasoning_id))
                                .modes(if initial_model == "plain" {
                                    SessionModeState::new(
                                        "off",
                                        vec![SessionMode::new("off", "Off")],
                                    )
                                } else {
                                    SessionModeState::new(
                                        "high",
                                        vec![
                                            SessionMode::new("high", "High"),
                                            SessionMode::new("max", "Max"),
                                        ],
                                    )
                                })),
                            "session/set_config_option" => {
                                model_requests += 1;
                                assert_eq!(request["params"]["configId"], "z_model");
                                assert_eq!(request["params"]["value"], "plain");
                                json!(SetSessionConfigOptionResponse::new(controls(
                                    "plain",
                                    reasoning_id
                                )))
                            }
                            "session/prompt" => {
                                prompts += 1;
                                json!(PromptResponse::new(StopReason::EndTurn))
                            }
                            other => panic!("unexpected ACP method: {other}"),
                        };
                        send_json(
                            &output_tx,
                            json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }),
                        )
                        .await;
                        if method == "session/prompt" {
                            break;
                        }
                    }
                    assert_eq!(model_requests, 1);
                    assert_eq!(prompts, usize::from(optional));
                });
                let result = run_turn(
                    AttachedContainer {
                        info: ContainerInfo {
                            container_id: "categoryless-container".into(),
                            agent_id: "session-1".into(),
                            status: "running".into(),
                            host_port: None,
                        },
                        input: Box::pin(client_input),
                        output: Box::pin(ReceiverStream::new(output_rx)),
                    },
                    AcpTurnRuntime::new(
                        recorder,
                        Arc::new(AcpElicitationBroker::new()),
                        Arc::new(AcpTurnControlBroker::new()),
                    ),
                    AcpSessionStart::New,
                    Path::new("/workspace"),
                    "Switch to plain model",
                    AcpTurnOptions {
                        session_config: [
                            ("z_model".into(), json!("plain")),
                            (reasoning_id.into(), json!("high")),
                        ]
                        .into(),
                        optional_session_config_ids: if optional {
                            HashSet::from([reasoning_id.into()])
                        } else {
                            HashSet::new()
                        },
                        ..AcpTurnOptions::default()
                    },
                )
                .await;
                if optional {
                    result.unwrap();
                    let events = SessionManager::new(db)
                        .list_events("session-1", None, 20)
                        .unwrap();
                    let snapshot = events
                        .iter()
                        .rev()
                        .find(|event| event.event_type == "session_config_options")
                        .unwrap();
                    assert_eq!(snapshot.payload["modes"]["currentModeId"], "off");
                    assert_eq!(
                        snapshot.payload["modes"]["availableModes"]
                            .as_array()
                            .unwrap()
                            .len(),
                        1
                    );
                } else {
                    assert!(result
                        .unwrap_err()
                        .to_string()
                        .contains("does not offer value 'high'"));
                }
                mock_agent.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn picker_model_supersedes_missing_or_broken_runner_defaults() {
        for (default_model, picker_model, valid_choice) in [
            ("removed-from-catalog", "reasoner", true),
            ("broken", "reasoner", true),
            ("broken", "invalid-explicit-choice", false),
        ] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (recorder, _) = test_recorder(db);
            let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
            let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
            let mock_agent = tokio::spawn(async move {
                let mut requests = BufReader::new(agent_input).lines();
                let mut model_requests = 0;
                let mut prompts = 0;
                while let Some(line) = requests.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let method = request["method"].as_str().unwrap();
                    let result = match method {
                        "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                        "session/new" => json!(NewSessionResponse::new("override-session")
                            .config_options(dynamic_controls("plain"))),
                        "session/set_config_option" => {
                            model_requests += 1;
                            assert_eq!(request["params"]["configId"], "z_model");
                            assert_eq!(
                                request["params"]["value"], "reasoner",
                                "must never try the runner default first"
                            );
                            json!(SetSessionConfigOptionResponse::new(dynamic_controls(
                                "reasoner"
                            )))
                        }
                        "session/prompt" => {
                            prompts += 1;
                            json!(PromptResponse::new(StopReason::EndTurn))
                        }
                        other => panic!("unexpected ACP method: {other}"),
                    };
                    send_json(
                        &output_tx,
                        json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }),
                    )
                    .await;
                    if method == "session/prompt" {
                        break;
                    }
                }
                assert_eq!(model_requests, usize::from(valid_choice));
                assert_eq!(prompts, usize::from(valid_choice));
            });
            let result = run_turn(
                AttachedContainer {
                    info: ContainerInfo {
                        container_id: "override-container".into(),
                        agent_id: "session-1".into(),
                        status: "running".into(),
                        host_port: None,
                    },
                    input: Box::pin(client_input),
                    output: Box::pin(ReceiverStream::new(output_rx)),
                },
                AcpTurnRuntime::new(
                    recorder,
                    Arc::new(AcpElicitationBroker::new()),
                    Arc::new(AcpTurnControlBroker::new()),
                ),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Use picker model",
                AcpTurnOptions {
                    model: Some(default_model.into()),
                    session_config: [("z_model".into(), json!(picker_model))].into(),
                    ..AcpTurnOptions::default()
                },
            )
            .await;
            if valid_choice {
                result.unwrap();
            } else {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("invalid-explicit-choice"));
            }
            mock_agent.await.unwrap();
        }
    }

    #[tokio::test]
    async fn config_notifications_persist_complete_cached_mode_catalogs() {
        for mode_case in ["independent", "mirrored", "removed"] {
            let db = Arc::new(Database::open_memory().unwrap());
            let (recorder, task_id) = test_recorder(db.clone());
            let attempt_id = recorder.attempt_id.clone();
            let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
            let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
            let mock_agent = tokio::spawn(async move {
                let mut requests = BufReader::new(agent_input).lines();
                while let Some(line) = requests.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let method = request["method"].as_str().unwrap();
                    let result = match method {
                        "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                        "session/new" => json!(NewSessionResponse::new("mode-cache-session")
                            .config_options(dynamic_controls("reasoner"))
                            .modes(if mode_case == "independent" {
                                SessionModeState::new(
                                    "plan",
                                    vec![
                                        SessionMode::new("plan", "Plan"),
                                        SessionMode::new("build", "Build"),
                                    ],
                                )
                            } else {
                                SessionModeState::new(
                                    "high",
                                    vec![
                                        SessionMode::new("high", "High"),
                                        SessionMode::new("max", "Max"),
                                    ],
                                )
                            })),
                        "session/prompt" => {
                            let mut options = dynamic_controls("plain");
                            if mode_case == "removed" {
                                options.retain(is_model_option);
                            }
                            // This delta has NO mode catalog. The recorder must
                            // use the synchronized connection cache, not null or
                            // an independently reconstructed older mode catalog.
                            send_json(&output_tx, json!({"jsonrpc":"2.0","method":"session/update","params":{
                                "sessionId":"mode-cache-session","update":{"sessionUpdate":"config_option_update","configOptions":options}
                            }})).await;
                            json!(PromptResponse::new(StopReason::EndTurn))
                        }
                        other => panic!("unexpected ACP request: {other}"),
                    };
                    send_json(
                        &output_tx,
                        json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                    )
                    .await;
                    if method == "session/prompt" {
                        break;
                    }
                }
            });
            run_turn(
                AttachedContainer {
                    info: ContainerInfo {
                        container_id: "mode-cache-container".into(),
                        agent_id: "session-1".into(),
                        status: "running".into(),
                        host_port: None,
                    },
                    input: Box::pin(client_input),
                    output: Box::pin(ReceiverStream::new(output_rx)),
                },
                AcpTurnRuntime::new(
                    recorder,
                    Arc::new(AcpElicitationBroker::new()),
                    Arc::new(AcpTurnControlBroker::new()),
                ),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Update controls",
                AcpTurnOptions::default(),
            )
            .await
            .unwrap();
            mock_agent.await.unwrap();
            let sessions = SessionManager::new(db.clone());
            // Exercise the same durable selection used by busy/disconnected
            // HTTP reads, rather than inspecting the in-memory cache alone.
            for status in ["running", "completed"] {
                db.with_conn(|conn| {
                    conn.execute(
                        "UPDATE work_attempts SET runner='codex',status=?1 WHERE id=?2",
                        [status, attempt_id.as_str()],
                    )
                })
                .unwrap();
                let target = sessions
                    .task_control_attempt(&task_id, "session-1", "codex", status == "running")
                    .unwrap()
                    .unwrap();
                let event = sessions
                    .task_control_event(
                        &task_id,
                        "session-1",
                        "codex",
                        target.native_session_id.as_deref().unwrap(),
                        "session_config_options",
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(event.payload["config_options"][0]["currentValue"], "plain");
                match mode_case {
                    "independent" => {
                        assert_eq!(event.payload["modes"]["currentModeId"], "plan");
                        assert_eq!(
                            event.payload["modes"]["availableModes"]
                                .as_array()
                                .unwrap()
                                .len(),
                            2
                        );
                        assert_eq!(event.payload["modes"]["availableModes"][1]["id"], "build");
                    }
                    "mirrored" => {
                        assert_eq!(event.payload["modes"]["currentModeId"], "off");
                        assert_eq!(
                            event.payload["modes"]["availableModes"]
                                .as_array()
                                .unwrap()
                                .len(),
                            1
                        );
                    }
                    _ => assert!(
                        event.payload["modes"].is_null(),
                        "do not resurrect a removed reasoning alias"
                    ),
                }
            }
        }
    }

    #[tokio::test]
    async fn model_controls_refresh_without_prompts_and_recover_from_failures() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let mut prompts = 0;
            let mut model = "reasoner".to_string();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => json!(InitializeResponse::new(ProtocolVersion::V1)),
                    "session/new" => json!(NewSessionResponse::new("dynamic-session")
                        .config_options(dynamic_controls(&model))
                        .modes(SessionModeState::new(
                            "high",
                            vec![
                                SessionMode::new("high", "Thinking: high"),
                                SessionMode::new("max", "Thinking: max")
                            ]
                        ))),
                    "session/set_config_option" => {
                        // The opaque model ID sorts AFTER effort: model must
                        // still be applied first. Invalid old effort is never sent.
                        assert_eq!(request["params"]["configId"], "z_model");
                        let selected = request["params"]["value"].as_str().unwrap();
                        if selected == "broken" {
                            send_json(
                                &output_tx,
                                json!({ "jsonrpc": "2.0", "id": id,
                                    "error": { "code": -32602, "message": "Backend unavailable" }
                                }),
                            )
                            .await;
                            continue;
                        }
                        model = selected.to_string();
                        if model == "plain" {
                            // Some adapters only publish the new schema
                            // in a notification, with an empty response.
                            send_json(&output_tx, json!({ "jsonrpc": "2.0", "method": "session/update",
                                        "params": { "sessionId": "dynamic-session", "update": {
                                            "sessionUpdate": "config_option_update", "configOptions": dynamic_controls(&model)
                                        }}
                                    })).await;
                            json!(SetSessionConfigOptionResponse::new(vec![]))
                        } else {
                            json!(SetSessionConfigOptionResponse::new(dynamic_controls(
                                &model
                            )))
                        }
                    }
                    "session/prompt" => {
                        prompts += 1;
                        if prompts == 2 {
                            assert_eq!(model, "plain");
                            send_json(
                                &output_tx,
                                json!({ "jsonrpc": "2.0", "id": id,
                                    "error": { "code": -32603, "message": "Provider failed" }
                                }),
                            )
                            .await;
                            continue;
                        }
                        json!(PromptResponse::new(StopReason::EndTurn))
                    }
                    other => panic!("unexpected ACP request: {other}"),
                };
                send_json(
                    &output_tx,
                    json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )
                .await;
                if prompts == 3 {
                    break;
                }
            }
            assert_eq!(prompts, 3);
        });
        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "dynamic-container".into(),
                agent_id: "session-1".into(),
                status: "running".into(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();
        let runtime = || {
            let (recorder, _) = test_recorder(db.clone());
            AcpTurnRuntime::new(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                Arc::new(AcpTurnControlBroker::new()),
            )
        };
        process
            .run_turn(
                runtime(),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "First",
                AcpTurnOptions::default(),
            )
            .await
            .unwrap();
        let busy = process.operation.lock().await;
        assert!(process
            .configure("dynamic-session", None)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("busy"));
        drop(busy);
        assert!(process.configure("wrong-session", None).await.is_err());
        let controls = process
            .configure("dynamic-session", Some(("z_model".into(), json!("plain"))))
            .await
            .unwrap();
        let legacy_modes = controls.modes.as_ref().unwrap();
        assert_eq!(legacy_modes.current_mode_id.to_string(), "off");
        assert_eq!(legacy_modes.available_modes.len(), 1);
        assert!(resolve_config_value(&controls.config_options[1], &json!("off")).is_ok());
        assert!(resolve_config_value(&controls.config_options[1], &json!("high")).is_err());
        assert!(process
            .configure("dynamic-session", Some(("a_effort".into(), json!("high"))))
            .await
            .is_err());
        assert!(process
            .configure("dynamic-session", Some(("z_model".into(), json!("broken"))))
            .await
            .is_err());
        assert!(process.is_alive());
        process
            .configure(
                "dynamic-session",
                Some(("z_model".into(), json!("reasoner"))),
            )
            .await
            .unwrap();
        let controls = process.configure("dynamic-session", None).await.unwrap();
        assert!(resolve_config_value(&controls.config_options[1], &json!("max")).is_ok());
        // Preserve explicit configuration requirements from workflows/messages:
        // only stale stored preferences may yield to a new model's defaults.
        let explicit_error = process
            .run_turn(
                runtime(),
                AcpSessionStart::Resume("dynamic-session".into()),
                Path::new("/workspace"),
                "Invalid explicit effort",
                AcpTurnOptions {
                    session_config: [
                        ("z_model".into(), json!("plain")),
                        ("a_effort".into(), json!("high")),
                    ]
                    .into_iter()
                    .collect(),
                    ..AcpTurnOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(explicit_error
            .to_string()
            .contains("does not offer value 'high'"));
        process
            .configure(
                "dynamic-session",
                Some(("z_model".into(), json!("reasoner"))),
            )
            .await
            .unwrap();
        let result = process
            .run_turn(
                runtime(),
                AcpSessionStart::Resume("dynamic-session".into()),
                Path::new("/workspace"),
                "Fails",
                AcpTurnOptions {
                    session_config: [
                        ("a_effort".into(), json!("high")),
                        ("mode".into(), json!("high")),
                        ("z_model".into(), json!("plain")),
                    ]
                    .into_iter()
                    .collect(),
                    optional_session_config_ids: HashSet::from(["a_effort".into(), "mode".into()]),
                    ..AcpTurnOptions::default()
                },
            )
            .await;
        assert!(result.is_err());
        assert!(process.is_alive());
        // A failed provider prompt must not force a sacrificial message before
        // switching back to a reasoning model.
        process
            .configure(
                "dynamic-session",
                Some(("z_model".into(), json!("reasoner"))),
            )
            .await
            .unwrap();
        process
            .run_turn(
                runtime(),
                AcpSessionStart::Resume("dynamic-session".into()),
                Path::new("/workspace"),
                "Recovered",
                AcpTurnOptions::default(),
            )
            .await
            .unwrap();
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_process_reuses_its_connection_and_live_session_across_turns() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (first_recorder, _) = test_recorder(db.clone());
        let (second_recorder, _) = test_recorder(db);
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let mut initialize_count = 0;
            let mut new_count = 0;
            let mut prompt_count = 0;
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        initialize_count += 1;
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": InitializeResponse::new(ProtocolVersion::V1),
                            }),
                        )
                        .await;
                    }
                    "session/new" => {
                        new_count += 1;
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": NewSessionResponse::new("shared-session"),
                            }),
                        )
                        .await;
                    }
                    "session/prompt" => {
                        prompt_count += 1;
                        assert_eq!(request["params"]["sessionId"], "shared-session");
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": PromptResponse::new(StopReason::EndTurn),
                            }),
                        )
                        .await;
                        if prompt_count == 2 {
                            break;
                        }
                    }
                    other => panic!("unexpected ACP method between turns: {other}"),
                }
            }
            assert_eq!(initialize_count, 1);
            assert_eq!(new_count, 1);
            assert_eq!(prompt_count, 2);
        });

        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".to_string(),
                agent_id: "test-project".to_string(),
                status: "running".to_string(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();
        let broker = Arc::new(AcpElicitationBroker::new());
        let controls = Arc::new(AcpTurnControlBroker::new());
        let first = process
            .run_turn(
                AcpTurnRuntime::new(first_recorder, broker.clone(), controls.clone()),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "First prompt",
                AcpTurnOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(first.session_id, "shared-session");
        assert!(process.is_alive());

        let second = process
            .run_turn(
                AcpTurnRuntime::new(second_recorder, broker.clone(), controls.clone()),
                AcpSessionStart::Resume(first.session_id.clone()),
                Path::new("/workspace"),
                "Second prompt",
                AcpTurnOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(second.session_id, "shared-session");
        mock_agent.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), process.wait_for_exit())
            .await
            .expect("ACP process should observe the closed container stream");
        assert!(!process.is_alive());
    }

    #[tokio::test]
    async fn out_of_band_mcp_and_additional_directory_changes_reload_a_live_session() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (first_recorder, _) = test_recorder(db.clone());
        let (second_recorder, _) = test_recorder(db.clone());
        let (third_recorder, _) = test_recorder(db);
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let mut prompt_count = 0;
            let mut resume_count = 0;
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        let mut result =
                            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1))
                                .unwrap();
                        result["agentCapabilities"] = json!({
                            "sessionCapabilities": { "resume": {} }
                        });
                        send_json(
                            &output_tx,
                            json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                        )
                        .await;
                    }
                    "session/new" => {
                        let mcp_servers = &request["params"]["mcpServers"];
                        assert!(
                            mcp_servers.is_null()
                                || mcp_servers.as_array().is_some_and(Vec::is_empty)
                        );
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": NewSessionResponse::new("pi-session"),
                            }),
                        )
                        .await;
                    }
                    "session/resume" => {
                        resume_count += 1;
                        assert_eq!(request["params"]["sessionId"], "pi-session");
                        let mcp_servers = &request["params"]["mcpServers"];
                        assert!(
                            mcp_servers.is_null()
                                || mcp_servers.as_array().is_some_and(Vec::is_empty)
                        );
                        if resume_count == 2 {
                            assert_eq!(
                                request["params"]["additionalDirectories"],
                                json!(["/opt/xpressclaw/presentation-runtime"])
                            );
                        }
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": ResumeSessionResponse::new(),
                            }),
                        )
                        .await;
                    }
                    "session/prompt" => {
                        prompt_count += 1;
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": PromptResponse::new(StopReason::EndTurn),
                            }),
                        )
                        .await;
                        if prompt_count == 3 {
                            break;
                        }
                    }
                    other => panic!("unexpected ACP method: {other}"),
                }
            }
            assert_eq!(resume_count, 2);
        });

        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".to_string(),
                agent_id: "test-project".to_string(),
                status: "running".to_string(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();
        let broker = Arc::new(AcpElicitationBroker::new());
        let controls = Arc::new(AcpTurnControlBroker::new());
        let first = process
            .run_turn(
                AcpTurnRuntime::new(first_recorder, broker.clone(), controls.clone()),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "First prompt",
                AcpTurnOptions {
                    mcp_signature: Some("pi-mcp:first".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        process
            .run_turn(
                AcpTurnRuntime::new(second_recorder, broker.clone(), controls.clone()),
                AcpSessionStart::Resume(first.session_id.clone()),
                Path::new("/workspace"),
                "Second prompt",
                AcpTurnOptions {
                    mcp_signature: Some("pi-mcp:second".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        process
            .run_turn(
                AcpTurnRuntime::new(third_recorder, broker, controls),
                AcpSessionStart::Resume(first.session_id),
                Path::new("/workspace"),
                "Third prompt",
                AcpTurnOptions {
                    mcp_signature: Some("pi-mcp:second".into()),
                    additional_directories: vec![PathBuf::from(
                        "/opt/xpressclaw/presentation-runtime",
                    )],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_turn_forks_an_inherited_session_when_advertised() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap();
                let response = match method {
                    "initialize" => {
                        let mut result =
                            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1))
                                .unwrap();
                        result["agentCapabilities"] = json!({
                            "sessionCapabilities": { "fork": {} }
                        });
                        json!({ "jsonrpc": "2.0", "id": id, "result": result })
                    }
                    "session/fork" => {
                        assert_eq!(request["params"]["sessionId"], "source-session");
                        assert_eq!(request["params"]["cwd"], "/workspace");
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": ForkSessionResponse::new("forked-session"),
                        })
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "forked-session");
                        assert_eq!(
                            request["params"]["prompt"][0]["text"],
                            "Continue the old task"
                        );
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": PromptResponse::new(StopReason::EndTurn),
                        })
                    }
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(&output_tx, response).await;
                if method == "session/prompt" {
                    break;
                }
            }
        });

        let result = run_turn(
            AttachedContainer {
                info: ContainerInfo {
                    container_id: "test-container".to_string(),
                    agent_id: "test-attempt".to_string(),
                    status: "running".to_string(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            },
            AcpTurnRuntime::new(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                Arc::new(AcpTurnControlBroker::new()),
            ),
            AcpSessionStart::Fork("source-session".into()),
            Path::new("/workspace"),
            "Continue the old task",
            AcpTurnOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(result.session_id, "forked-session");
        let events = SessionManager::new(db)
            .list_events("session-1", None, 20)
            .unwrap();
        let fork = events
            .iter()
            .find(|event| event.event_type == "session_fork")
            .unwrap();
        assert_eq!(fork.payload["source_session_id"], "source-session");
        assert_eq!(fork.payload["session_id"], "forked-session");
        assert!(!events
            .iter()
            .any(|event| event.event_type == "session_fork_fallback"));
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_turn_resumes_a_fork_before_configuring_and_prompting() {
        assert_fork_is_activated_before_prompt("session/resume").await;
    }

    #[tokio::test]
    async fn acp_turn_loads_a_fork_when_resume_is_unavailable() {
        assert_fork_is_activated_before_prompt("session/load").await;
    }

    async fn assert_fork_is_activated_before_prompt(activation_method: &'static str) {
        let db = Arc::new(Database::open_memory().unwrap());
        let (first_recorder, _) = test_recorder(db.clone());
        let (second_recorder, _) = test_recorder(db.clone());
        let first_attempt_id = first_recorder.attempt_id.clone();
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);
        let db_for_agent = db.clone();

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            // A fork is initially detached, as in recent Codex ACP versions.
            // The second turn must reuse the activated fork without reopening it.
            for expected_method in [
                "initialize",
                "session/fork",
                activation_method,
                "session/set_config_option",
                "session/set_config_option",
                "session/prompt",
                "session/prompt",
            ] {
                let line = requests.next_line().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], expected_method);
                let result = match expected_method {
                    "initialize" => {
                        let mut result =
                            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1))
                                .unwrap();
                        result["agentCapabilities"] = json!({
                            "loadSession": true,
                            "sessionCapabilities": { "fork": {} },
                        });
                        if activation_method == "session/resume" {
                            result["agentCapabilities"]["sessionCapabilities"]["resume"] =
                                json!({});
                        }
                        result
                    }
                    "session/fork" | "session/resume" | "session/load" => {
                        let is_fork = expected_method == "session/fork";
                        assert_eq!(
                            request["params"]["sessionId"],
                            if is_fork {
                                "source-session"
                            } else {
                                "forked-session"
                            }
                        );
                        assert_eq!(request["params"]["cwd"], "/workspace");
                        assert_eq!(request["params"]["mcpServers"][0]["name"], "test-mcp");
                        assert_eq!(
                            request["params"]["additionalDirectories"],
                            json!(["/extra-workspace"])
                        );
                        if is_fork {
                            // Controls returned by the fork may differ from those
                            // returned when it is actually activated.
                            serde_json::to_value(ForkSessionResponse::new("forked-session"))
                                .unwrap()
                        } else {
                            assert_eq!(
                                SessionManager::new(db_for_agent.clone())
                                    .get_attempt(&first_attempt_id)
                                    .unwrap()
                                    .native_session_id
                                    .as_deref(),
                                Some("forked-session")
                            );
                            let config_options = vec![
                                SessionConfigOption::select(
                                    "model",
                                    "Model",
                                    "model-test",
                                    vec![SessionConfigSelectOption::new(
                                        "model-test",
                                        "Test Model",
                                    )],
                                )
                                .category(SessionConfigOptionCategory::Model),
                                SessionConfigOption::select(
                                    "collaboration_mode",
                                    "Collaboration mode",
                                    "default",
                                    vec![SessionConfigSelectOption::new("default", "Default")],
                                ),
                            ];
                            serde_json::to_value(
                                ResumeSessionResponse::new().config_options(config_options),
                            )
                            .unwrap()
                        }
                    }
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["sessionId"], "forked-session");
                        match request["params"]["configId"].as_str().unwrap() {
                            "model" => assert_eq!(request["params"]["value"], "model-test"),
                            "collaboration_mode" => {
                                assert_eq!(request["params"]["value"], "default")
                            }
                            other => panic!("unexpected session option: {other}"),
                        }
                        serde_json::to_value(SetSessionConfigOptionResponse::new(vec![])).unwrap()
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "forked-session");
                        assert_eq!(
                            request["params"]["prompt"][0]["text"],
                            "Continue the old task"
                        );
                        serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap()
                    }
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(
                    &output_tx,
                    json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }),
                )
                .await;
            }
        });

        let process = AcpProcess::start(AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".to_string(),
                agent_id: "test-attempt".to_string(),
                status: "running".to_string(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        })
        .await
        .unwrap();
        let mut options = AcpTurnOptions {
            model: Some("Test Model".to_string()),
            session_config: [("collaboration_mode".to_string(), json!("default"))].into(),
            mcp_servers: vec![McpServer::Stdio(McpServerStdio::new(
                "test-mcp",
                "/test-mcp",
            ))],
            additional_directories: vec![PathBuf::from("/extra-workspace")],
            ..Default::default()
        };
        for (recorder, session_start) in [
            (
                first_recorder,
                AcpSessionStart::Fork("source-session".into()),
            ),
            (
                second_recorder,
                AcpSessionStart::Resume("forked-session".into()),
            ),
        ] {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                process.run_turn(
                    AcpTurnRuntime::new(
                        recorder,
                        Arc::new(AcpElicitationBroker::new()),
                        Arc::new(AcpTurnControlBroker::new()),
                    ),
                    session_start,
                    Path::new("/workspace"),
                    "Continue the old task",
                    AcpTurnOptions {
                        model: options.model.take(),
                        session_config: std::mem::take(&mut options.session_config),
                        mcp_servers: options.mcp_servers.clone(),
                        additional_directories: options.additional_directories.clone(),
                        ..Default::default()
                    },
                ),
            )
            .await
            .expect("the continuation must start without an interrupt or a second message")
            .unwrap();
            assert_eq!(result.session_id, "forked-session");
            assert!(!result.interrupted);
        }
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_turn_resumes_when_the_agent_cannot_fork() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap();
                let response = match method {
                    "initialize" => {
                        let mut result =
                            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1))
                                .unwrap();
                        result["agentCapabilities"] = json!({
                            "sessionCapabilities": { "resume": {} }
                        });
                        json!({ "jsonrpc": "2.0", "id": id, "result": result })
                    }
                    "session/resume" => {
                        assert_eq!(request["params"]["sessionId"], "source-session");
                        assert_eq!(request["params"]["cwd"], "/workspace");
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": ResumeSessionResponse::new(),
                        })
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "source-session");
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": PromptResponse::new(StopReason::EndTurn),
                        })
                    }
                    other => panic!("unexpected ACP method: {other}"),
                };
                send_json(&output_tx, response).await;
                if method == "session/prompt" {
                    break;
                }
            }
        });

        let result = run_turn(
            AttachedContainer {
                info: ContainerInfo {
                    container_id: "test-container".to_string(),
                    agent_id: "test-attempt".to_string(),
                    status: "running".to_string(),
                    host_port: None,
                },
                input: Box::pin(client_input),
                output: Box::pin(ReceiverStream::new(output_rx)),
            },
            AcpTurnRuntime::new(
                recorder,
                Arc::new(AcpElicitationBroker::new()),
                Arc::new(AcpTurnControlBroker::new()),
            ),
            AcpSessionStart::Fork("source-session".into()),
            Path::new("/workspace"),
            "Continue the old task",
            AcpTurnOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(result.session_id, "source-session");
        let events = SessionManager::new(db)
            .list_events("session-1", None, 20)
            .unwrap();
        let fallback = events
            .iter()
            .find(|event| event.event_type == "session_fork_fallback")
            .unwrap();
        assert_eq!(fallback.payload["source_session_id"], "source-session");
        assert_eq!(fallback.payload["reason"], "unsupported");
        assert!(!events
            .iter()
            .any(|event| event.event_type == "session_fork"));
        mock_agent.await.unwrap();
    }

    #[tokio::test]
    async fn acp_elicitation_pauses_and_resumes_the_active_prompt() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, task_id) = test_recorder(db.clone());
        let broker = Arc::new(AcpElicitationBroker::new());
        let (client_input, agent_input) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = tokio::sync::mpsc::channel(8);

        let mock_agent = tokio::spawn(async move {
            let mut requests = BufReader::new(agent_input).lines();
            let mut prompt_id = None;
            while let Some(line) = requests.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                if request.get("method").is_none() && request["id"] == 700 {
                    assert_eq!(request["result"]["action"], "accept");
                    assert_eq!(request["result"]["content"]["question_0"], "PostgreSQL");
                    send_json(
                        &output_tx,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": SessionNotification::new(
                                "acp-session-questions",
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("Continuing with PostgreSQL")),
                                )),
                            ),
                        }),
                    )
                    .await;
                    send_json(
                        &output_tx,
                        json!({
                            "jsonrpc": "2.0",
                            "id": prompt_id.take().unwrap(),
                            "result": PromptResponse::new(StopReason::EndTurn),
                        }),
                    )
                    .await;
                    break;
                }

                let id = request["id"].clone();
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        assert!(
                            request["params"]["clientCapabilities"]["elicitation"]["form"]
                                .is_object()
                        );
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": InitializeResponse::new(ProtocolVersion::V1),
                            }),
                        )
                        .await;
                    }
                    "session/new" => {
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": NewSessionResponse::new("acp-session-questions"),
                            }),
                        )
                        .await;
                    }
                    "session/prompt" => {
                        prompt_id = Some(id);
                        send_json(
                            &output_tx,
                            json!({
                                "jsonrpc": "2.0",
                                "id": 700,
                                "method": "elicitation/create",
                                "params": {
                                    "mode": "form",
                                    "sessionId": "acp-session-questions",
                                    "message": "Which database should I use?",
                                    "requestedSchema": {
                                        "type": "object",
                                        "properties": {
                                            "question_0": {
                                                "type": "string",
                                                "oneOf": [
                                                    { "const": "PostgreSQL", "title": "PostgreSQL" },
                                                    { "const": "SQLite", "title": "SQLite" }
                                                ]
                                            },
                                            "question_0_custom": {
                                                "type": "string",
                                                "title": "Other"
                                            }
                                        }
                                    }
                                }
                            }),
                        )
                        .await;
                    }
                    method => panic!("unexpected ACP method: {method}"),
                }
            }
        });

        let response_db = db.clone();
        let response_broker = broker.clone();
        let response_task_id = task_id.clone();
        let simulated_ui = tokio::spawn(async move {
            for _ in 0..100 {
                let events = SessionManager::new(response_db.clone())
                    .list_events("session-1", None, 50)
                    .unwrap();
                if let Some(event) = events
                    .iter()
                    .find(|event| event.event_type == "elicitation_pending")
                {
                    let elicitation_id = event.payload["elicitationId"].as_str().unwrap();
                    let response = serde_json::from_value(json!({
                        "action": "accept",
                        "content": { "question_0": "PostgreSQL" }
                    }))
                    .unwrap();
                    response_broker
                        .respond(&response_task_id, elicitation_id, response)
                        .unwrap();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("elicitation was not persisted");
        });

        let attached = AttachedContainer {
            info: ContainerInfo {
                container_id: "test-container".to_string(),
                agent_id: "test-attempt".to_string(),
                status: "running".to_string(),
                host_port: None,
            },
            input: Box::pin(client_input),
            output: Box::pin(ReceiverStream::new(output_rx)),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            run_turn(
                attached,
                AcpTurnRuntime::new(recorder, broker, Arc::new(AcpTurnControlBroker::new())),
                AcpSessionStart::New,
                Path::new("/workspace"),
                "Choose the database",
                AcpTurnOptions::default(),
            ),
        )
        .await
        .expect("ACP turn timed out")
        .unwrap();

        assert_eq!(result.summary, "Continuing with PostgreSQL");
        simulated_ui.await.unwrap();
        mock_agent.await.unwrap();
        let events = SessionManager::new(db.clone())
            .list_events("session-1", None, 50)
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "elicitation_pending"));
        assert!(events
            .iter()
            .any(|event| event.event_type == "elicitation_resolved"));
        assert_eq!(
            TaskBoard::new(db).get(&task_id).unwrap().status,
            TaskStatus::InProgress
        );
    }

    #[tokio::test]
    async fn elicitation_broker_routes_only_the_matching_task_response() {
        let broker = AcpElicitationBroker::new();
        let (elicitation_id, receiver) = broker.begin("task-1", "attempt-1");
        let response: CreateElicitationResponse = serde_json::from_value(json!({
            "action": "accept",
            "content": { "question_0": "PostgreSQL" }
        }))
        .unwrap();

        assert_eq!(
            broker.respond("task-2", &elicitation_id, response.clone()),
            Err(AcpElicitationResponseError::WrongTask)
        );
        broker.respond("task-1", &elicitation_id, response).unwrap();
        let delivered = serde_json::to_value(receiver.await.unwrap()).unwrap();
        assert_eq!(delivered["action"], "accept");
        assert_eq!(delivered["content"]["question_0"], "PostgreSQL");
    }

    #[tokio::test]
    async fn cancelling_an_attempt_releases_its_pending_elicitation() {
        let broker = AcpElicitationBroker::new();
        let (_first_id, first) = broker.begin("task-1", "attempt-1");
        let (_second_id, second) = broker.begin("task-2", "attempt-2");

        assert_eq!(broker.cancel_attempt("attempt-1"), 1);
        let cancelled = serde_json::to_value(first.await.unwrap()).unwrap();
        assert_eq!(cancelled["action"], "cancel");
        assert_eq!(broker.cancel_attempt("attempt-2"), 1);
        assert_eq!(
            serde_json::to_value(second.await.unwrap()).unwrap()["action"],
            "cancel"
        );
    }

    #[test]
    fn model_preferences_are_validated_against_agent_choices() {
        let options = vec![SessionConfigOption::select(
            "model-selector",
            "Language model",
            "sonnet",
            vec![
                SessionConfigSelectOption::new("sonnet", "Sonnet"),
                SessionConfigSelectOption::new("opus", "Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];

        assert_eq!(
            resolve_model_selection(&options, "Opus").unwrap(),
            ("model-selector".to_string(), "opus".to_string())
        );
        assert!(resolve_model_selection(&options, "unknown")
            .unwrap_err()
            .contains("Sonnet (sonnet), Opus (opus)"));
    }

    #[test]
    fn acp_message_chunks_form_the_final_response() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db);
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("Implemented "),
                ))),
            ))
            .unwrap();
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("the change."),
                ))),
            ))
            .unwrap();

        assert_eq!(
            recorder.finish("end_turn", false).unwrap().0,
            "Implemented the change."
        );
    }

    #[test]
    fn acp_agent_updates_are_emitted_before_the_tool_that_follows_them() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::AgentMessageChunk(
                    ContentChunk::new(ContentBlock::Text(TextContent::new(
                        "Yes, I'll inspect the project.",
                    )))
                    .message_id("status-1"),
                ),
            ))
            .unwrap();
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::ToolCall(
                    ToolCall::new("tool-1", "Read the project").status(ToolCallStatus::InProgress),
                ),
            ))
            .unwrap();
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::AgentMessageChunk(
                    ContentChunk::new(ContentBlock::Text(TextContent::new(
                        "The project is ready.",
                    )))
                    .message_id("final-1"),
                ),
            ))
            .unwrap();

        assert_eq!(
            recorder.finish("end_turn", false).unwrap().0,
            "The project is ready."
        );
        let events = SessionManager::new(db)
            .list_events("session-1", None, 50)
            .unwrap();
        let update = events
            .iter()
            .find(|event| event.payload["item_type"] == "agent_message")
            .unwrap();
        let tool = events
            .iter()
            .find(|event| event.event_type == "tool_call")
            .unwrap();
        assert_eq!(update.summary, "Yes, I'll inspect the project.");
        assert_eq!(update.payload["message_id"], "status-1");
        assert!(update.id < tool.id);
        assert!(!events
            .iter()
            .any(|event| event.summary == "The project is ready."));
    }

    #[test]
    fn acp_message_ids_separate_updates_without_a_tool_boundary() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        for (message_id, text) in [("status-1", "Starting now."), ("final-1", "Finished.")] {
            recorder
                .record_notification(SessionNotification::new(
                    "session-1",
                    SessionUpdate::AgentMessageChunk(
                        ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
                            .message_id(message_id),
                    ),
                ))
                .unwrap();
        }

        assert_eq!(recorder.finish("end_turn", false).unwrap().0, "Finished.");
        let events = SessionManager::new(db)
            .list_events("session-1", None, 50)
            .unwrap();
        let updates = events
            .iter()
            .filter(|event| event.payload["item_type"] == "agent_message")
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].summary, "Starting now.");
    }

    #[test]
    fn acp_tool_updates_do_not_prefix_completed_titles() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::ToolCall(
                    ToolCall::new("tool-1", "Run tests").status(ToolCallStatus::InProgress),
                ),
            ))
            .unwrap();
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    "tool-1",
                    ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
                )),
            ))
            .unwrap();

        let events = SessionManager::new(db)
            .list_events("session-1", None, 20)
            .unwrap();
        assert!(events.iter().any(|event| event.summary == "Run tests"));
        assert!(!events
            .iter()
            .any(|event| event.summary == "Completed Run tests"));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.summary == "Run tests")
                .count(),
            2
        );
    }

    #[test]
    fn acp_usage_updates_attempt_state_without_timeline_noise() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        let attempt_id = recorder.attempt_id.clone();
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::UsageUpdate(agent_client_protocol::schema::v1::UsageUpdate::new(
                    125_436, 258_400,
                )),
            ))
            .unwrap();

        let manager = SessionManager::new(db);
        let attempt = manager.get_attempt(&attempt_id).unwrap();
        assert_eq!(attempt.context_used, Some(125_436));
        assert_eq!(attempt.context_size, Some(258_400));
        assert!(!manager
            .list_events("session-1", None, 20)
            .unwrap()
            .iter()
            .any(|event| event.event_type == "usage"));
    }

    #[test]
    fn acp_activity_is_not_capped_at_250_events() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, _) = test_recorder(db.clone());
        for index in 0..300 {
            recorder
                .record_notification(SessionNotification::new(
                    "session-1",
                    SessionUpdate::ToolCall(
                        ToolCall::new(format!("tool-{index}"), format!("Tool {index}"))
                            .status(ToolCallStatus::InProgress),
                    ),
                ))
                .unwrap();
        }

        let events = SessionManager::new(db)
            .list_events("session-1", None, 500)
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "tool_call")
                .count(),
            300
        );
    }

    #[test]
    fn acp_plans_become_real_subtasks() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (recorder, task_id) = test_recorder(db.clone());
        recorder
            .record_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::Plan(Plan::new(vec![
                    PlanEntry::new(
                        "Implement ACP",
                        PlanEntryPriority::High,
                        PlanEntryStatus::InProgress,
                    ),
                    PlanEntry::new(
                        "Run tests",
                        PlanEntryPriority::Medium,
                        PlanEntryStatus::Pending,
                    ),
                ])),
            ))
            .unwrap();

        let subtasks = TaskBoard::new(db).list_subtasks(&task_id).unwrap();
        assert_eq!(subtasks.len(), 2);
        assert_eq!(subtasks[0].title, "Implement ACP");
        assert!(subtasks.iter().all(|task| task.is_native_plan_item()));
        assert!(subtasks.iter().all(|task| !task.blocks_parent));
    }

    fn test_recorder(db: Arc<Database>) -> (AcpEventRecorder, String) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO agents (id, name, backend, config)
                 VALUES ('session-1', 'Session 1', 'native', '{}')",
                [],
            )
        })
        .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&crate::tasks::board::CreateTask {
                backlog: false,
                start_after: None,
                title: "Parent task".to_string(),
                description: None,
                agent_id: Some("session-1".to_string()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: Some(0),
                context: None,
            })
            .unwrap();
        let queued = crate::tasks::queue::TaskQueue::new(db.clone())
            .enqueue(&task.id, "session-1")
            .unwrap();
        let attempt_id = queued.attempt_id.unwrap();
        let recorder = AcpEventRecorder::new(db, "session-1", attempt_id, task.id.clone(), "codex");
        recorder.reset_prompt_output();
        (recorder, task.id)
    }

    async fn send_json(
        sender: &tokio::sync::mpsc::Sender<std::result::Result<LogOutput, bollard::errors::Error>>,
        value: Value,
    ) {
        let mut encoded = serde_json::to_vec(&value).unwrap();
        encoded.push(b'\n');
        sender
            .send(Ok(LogOutput::StdOut {
                message: Bytes::from(encoded),
            }))
            .await
            .unwrap();
    }
}
