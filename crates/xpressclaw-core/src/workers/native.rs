//! Dispatcher and adapters for native coding-agent CLIs running in retained
//! project environments.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use agent_client_protocol::schema::v1::{
    EnvVariable, HttpHeader, McpServer, McpServerHttp, McpServerSse, McpServerStdio,
};
use futures_util::future::{AbortHandle, AbortRegistration, Abortable};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{
    Mutex as AsyncMutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock as AsyncRwLock,
    Semaphore,
};
use tracing::{error, info, warn};

use crate::acp::{
    agent_definition, canonical_agent_kind, infer_agent_kind_from_backend,
    is_builtin_runner_image_for_kind, is_managed_runner_image_for_kind, local_runner_image,
};
use crate::agents::registry::AgentRegistry;
use crate::collaboration::{network_name as collaboration_network_name, CollaborationSecrets};
use crate::config::{
    default_native_runner_image, AgentConfig, Config, ContainerEngineAccess, McpServerConfig,
    NativeRunnerConfig,
};
use crate::conversations::event_bus::{ConversationEvent, ConversationEventBus};
use crate::conversations::runtime::{ConversationTurn, ConversationTurnQueue};
use crate::conversations::{ConversationManager, NewConversationAttachment, SendMessage};
use crate::dashboard::DashboardManager;
use crate::db::Database;
#[cfg(test)]
use crate::docker::manager::container_spec_fingerprint;
use crate::docker::manager::{
    retained_process_fingerprint, ContainerSpec, DockerManager, SelinuxRelabel, VolumeMount,
};
use crate::docker::ssh_forwarding::ssh_agent_forwarding;
use crate::error::{Error, Result};
use crate::external_tools::path_for_external_tool;
use crate::harness_runtime::{
    harness_runtime_mount, uses_live_harness_overlay, wrap_command_with_harness_runtime,
    HarnessRuntimeManager,
};
use crate::message_artifacts::{bound_published_file_name, prepare_message_artifacts};
use crate::repositories::{
    agent_callback_capability, discover_github_access, run_repository_blocking,
    AgentRepositoryManager, RepositoryBoundaryResult, RepositoryInspection,
};
use crate::sessions::SessionManager;
use crate::tasks::board::{Task, TaskBoard, TaskStatus};
use crate::tasks::conversation::{FinalAssistantAttempt, PromptImageAttachment, TaskConversation};
use crate::tasks::queue::{QueueItem, TaskQueue};
use crate::visualizations::{
    is_absolute_runner_root, prepare_message_visualizations, PreparedVisualization,
    VisualizationSourceRoot,
};
use crate::workers::acp::{
    AcpElicitationBroker, AcpEventRecorder, AcpProcess, AcpSessionStart, AcpTurnControlBroker,
    AcpTurnOptions, AcpTurnResult, AcpTurnRuntime, DispatchPermit, RetryCapacity,
};
use crate::workers::presentations::{
    configure_codex_presentations, PRESENTATION_CAPABILITY, PRESENTATION_CAPABILITY_LABEL,
    PRESENTATION_RUNTIME_VERSION, PRESENTATION_RUNTIME_VERSION_LABEL,
};
use crate::workers::{antigravity, github};

const BUILT_IN_RUNNER_PROTOCOL: &str = "acp-xpressclaw-v2";
const PI_MCP_BRIDGE_LABEL: &str = "pi-config-v1";
const PI_MCP_CONFIG_TARGET: &str = "/run/xpressclaw/pi-mcp/config.json";
const PI_MCP_CONFIG_DIR_TARGET: &str = "/run/xpressclaw/pi-mcp";
const PI_MCP_WRAPPER: &str = "/opt/xpressclaw/pi-with-mcp";
static PI_MCP_CONFIG_LOCK: StdMutex<()> = StdMutex::new(());
const JOUZU_MCP_BRIDGE_LABEL: &str = "jouzu-config-v1";
const JOUZU_MCP_CONFIG_TARGET: &str = "/run/xpressclaw/jouzu-mcp/config.json";
const JOUZU_MCP_CONFIG_DIR_TARGET: &str = "/run/xpressclaw/jouzu-mcp";
const JOUZU_MCP_WRAPPER: &str = "/opt/xpressclaw/jouzu-with-mcp";
static JOUZU_MCP_CONFIG_LOCK: StdMutex<()> = StdMutex::new(());
static GIT_WORKTREE_REDIRECT_LOCK: StdMutex<()> = StdMutex::new(());
const BUNDLED_CONTROL_MCP_COMMAND: &str = "/usr/local/bin/node";
const CODEX_INITIAL_AGENT_MODE: &str = "INITIAL_AGENT_MODE";
const CODEX_FULL_ACCESS_MODE: &str = "agent-full-access";
const SSH_AGENT_SOCKET_TARGET: &str = "/tmp/xpressclaw-ssh-agent.sock";
const SSH_DEFAULT_CONFIG_TARGET: &str = "/home/node/.ssh/config";
const SSH_HOME_TARGET: &str = "/home/node/.ssh";
const SSH_CONFIG_TARGET: &str = "/tmp/xpressclaw-host-ssh-config";
const SSH_KNOWN_HOSTS_TARGET: &str = "/tmp/xpressclaw-host-known-hosts";
const SSH_RUNTIME_DIR_TARGET: &str = "/run/xpressclaw/ssh";
const SSH_RETAINED_KNOWN_HOSTS: &str = "/run/xpressclaw/ssh/known_hosts";
const SSH_CONFIG_INCLUDE_LIMIT: usize = 128;
const SSH_CONFIG_FILE_SIZE_LIMIT: u64 = 1024 * 1024;
const BUNDLED_CONTROL_MCP_SOURCE: &str = concat!(
    include_str!("../../../../harnesses/native/common/mcp-xpressclaw.mjs"),
    "\nawait main();\n"
);

#[derive(Clone)]
struct NativeAttemptRuntime {
    db: Arc<Database>,
    config: Arc<RwLock<Arc<Config>>>,
    docker: Arc<DockerManager>,
    event_bus: Arc<ConversationEventBus>,
    elicitation_broker: Arc<AcpElicitationBroker>,
    turn_controls: Arc<AcpTurnControlBroker>,
    retry_capacity: Arc<RetryCapacity>,
    processes: Arc<ProjectAcpProcesses>,
    conversation_processes: Arc<ConversationAcpProcesses>,
    runtime_lifecycle: Arc<NativeRuntimeLifecycle>,
    harness_runtime: Arc<HarnessRuntimeManager>,
    control_plane_port: u16,
    control_plane_token: Arc<str>,
}

#[derive(Clone)]
struct ProjectAcpProcess {
    runner_kind: String,
    fingerprint: String,
    overlay_version: Option<String>,
    container_id: String,
    process: AcpProcess,
}

#[derive(Default)]
pub struct ProjectAcpProcesses {
    slots: StdMutex<HashMap<String, Arc<AsyncMutex<Option<ProjectAcpProcess>>>>>,
}

#[derive(Clone)]
struct ConversationAcpProcess {
    fingerprint: String,
    container_id: String,
    process: AcpProcess,
}

#[derive(Debug)]
struct PiMcpBridge {
    signature: String,
    process_environment: Vec<String>,
}

#[derive(Default)]
pub struct ConversationAcpProcesses {
    slots: StdMutex<HashMap<String, Arc<AsyncMutex<Option<ConversationAcpProcess>>>>>,
}

/// Per-Agent barrier covering native runtime preparation, launch, and use.
///
/// Destructive Project lifecycle operations take the write side for their
/// stable Agent IDs after signalling cancellation. This waits for workers that
/// already passed their durable queue checks and prevents a claimed worker
/// from launching a new retained runtime until deletion has finalized.
#[derive(Default)]
pub struct NativeRuntimeLifecycle {
    slots: StdMutex<HashMap<String, Arc<AsyncRwLock<()>>>>,
    workers: StdMutex<HashMap<String, RegisteredNativeWorker>>,
}

struct RegisteredNativeWorker {
    agent: String,
    source: NativeWorkerSource,
    abort: AbortHandle,
}

enum NativeWorkerSource {
    Task(i64),
    Conversation(String),
}

struct NativeWorkerRegistration {
    lifecycle: Arc<NativeRuntimeLifecycle>,
    key: String,
}

impl Drop for NativeWorkerRegistration {
    fn drop(&mut self) {
        self.lifecycle.workers.lock().unwrap().remove(&self.key);
    }
}

impl NativeRuntimeLifecycle {
    fn register_worker(
        self: &Arc<Self>,
        agent: &str,
        source: NativeWorkerSource,
    ) -> (NativeWorkerRegistration, AbortRegistration) {
        let (abort, cancellation) = AbortHandle::new_pair();
        let key = uuid::Uuid::new_v4().to_string();
        self.workers.lock().unwrap().insert(
            key.clone(),
            RegisteredNativeWorker {
                agent: agent.into(),
                source,
                abort,
            },
        );
        (
            NativeWorkerRegistration {
                lifecycle: self.clone(),
                key,
            },
            cancellation,
        )
    }

    /// Only cancel workers whose durable dispatch is already finished. A task
    /// title/status alone is not sufficient: a running dispatch remains a lease.
    /// Cancellation drops the worker future, releasing its actual runtime guard;
    /// we never replace the lock or pretend a still-held lease is idle.
    pub fn release_finished_workers(&self, db: &Database, agent: &str) -> Result<usize> {
        // Never interrupt an exclusive repository/environment transaction. Keep
        // a read lease until all cancellation signals are sent, so a worker
        // cannot escalate into recovery between this check and cancellation.
        let Ok(_boundary) = self.slot(agent).try_read_owned() else {
            return Ok(0);
        };
        let workers = self.workers.lock().unwrap();
        let mut aborted = 0;
        for worker in workers.values().filter(|worker| worker.agent == agent) {
            let running = db.with_conn(|conn| {
                let (sql, value): (&str, &dyn rusqlite::ToSql) = match &worker.source {
                    NativeWorkerSource::Task(id) => ("SELECT EXISTS(SELECT 1 FROM task_queue WHERE id=?1 AND status='running')", id),
                    NativeWorkerSource::Conversation(id) => ("SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE id=?1 AND status='running')", id),
                };
                conn.query_row(sql, [value], |row| row.get::<_, bool>(0))
            })?;
            if !running {
                worker.abort.abort();
                aborted += 1;
            }
        }
        Ok(aborted)
    }

    fn slot(&self, agent_id: &str) -> Arc<AsyncRwLock<()>> {
        self.slots
            .lock()
            .unwrap()
            .entry(agent_id.to_string())
            .or_insert_with(|| Arc::new(AsyncRwLock::new(())))
            .clone()
    }

    /// Enter a runtime operation that may create, replace, or use resources
    /// owned by an Agent. Reconcilers and dispatchers must acquire this before
    /// acting on a durable desired-state snapshot so Project deletion can
    /// quiesce every launch path with the write side of the same barrier.
    pub(crate) async fn enter(&self, agent_id: &str) -> OwnedRwLockReadGuard<()> {
        self.slot(agent_id).read_owned().await
    }

    /// Wait for all in-flight native work using these stable Agent IDs and
    /// prevent new work from entering until the returned guards are dropped.
    pub async fn quiesce_agents(&self, agent_ids: &[String]) -> Vec<OwnedRwLockWriteGuard<()>> {
        let mut agent_ids = agent_ids.to_vec();
        agent_ids.sort();
        agent_ids.dedup();
        let slots = agent_ids
            .iter()
            .map(|agent_id| self.slot(agent_id))
            .collect::<Vec<_>>();
        let mut guards = Vec::with_capacity(slots.len());
        for slot in slots {
            guards.push(slot.write_owned().await);
        }
        guards
    }

    /// Enter an exclusive Agent runtime boundary only when no turn is using
    /// it. User-initiated maintenance should fail fast instead of waiting for
    /// an arbitrarily long coding turn to finish.
    pub fn try_quiesce_agent(&self, agent_id: &str) -> Option<OwnedRwLockWriteGuard<()>> {
        self.slot(agent_id).try_write_owned().ok()
    }
}

impl ConversationAcpProcesses {
    fn key(conversation_id: &str, agent_id: &str) -> String {
        format!("{conversation_id}\u{0}{agent_id}")
    }

    fn slot(
        &self,
        conversation_id: &str,
        agent_id: &str,
    ) -> Arc<AsyncMutex<Option<ConversationAcpProcess>>> {
        let key = Self::key(conversation_id, agent_id);
        self.slots
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_or_start(
        &self,
        docker: &DockerManager,
        conversation_id: &str,
        agent_id: &str,
        base: &ProjectAcpProcess,
        spec: &ContainerSpec,
        process_environment: &[String],
        harness_overlay_version: Option<&str>,
    ) -> Result<ConversationAcpProcess> {
        let fingerprint = format!(
            "{}:{}",
            retained_process_fingerprint(spec)?,
            harness_overlay_version.unwrap_or("")
        );
        let slot = self.slot(conversation_id, agent_id);
        let mut entry = slot.lock().await;
        if entry.as_ref().is_some_and(|current| {
            current.fingerprint == fingerprint
                && current.container_id == base.container_id
                && current.process.is_alive()
        }) {
            return Ok(entry.as_ref().unwrap().clone());
        }
        entry.take();
        let command = spec.cmd.as_deref().ok_or_else(|| {
            Error::Backend("the selected ACP runner has no process command".into())
        })?;
        let attached = docker
            .open_project_process(
                agent_id,
                command,
                spec.working_dir.as_deref(),
                process_environment,
            )
            .await?;
        let process = AcpProcess::start(attached).await?;
        let started = ConversationAcpProcess {
            fingerprint,
            container_id: base.container_id.clone(),
            process,
        };
        *entry = Some(started.clone());
        Ok(started)
    }

    async fn invalidate(&self, conversation_id: &str, agent_id: &str, process: &AcpProcess) {
        let key = Self::key(conversation_id, agent_id);
        let Some(slot) = self.slots.lock().unwrap().get(&key).cloned() else {
            return;
        };
        let mut entry = slot.lock().await;
        if entry
            .as_ref()
            .is_some_and(|current| current.process.same_process(process))
        {
            entry.take();
        }
    }

    /// Remove and close every retained ACP lane for a deleted Conversation.
    /// The shared project container and its task process remain untouched.
    pub async fn retire_conversation(&self, conversation_id: &str) -> usize {
        let prefix = format!("{conversation_id}\u{0}");
        let slots = {
            let mut registered = self.slots.lock().unwrap();
            let keys = registered
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| registered.remove(&key))
                .collect::<Vec<_>>()
        };
        Self::shutdown_slots(slots).await
    }

    /// Remove and close one Agent's lane after it leaves a Conversation.
    pub async fn retire_agent(&self, conversation_id: &str, agent_id: &str) -> usize {
        let slot = self
            .slots
            .lock()
            .unwrap()
            .remove(&Self::key(conversation_id, agent_id));
        Self::shutdown_slots(slot.into_iter().collect()).await
    }

    /// Remove and close an Agent's retained lanes in every Conversation while
    /// leaving the shared project container and all other Agent lanes intact.
    pub async fn retire_agent_everywhere(&self, agent_id: &str) -> usize {
        let suffix = format!("\u{0}{agent_id}");
        let slots = {
            let mut registered = self.slots.lock().unwrap();
            let keys = registered
                .keys()
                .filter(|key| key.ends_with(&suffix))
                .cloned()
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| registered.remove(&key))
                .collect::<Vec<_>>()
        };
        Self::shutdown_slots(slots).await
    }

    async fn shutdown_slots(slots: Vec<Arc<AsyncMutex<Option<ConversationAcpProcess>>>>) -> usize {
        let count = slots.len();
        let mut processes = Vec::new();
        for slot in slots {
            if let Some(process) = slot.lock().await.take() {
                process.process.shutdown();
                processes.push(process.process);
            }
        }
        if !processes.is_empty() {
            let waits = processes
                .into_iter()
                .map(|process| async move { process.wait_for_exit().await });
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                futures_util::future::join_all(waits),
            )
            .await;
        }
        count
    }

    #[cfg(test)]
    fn slot_count(&self) -> usize {
        self.slots.lock().unwrap().len()
    }
}

#[path = "native_auth.rs"]
pub mod authentication;

impl ProjectAcpProcesses {
    /// Resolve only an existing connection; opening a picker must not launch
    /// containers, create work attempts, or make a model request.
    pub async fn connected_process(&self, agent_id: &str, runner_kind: &str) -> Option<AcpProcess> {
        let slot = self.slots.lock().unwrap().get(agent_id).cloned()?;
        let entry = slot.lock().await;
        entry
            .as_ref()
            .filter(|entry| entry.runner_kind == runner_kind && entry.process.is_alive())
            .map(|entry| entry.process.clone())
    }

    fn slot(&self, agent_id: &str) -> Arc<AsyncMutex<Option<ProjectAcpProcess>>> {
        self.slots
            .lock()
            .unwrap()
            .entry(agent_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    async fn needs_restart_for_overlay(
        &self,
        agent_id: &str,
        spec: &ContainerSpec,
        harness_overlay_version: Option<&str>,
    ) -> Result<bool> {
        let desired_fingerprint = format!(
            "{}:{}",
            retained_process_fingerprint(spec)?,
            harness_overlay_version.unwrap_or("")
        );
        let slot = {
            let slots = self.slots.lock().unwrap();
            slots.get(agent_id).cloned()
        };
        let Some(slot) = slot else {
            return Ok(false);
        };
        let entry = slot.lock().await;
        Ok(entry.as_ref().is_some_and(|current| {
            current.process.is_alive() && current.fingerprint != desired_fingerprint
        }))
    }

    async fn get_or_start(
        &self,
        docker: &DockerManager,
        agent_id: &str,
        spec: &ContainerSpec,
        runner_kind: &str,
    ) -> Result<ProjectAcpProcess> {
        self.get_or_start_with_overlay(docker, agent_id, spec, runner_kind, None, true)
            .await?
            .ok_or_else(|| Error::Container("ACP process restart unexpectedly deferred".into()))
    }

    async fn get_or_start_with_overlay(
        &self,
        docker: &DockerManager,
        agent_id: &str,
        spec: &ContainerSpec,
        runner_kind: &str,
        harness_overlay_version: Option<&str>,
        allow_restart_live: bool,
    ) -> Result<Option<ProjectAcpProcess>> {
        let fingerprint = format!(
            "{}:{}",
            retained_process_fingerprint(spec)?,
            harness_overlay_version.unwrap_or("")
        );
        let slot = self.slot(agent_id);
        let mut entry = slot.lock().await;
        let retained_id = docker
            .validate_project_configuration(agent_id, spec)
            .await?;
        let reusable = if let Some(current) = entry.as_ref() {
            current.fingerprint == fingerprint
                && current.process.is_alive()
                && docker.is_running(agent_id).await
                && retained_id.as_deref() == Some(current.container_id.as_str())
        } else {
            false
        };
        if reusable {
            let current = entry.as_mut().unwrap();
            current.runner_kind = runner_kind.to_string();
            return Ok(Some(current.clone()));
        }
        if !allow_restart_live
            && entry
                .as_ref()
                .is_some_and(|current| current.process.is_alive())
        {
            return Ok(None);
        }

        let previous = entry.take();
        docker.stop_preserving(agent_id).await?;
        if let Some(previous) = previous {
            let _ = tokio::time::timeout(Duration::from_secs(2), previous.process.wait_for_exit())
                .await;
        }
        let attached = docker.launch_project_attached(agent_id, spec).await?;
        let container_id = attached.info.container_id.clone();
        let process = match AcpProcess::start(attached).await {
            Ok(process) => process,
            Err(error) => {
                let _ = docker.stop_preserving(agent_id).await;
                return Err(error);
            }
        };
        let started = ProjectAcpProcess {
            runner_kind: runner_kind.to_string(),
            fingerprint,
            overlay_version: harness_overlay_version.map(str::to_string),
            container_id,
            process,
        };
        *entry = Some(started.clone());
        Ok(Some(started))
    }

    async fn stop_if_current(
        &self,
        docker: &DockerManager,
        agent_id: &str,
        process: &AcpProcess,
    ) -> Result<()> {
        let slot = self.slot(agent_id);
        let mut entry = slot.lock().await;
        if entry
            .as_ref()
            .is_some_and(|current| current.process.same_process(process))
        {
            // get_or_start can install a new process in this same container.
            // Keep the slot locked until the old process's stop request finishes.
            let result = docker.stop_preserving(agent_id).await;
            entry.take();
            result?;
        }
        Ok(())
    }

    pub async fn retire_agent(&self, agent_id: &str) -> bool {
        let slot = self.slots.lock().unwrap().remove(agent_id);
        let Some(slot) = slot else {
            return false;
        };
        let Some(process) = slot.lock().await.take() else {
            return false;
        };
        process.process.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(2), process.process.wait_for_exit()).await;
        true
    }

    /// Retire all connected ACP processes running `runner_kind` so their next
    /// turn restarts inside the same retained container using an updated live
    /// harness overlay. Returns the retired Agent IDs.
    pub async fn retire_kind(&self, runner_kind: &str) -> Vec<String> {
        let slots: Vec<(String, Arc<AsyncMutex<Option<ProjectAcpProcess>>>)> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        let mut retired = Vec::new();
        for (agent_id, slot) in slots {
            let matches = {
                let guard = slot.lock().await;
                guard
                    .as_ref()
                    .is_some_and(|entry| entry.runner_kind == runner_kind)
            };
            if matches && self.retire_agent(&agent_id).await {
                retired.push(agent_id);
            }
        }
        retired
    }
}

/// Shared control-plane services used by both task and Conversation ACP
/// dispatch. Keeping these together also guarantees that HTTP lifecycle
/// handlers and the background workers refer to the same process registry.
pub struct NativeDispatcherServices {
    pub event_bus: Arc<ConversationEventBus>,
    pub elicitation_broker: Arc<AcpElicitationBroker>,
    pub turn_controls: Arc<AcpTurnControlBroker>,
    pub conversation_processes: Arc<ConversationAcpProcesses>,
    pub project_processes: Arc<ProjectAcpProcesses>,
    /// Per-Agent launch/use barrier shared with destructive lifecycle routes.
    pub runtime_lifecycle: Arc<NativeRuntimeLifecycle>,
    /// Shared live harness runtime manager for non-destructive updates.
    pub harness_runtime: Arc<HarnessRuntimeManager>,
    /// Ephemeral capability used only on the container callback listener.
    pub control_plane_token: Arc<str>,
}

/// Consume the durable task queue as an Agent Client Protocol client. Each
/// project gets one retained container and initialized ACP process that are
/// reused across ordinary prompt turns.
pub async fn start_dispatcher(
    db: Arc<Database>,
    config: Arc<RwLock<Arc<Config>>>,
    initial_docker: Option<Arc<DockerManager>>,
    services: NativeDispatcherServices,
    control_plane_port: u16,
) {
    info!("native attempt dispatcher started");
    let NativeDispatcherServices {
        event_bus,
        elicitation_broker,
        turn_controls,
        conversation_processes,
        project_processes: processes,
        runtime_lifecycle,
        harness_runtime,
        control_plane_token,
    } = services;
    let installation_id = match db.installation_id() {
        Ok(installation_id) => installation_id,
        Err(error) => {
            warn!(%error, "native dispatcher could not load its installation identity");
            return;
        }
    };
    let concurrency = Arc::new(Semaphore::new(4));
    let mut docker = initial_docker;

    let _ = ConversationTurnQueue::new(db.clone()).recover();
    let conversation_db = db.clone();
    let conversation_config = config.clone();
    let conversation_docker = docker.clone();
    let conversation_bus = event_bus.clone();
    let conversation_elicitations = elicitation_broker.clone();
    let conversation_controls = turn_controls.clone();
    let conversation_base_processes = processes.clone();
    let conversation_runtime_lifecycle = runtime_lifecycle.clone();
    let conversation_harness_runtime = harness_runtime.clone();
    let conversation_control_token = control_plane_token.clone();
    let task_conversation_processes = conversation_processes.clone();
    tokio::spawn(async move {
        start_conversation_dispatcher(
            conversation_db,
            conversation_config,
            conversation_docker,
            conversation_bus,
            conversation_elicitations,
            conversation_controls,
            conversation_base_processes,
            conversation_processes,
            conversation_runtime_lifecycle,
            conversation_harness_runtime,
            control_plane_port,
            conversation_control_token,
        )
        .await;
    });

    loop {
        let docker = match docker.clone() {
            Some(docker) => docker,
            None => match DockerManager::connect_for_installation(&installation_id).await {
                Ok(connected) => {
                    let connected = Arc::new(connected);
                    docker = Some(connected.clone());
                    connected
                }
                Err(_) => {
                    warn!("native dispatcher is waiting for Docker/Podman");
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    continue;
                }
            },
        };

        let permit = match concurrency.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };
        let queue = TaskQueue::new(db.clone());
        match queue.claim_next() {
            Ok(Some(item)) => {
                if let Err(error) = crate::workflows::engine::WorkflowEngine::new(db.clone())
                    .attach_default_workflows_to_task(&item.task_id)
                {
                    warn!(
                        task_id = item.task_id,
                        error = %error,
                        "default task workflow attachment failed"
                    );
                }
                let db = db.clone();
                let config = config.clone();
                let event_bus = event_bus.clone();
                let elicitation_broker = elicitation_broker.clone();
                let turn_controls = turn_controls.clone();
                let processes = processes.clone();
                let conversation_processes = task_conversation_processes.clone();
                let runtime_lifecycle = runtime_lifecycle.clone();
                let harness_runtime = harness_runtime.clone();
                let control_plane_token = control_plane_token.clone();
                let permit = DispatchPermit::new(concurrency.clone(), permit);
                let retry_capacity = permit.retry_capacity();
                if let Some(attempt_id) = item.attempt_id.as_deref() {
                    turn_controls.begin_attempt(attempt_id);
                }
                let (registration, cancellation) = runtime_lifecycle
                    .register_worker(&item.agent_id, NativeWorkerSource::Task(item.id));
                tokio::spawn(async move {
                    let _permit = permit;
                    let _registration = registration;
                    let result = Abortable::new(
                        execute_item(
                            NativeAttemptRuntime {
                                db: db.clone(),
                                config,
                                docker,
                                event_bus: event_bus.clone(),
                                elicitation_broker,
                                turn_controls: turn_controls.clone(),
                                retry_capacity,
                                processes,
                                conversation_processes,
                                runtime_lifecycle,
                                harness_runtime,
                                control_plane_port,
                                control_plane_token,
                            },
                            item.clone(),
                        ),
                        cancellation,
                    )
                    .await;
                    if let Some(attempt_id) = item.attempt_id.as_deref() {
                        turn_controls.finish_attempt(attempt_id);
                    }
                    if let Ok(Err(error)) = result {
                        error!(
                            queue_id = item.id,
                            task_id = item.task_id,
                            error = %error,
                            "native work attempt failed"
                        );
                        if let Err(persistence_error) =
                            fail_item(&db, &item, &error.to_string(), &event_bus)
                        {
                            error!(queue_id = item.id, task_id = item.task_id, error = %persistence_error,
                                "could not persist native work attempt failure");
                        }
                    }
                });
            }
            Ok(None) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(750)).await;
            }
            Err(error) => {
                drop(permit);
                warn!(error = %error, "failed to claim native work");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_conversation_dispatcher(
    db: Arc<Database>,
    config: Arc<RwLock<Arc<Config>>>,
    initial_docker: Option<Arc<DockerManager>>,
    event_bus: Arc<ConversationEventBus>,
    elicitation_broker: Arc<AcpElicitationBroker>,
    turn_controls: Arc<AcpTurnControlBroker>,
    project_processes: Arc<ProjectAcpProcesses>,
    conversation_processes: Arc<ConversationAcpProcesses>,
    runtime_lifecycle: Arc<NativeRuntimeLifecycle>,
    harness_runtime: Arc<HarnessRuntimeManager>,
    control_plane_port: u16,
    control_plane_token: Arc<str>,
) {
    info!("conversation ACP dispatcher started");
    let installation_id = match db.installation_id() {
        Ok(installation_id) => installation_id,
        Err(error) => {
            warn!(%error, "conversation dispatcher could not load installation identity");
            return;
        }
    };
    let concurrency = Arc::new(Semaphore::new(8));
    let mut docker = initial_docker;
    loop {
        let docker = match docker.clone() {
            Some(docker) => docker,
            None => match DockerManager::connect_for_installation(&installation_id).await {
                Ok(connected) => {
                    let connected = Arc::new(connected);
                    docker = Some(connected.clone());
                    connected
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    continue;
                }
            },
        };
        let permit = match concurrency.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };
        match ConversationTurnQueue::new(db.clone()).claim_next() {
            Ok(Some(turn)) => {
                let permit = DispatchPermit::new(concurrency.clone(), permit);
                let runtime = ConversationAttemptRuntime {
                    db: db.clone(),
                    config: config.clone(),
                    docker,
                    event_bus: event_bus.clone(),
                    elicitation_broker: elicitation_broker.clone(),
                    turn_controls: turn_controls.clone(),
                    retry_capacity: permit.retry_capacity(),
                    project_processes: project_processes.clone(),
                    conversation_processes: conversation_processes.clone(),
                    runtime_lifecycle: runtime_lifecycle.clone(),
                    harness_runtime: harness_runtime.clone(),
                    control_plane_port,
                    control_plane_token: control_plane_token.clone(),
                };
                let failure_db = runtime.db.clone();
                let failure_bus = runtime.event_bus.clone();
                let (registration, cancellation) = runtime_lifecycle.register_worker(
                    &turn.agent_id,
                    NativeWorkerSource::Conversation(turn.id.clone()),
                );
                tokio::spawn(async move {
                    let _permit = permit;
                    let _registration = registration;
                    if let Ok(Err(error)) = Abortable::new(
                        execute_conversation_turn(runtime, turn.clone()),
                        cancellation,
                    )
                    .await
                    {
                        warn!(
                            conversation_id = turn.conversation_id,
                            agent_id = turn.agent_id,
                            %error,
                            "conversation turn failed"
                        );
                        let _ =
                            ConversationTurnQueue::new(failure_db).fail(&turn, &error.to_string());
                        failure_bus.send(
                            &turn.conversation_id,
                            ConversationEvent::Error {
                                agent_id: Some(turn.agent_id.clone()),
                                error: error.to_string(),
                            },
                        );
                        failure_bus.send(&turn.conversation_id, ConversationEvent::Done);
                    }
                });
            }
            Ok(None) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) => {
                drop(permit);
                warn!(%error, "failed to claim conversation turn");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

#[derive(Clone)]
struct ConversationAttemptRuntime {
    db: Arc<Database>,
    config: Arc<RwLock<Arc<Config>>>,
    docker: Arc<DockerManager>,
    event_bus: Arc<ConversationEventBus>,
    elicitation_broker: Arc<AcpElicitationBroker>,
    turn_controls: Arc<AcpTurnControlBroker>,
    retry_capacity: Arc<RetryCapacity>,
    project_processes: Arc<ProjectAcpProcesses>,
    conversation_processes: Arc<ConversationAcpProcesses>,
    runtime_lifecycle: Arc<NativeRuntimeLifecycle>,
    harness_runtime: Arc<HarnessRuntimeManager>,
    control_plane_port: u16,
    control_plane_token: Arc<str>,
}

enum TurnOutcome {
    Finished,
    RetryPreparation,
}

async fn execute_conversation_turn(
    runtime: ConversationAttemptRuntime,
    turn: ConversationTurn,
) -> Result<()> {
    loop {
        match execute_conversation_turn_once(runtime.clone(), turn.clone()).await? {
            TurnOutcome::Finished => return Ok(()),
            TurnOutcome::RetryPreparation => continue,
        }
    }
}

async fn execute_conversation_turn_once(
    runtime: ConversationAttemptRuntime,
    turn: ConversationTurn,
) -> Result<TurnOutcome> {
    let ConversationAttemptRuntime {
        db,
        config: config_source,
        docker,
        event_bus,
        elicitation_broker,
        turn_controls,
        retry_capacity,
        project_processes,
        conversation_processes,
        runtime_lifecycle,
        harness_runtime,
        control_plane_port,
        control_plane_token,
    } = runtime;
    let queue = ConversationTurnQueue::new(db.clone());
    if !queue.is_running(&turn.id)? {
        return Ok(TurnOutcome::Finished);
    }
    let manager = ConversationManager::new(db.clone());
    let conversation = manager.get(&turn.conversation_id)?;
    let (_runtime_lifecycle_guard, config, repository) = prepare_repository_for_turn(
        &db,
        &config_source,
        &turn.agent_id,
        &docker,
        &project_processes,
        &conversation_processes,
        &runtime_lifecycle,
    )
    .await?;
    let agent = config
        .agents
        .iter()
        .find(|agent| agent.name == turn.agent_id)
        .ok_or_else(|| Error::AgentNotFound {
            name: turn.agent_id.clone(),
        })?;
    let kind = resolve_runner_kind(agent)?;
    if !queue.is_running(&turn.id)? {
        return Ok(TurnOutcome::Finished);
    }
    let github = if repository.active {
        discover_github_access(&db, &repository.active_root).await?
    } else {
        None
    };
    let mut spec = build_spec(&config, agent, &kind, &docker, &repository, github.as_ref())?;
    let collaboration_token =
        configure_local_collaboration_access(&db, &config, agent, &mut spec, &docker).await?;
    crate::proxy::service::configure_runner(
        &docker,
        &config.system.data_dir,
        &db.installation_id()?,
        &config.proxy,
        agent,
        &mut spec,
        control_plane_port,
    )
    .await?;
    let container_workspace = spec
        .working_dir
        .clone()
        .unwrap_or_else(|| repository.container_root.clone());
    let visualization_roots = visualization_source_roots(
        &repository.bootstrap_root,
        &repository.container_bootstrap,
        agent,
    );
    let built_in_image = is_builtin_runner_image_for_kind(&spec.image, &kind);
    let image_ready =
        retained_runner_image_ready(&docker, agent, &mut spec, built_in_image).await?;
    if !image_ready {
        let local_fallback = match local_runner_image_alias(&spec.image) {
            Some(image) if runner_image_ready(&docker, image, built_in_image, agent).await => {
                Some(image)
            }
            _ => None,
        };
        if let Some(local_image) = local_fallback {
            spec.image = local_image.to_string();
        } else {
            docker.pull_image(&spec.image).await?;
        }
    }

    let mut mcp_servers = configured_mcp_servers(&config, agent)?;
    let bundled_control_tools = docker
        .image_has_label(
            &spec.image,
            "io.xpressclaw.protocol",
            BUILT_IN_RUNNER_PROTOCOL,
        )
        .await;
    let journal = crate::connect::ConnectJournal::new(db.clone());
    let connected_command = journal.command_for_execution(&turn.id)?;
    let connected = connected_command.is_some() || journal.is_linked(&turn.conversation_id)?;
    if connected
        && (!bundled_control_tools
            || agent
                .runner
                .mcp_servers
                .iter()
                .any(|name| name == "xpressclaw"))
    {
        return Err(Error::Backend(
            "Xpress AI Connect requires the bundled XpressClaw control tools".into(),
        ));
    }
    let github_mcp_attached = configure_bundled_github_mcp(
        &agent.runner,
        &kind,
        bundled_control_tools,
        &mut spec.environment,
    )?;
    let presentation_runtime = presentation_runtime_available(&docker, &spec.image).await;
    let presentation_support =
        configure_codex_presentations(&kind, presentation_runtime, &mut spec.environment)?;
    if bundled_control_tools
        && !agent
            .runner
            .mcp_servers
            .iter()
            .any(|name| name == "xpressclaw")
    {
        mcp_servers.push(xpressclaw_control_mcp_server_for_context(
            &agent.name,
            None,
            Some(&turn.conversation_id),
            conversation.project_id.as_deref(),
            &repository.container_bootstrap,
            &repository.container_root,
            RunnerCallback {
                connected,
                command_id: connected_command.as_deref(),
                port: control_plane_port,
                token: control_plane_token.as_ref(),
                container_runtime: docker.runtime(),
                proxied: config.proxy.applies_to(agent.runner.proxy),
                collaboration_token: collaboration_token.as_deref(),
                thread_id: None,
            },
        ));
    }
    if github_mcp_attached {
        mcp_servers.push(github::mcp_server(&github::GithubMcpContext {
            control_plane_url: control_plane_url(
                control_plane_port,
                docker.runtime(),
                config.proxy.applies_to(agent.runner.proxy),
            ),
            control_plane_token: if connected {
                crate::connect::callback_capability(control_plane_token.as_ref(), &agent.name)
            } else {
                agent_callback_capability(control_plane_token.as_ref(), &agent.name)
            },
            agent_id: agent.name.clone(),
            workspace: repository.container_bootstrap.clone(),
            active_repository: repository.active.then(|| repository.container_root.clone()),
            task_id: None,
            thread_id: None,
            review_lifecycle: false,
        }));
    }
    let pi_mcp_bridge = kind == "pi"
        && docker
            .image_has_label(&spec.image, "io.xpressclaw.pi-mcp", PI_MCP_BRIDGE_LABEL)
            .await;
    let jouzu_mcp_bridge = kind == "jouzu"
        && docker
            .image_has_label(
                &spec.image,
                "io.xpressclaw.jouzu-mcp",
                JOUZU_MCP_BRIDGE_LABEL,
            )
            .await;
    let (mcp_signature, pi_process_environment) = if pi_mcp_bridge {
        let bridge = configure_pi_mcp_bridge(
            &config.system.data_dir,
            &agent.name,
            Some(&turn.conversation_id),
            &mcp_servers,
            &mut spec,
        )?;
        mcp_servers.clear();
        (Some(bridge.signature), bridge.process_environment)
    } else if jouzu_mcp_bridge {
        let bridge = configure_jouzu_mcp_bridge(
            &config.system.data_dir,
            &agent.name,
            Some(&turn.conversation_id),
            &mcp_servers,
            &mut spec,
        )?;
        mcp_servers.clear();
        (Some(bridge.signature), bridge.process_environment)
    } else {
        (None, Vec::new())
    };

    if !queue.is_running(&turn.id)? {
        return Ok(TurnOutcome::Finished);
    }

    let Some((_runtime_lifecycle_guard, base)) = start_project_with_recovery(
        &db,
        &docker,
        &agent.name,
        &spec,
        &project_processes,
        &conversation_processes,
        &runtime_lifecycle,
        _runtime_lifecycle_guard,
        &config_source,
        &config,
        Some(harness_runtime.as_ref()),
    )
    .await?
    else {
        return Ok(TurnOutcome::RetryPreparation);
    };
    docker.restore_forwards(&db, &agent.name).await;
    let live = conversation_processes
        .get_or_start(
            &docker,
            &turn.conversation_id,
            &turn.agent_id,
            &base,
            &spec,
            &pi_process_environment,
            base.overlay_version.as_deref(),
        )
        .await?;
    let session = queue.session(&turn.conversation_id, &turn.agent_id)?;
    let session_start = session
        .native_session_id
        .map(AcpSessionStart::Resume)
        .unwrap_or(AcpSessionStart::New);
    let previous_trigger_message_id = conversation_prompt_boundary(&queue, &turn, &session_start)?;
    let content = build_conversation_prompt(
        &manager,
        &conversation,
        &turn,
        agent,
        &session_start,
        previous_trigger_message_id,
    )?;
    let mut prompt = AgentPrompt {
        content,
        attachments: conversation_prompt_attachments(&manager, &turn)?,
    };
    stage_prompt_files(&mut prompt, &container_workspace, |request| {
        docker.container_files(&turn.agent_id, request)
    })
    .await?;
    turn_controls.begin_attempt(&turn.id);
    if !queue.is_running(&turn.id)? {
        turn_controls.finish_attempt(&turn.id);
        conversation_processes
            .retire_agent(&turn.conversation_id, &turn.agent_id)
            .await;
        return Ok(TurnOutcome::Finished);
    }
    if !queue.start_response(&turn.id)? {
        turn_controls.finish_attempt(&turn.id);
        conversation_processes
            .retire_agent(&turn.conversation_id, &turn.agent_id)
            .await;
        return Ok(TurnOutcome::Finished);
    }
    event_bus.send(
        &turn.conversation_id,
        ConversationEvent::Thinking {
            agent_id: turn.agent_id.clone(),
        },
    );
    let recorder = AcpEventRecorder::for_conversation(
        db.clone(),
        turn.conversation_id.clone(),
        turn.agent_id.clone(),
        turn.id.clone(),
        kind.clone(),
    );
    if let Err(error) = DashboardManager::new(db.clone()).capture_git_baseline(
        "conversation_turn",
        &turn.id,
        conversation.project_id.as_deref(),
        &turn.agent_id,
        &repository.active_root,
    ) {
        warn!(%error, turn_id = turn.id, "failed to capture conversation Git baseline");
    }
    let mut result = live
        .process
        .run_turn(
            AcpTurnRuntime::for_conversation(recorder, elicitation_broker, turn_controls.clone())
                .with_retry_capacity(retry_capacity),
            session_start,
            Path::new(&container_workspace),
            &prompt.content,
            AcpTurnOptions {
                model: agent.runner.model.clone(),
                session_config: agent.runner.session_config.clone(),
                optional_session_config_ids: agent.runner.session_config.keys().cloned().collect(),
                mcp_servers,
                mcp_signature,
                additional_directories: presentation_support.additional_directories,
                image_attachments: prompt.attachments,
            },
        )
        .await;
    record_container_exit_on_failure(&docker, &live.container_id, &mut result).await;
    if let Err(error) =
        DashboardManager::new(db.clone()).record_git_snapshot("conversation_turn", &turn.id, true)
    {
        warn!(%error, turn_id = turn.id, "failed to finalize conversation Git metrics");
    }
    turn_controls.finish_attempt(&turn.id);
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            conversation_processes
                .invalidate(&turn.conversation_id, &turn.agent_id, &live.process)
                .await;
            if !queue.is_running(&turn.id)? {
                return Ok(TurnOutcome::Finished);
            }
            return Err(error);
        }
    };
    let visualizations = prepare_message_visualizations(&result.summary, &visualization_roots);
    let published = prepare_message_artifacts(&result.summary, &visualization_roots);
    let Some(message) = queue.complete_with_message_and_visualizations(
        &turn,
        &result.session_id,
        &SendMessage {
            sender_type: "agent".into(),
            sender_id: turn.agent_id.clone(),
            sender_name: Some(agent.context_label()),
            content: published.content,
            message_type: None,
        },
        &json!({ "conversation_turn_id": turn.id, "runner": kind }),
        &visualizations,
        &published.attachments,
    )?
    else {
        event_bus.send(&turn.conversation_id, ConversationEvent::Done);
        return Ok(TurnOutcome::Finished);
    };
    let mut message_value = json!(message);
    message_value["attachments"] = json!(manager.attachments(message.id).unwrap_or_default());
    message_value["visualizations"] = json!(manager.visualizations(message.id).unwrap_or_default());
    event_bus.send(
        &turn.conversation_id,
        ConversationEvent::Message {
            message: message_value,
        },
    );
    event_bus.send(&turn.conversation_id, ConversationEvent::Done);
    Ok(TurnOutcome::Finished)
}

/// Materialize only the triggering message's attachments. Older history keeps
/// download references so resuming a long conversation does not restage it all.
fn conversation_prompt_attachments(
    manager: &ConversationManager,
    turn: &ConversationTurn,
) -> Result<Vec<PromptImageAttachment>> {
    let Some(message_id) = turn.trigger_message_id else {
        return Ok(vec![]);
    };
    manager
        .attachments(message_id)?
        .into_iter()
        .map(|attachment| {
            let (attachment, data) =
                manager.attachment_data(&turn.conversation_id, &attachment.id)?;
            Ok(PromptImageAttachment {
                name: attachment.name,
                mime_type: attachment.mime_type,
                data,
            })
        })
        .collect()
}

fn build_conversation_prompt(
    manager: &ConversationManager,
    conversation: &crate::conversations::Conversation,
    turn: &ConversationTurn,
    agent: &AgentConfig,
    session_start: &AcpSessionStart,
    previous_trigger_message_id: Option<i64>,
) -> Result<String> {
    let messages = match (previous_trigger_message_id, turn.trigger_message_id) {
        (Some(after_id), Some(through_id)) => {
            manager.get_messages_between(&turn.conversation_id, after_id, through_id, 80)?
        }
        (None, Some(through_id)) => {
            manager.get_messages_between(&turn.conversation_id, 0, through_id, 80)?
        }
        (_, None) => manager.get_messages(&turn.conversation_id, 80, None)?,
    }
    .into_iter()
    .filter(|message| {
        matches!(session_start, AcpSessionStart::New)
            || message.sender_type != "agent"
            || message.sender_id != turn.agent_id
    })
    .collect::<Vec<_>>();
    let mut history = String::new();
    for message in messages {
        let name = message.sender_name.as_deref().unwrap_or(&message.sender_id);
        history.push_str(&format!("[{name}]: {}\n", message.content));
        for attachment in manager.attachments(message.id).unwrap_or_default() {
            history.push_str(&format!(
                "  [file: {} | attachment_id: {} | {} bytes]\n",
                attachment.name, attachment.id, attachment.size
            ));
        }
    }
    let history_label = if previous_trigger_message_id.is_some() {
        "New conversation activity since your previous response"
    } else {
        "Recent conversation history"
    };
    Ok(format!(
        "You are {} participating in the project conversation {:?}. Reply conversationally and concisely to the newest messages addressed to you. Your normal final response is automatically delivered to this project conversation; use it for your one final reply. Reserve send_conversation_message for genuine interim updates or publishing workspace files while you continue working. Never use the tool to duplicate your final response. You are in an independent chat lane, so do not duplicate a long-running task. If substantial work is needed, use create_conversation_task to create it and tell the participants. Use download_conversation_attachment with an attachment_id when you need to inspect a published file. Other Agents may be working in parallel.\n\nConversation ID: {}\nProject ID: {}\n\n{history_label}:\n{}",
        agent.context_label(),
        conversation.title.as_deref().unwrap_or("Untitled conversation"),
        turn.conversation_id,
        conversation.project_id.as_deref().unwrap_or("unassigned"),
        history,
    ))
}

/// Resumed sessions already retain completed history, while a fresh session
/// must reconstruct it. Cancelled and failed work remains a boundary in both
/// cases so rotating a session cannot put stopped work back into a prompt.
fn conversation_prompt_boundary(
    queue: &ConversationTurnQueue,
    turn: &ConversationTurn,
    session_start: &AcpSessionStart,
) -> Result<Option<i64>> {
    match turn.trigger_message_id {
        Some(trigger_message_id) => match session_start {
            AcpSessionStart::New => queue.last_interrupted_trigger_before(
                &turn.conversation_id,
                &turn.agent_id,
                trigger_message_id,
            ),
            AcpSessionStart::Resume(_)
            | AcpSessionStart::Fork(_)
            | AcpSessionStart::IsolatedFork(_) => queue.last_terminal_trigger_before(
                &turn.conversation_id,
                &turn.agent_id,
                trigger_message_id,
            ),
        },
        None => Ok(None),
    }
}

#[derive(Debug, Clone)]
struct RuntimeRepository {
    bootstrap_root: PathBuf,
    active_root: PathBuf,
    active: bool,
    git_dir: Option<PathBuf>,
    git_common_dir: Option<PathBuf>,
    container_bootstrap: String,
    container_root: String,
}

impl RuntimeRepository {
    fn from_inspection(inspection: RepositoryInspection, agent: &AgentConfig) -> Self {
        let bootstrap_root = inspection.bootstrap_root.clone();
        let active_root = inspection.active_root().to_path_buf();
        let git_dir = inspection
            .active
            .as_ref()
            .map(|candidate| candidate.git_dir().to_path_buf());
        let git_common_dir = inspection
            .active
            .as_ref()
            .map(|candidate| candidate.git_common_dir().to_path_buf());
        let container_bootstrap =
            container_workspace_path(&bootstrap_root, agent.runner.container_engine);
        let container_root =
            if agent.runner.container_engine == ContainerEngineAccess::Host && cfg!(unix) {
                active_root.display().to_string()
            } else {
                inspection
                    .active_relative_path()
                    .filter(|relative| *relative != ".")
                    .map(|relative| format!("{container_bootstrap}/{relative}"))
                    .unwrap_or_else(|| container_bootstrap.clone())
            };
        Self {
            bootstrap_root,
            active_root,
            active: inspection.active.is_some(),
            git_dir,
            git_common_dir,
            container_bootstrap,
            container_root,
        }
    }
}

async fn enter_agent_runtime_config(
    config: &Arc<RwLock<Arc<Config>>>,
    runtime_lifecycle: &NativeRuntimeLifecycle,
    agent_id: &str,
) -> (OwnedRwLockReadGuard<()>, Arc<Config>) {
    let guard = runtime_lifecycle.enter(agent_id).await;
    let config_snapshot = config.read().unwrap().clone();
    (guard, config_snapshot)
}

/// Settings recovery replaces the container, so it must wait for every Task
/// and Conversation lane to leave the shared runtime. Ordinary turns retain
/// their concurrent read lease. The backup is removed only after ACP starts.
#[allow(clippy::too_many_arguments)]
async fn start_project_with_recovery(
    db: &Arc<Database>,
    docker: &DockerManager,
    agent: &str,
    spec: &ContainerSpec,
    processes: &ProjectAcpProcesses,
    conversations: &ConversationAcpProcesses,
    lifecycle: &NativeRuntimeLifecycle,
    guard: OwnedRwLockReadGuard<()>,
    config: &Arc<RwLock<Arc<Config>>>,
    prepared_config: &Arc<Config>,
    harness_runtime: Option<&HarnessRuntimeManager>,
) -> Result<Option<(OwnedRwLockReadGuard<()>, ProjectAcpProcess)>> {
    let configured = prepared_config
        .agents
        .iter()
        .find(|configured| configured.name == agent)
        .ok_or_else(|| Error::AgentNotFound {
            name: agent.to_string(),
        })?;
    let runner_kind = resolve_runner_kind(configured)?;
    let live_overlay = uses_live_harness_overlay(&spec.image, &runner_kind);
    if live_overlay {
        if let Some(harness_runtime) = harness_runtime {
            if configured.runner.subscription_auth && prepared_config.system.auto_update_harnesses {
                // Compare host CLI against the image actually backing the
                // retained environment (not a newer configured image that has
                // not replaced the retained container yet).
                let effective_image = docker
                    .retained_project_image(agent)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| spec.image.clone());
                let image_version = docker
                    .image_label(&effective_image, "io.xpressclaw.runner.version")
                    .await;
                harness_runtime
                    .maybe_auto_update_for_host_mismatch(
                        docker,
                        &runner_kind,
                        image_version.as_deref(),
                        Some(&effective_image),
                        true,
                    )
                    .await;
            }
        }
    }
    let overlay_version = live_overlay
        .then(|| harness_runtime.and_then(|mgr| mgr.active_overlay_fingerprint(&runner_kind)))
        .flatten();
    if !docker
        .project_configuration_needs_recovery(agent, spec)
        .await?
    {
        if let Some(process) = processes
            .get_or_start_with_overlay(
                docker,
                agent,
                spec,
                &runner_kind,
                overlay_version.as_deref(),
                false,
            )
            .await?
        {
            return Ok(Some((guard, process)));
        }
    }
    drop(guard);
    let exclusive = lifecycle.slot(agent).write_owned().await;
    // Deletion may have won the write lease while this turn was waiting.
    AgentRegistry::new(db.clone()).get(agent)?;
    // Every prepared setting (mounts, credentials, MCP and session options)
    // came from this snapshot. If it changed during escalation, restart the
    // entire preparation path under a fresh lease before mutating the runtime.
    if !Arc::ptr_eq(&config.read().unwrap(), prepared_config) {
        return Ok(None);
    }
    let mut recovered_container = false;
    let overlay_version = live_overlay
        .then(|| harness_runtime.and_then(|mgr| mgr.active_overlay_fingerprint(&runner_kind)))
        .flatten();
    if docker
        .project_configuration_needs_recovery(agent, spec)
        .await?
    {
        docker.recover_project_configuration(agent, spec).await?;
        recovered_container = true;
        conversations.retire_agent_everywhere(agent).await;
        processes.retire_agent(agent).await;
    } else if processes
        .needs_restart_for_overlay(agent, spec, overlay_version.as_deref())
        .await?
    {
        // Quiesced exclusive lease guarantees no active conversation or task
        // lane is using the shared container while we restart it for the new
        // live harness overlay (without rebuilding or modifying the container).
        conversations.retire_agent_everywhere(agent).await;
        processes.retire_agent(agent).await;
    }
    let process = match processes
        .get_or_start_with_overlay(
            docker,
            agent,
            spec,
            &runner_kind,
            overlay_version.as_deref(),
            true,
        )
        .await
    {
        Ok(Some(process)) => process,
        Ok(None) => {
            return Err(Error::Container(
                "ACP process restart unexpectedly deferred under exclusive lease".to_string(),
            ));
        }
        Err(error) => {
            if recovered_container {
                if let Err(rollback) = docker.rollback_project_recovery(agent).await {
                    return Err(Error::Container(format!(
                        "Could not start the recovered environment: {error}. {rollback}"
                    )));
                }
            }
            return Err(error);
        }
    };
    if recovered_container {
        docker.finish_project_recovery(agent).await?;
    }
    Ok(Some((OwnedRwLockWriteGuard::downgrade(exclusive), process)))
}

async fn prepare_repository_for_turn(
    db: &Arc<Database>,
    config: &Arc<RwLock<Arc<Config>>>,
    agent_id: &str,
    docker: &DockerManager,
    project_processes: &ProjectAcpProcesses,
    conversation_processes: &ConversationAcpProcesses,
    runtime_lifecycle: &NativeRuntimeLifecycle,
) -> Result<(OwnedRwLockReadGuard<()>, Arc<Config>, RuntimeRepository)> {
    // Stable repositories retain the ordinary shared runtime path, so Task
    // and Conversation lanes for one Agent can continue concurrently.
    // Snapshot configuration only after entering the runtime boundary. An
    // update may commit while a dispatcher has claimed work, and that claimed
    // work must observe the new image after the update releases this lock.
    let (read_guard, config_snapshot) =
        enter_agent_runtime_config(config, runtime_lifecycle, agent_id).await;
    let agent = config_snapshot
        .agents
        .iter()
        .find(|agent| agent.name == agent_id)
        .ok_or_else(|| Error::AgentNotFound {
            name: agent_id.to_string(),
        })?;
    let bootstrap_root = resolved_workspace(&config_snapshot, agent);
    let inspection = inspect_repository_for_turn(db, agent_id, &bootstrap_root).await?;
    if !inspection.requires_boundary_change() {
        let repository = RuntimeRepository::from_inspection(inspection, agent);
        return Ok((read_guard, config_snapshot, repository));
    }

    // Repository reconciliation and destructive Project cleanup share the
    // same per-Agent write boundary. Recheck after escalation because another
    // turn or Project deletion may have completed while the read guard was
    // released. Downgrading atomically then prevents deletion from entering
    // between repository cleanup and the new turn.
    drop(read_guard);
    let lifecycle = runtime_lifecycle.slot(agent_id);
    let write_guard = lifecycle.write_owned().await;
    AgentRegistry::new(db.clone()).get(agent_id)?;
    let config_snapshot = config.read().unwrap().clone();
    let agent = config_snapshot
        .agents
        .iter()
        .find(|agent| agent.name == agent_id)
        .ok_or_else(|| Error::AgentNotFound {
            name: agent_id.to_string(),
        })?;
    let bootstrap_root = resolved_workspace(&config_snapshot, agent);
    let inspection = inspect_repository_for_turn(db, agent_id, &bootstrap_root).await?;
    let inspection = if inspection.requires_boundary_change() {
        let boundary = apply_repository_boundary_for_turn(db, agent_id, &bootstrap_root).await?;
        if boundary.changed {
            conversation_processes
                .retire_agent_everywhere(agent_id)
                .await;
            project_processes.retire_agent(agent_id).await;
            let _ = docker.stop_preserving(agent_id).await;
        }
        boundary.inspection
    } else {
        inspection
    };
    let guard = OwnedRwLockWriteGuard::downgrade(write_guard);
    let repository = RuntimeRepository::from_inspection(inspection, agent);
    Ok((guard, config_snapshot, repository))
}

async fn inspect_repository_for_turn(
    db: &Arc<Database>,
    agent_id: &str,
    bootstrap_root: &Path,
) -> Result<RepositoryInspection> {
    let db = db.clone();
    let agent_id = agent_id.to_string();
    let bootstrap_root = bootstrap_root.to_path_buf();
    run_repository_blocking(move || {
        AgentRepositoryManager::new(db).inspect(&agent_id, &bootstrap_root)
    })
    .await
}

async fn apply_repository_boundary_for_turn(
    db: &Arc<Database>,
    agent_id: &str,
    bootstrap_root: &Path,
) -> Result<RepositoryBoundaryResult> {
    let db = db.clone();
    let agent_id = agent_id.to_string();
    let bootstrap_root = bootstrap_root.to_path_buf();
    run_repository_blocking(move || {
        AgentRepositoryManager::new(db).apply_boundary(&agent_id, &bootstrap_root)
    })
    .await
}

async fn execute_item(runtime: NativeAttemptRuntime, item: QueueItem) -> Result<()> {
    loop {
        match execute_item_once(runtime.clone(), item.clone()).await? {
            TurnOutcome::Finished => return Ok(()),
            TurnOutcome::RetryPreparation => continue,
        }
    }
}

async fn execute_item_once(runtime: NativeAttemptRuntime, item: QueueItem) -> Result<TurnOutcome> {
    let NativeAttemptRuntime {
        db,
        config: config_source,
        docker,
        event_bus,
        elicitation_broker,
        turn_controls,
        retry_capacity,
        processes,
        conversation_processes,
        runtime_lifecycle,
        harness_runtime,
        control_plane_port,
        control_plane_token,
    } = runtime;
    let attempt_id = item
        .attempt_id
        .as_deref()
        .ok_or_else(|| Error::Task(format!("queue item {} has no work attempt", item.id)))?;
    // Picker choices are task preferences, not message payload. Freeze them
    // before asynchronous preparation; edits during this turn belong to the
    // next dispatch. No queue or automatic-continuation fencing is needed.
    let picker_preferences = crate::tasks::controls::preferences_for_thread(
        &db,
        &item.task_id,
        item.thread_id.as_deref(),
    )?;
    let (_runtime_lifecycle_guard, config, repository) = prepare_repository_for_turn(
        &db,
        &config_source,
        &item.agent_id,
        &docker,
        &processes,
        &conversation_processes,
        &runtime_lifecycle,
    )
    .await?;
    let agent = config
        .agents
        .iter()
        .find(|agent| agent.name == item.agent_id)
        .ok_or_else(|| Error::AgentNotFound {
            name: item.agent_id.clone(),
        })?;
    let resolved_thread_id = {
        let default_tid: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COALESCE(default_thread_id, id) FROM tasks WHERE id = ?1",
                    [&item.task_id],
                    |row| row.get(0),
                )
            })
            .unwrap_or_else(|_| item.task_id.clone());
        item.thread_id.clone().unwrap_or(default_tid)
    };
    let workflow_command =
        crate::workflows::commands::for_task(&db, &item.task_id)?.filter(|command| {
            db.with_conn(|conn| {
                conn.query_row(
                    "SELECT EXISTS(
                         SELECT 1
                         FROM workflow_step_executions e
                         JOIN tasks t ON t.id = e.task_id
                         LEFT JOIN task_threads th
                           ON th.id = COALESCE(e.thread_id, t.default_thread_id, t.id)
                          AND th.task_id = t.id
                         WHERE e.id = ?1
                           AND e.task_id = ?2
                           AND COALESCE(e.thread_id, t.default_thread_id, t.id) = ?3
                           AND COALESCE(th.agent_id, t.agent_id) = ?4
                     )",
                    rusqlite::params![
                        command.execution_id,
                        item.task_id,
                        resolved_thread_id,
                        item.agent_id
                    ],
                    |row| row.get::<_, bool>(0),
                )
            })
            .unwrap_or(false)
        });
    let connected_command =
        crate::connect::ConnectJournal::new(db.clone()).command_for_execution(attempt_id)?;
    let connected = connected_command.is_some();
    let kind = resolve_runner_kind(agent)?;
    let (session_start, mut prompt) =
        prepare_task_session_and_prompt(&db, &item, attempt_id, &kind)?;
    let requested_session_config = requested_session_config_for_thread(
        &db,
        agent,
        &item.task_id,
        item.thread_id.as_deref(),
        &kind,
        picker_preferences.as_ref(),
    )?;
    if connected {
        prompt.content = format!("You are executing an assigned Xpress AI task through XpressClaw's task runtime. Perform the requested work in this task. Do not create a replacement task for this assignment or defer implementation to a chat/task lane. Read its platform checklist with get_task, update the checklist as you work, and report the final platform task status using update_task_status. Create follow-up work only for genuinely separate scope. The platform owns scheduling and review; local wakeups, delegation, and automatic GitHub review continuation are unavailable.\n\n{}", prompt.content);
    }
    append_plan_lifecycle_guidance(&mut prompt.content);
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE work_attempts SET runner = ?1, prompt = ?2 WHERE id = ?3",
            rusqlite::params![kind, prompt.content, attempt_id],
        )
    })?;

    let sessions = SessionManager::new(db.clone());
    let preparing = sessions.transition_attempt(
        attempt_id,
        "preparing",
        &format!("Preparing {kind}"),
        None,
        None,
    )?;
    if finish_terminal_dispatch_after_worker_exit(&db, &item, &preparing.status)? {
        return Ok(TurnOutcome::Finished);
    }
    if let Some(conversation_id) = conversation_id(&db, &item.task_id) {
        event_bus.send(
            &conversation_id,
            ConversationEvent::Thinking {
                agent_id: item.agent_id.clone(),
            },
        );
    }
    let board = TaskBoard::new(db.clone());
    let task = board.get(&item.task_id)?;
    let task_project_id = board.project_id(&task.id)?;
    let capture_task_dashboard_metrics = dashboard_task_metrics_enabled(&task);
    let control_task_id = continuation_task_id(&task).map(str::to_owned);
    let github_review_lifecycle =
        !connected && control_task_id.is_some() && github_review_lifecycle_enabled(&task);
    board.refresh_execution_status(&item.task_id, TaskStatus::InProgress)?;

    if let AcpSessionStart::Resume(native_session_id) = &session_start {
        sessions.set_native_session(attempt_id, native_session_id)?;
    }
    let github = if repository.active {
        discover_github_access(&db, &repository.active_root).await?
    } else {
        None
    };
    let mut spec = build_spec(&config, agent, &kind, &docker, &repository, github.as_ref())?;
    let collaboration_token =
        configure_local_collaboration_access(&db, &config, agent, &mut spec, &docker).await?;
    crate::proxy::service::configure_runner(
        &docker,
        &config.system.data_dir,
        &db.installation_id()?,
        &config.proxy,
        agent,
        &mut spec,
        control_plane_port,
    )
    .await?;
    let container_workspace = spec
        .working_dir
        .clone()
        .unwrap_or_else(|| repository.container_root.clone());
    let visualization_roots = visualization_source_roots(
        &repository.bootstrap_root,
        &repository.container_bootstrap,
        agent,
    );
    let built_in_image = is_builtin_runner_image_for_kind(&spec.image, &kind);
    let image_ready =
        retained_runner_image_ready(&docker, agent, &mut spec, built_in_image).await?;
    if !image_ready {
        let local_fallback = match local_runner_image_alias(&spec.image) {
            Some(image) if runner_image_ready(&docker, image, built_in_image, agent).await => {
                Some(image)
            }
            _ => None,
        };
        if let Some(local_image) = local_fallback {
            spec.image = local_image.to_string();
        } else {
            let pulling = sessions.transition_attempt(
                attempt_id,
                "preparing",
                &format!("Pulling {kind} runner image"),
                None,
                None,
            )?;
            if finish_terminal_dispatch_after_worker_exit(&db, &item, &pulling.status)? {
                return Ok(TurnOutcome::Finished);
            }
            docker.pull_image(&spec.image).await?;
            if !runner_image_ready(&docker, &spec.image, built_in_image, agent).await {
                return Err(Error::Backend(format!(
                    "runner image {} is incompatible with the configured ACP or container-engine mode; rebuild it from the current Dockerfile",
                    spec.image
                )));
            }
        }
    }
    let current = sessions.get_attempt(attempt_id)?;
    if finish_terminal_dispatch_after_worker_exit(&db, &item, &current.status)? {
        return Ok(TurnOutcome::Finished);
    }
    let mut mcp_servers = configured_mcp_servers(&config, agent)?;
    let bundled_control_tools = docker
        .image_has_label(
            &spec.image,
            "io.xpressclaw.protocol",
            BUILT_IN_RUNNER_PROTOCOL,
        )
        .await;
    if connected
        && (!bundled_control_tools
            || agent
                .runner
                .mcp_servers
                .iter()
                .any(|name| name == "xpressclaw"))
    {
        return Err(Error::Backend(
            "Xpress AI Connect requires the bundled XpressClaw control tools".into(),
        ));
    }
    let github_mcp_attached = configure_bundled_github_mcp(
        &agent.runner,
        &kind,
        bundled_control_tools,
        &mut spec.environment,
    )?;
    let presentation_runtime = presentation_runtime_available(&docker, &spec.image).await;
    let presentation_support =
        configure_codex_presentations(&kind, presentation_runtime, &mut spec.environment)?;
    let control_thread_id = control_task_id.as_ref().map(|_| {
        item.thread_id.clone().unwrap_or_else(|| {
            task.default_thread_id
                .clone()
                .unwrap_or_else(|| task.id.clone())
        })
    });
    if bundled_control_tools
        && !agent
            .runner
            .mcp_servers
            .iter()
            .any(|name| name == "xpressclaw")
    {
        mcp_servers.push(xpressclaw_control_mcp_server_for_context(
            &agent.name,
            control_task_id.as_deref(),
            task.conversation_id.as_deref(),
            task_project_id.as_deref(),
            &repository.container_bootstrap,
            &repository.container_root,
            RunnerCallback {
                connected,
                command_id: connected_command.as_deref(),
                port: control_plane_port,
                token: control_plane_token.as_ref(),
                container_runtime: docker.runtime(),
                proxied: config.proxy.applies_to(agent.runner.proxy),
                collaboration_token: collaboration_token.as_deref(),
                thread_id: control_thread_id.as_deref(),
            },
        ));
    }
    if github_mcp_attached {
        mcp_servers.push(github::mcp_server(&github::GithubMcpContext {
            control_plane_url: control_plane_url(
                control_plane_port,
                docker.runtime(),
                config.proxy.applies_to(agent.runner.proxy),
            ),
            control_plane_token: if connected {
                crate::connect::callback_capability(control_plane_token.as_ref(), &agent.name)
            } else {
                agent_callback_capability(control_plane_token.as_ref(), &agent.name)
            },
            agent_id: agent.name.clone(),
            workspace: repository.container_bootstrap.clone(),
            active_repository: repository.active.then(|| repository.container_root.clone()),
            task_id: control_task_id.clone(),
            thread_id: control_thread_id.clone(),
            review_lifecycle: github_review_lifecycle,
        }));
    } else if github.is_some() && !bundled_control_tools {
        warn!(
            image = spec.image,
            repository = github.as_ref().map(|access| access.repository()),
            "runner image does not include the constrained GitHub MCP server"
        );
    }
    let pi_mcp_bridge = kind == "pi"
        && docker
            .image_has_label(&spec.image, "io.xpressclaw.pi-mcp", PI_MCP_BRIDGE_LABEL)
            .await;
    let jouzu_mcp_bridge = kind == "jouzu"
        && docker
            .image_has_label(
                &spec.image,
                "io.xpressclaw.jouzu-mcp",
                JOUZU_MCP_BRIDGE_LABEL,
            )
            .await;
    let mcp_signature = if pi_mcp_bridge {
        let bridge = configure_pi_mcp_bridge(
            &config.system.data_dir,
            &agent.name,
            None,
            &mcp_servers,
            &mut spec,
        )?;
        mcp_servers.clear();
        Some(bridge.signature)
    } else if jouzu_mcp_bridge {
        let bridge = configure_jouzu_mcp_bridge(
            &config.system.data_dir,
            &agent.name,
            None,
            &mcp_servers,
            &mut spec,
        )?;
        mcp_servers.clear();
        Some(bridge.signature)
    } else {
        None
    };
    if finish_terminal_dispatch_after_worker_exit(
        &db,
        &item,
        &sessions.get_attempt(attempt_id)?.status,
    )? {
        return Ok(TurnOutcome::Finished);
    }
    let workload_id = agent.name.as_str();
    let Some((_runtime_lifecycle_guard, live)) = start_project_with_recovery(
        &db,
        &docker,
        workload_id,
        &spec,
        &processes,
        &conversation_processes,
        &runtime_lifecycle,
        _runtime_lifecycle_guard,
        &config_source,
        &config,
        Some(harness_runtime.as_ref()),
    )
    .await?
    else {
        return Ok(TurnOutcome::RetryPreparation);
    };
    docker.restore_forwards(&db, workload_id).await;
    if let Err(error) = sessions.set_container(attempt_id, &live.container_id) {
        let _ = processes
            .stop_if_current(&docker, workload_id, &live.process)
            .await;
        return Err(error);
    }
    let running = match sessions.transition_attempt(
        attempt_id,
        "running",
        &if workflow_command.is_some() {
            "Running workflow command".into()
        } else {
            format!("{kind} is working over ACP")
        },
        None,
        None,
    ) {
        Ok(running) => running,
        Err(error) => {
            if processes
                .stop_if_current(&docker, workload_id, &live.process)
                .await
                .is_ok()
            {
                let _ = sessions.clear_container(attempt_id);
            }
            return Err(error);
        }
    };
    if attempt_is_terminal(&running.status) {
        if processes
            .stop_if_current(&docker, workload_id, &live.process)
            .await
            .is_ok()
        {
            let _ = sessions.clear_container(attempt_id);
        }
        let current = sessions.get_attempt(attempt_id)?;
        finish_terminal_dispatch_after_worker_exit(&db, &item, &current.status)?;
        return Ok(TurnOutcome::Finished);
    }

    if let Some(command) = workflow_command {
        let saved_result = match crate::workflows::commands::begin(&db, &command) {
            Ok(saved) => saved,
            Err(error) => {
                sessions.clear_container(attempt_id)?;
                return Err(error);
            }
        };
        let result = match saved_result {
            Some(result) => result,
            None => {
                let result = crate::tasks::directories::track(
                    &db,
                    &docker,
                    &item.task_id,
                    &item.agent_id,
                    attempt_id,
                    docker.workflow_command(
                        workload_id,
                        &container_workspace,
                        &repository.container_bootstrap,
                        &command,
                    ),
                )
                .await;
                sessions.clear_container(attempt_id)?;
                if finish_terminal_dispatch_after_worker_exit(
                    &db,
                    &item,
                    &sessions.get_attempt(attempt_id)?.status,
                )? {
                    return Ok(TurnOutcome::Finished);
                }
                let result = result?;
                crate::workflows::commands::save_result(&db, &command, &result)?;
                result
            }
        };
        sessions.clear_container(attempt_id)?;
        let output = result.json_output()?;
        sessions.add_artifact(
            attempt_id,
            "result",
            "Command result",
            Some(&output),
            None,
            json!({"protocol": "command", "execution_id": command.execution_id}),
        )?;
        if !result.succeeds(command.allow_failure) {
            fail_item(&db, &item, &output, &event_bus)?;
            return Ok(TurnOutcome::Finished);
        }
        if TaskConversation::new(db.clone())
            .complete_final_command_attempt(FinalAssistantAttempt {
                task_id: &item.task_id,
                queue_id: item.id,
                attempt_id,
                completion_summary: &format!(
                    "Command exited with status {}",
                    result.exit_code.unwrap_or(-1)
                ),
                content: &output,
                visualizations: &[],
                published_files: &[],
            })?
            .is_some()
        {
            // Command output is data, so it must not enter the model's
            // user-question or review heuristics.
            advance_workflow_attempt(&db, &item.task_id, attempt_id, "completed", &output);
            if board.complete_command_if_ready(&item.task_id)? {
                advance_workflow(&db, &item.task_id, "completed", &output);
            }
            sessions.refresh_status(&item.agent_id)?;
            publish_conversation_result(
                &db,
                &event_bus,
                &item,
                &agent.context_label(),
                &output,
                attempt_id,
                ConversationResultArtifacts {
                    visualizations: &[],
                    published_files: &[],
                },
            );
        }
        return Ok(TurnOutcome::Finished);
    }

    let attempt = sessions.get_attempt(attempt_id)?;
    let recorder = AcpEventRecorder::new(
        db.clone(),
        attempt.session_id.clone(),
        attempt_id,
        item.task_id.clone(),
        kind.clone(),
    );
    if capture_task_dashboard_metrics {
        if let Err(error) = DashboardManager::new(db.clone()).capture_git_baseline(
            "attempt",
            attempt_id,
            task_project_id.as_deref(),
            &item.agent_id,
            &repository.active_root,
        ) {
            warn!(%error, attempt_id, "failed to capture task Git baseline");
        }
    }
    let had_non_image_files = prompt
        .attachments
        .iter()
        .any(|attachment| !crate::tasks::attachments::is_prompt_image(&attachment.mime_type));
    stage_prompt_files(&mut prompt, &container_workspace, |request| {
        docker.container_files(workload_id, request)
    })
    .await?;
    if had_non_image_files {
        let _ = db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET prompt = ?1 WHERE id = ?2",
                rusqlite::params![prompt.content, attempt_id],
            )
        });
    }
    let mut turn = crate::tasks::directories::track(
        &db,
        &docker,
        &item.task_id,
        &item.agent_id,
        attempt_id,
        live.process.run_turn(
            AcpTurnRuntime::new(recorder, elicitation_broker, turn_controls)
                .with_retry_capacity(retry_capacity),
            session_start,
            Path::new(&container_workspace),
            &prompt.content,
            AcpTurnOptions {
                model: agent.runner.model.clone(),
                session_config: requested_session_config.values,
                optional_session_config_ids: requested_session_config.optional_ids,
                mcp_servers,
                mcp_signature,
                additional_directories: presentation_support.additional_directories,
                image_attachments: prompt.attachments,
            },
        ),
    )
    .await;
    record_container_exit_on_failure(&docker, &live.container_id, &mut turn).await;
    if capture_task_dashboard_metrics {
        if let Err(error) =
            DashboardManager::new(db.clone()).record_git_snapshot("attempt", attempt_id, true)
        {
            warn!(%error, attempt_id, "failed to finalize task Git metrics");
        }
    }
    if turn.is_err() && !live.process.is_alive() {
        processes
            .stop_if_current(&docker, workload_id, &live.process)
            .await?;
    }
    sessions.clear_container(attempt_id)?;
    let current = sessions.get_attempt(attempt_id)?;
    if finish_terminal_dispatch_after_worker_exit(&db, &item, &current.status)? {
        return Ok(TurnOutcome::Finished);
    }
    let mut turn = turn?;
    if turn.interrupted {
        sessions.add_artifact(
            attempt_id,
            "runner_output",
            "Interrupted ACP event transcript",
            Some(&turn.diagnostic),
            None,
            json!({ "protocol": "acp", "stop_reason": turn.stop_reason, "runner": kind }),
        )?;
        sessions.set_native_session(attempt_id, &turn.session_id)?;
        let interrupted = sessions.transition_attempt(
            attempt_id,
            "interrupted",
            "Agent interrupted to apply new guidance",
            None,
            None,
        )?;
        if interrupted.status != "interrupted" {
            return Ok(TurnOutcome::Finished);
        }
        let queue = TaskQueue::new(db.clone());
        queue.complete(item.id, "interrupted to apply new guidance")?;
        advance_workflow_attempt(
            &db,
            &item.task_id,
            attempt_id,
            "interrupted",
            "Agent interrupted to apply new guidance",
        );
        board.refresh_execution_status(&item.task_id, TaskStatus::Pending)?;
        sessions.refresh_status(&item.agent_id)?;
        return Ok(TurnOutcome::Finished);
    }
    let visualizations = prepare_message_visualizations(&turn.summary, &visualization_roots);
    let published = prepare_message_artifacts(&turn.summary, &visualization_roots);
    turn.summary = published.content;
    sessions.add_artifact(
        attempt_id,
        "runner_output",
        "ACP event transcript",
        Some(&turn.diagnostic),
        None,
        json!({ "protocol": "acp", "stop_reason": turn.stop_reason, "runner": kind }),
    )?;
    sessions.set_native_session(attempt_id, &turn.session_id)?;
    sessions.add_artifact(
        attempt_id,
        "result",
        "Attempt result",
        Some(&turn.summary),
        None,
        json!({ "protocol": "acp", "stop_reason": turn.stop_reason, "runner": kind }),
    )?;
    let completion_summary = truncate(&turn.summary, 2_000);
    let Some(_) = TaskConversation::new(db.clone()).complete_final_assistant_attempt(
        FinalAssistantAttempt {
            task_id: &item.task_id,
            queue_id: item.id,
            attempt_id,
            completion_summary: &completion_summary,
            content: &turn.summary,
            visualizations: &visualizations,
            published_files: &published.attachments,
        },
    )?
    else {
        return Ok(TurnOutcome::Finished);
    };
    finalize_successful_task_attempt(
        &db,
        &item.task_id,
        &item.agent_id,
        attempt_id,
        &turn.summary,
    )?;
    sessions.refresh_status(&item.agent_id)?;
    publish_conversation_result(
        &db,
        &event_bus,
        &item,
        &agent.context_label(),
        &turn.summary,
        attempt_id,
        ConversationResultArtifacts {
            visualizations: &visualizations,
            published_files: &published.attachments,
        },
    );
    Ok(TurnOutcome::Finished)
}

async fn record_container_exit_on_failure(
    docker: &DockerManager,
    container_id: &str,
    result: &mut Result<AcpTurnResult>,
) {
    let Err(Error::Backend(message)) = result else {
        return;
    };
    // The request error can reach the worker before the ACP actor observes EOF.
    // The bounded engine probe also covers that ordering.
    if let Some(detail) = docker.container_exit_detail(container_id).await {
        *message = format!("{detail}.\n\n{message}");
    }
}

fn attempt_is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn finish_terminal_dispatch_after_worker_exit(
    db: &Arc<Database>,
    item: &QueueItem,
    attempt_status: &str,
) -> Result<bool> {
    if !attempt_is_terminal(attempt_status) {
        return Ok(false);
    }
    TaskQueue::new(db.clone()).finalize_released_terminal_dispatch(item.id)?;
    Ok(true)
}

/// Advance a workflow-owned response before deciding whether the task is idle.
/// The callback may synchronously enqueue another fixed prompt, so the active-
/// response snapshot must be taken afterwards. Source gates advance only from
/// the ordered completion callback below, after review and subtask gates pass.
pub(super) fn finalize_successful_task_attempt(
    db: &Arc<Database>,
    task_id: &str,
    agent_id: &str,
    attempt_id: &str,
    output: &str,
) -> Result<Vec<Task>> {
    let queue = TaskQueue::new(db.clone());
    let board = TaskBoard::new(db.clone());
    let waiting_for_user = needs_user_input(output);
    if !waiting_for_user {
        advance_workflow_attempt(db, task_id, attempt_id, "completed", output);
    }
    if matches!(
        board.get(task_id)?.status,
        crate::tasks::board::TaskStatus::Completed | crate::tasks::board::TaskStatus::Cancelled
    ) {
        return Ok(Vec::new());
    }
    let (attempt_thread_id, thread_has_active): (Option<String>, bool) = db.with_conn(|conn| {
        let default_thread_id: String = conn
            .query_row(
                "SELECT COALESCE(default_thread_id, id) FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| task_id.to_string());
        let thread_id: String = conn
            .query_row(
                "SELECT COALESCE(thread_id, ?3)
                 FROM work_attempts
                 WHERE id = ?1 AND task_id = ?2",
                rusqlite::params![attempt_id, task_id, default_thread_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| default_thread_id.clone());
        let has_active: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM task_queue
                 WHERE task_id = ?1
                   AND COALESCE(thread_id, ?3) = ?2
                   AND status IN ('queued', 'running')
             ) OR EXISTS(
                 SELECT 1 FROM work_attempts
                 WHERE task_id = ?1
                   AND COALESCE(thread_id, ?3) = ?2
                   AND status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')
             )",
            rusqlite::params![task_id, thread_id, default_thread_id],
            |row| row.get(0),
        )?;
        Ok::<_, Error>((Some(thread_id), has_active))
    })?;
    let response_active = queue.has_active_response_for_task(task_id)?;
    if !thread_has_active && !waiting_for_user {
        board.defer_reported_subtasks_for_thread(
            task_id,
            attempt_thread_id.as_deref(),
            "successful_attempt_completed",
        )?;
    }
    let review_gate =
        crate::workers::github_review::GithubReviewManager::new(db.clone()).gate(task_id)?;
    let (multi_thread_task, any_thread_waiting): (bool, bool) = db.with_conn(|conn| {
        let multi: bool = conn.query_row(
            "SELECT COUNT(*) > 1 FROM task_threads WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )?;
        let waiting =
            crate::tasks::threads::TaskThreadManager::has_pending_input(conn, task_id, None)?;
        Ok::<_, Error>((multi, waiting))
    })?;
    if response_active
        || waiting_for_user
        || any_thread_waiting
        || matches!(
            review_gate,
            crate::workers::github_review::GithubReviewGate::Waiting
                | crate::workers::github_review::GithubReviewGate::NeedsInput
        )
    {
        board.refresh_execution_status(task_id, TaskStatus::InProgress)?;
        Ok(Vec::new())
    } else if board.has_active_thread_workflow(task_id)? {
        // Tasks with an active/waiting thread-mode workflow remain open until
        // the workflow finishes or the user explicitly completes them (ADR-050).
        board.refresh_execution_status(task_id, TaskStatus::InProgress)?;
        Ok(Vec::new())
    } else if multi_thread_task && !board.is_completed_workflow_root(task_id)? {
        // Multi-thread tasks normally remain open until the user or an attached
        // workflow completes the overall work item (ADR-050). However, if the
        // task had monitored pull requests and every one is now approved/merged
        // (for instance when PR approval landed while a sibling thread was still
        // finishing), re-evaluate completion now that the last attempt retired.
        let pr_satisfied = crate::workers::github_review::GithubReviewManager::new(db.clone())
            .has_satisfied_pull_requests(task_id)?;
        if pr_satisfied && board.subtasks_complete(task_id)? {
            board.complete_and_roll_up_with(task_id, None, |completed| {
                advance_workflow(db, &completed.id, "completed", output);
                Ok(())
            })
        } else {
            board.refresh_execution_status(task_id, TaskStatus::InProgress)?;
            Ok(Vec::new())
        }
    } else if board.subtasks_complete(task_id)? {
        board.complete_and_roll_up_with(
            task_id,
            (!multi_thread_task).then_some(agent_id),
            |completed| {
                advance_workflow(db, &completed.id, "completed", output);
                Ok(())
            },
        )
    } else {
        board.refresh_execution_status(task_id, TaskStatus::InProgress)?;
        Ok(Vec::new())
    }
}

fn fail_item(
    db: &Arc<Database>,
    item: &QueueItem,
    message: &str,
    event_bus: &Arc<ConversationEventBus>,
) -> Result<()> {
    let sessions = SessionManager::new(db.clone());
    if let Some(attempt_id) = item.attempt_id.as_deref() {
        if let Ok(attempt) = sessions.get_attempt(attempt_id) {
            // Cancellation updates the durable queue/task state before it
            // stops the container. The waiter may then observe a Docker error;
            // do not overwrite the user's cancellation with a failure.
            if finish_terminal_dispatch_after_worker_exit(db, item, &attempt.status)? {
                return Ok(());
            }
            let failed = sessions.transition_attempt(
                attempt_id,
                "failed",
                "Work attempt failed",
                None,
                Some(message),
            )?;
            if failed.status != "failed" {
                finish_terminal_dispatch_after_worker_exit(db, item, &failed.status)?;
                return Ok(());
            }
        }
    }
    let queue = TaskQueue::new(db.clone());
    queue.fail(item.id, message)?;
    let chat_message = format!(
        "The worker could not complete this turn.\n\n{}",
        truncate(message, 2_000)
    );
    if let Err(error) = TaskConversation::new(db.clone()).add_message_for_thread_with_attempt(
        &item.task_id,
        item.thread_id.as_deref(),
        item.attempt_id.as_deref(),
        "assistant",
        &chat_message,
    ) {
        warn!(%error, task_id = item.task_id, "failed to persist native task failure");
    }
    if let Some(attempt_id) = item.attempt_id.as_deref() {
        advance_workflow_attempt(db, &item.task_id, attempt_id, "failed", message);
    }
    let board = TaskBoard::new(db.clone());
    let _ = board.refresh_execution_status(&item.task_id, TaskStatus::Blocked);
    let _ = sessions.refresh_status(&item.agent_id);
    if let Some(conversation_id) = conversation_id(db, &item.task_id) {
        event_bus.send(
            &conversation_id,
            ConversationEvent::Error {
                agent_id: Some(item.agent_id.clone()),
                error: message.to_string(),
            },
        );
        event_bus.send(&conversation_id, ConversationEvent::Done);
    }
    Ok(())
}

fn conversation_id(db: &Arc<Database>, task_id: &str) -> Option<String> {
    TaskBoard::new(db.clone())
        .get(task_id)
        .ok()
        .and_then(|task| task.conversation_id)
}

struct ConversationResultArtifacts<'a> {
    visualizations: &'a [PreparedVisualization],
    published_files: &'a [crate::message_artifacts::PublishedFileAttachment],
}

fn publish_conversation_result(
    db: &Arc<Database>,
    event_bus: &Arc<ConversationEventBus>,
    item: &QueueItem,
    sender_name: &str,
    content: &str,
    attempt_id: &str,
    artifacts: ConversationResultArtifacts<'_>,
) {
    let Some(conversation_id) = conversation_id(db, &item.task_id) else {
        return;
    };
    let manager = ConversationManager::new(db.clone());
    let attachments = artifacts
        .published_files
        .iter()
        .map(|attachment| NewConversationAttachment {
            name: bound_published_file_name(&attachment.name),
            mime_type: attachment.mime_type.clone(),
            data: attachment.data.clone(),
            source_task_id: Some(item.task_id.clone()),
        })
        .collect::<Vec<_>>();
    if let Ok((message, _, _)) = manager.send_agent_routed_message_with_visualizations(
        &conversation_id,
        &SendMessage {
            sender_type: "agent".to_string(),
            sender_id: item.agent_id.clone(),
            sender_name: Some(sender_name.to_string()),
            content: content.to_string(),
            message_type: Some("task_result".to_string()),
        },
        Some(&item.task_id),
        &attachments,
        Some(attempt_id),
        artifacts.visualizations,
    ) {
        let mut message_value = json!(message);
        message_value["attachments"] = json!(manager.attachments(message.id).unwrap_or_default());
        message_value["visualizations"] =
            json!(manager.visualizations(message.id).unwrap_or_default());
        event_bus.send(
            &conversation_id,
            ConversationEvent::Message {
                message: message_value,
            },
        );
    }
    let _ = manager.mark_processed(&conversation_id);
    event_bus.send(&conversation_id, ConversationEvent::Done);
}

fn advance_workflow(db: &Arc<Database>, task_id: &str, status: &str, output: &str) {
    let engine = crate::workflows::engine::WorkflowEngine::new(db.clone());
    if engine
        .find_execution_by_task(task_id)
        .is_ok_and(|execution| execution.is_some())
    {
        if let Err(error) = engine.on_task_completed(task_id, status, output) {
            warn!(task_id, status, error = %error, "failed to advance workflow");
        }
    }
}

fn advance_workflow_attempt(
    db: &Arc<Database>,
    task_id: &str,
    attempt_id: &str,
    status: &str,
    output: &str,
) {
    if let Err(error) = crate::workflows::engine::WorkflowEngine::new(db.clone())
        .on_attempt_completed(task_id, attempt_id, status, output)
    {
        warn!(
            task_id,
            attempt_id,
            status,
            error = %error,
            "failed to advance workflow-owned response attempt"
        );
    }
}

pub fn resolve_runner_kind(agent: &AgentConfig) -> Result<String> {
    if agent.runner.kind != "auto" {
        let configured = agent.runner.kind.to_lowercase();
        return Ok(canonical_agent_kind(&configured)
            .unwrap_or(configured.as_str())
            .to_string());
    }
    let backend = agent.backend.to_lowercase();
    if let Some(kind) = infer_agent_kind_from_backend(&backend) {
        Ok(kind.to_string())
    } else if !agent.runner.command.is_empty() {
        Ok("custom".to_string())
    } else {
        Err(Error::Backend(format!(
            "session '{}' needs runner.kind or runner.command (backend was '{}')",
            agent.name, agent.backend
        )))
    }
}

struct AgentPrompt {
    content: String,
    attachments: Vec<PromptImageAttachment>,
}

async fn stage_prompt_files<F, Fut>(
    prompt: &mut AgentPrompt,
    container_workspace: &str,
    mut stage: F,
) -> Result<()>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    use crate::tasks::attachments::is_prompt_image;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let mut images = Vec::new();
    for attachment in std::mem::take(&mut prompt.attachments) {
        if is_prompt_image(&attachment.mime_type) {
            images.push(attachment);
            continue;
        }
        let staged = stage(json!({
            "operation": "stage",
            "workspace": container_workspace,
            "name": attachment.name,
            "data": STANDARD.encode(&attachment.data),
        }))
        .await?;
        let path = staged["path"]
            .as_str()
            .ok_or_else(|| Error::Task("Container did not return the staged upload path".into()))?;
        prompt.content.push_str(&format!("\n\nAttached file (inspect with your file tools): {}\n", serde_json::json!({"name":attachment.name, "path":path, "mime_type":attachment.mime_type})));
    }
    prompt.attachments = images;
    Ok(())
}

const PLAN_LIFECYCLE_GUIDANCE: &str = "<xpressclaw-plan-lifecycle>\n\
ACP plan items are current-turn checklists, not durable future work. Before finishing, mark completed current-turn items complete and do not leave speculative review, approval, merge, or other future work in progress. Use create_task with this task as parent when work must be explicitly delegated and block completion.\n\
</xpressclaw-plan-lifecycle>";

fn append_plan_lifecycle_guidance(prompt: &mut String) {
    if prompt.contains(PLAN_LIFECYCLE_GUIDANCE) {
        return;
    }
    if !prompt.trim().is_empty() {
        prompt.push_str("\n\n");
    }
    prompt.push_str(PLAN_LIFECYCLE_GUIDANCE);
}

fn prepend_unresumed_interrupted_prompt(
    db: &Arc<Database>,
    item: &QueueItem,
    attempt_id: &str,
    prompt: &mut AgentPrompt,
) -> Result<()> {
    // Each platform command supplies its own authorized context. A fresh native
    // session must not revive an earlier command's interrupted instructions.
    if crate::tasks::delegation_notifications::is_recovery(db, attempt_id)?
        || crate::connect::ConnectJournal::new(db.clone())
            .command_for_execution(attempt_id)?
            .is_some()
    {
        return Ok(());
    }
    let resolved_thread_id = item.thread_id.as_deref().unwrap_or(item.task_id.as_str());
    let previous_prompt: Option<String> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT prompt FROM work_attempts
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
               AND id != ?3 AND status = 'interrupted'
               AND native_session_id IS NULL AND prompt != ''
             ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
            rusqlite::params![item.task_id, resolved_thread_id, attempt_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
    })?;
    let Some(previous_prompt) = previous_prompt else {
        return Ok(());
    };
    if prompt.content.trim().is_empty() {
        prompt.content = previous_prompt;
    } else if prompt.content != previous_prompt
        && !prompt
            .content
            .starts_with(&format!("{previous_prompt}\n\n"))
    {
        prompt.content = format!(
            "{previous_prompt}\n\nAdditional guidance from the user:\n{}",
            prompt.content
        );
    }
    Ok(())
}

fn build_prompt(db: &Arc<Database>, item: &QueueItem, attempt_id: &str) -> Result<AgentPrompt> {
    // Connect v1 admits one text message, including authorized platform history,
    // per command. Reusing the Task must not replay any earlier command, even
    // when it was cancelled/failed before recording a started_at boundary.
    let connected_prompt: Option<Option<String>> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT m.content FROM connect_commands c
             LEFT JOIN work_attempts a ON a.id=c.attempt_id AND a.task_id=c.task_id
             LEFT JOIN task_messages m ON m.id=a.trigger_message_id
               AND m.task_id=c.task_id AND m.task_id=?2 AND m.role='user'
             WHERE c.attempt_id=?1",
            rusqlite::params![attempt_id, item.task_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
    })?;
    if let Some(content) = connected_prompt {
        return Ok(AgentPrompt {
            content: content.ok_or_else(|| {
                Error::Task("Connected task command is missing its owned prompt message".into())
            })?,
            attachments: Vec::new(),
        });
    }
    let recovery = crate::tasks::delegation_notifications::prompt(db, &item.task_id, attempt_id)?;
    let task = TaskBoard::new(db.clone()).get(&item.task_id)?;
    let thread_id = item
        .thread_id
        .as_deref()
        .or(task.default_thread_id.as_deref())
        .unwrap_or(&item.task_id);
    let (previous_trigger_message_id, previous_started, trigger_message_id) =
        db.with_conn(|conn| {
            let trigger_message_id = conn.query_row(
                "SELECT trigger_message_id FROM work_attempts WHERE id = ?1 AND task_id = ?2",
                rusqlite::params![attempt_id, item.task_id],
                |row| row.get::<_, Option<i64>>(0),
            )?;
            let previous = conn
                .query_row(
                    "SELECT trigger_message_id, started_at FROM work_attempts
                     WHERE task_id = ?1
                       AND COALESCE(thread_id, task_id) = ?5
                       AND id != ?2 AND started_at IS NOT NULL
                       AND (?4 OR NOT (status = 'interrupted' AND native_session_id IS NULL))
                       AND (?3 IS NULL OR trigger_message_id IS NULL OR trigger_message_id < ?3)
                     ORDER BY trigger_message_id DESC, created_at DESC, rowid DESC LIMIT 1",
                    rusqlite::params![
                        item.task_id,
                        attempt_id,
                        trigger_message_id,
                        recovery.is_some(),
                        thread_id
                    ],
                    |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let (previous_trigger_message_id, previous_started) = previous
                .map(|(trigger_message_id, started_at)| (trigger_message_id, Some(started_at)))
                .unwrap_or_default();
            Ok::<_, Error>((
                previous_trigger_message_id,
                previous_started,
                trigger_message_id,
            ))
        })?;
    let pending_user_messages = TaskConversation::new(db.clone())
        .get_user_messages_for_attempt_in_thread(
            &item.task_id,
            Some(thread_id),
            previous_trigger_message_id,
            previous_started.as_deref(),
            trigger_message_id,
            Some(attempt_id),
        )?;
    if recovery.is_some() || !pending_user_messages.is_empty() {
        let guidance = pending_user_messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let attachments = pending_user_messages
            .into_iter()
            .flat_map(|message| message.attachments)
            .collect();
        let content = match recovery {
            Some(notification) if guidance.is_empty() => notification,
            Some(notification) => {
                format!("{notification}\n\nPending guidance from the user:\n{guidance}")
            }
            None => guidance,
        };
        return Ok(AgentPrompt {
            content,
            attachments,
        });
    }

    Ok(AgentPrompt {
        content: task_initial_request(&task),
        attachments: Vec::new(),
    })
}

fn task_initial_request(task: &crate::tasks::board::Task) -> String {
    let description = task
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty());
    let from_project_composer = matches!(
        task.context
            .as_ref()
            .and_then(|context| context.get("origin"))
            .and_then(Value::as_str),
        Some("session_message" | "task_fork")
    );
    match (description, from_project_composer) {
        (Some(description), true) => description.to_string(),
        (Some(description), false) => format!("{}\n\n{}", task.title, description),
        (None, _) => task.title.clone(),
    }
}

const MAX_RESTORED_CONTEXT_MESSAGES: usize = 24;
const MAX_RESTORED_MESSAGE_BYTES: usize = 2_000;
const MAX_RESTORED_CONTEXT_BYTES: usize = 16_000;
const STAGED_FILE_PREFIX: &str = "Attached file (inspect with your file tools): ";

fn prepare_task_session_and_prompt(
    db: &Arc<Database>,
    item: &QueueItem,
    attempt_id: &str,
    runner: &str,
) -> Result<(AcpSessionStart, AgentPrompt)> {
    let preferred = preferred_session_start(db, item, runner)?;
    let session_start = if runner == "antigravity" {
        antigravity::task_session(db, &item.agent_id, preferred.clone())?
    } else {
        preferred.clone()
    };
    let mut prompt = build_prompt(db, item, attempt_id)?;
    let restored_rejected_context = if runner == "antigravity" {
        let replaced_rejected_session =
            preferred != AcpSessionStart::New && session_start == AcpSessionStart::New;
        restore_rejected_antigravity_prompt(
            db,
            item,
            attempt_id,
            replaced_rejected_session,
            &mut prompt,
        )?
    } else {
        false
    };
    if session_start == AcpSessionStart::New && !restored_rejected_context {
        prepend_unresumed_interrupted_prompt(db, item, attempt_id, &mut prompt)?;
    }
    Ok((session_start, prompt))
}

fn format_text_only_messages(
    messages: &[crate::tasks::conversation::TaskMessage],
) -> (String, usize) {
    if messages.is_empty() {
        return (String::new(), 0);
    }
    let window_start = messages.len().saturating_sub(MAX_RESTORED_CONTEXT_MESSAGES);
    let window = &messages[window_start..];
    let mut omitted = window_start;
    let mut entries = Vec::new();
    let mut total_bytes = 0usize;
    for (offset, message) in window.iter().rev().enumerate() {
        let text = truncate(message.content.trim(), MAX_RESTORED_MESSAGE_BYTES);
        let mut entry = if text.is_empty() {
            format!("[{}]:", message.role)
        } else {
            format!("[{}]: {text}", message.role)
        };
        for attachment in &message.attachments {
            entry.push_str(&format!(
                "\n  [attached file (not reattached): {} | {} | {} bytes]",
                attachment.name, attachment.mime_type, attachment.size
            ));
        }
        let added_bytes = entry.len() + if entries.is_empty() { 0 } else { 2 };
        if !entries.is_empty() && total_bytes + added_bytes > MAX_RESTORED_CONTEXT_BYTES {
            omitted += window.len() - offset;
            break;
        }
        total_bytes += added_bytes;
        entries.push(entry);
    }
    entries.reverse();
    let mut formatted = String::new();
    if omitted > 0 {
        formatted.push_str(&format!(
            "[... {omitted} earlier message{} omitted ...]\n\n",
            if omitted == 1 { "" } else { "s" }
        ));
    }
    formatted.push_str(&entries.join("\n\n"));
    (formatted, omitted)
}

fn staged_file_references_for_thread(
    db: &Arc<Database>,
    task_id: &str,
    thread_id: &str,
    exclude_attempt_id: Option<&str>,
) -> Result<Vec<String>> {
    let prompts: Vec<String> = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT prompt FROM work_attempts
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
               AND (?3 IS NULL OR id != ?3)
               AND prompt LIKE '%Attached file (inspect with your file tools): %'
             ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![task_id, thread_id, exclude_attempt_id],
                |row| row.get(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok::<_, Error>(rows)
    })?;
    let mut references = Vec::new();
    for text in prompts {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with(STAGED_FILE_PREFIX) && !references.iter().any(|r| r == trimmed) {
                references.push(trimmed.to_string());
                if references.len() >= 16 {
                    return Ok(references);
                }
            }
        }
    }
    Ok(references)
}

fn load_attachments_for_messages(
    db: &Arc<Database>,
    message_ids: &[i64],
) -> Result<Vec<PromptImageAttachment>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT name, mime_type, data
             FROM task_message_attachments
             WHERE message_id = ?1
             ORDER BY created_at, id",
        )?;
        let mut attachments = Vec::new();
        for message_id in message_ids {
            let rows = stmt.query_map([message_id], |row| {
                Ok(PromptImageAttachment {
                    name: row.get(0)?,
                    mime_type: row.get(1)?,
                    data: row.get(2)?,
                })
            })?;
            for row in rows {
                attachments.push(row?);
            }
        }
        Ok::<_, Error>(attachments)
    })
}

/// Rebuild text-only task/thread context when Antigravity cannot reuse a
/// session that previously rejected media, without reattaching rejected media.
fn restore_rejected_antigravity_prompt(
    db: &Arc<Database>,
    item: &QueueItem,
    attempt_id: &str,
    replaced_rejected_session: bool,
    prompt: &mut AgentPrompt,
) -> Result<bool> {
    if crate::tasks::delegation_notifications::is_recovery(db, attempt_id)?
        || crate::connect::ConnectJournal::new(db.clone())
            .command_for_execution(attempt_id)?
            .is_some()
    {
        return Ok(false);
    }

    let board = TaskBoard::new(db.clone());
    let task = board.get(&item.task_id)?;
    let thread_id = item
        .thread_id
        .as_deref()
        .or(task.default_thread_id.as_deref())
        .unwrap_or(&item.task_id);
    let thread_rejected =
        antigravity::thread_ended_with_rejected_media(db, &item.task_id, thread_id, attempt_id)?;
    if !replaced_rejected_session && !thread_rejected {
        return Ok(false);
    }

    let (attempt_trigger_message_id, previous_trigger_message_id) = db.with_conn(|conn| {
        let trigger_message_id = conn.query_row(
            "SELECT trigger_message_id FROM work_attempts WHERE id = ?1 AND task_id = ?2",
            rusqlite::params![attempt_id, item.task_id],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let previous_trigger_message_id = conn
            .query_row(
                "SELECT trigger_message_id FROM work_attempts
                 WHERE task_id = ?1
                   AND COALESCE(thread_id, task_id) = ?4
                   AND id != ?2
                   AND (started_at IS NOT NULL OR status IN ('completed', 'failed'))
                   AND NOT (status = 'interrupted' AND native_session_id IS NULL)
                   AND (?3 IS NULL OR trigger_message_id IS NULL OR trigger_message_id <= ?3)
                 ORDER BY trigger_message_id DESC, created_at DESC, rowid DESC LIMIT 1",
                rusqlite::params![item.task_id, attempt_id, trigger_message_id, thread_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        Ok::<_, Error>((trigger_message_id, previous_trigger_message_id))
    })?;

    let conversation = TaskConversation::new(db.clone());
    let mut messages =
        conversation.get_messages_after_for_thread(&item.task_id, Some(thread_id), None)?;
    if let Some(tid) = attempt_trigger_message_id {
        messages.retain(|message| message.id <= tid);
    }

    let last_assistant_id = messages
        .iter()
        .rev()
        .find(|message| {
            message.role == "assistant"
                && attempt_trigger_message_id.is_none_or(|tid| message.id < tid)
        })
        .map(|message| message.id);
    let new_user_cutoff = match (previous_trigger_message_id, last_assistant_id) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let mut prior_messages = Vec::new();
    let mut new_user_messages = Vec::new();
    for message in messages {
        let is_new_user = message.role == "user"
            && match (attempt_trigger_message_id, new_user_cutoff) {
                (_, Some(cutoff)) => message.id > cutoff,
                (Some(tid), None) => message.id == tid,
                (None, None) => false,
            };
        if is_new_user {
            new_user_messages.push(message);
        } else {
            prior_messages.push(message);
        }
    }

    // If this turn is a brand-new thread/task whose preferred session was
    // rejected, check whether it was explicitly forked from another thread/task.
    if !thread_rejected && prior_messages.is_empty() {
        if !prompt.content.trim().contains(['\r', '\n'])
            && antigravity::is_slash_command(&prompt.content)
        {
            return Ok(false);
        }
        let threads = crate::tasks::threads::TaskThreadManager::new(db.clone());
        let thread = threads.get_for_task(&item.task_id, thread_id).ok();
        let is_default_thread = thread
            .as_ref()
            .map(|t| {
                t.id == task
                    .default_thread_id
                    .as_deref()
                    .unwrap_or(task.id.as_str())
            })
            .unwrap_or(true);
        let thread_fork_source = thread
            .as_ref()
            .and_then(|t| t.fork_source_thread_id.as_deref())
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let task_fork_source_thread = is_default_thread
            .then(|| {
                task.context
                    .as_ref()
                    .and_then(|context| context.get("fork_source_thread_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            })
            .flatten();
        let task_fork_source_task = is_default_thread
            .then(|| {
                task.context
                    .as_ref()
                    .and_then(|context| context.get("fork_source_task_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            })
            .flatten();

        let resolved_source: Option<(String, Option<String>)> =
            if let Some(source_thread_id) = thread_fork_source {
                Some((item.task_id.clone(), Some(source_thread_id.to_string())))
            } else if let Some(source_thread_id) = task_fork_source_thread {
                let source_task_id = task_fork_source_task
                    .map(ToString::to_string)
                    .or_else(|| threads.get(source_thread_id).ok().map(|t| t.task_id))
                    .unwrap_or_else(|| item.task_id.clone());
                Some((source_task_id, Some(source_thread_id.to_string())))
            } else {
                task_fork_source_task.map(|source_task_id| (source_task_id.to_string(), None))
            };
        let Some((source_task_id, explicit_source_thread_id)) = resolved_source else {
            // Brand-new unrelated task that simply avoided inheriting a
            // rejected project session; its own prompt is already complete.
            return Ok(false);
        };
        let Ok(source_task) = board.get(&source_task_id) else {
            return Ok(false);
        };
        let source_thread_id = explicit_source_thread_id.unwrap_or_else(|| {
            source_task
                .default_thread_id
                .clone()
                .unwrap_or_else(|| source_task.id.clone())
        });
        let source_request = task_initial_request(&source_task);
        let source_messages = match conversation.get_messages_after_for_thread(
            &source_task.id,
            Some(&source_thread_id),
            None,
        ) {
            Ok(messages) => messages,
            Err(Error::TaskNotFound { .. }) => Vec::new(),
            Err(error) => return Err(error),
        };
        let source_staged =
            staged_file_references_for_thread(db, &source_task.id, &source_thread_id, None)?;
        if source_messages.is_empty() && source_request.trim().is_empty() {
            return Ok(false);
        }
        let mut sections = vec![
            "The previous Antigravity session was discarded after rejecting media input. Continue in this fresh text-only session using the prior context below without reattaching rejected media.".to_string(),
        ];
        let (history, omitted) = format_text_only_messages(&source_messages);
        let first_user_matches = omitted == 0
            && source_messages
                .first()
                .is_some_and(|m| m.role == "user" && m.content.trim() == source_request.trim());
        if !source_request.trim().is_empty() && !first_user_matches {
            sections.push(format!(
                "Original task request:\n{}",
                truncate(source_request.trim(), MAX_RESTORED_MESSAGE_BYTES)
            ));
        }
        if !history.is_empty() {
            sections.push(format!("Prior thread history (text-only):\n{history}"));
        }
        if !source_staged.is_empty() {
            sections.push(format!(
                "Previously staged files:\n{}",
                source_staged.join("\n")
            ));
        }
        if !prompt.content.trim().is_empty() {
            sections.push(format!("Current request:\n{}", prompt.content.trim()));
        }
        prompt.content = sections.join("\n\n");
        return Ok(true);
    }

    let task_request = task_initial_request(&task);
    let (history, omitted) = format_text_only_messages(&prior_messages);
    let staged_files =
        staged_file_references_for_thread(db, &item.task_id, thread_id, Some(attempt_id))?;

    let mut sections = vec![
        "The previous Antigravity session was discarded after rejecting media input. Continue in this fresh text-only session using the prior task context below without reattaching rejected media.".to_string(),
    ];
    let first_user_matches = omitted == 0
        && prior_messages
            .first()
            .is_some_and(|m| m.role == "user" && m.content.trim() == task_request.trim());
    if !task_request.trim().is_empty() && !first_user_matches {
        sections.push(format!(
            "Original task request:\n{}",
            truncate(task_request.trim(), MAX_RESTORED_MESSAGE_BYTES)
        ));
    }
    if !history.is_empty() {
        sections.push(format!("Prior thread history (text-only):\n{history}"));
    }
    if !staged_files.is_empty() {
        sections.push(format!(
            "Previously staged files:\n{}",
            staged_files.join("\n")
        ));
    }

    if !new_user_messages.is_empty() {
        let guidance = new_user_messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let new_ids: Vec<i64> = new_user_messages.iter().map(|message| message.id).collect();
        prompt.attachments = load_attachments_for_messages(db, &new_ids)?;
        if new_user_messages.len() == 1
            && !guidance.trim().contains(['\r', '\n'])
            && antigravity::is_slash_command(&guidance)
        {
            prompt.content = guidance;
            return Ok(true);
        }
        sections.push(format!("New guidance from the user:\n{guidance}"));
    } else {
        sections.push(
            "Continue from the prior task context above without reattaching rejected media."
                .to_string(),
        );
        prompt.attachments.clear();
    }
    prompt.content = sections.join("\n\n");
    Ok(true)
}

/// Pick how this task enters its ACP conversation.
///
/// Follow-ups resume the task's branch while it is still active. Reopening an
/// older task forks its saved branch, and first turns fork either their
/// dependency or the project's active branch. Agents without `session/fork`
/// support fall back to resuming the selected source inside `run_turn`.
#[cfg(test)]
fn session_start(db: &Arc<Database>, item: &QueueItem, runner: &str) -> Result<AcpSessionStart> {
    let start = preferred_session_start(db, item, runner)?;
    if runner == "antigravity" {
        return antigravity::task_session(db, &item.agent_id, start);
    }
    Ok(start)
}

fn preferred_session_start(
    db: &Arc<Database>,
    item: &QueueItem,
    runner: &str,
) -> Result<AcpSessionStart> {
    let board = TaskBoard::new(db.clone());
    let task = board.get(&item.task_id)?;
    let thread_id = item
        .thread_id
        .as_deref()
        .or(task.default_thread_id.as_deref())
        .unwrap_or(&item.task_id);
    let thread = crate::tasks::threads::TaskThreadManager::new(db.clone())
        .get_for_task(&item.task_id, thread_id)
        .ok();
    let sessions = SessionManager::new(db.clone());

    let thread_session = sessions
        .thread_control_attempt(thread_id, &item.agent_id, runner, false)?
        .and_then(|attempt| attempt.native_session_id.map(|native| (attempt.id, native)));

    let project_session: Option<(String, String)> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, native_session_id FROM work_attempts
             WHERE session_id = ?1 AND runner = ?2
               AND NOT EXISTS(SELECT 1 FROM connect_commands c WHERE c.attempt_id=work_attempts.id)
               AND native_session_id IS NOT NULL
               AND status IN ('completed', 'interrupted')
             ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
            rusqlite::params![item.agent_id, runner],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Error::from)
    })?;
    if let Some((thread_attempt_id, thread_session_id)) = thread_session {
        return if project_session
            .as_ref()
            .is_some_and(|(project_attempt_id, _)| project_attempt_id != &thread_attempt_id)
        {
            Ok(AcpSessionStart::Fork(thread_session_id))
        } else {
            Ok(AcpSessionStart::Resume(thread_session_id))
        };
    }

    if let Some(fork_source_thread_id) = thread
        .as_ref()
        .and_then(|t| t.fork_source_thread_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        let source_session =
            sessions.thread_fork_source_session(fork_source_thread_id, &item.agent_id, runner)?;
        return Ok(source_session.map_or(AcpSessionStart::New, AcpSessionStart::IsolatedFork));
    }

    let thread_start_new = thread
        .as_ref()
        .and_then(|t| t.context.as_ref())
        .and_then(|context| context.get("session_mode"))
        .and_then(Value::as_str)
        == Some("new");
    if thread_start_new {
        return Ok(AcpSessionStart::New);
    }

    let is_default_thread = thread
        .as_ref()
        .map(|t| {
            t.id == task
                .default_thread_id
                .as_deref()
                .unwrap_or(task.id.as_str())
        })
        .unwrap_or(true);
    if !is_default_thread {
        // Non-fork secondary threads with no saved local session start fresh
        // rather than inheriting another unrelated project conversation.
        return Ok(AcpSessionStart::New);
    }
    if is_default_thread {
        if let Some(fork_source_thread_id) = task
            .context
            .as_ref()
            .and_then(|context| context.get("fork_source_thread_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            let source_session = sessions.thread_fork_source_session(
                fork_source_thread_id,
                &item.agent_id,
                runner,
            )?;
            return Ok(source_session.map_or(AcpSessionStart::New, AcpSessionStart::IsolatedFork));
        }

        if let Some(fork_source_task_id) = task
            .context
            .as_ref()
            .and_then(|context| context.get("fork_source_task_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            let source_session =
                sessions.task_fork_source_session(fork_source_task_id, &item.agent_id, runner)?;
            return Ok(source_session.map_or(AcpSessionStart::New, AcpSessionStart::Fork));
        }
    }

    let dependency_session: Option<String> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT a.native_session_id
             FROM task_dependencies d
             JOIN work_attempts a ON a.task_id = d.depends_on_id
             WHERE d.task_id = ?1 AND a.session_id = ?2 AND a.runner = ?3
               AND a.native_session_id IS NOT NULL
               AND a.status IN ('completed', 'interrupted')
             ORDER BY COALESCE(a.completed_at, a.created_at) DESC, a.rowid DESC LIMIT 1",
            rusqlite::params![item.task_id, item.agent_id, runner],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
    })?;
    if let Some(dependency_session) = dependency_session {
        return Ok(AcpSessionStart::Fork(dependency_session));
    }

    let start_new = task
        .context
        .as_ref()
        .and_then(|context| context.get("session_mode"))
        .and_then(Value::as_str)
        == Some("new");
    if start_new {
        return Ok(AcpSessionStart::New);
    }

    Ok(
        project_session.map_or(AcpSessionStart::New, |(_, session_id)| {
            AcpSessionStart::Fork(session_id)
        }),
    )
}

/// Resolve the compatible image backing an Agent's retained environment.
/// Readiness and preparation use the same non-mutating check as dispatch.
pub async fn compatible_retained_runner_image(
    docker: &DockerManager,
    agent: &AgentConfig,
    built_in_image: bool,
) -> Result<Option<String>> {
    let retained = docker.retained_project_image(&agent.name).await?;
    if let Some(image) = retained.as_ref() {
        let requested_kind = resolve_runner_kind(agent)?;
        let retained_kind = docker.image_label(image, "io.xpressclaw.agent").await;
        if retained_kind
            .as_deref()
            .is_some_and(|kind| kind != requested_kind)
            || (built_in_image && retained_kind.is_none())
        {
            return Err(Error::Backend(format!(
                "This Agent's retained environment uses {} and cannot be reused for the selected {requested_kind} harness. Installed tools and files have been preserved. Rebuild the environment in Agent settings > Harness to use the selected harness, or restore the previous harness settings.",
                retained_kind.as_deref().map(|kind| format!("the {kind} harness")).unwrap_or_else(|| "an image without a declared harness".into())
            )));
        }
    }
    if let Some(image) = retained.as_deref() {
        if !runner_image_ready(docker, image, built_in_image, agent).await {
            return Err(Error::Backend("This Agent's retained environment does not support the selected harness capabilities. It has been preserved; restore the previous settings or explicitly rebuild it in Agent settings > Harness.".into()));
        }
    }
    Ok(retained)
}

async fn retained_runner_image_ready(
    docker: &DockerManager,
    agent: &AgentConfig,
    spec: &mut ContainerSpec,
    built_in_image: bool,
) -> Result<bool> {
    if let Some(image) = compatible_retained_runner_image(docker, agent, built_in_image).await? {
        spec.image = image;
        return Ok(true);
    }
    Ok(runner_image_ready(docker, &spec.image, built_in_image, agent).await)
}

async fn runner_image_ready(
    docker: &DockerManager,
    image: &str,
    built_in_image: bool,
    agent: &AgentConfig,
) -> bool {
    let mcp_bridge_kind = built_in_image
        .then(|| resolve_runner_kind(agent).ok())
        .flatten();
    runner_image_compatible(
        docker,
        image,
        built_in_image,
        built_in_image && agent.runner.container_engine == ContainerEngineAccess::Host,
        mcp_bridge_kind.as_deref(),
    )
    .await
}

/// Apply the one compatibility contract used by readiness checks and the
/// dispatcher. Keeping this in the core worker module prevents the UI from
/// accepting a stale local image that the dispatcher will reject (or vice
/// versa), which otherwise turns Prepare runner into an unnecessary registry
/// pull.
pub async fn runner_image_compatible(
    docker: &DockerManager,
    image: &str,
    built_in_image: bool,
    host_engine_image: bool,
    mcp_bridge_kind: Option<&str>,
) -> bool {
    let mcp_bridge_ok = match mcp_bridge_kind {
        Some("pi") => {
            docker
                .image_has_label(image, "io.xpressclaw.pi-mcp", PI_MCP_BRIDGE_LABEL)
                .await
        }
        Some("jouzu") => {
            docker
                .image_has_label(image, "io.xpressclaw.jouzu-mcp", JOUZU_MCP_BRIDGE_LABEL)
                .await
        }
        _ => true,
    };
    docker.has_image(image).await
        && (!built_in_image
            || docker
                .image_has_label(image, "io.xpressclaw.protocol", BUILT_IN_RUNNER_PROTOCOL)
                .await)
        && (!host_engine_image
            || docker
                .image_has_label(image, "io.xpressclaw.container-engine", "host")
                .await)
        && mcp_bridge_ok
}

/// Exact image contract for the XpressClaw-owned Codex presentation workflow.
/// Custom images may opt in only by packaging the same paths and labels.
pub async fn presentation_runtime_available(docker: &DockerManager, image: &str) -> bool {
    docker
        .image_has_label(
            image,
            PRESENTATION_CAPABILITY_LABEL,
            PRESENTATION_CAPABILITY,
        )
        .await
        && docker
            .image_has_label(
                image,
                PRESENTATION_RUNTIME_VERSION_LABEL,
                PRESENTATION_RUNTIME_VERSION,
            )
            .await
}

fn configure_pi_mcp_bridge(
    data_dir: &Path,
    agent_id: &str,
    process_scope: Option<&str>,
    mcp_servers: &[McpServer],
    spec: &mut ContainerSpec,
) -> Result<PiMcpBridge> {
    // Pi reads MCP configuration from a file when its ACP process starts.
    // Serialize the small host-side publication step so a task and a newly
    // created conversation process cannot contend over temporary files.
    let _config_guard = PI_MCP_CONFIG_LOCK.lock().unwrap();
    if spec
        .volumes
        .iter()
        .any(|mount| container_paths_overlap(&mount.target, PI_MCP_CONFIG_DIR_TARGET))
    {
        return Err(Error::Backend(format!(
            "the Pi MCP bridge reserves container mount target {PI_MCP_CONFIG_DIR_TARGET}"
        )));
    }
    let encoded = pi_mcp_config(mcp_servers)?;
    let config_dir = pi_mcp_config_dir(data_dir, agent_id);
    std::fs::create_dir_all(&config_dir).map_err(|error| {
        Error::Backend(format!(
            "failed to create Pi MCP runtime directory {}: {error}",
            config_dir.display()
        ))
    })?;
    set_private_directory_permissions(&config_dir)?;

    let (config_path, process_environment) = if let Some(scope) = process_scope {
        let scope_hash = format!("{:x}", Sha256::digest(scope.as_bytes()));
        let process_dir = config_dir.join("processes").join(&scope_hash);
        std::fs::create_dir_all(&process_dir).map_err(|error| {
            Error::Backend(format!(
                "failed to create scoped Pi MCP runtime directory {}: {error}",
                process_dir.display()
            ))
        })?;
        set_private_directory_permissions(&config_dir.join("processes"))?;
        set_private_directory_permissions(&process_dir)?;

        // The retained container starts one primary ACP process as its init
        // command. Give that process a valid, context-free bootstrap file;
        // the independently exec'd conversation process receives its own
        // immutable path below. Never replace an active task's root config.
        let bootstrap_path = config_dir.join("config.json");
        if !bootstrap_path.exists() {
            write_private_atomic(&bootstrap_path, &pi_mcp_config(&[])?)?;
        }

        (
            process_dir.join("config.json"),
            vec![format!(
                "XPRESSCLAW_PI_MCP_CONFIG={PI_MCP_CONFIG_DIR_TARGET}/processes/{scope_hash}/config.json"
            )],
        )
    } else {
        (config_dir.join("config.json"), Vec::new())
    };
    write_private_atomic(&config_path, &encoded)?;

    spec.volumes.push(VolumeMount {
        source: config_dir.display().to_string(),
        target: PI_MCP_CONFIG_DIR_TARGET.to_string(),
        read_only: true,
        selinux_relabel: SelinuxRelabel::Shared,
    });
    spec.environment.retain(|variable| {
        !variable.starts_with("PI_ACP_PI_COMMAND=")
            && !variable.starts_with("XPRESSCLAW_PI_MCP_CONFIG=")
    });
    spec.environment
        .push(format!("PI_ACP_PI_COMMAND={PI_MCP_WRAPPER}"));
    spec.environment
        .push(format!("XPRESSCLAW_PI_MCP_CONFIG={PI_MCP_CONFIG_TARGET}"));

    Ok(PiMcpBridge {
        signature: format!("pi-mcp:{:x}", Sha256::digest(&encoded)),
        process_environment,
    })
}

fn container_paths_overlap(left: &str, right: &str) -> bool {
    let left = left.trim_end_matches('/');
    let right = right.trim_end_matches('/');
    left == right
        || left
            .strip_prefix(right)
            .is_some_and(|suffix| suffix.starts_with('/'))
        || right
            .strip_prefix(left)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn pi_mcp_config_dir(data_dir: &Path, agent_id: &str) -> PathBuf {
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    data_dir.join("runtime").join("pi-mcp").join(agent_hash)
}

fn jouzu_mcp_config_dir(data_dir: &Path, agent_id: &str) -> PathBuf {
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    data_dir.join("runtime").join("jouzu-mcp").join(agent_hash)
}

fn configure_jouzu_mcp_bridge(
    data_dir: &Path,
    agent_id: &str,
    process_scope: Option<&str>,
    mcp_servers: &[McpServer],
    spec: &mut ContainerSpec,
) -> Result<PiMcpBridge> {
    // Jouzu's ACP server rejects non-empty ACP `mcpServers` lists and instead
    // loads MCP servers in each `jouzu --mode rpc` session child. Mount a
    // private per-process runtime file read-only and register its servers via
    // `/opt/xpressclaw/jouzu-with-mcp` without touching the user's host config.
    let _config_guard = JOUZU_MCP_CONFIG_LOCK.lock().unwrap();
    if spec
        .volumes
        .iter()
        .any(|mount| container_paths_overlap(&mount.target, JOUZU_MCP_CONFIG_DIR_TARGET))
    {
        return Err(Error::Backend(format!(
            "the Jouzu MCP bridge reserves container mount target {JOUZU_MCP_CONFIG_DIR_TARGET}"
        )));
    }
    let encoded = jouzu_mcp_config(mcp_servers)?;
    let config_dir = jouzu_mcp_config_dir(data_dir, agent_id);
    std::fs::create_dir_all(&config_dir).map_err(|error| {
        Error::Backend(format!(
            "failed to create Jouzu MCP runtime directory {}: {error}",
            config_dir.display()
        ))
    })?;
    set_private_directory_permissions(&config_dir)?;

    let (config_path, process_environment) = if let Some(scope) = process_scope {
        let scope_hash = format!("{:x}", Sha256::digest(scope.as_bytes()));
        let process_dir = config_dir.join("processes").join(&scope_hash);
        std::fs::create_dir_all(&process_dir).map_err(|error| {
            Error::Backend(format!(
                "failed to create scoped Jouzu MCP runtime directory {}: {error}",
                process_dir.display()
            ))
        })?;
        set_private_directory_permissions(&config_dir.join("processes"))?;
        set_private_directory_permissions(&process_dir)?;

        let bootstrap_path = config_dir.join("config.json");
        if !bootstrap_path.exists() {
            write_private_atomic(&bootstrap_path, &jouzu_mcp_config(&[])?)?;
        }

        (
            process_dir.join("config.json"),
            vec![format!(
                "XPRESSCLAW_JOUZU_MCP_CONFIG={JOUZU_MCP_CONFIG_DIR_TARGET}/processes/{scope_hash}/config.json"
            )],
        )
    } else {
        (config_dir.join("config.json"), Vec::new())
    };
    write_private_atomic(&config_path, &encoded)?;

    spec.volumes.push(VolumeMount {
        source: config_dir.display().to_string(),
        target: JOUZU_MCP_CONFIG_DIR_TARGET.to_string(),
        read_only: true,
        selinux_relabel: SelinuxRelabel::Shared,
    });
    spec.environment
        .retain(|variable| !variable.starts_with("XPRESSCLAW_JOUZU_MCP_CONFIG="));
    spec.environment.push(format!(
        "XPRESSCLAW_JOUZU_MCP_CONFIG={JOUZU_MCP_CONFIG_TARGET}"
    ));
    if let Some(command) = spec.cmd.as_mut() {
        rewrite_jouzu_wrapper_command(command);
    }

    Ok(PiMcpBridge {
        signature: format!("jouzu-mcp:{:x}", Sha256::digest(&encoded)),
        process_environment,
    })
}

fn rewrite_jouzu_wrapper_command(command: &mut [String]) {
    let mut offset = 0;
    while command.len() >= offset + 5
        && command[offset] == "/bin/sh"
        && ((command[offset + 1] == "-c" && command[offset + 3] == "xpressclaw-harness")
            || (command[offset + 1] == "-lc" && command[offset + 3] == "xpressclaw-startup"))
    {
        offset += 4;
    }
    if command.get(offset).map(String::as_str) == Some("jouzu") {
        command[offset] = JOUZU_MCP_WRAPPER.to_string();
    }
}

fn jouzu_mcp_config(mcp_servers: &[McpServer]) -> Result<Vec<u8>> {
    let mut servers = serde_json::Map::new();
    let mut namespaces = std::collections::HashSet::new();
    for server in mcp_servers {
        let (name, mut definition) = jouzu_mcp_server(server)?;
        if matches!(name.as_str(), "xpressclaw" | "github") {
            definition.insert("exposure".to_string(), json!("direct"));
        }
        let namespace = name.replace('-', "_");
        if !namespaces.insert(namespace) {
            return Err(Error::Backend(format!(
                "Jouzu MCP configuration contains conflicting server name '{name}'"
            )));
        }
        if servers
            .insert(name.clone(), Value::Object(definition))
            .is_some()
        {
            return Err(Error::Backend(format!(
                "Jouzu MCP configuration contains duplicate server name '{name}'"
            )));
        }
    }
    serde_json::to_vec_pretty(&json!({ "mcpServers": servers })).map_err(Error::from)
}

fn jouzu_mcp_server(server: &McpServer) -> Result<(String, serde_json::Map<String, Value>)> {
    let mut definition = serde_json::Map::new();
    let name = match server {
        McpServer::Stdio(server) => {
            let command = server.command.to_str().ok_or_else(|| {
                Error::Backend(format!(
                    "Jouzu MCP server '{}' command is not valid UTF-8",
                    server.name
                ))
            })?;
            definition.insert("command".to_string(), json!(command));
            if !server.args.is_empty() {
                definition.insert("args".to_string(), json!(server.args));
            }
            if !server.env.is_empty() {
                let env = server
                    .env
                    .iter()
                    .map(|variable| (variable.name.clone(), json!(variable.value)))
                    .collect::<serde_json::Map<_, _>>();
                definition.insert("env".to_string(), Value::Object(env));
            }
            server.name.clone()
        }
        McpServer::Http(server) => {
            definition.insert("url".to_string(), json!(server.url));
            add_pi_mcp_headers(&mut definition, &server.headers);
            server.name.clone()
        }
        McpServer::Sse(server) => {
            return Err(Error::Backend(format!(
                "Jouzu does not support legacy SSE MCP server '{}'; configure a streamable HTTP or stdio server instead",
                server.name
            )));
        }
        _ => {
            return Err(Error::Backend(
                "Jouzu MCP bridge received an unsupported ACP MCP transport".to_string(),
            ));
        }
    };
    Ok((name, definition))
}

/// Remove XpressClaw-generated per-Agent runtime files after an Agent is
/// permanently deleted. Repository and managed-workspace directories are
/// intentionally outside these hashed runtime roots and are never touched.
pub fn remove_agent_runtime_state(data_dir: &Path, agent_id: &str) -> Result<()> {
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    for runtime_kind in [
        "pi-mcp",
        "jouzu-mcp",
        "ssh-known-hosts",
        "ssh-config",
        "git-worktrees",
    ] {
        let path = data_dir
            .join("runtime")
            .join(runtime_kind)
            .join(&agent_hash);
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::Backend(format!(
                    "failed to remove Agent runtime directory {}: {error}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

fn pi_mcp_config(mcp_servers: &[McpServer]) -> Result<Vec<u8>> {
    let mut servers = serde_json::Map::new();
    for server in mcp_servers {
        let (name, mut definition) = pi_mcp_server(server)?;
        if matches!(name.as_str(), "xpressclaw" | "github") {
            definition.insert("directTools".to_string(), Value::Bool(true));
        }
        if servers
            .insert(name.clone(), Value::Object(definition))
            .is_some()
        {
            return Err(Error::Backend(format!(
                "Pi MCP configuration contains duplicate server name '{name}'"
            )));
        }
    }
    serde_json::to_vec_pretty(&json!({ "mcpServers": servers })).map_err(Error::from)
}

fn pi_mcp_server(server: &McpServer) -> Result<(String, serde_json::Map<String, Value>)> {
    let mut definition = serde_json::Map::new();
    let name = match server {
        McpServer::Stdio(server) => {
            let command = server.command.to_str().ok_or_else(|| {
                Error::Backend(format!(
                    "Pi MCP server '{}' command is not valid UTF-8",
                    server.name
                ))
            })?;
            definition.insert("command".to_string(), json!(command));
            if !server.args.is_empty() {
                definition.insert("args".to_string(), json!(server.args));
            }
            if !server.env.is_empty() {
                let env = server
                    .env
                    .iter()
                    .map(|variable| (variable.name.clone(), json!(variable.value)))
                    .collect::<serde_json::Map<_, _>>();
                definition.insert("env".to_string(), Value::Object(env));
            }
            server.name.clone()
        }
        McpServer::Http(server) => {
            definition.insert("url".to_string(), json!(server.url));
            definition.insert("httpTransport".to_string(), json!("streamable-http"));
            add_pi_mcp_headers(&mut definition, &server.headers);
            server.name.clone()
        }
        McpServer::Sse(server) => {
            definition.insert("url".to_string(), json!(server.url));
            definition.insert("httpTransport".to_string(), json!("sse"));
            add_pi_mcp_headers(&mut definition, &server.headers);
            server.name.clone()
        }
        _ => {
            return Err(Error::Backend(
                "Pi MCP bridge received an unsupported ACP MCP transport".to_string(),
            ));
        }
    };
    Ok((name, definition))
}

fn add_pi_mcp_headers(definition: &mut serde_json::Map<String, Value>, headers: &[HttpHeader]) {
    if headers.is_empty() {
        return;
    }
    let headers = headers
        .iter()
        .map(|header| (header.name.clone(), json!(header.value)))
        .collect::<serde_json::Map<_, _>>();
    definition.insert("headers".to_string(), Value::Object(headers));
}

fn set_private_directory_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| {
                Error::Backend(format!(
                    "failed to protect private runtime directory {}: {error}",
                    path.display()
                ))
            },
        )?;
    }
    #[cfg(windows)]
    set_windows_owner_only_acl(path, true)?;
    #[cfg(not(any(unix, windows)))]
    let _ = path;
    Ok(())
}

fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(contents) {
        set_private_file_permissions(path)?;
        return Ok(());
    }
    let temporary = path.with_extension("json.tmp");
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|error| {
        Error::Backend(format!(
            "failed to create private runtime file {}: {error}",
            temporary.display()
        ))
    })?;
    set_private_file_permissions(&temporary)?;
    file.write_all(contents).map_err(|error| {
        Error::Backend(format!(
            "failed to write private runtime file {}: {error}",
            temporary.display()
        ))
    })?;
    file.sync_all().map_err(|error| {
        Error::Backend(format!(
            "failed to sync private runtime file {}: {error}",
            temporary.display()
        ))
    })?;
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(path).map_err(|error| {
            Error::Backend(format!(
                "failed to replace private runtime file {}: {error}",
                path.display()
            ))
        })?;
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        Error::Backend(format!(
            "failed to publish private runtime file {}: {error}",
            path.display()
        ))
    })?;
    set_private_file_permissions(path)
}

fn set_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                Error::Backend(format!(
                    "failed to protect private runtime file {}: {error}",
                    path.display()
                ))
            },
        )?;
    }
    #[cfg(windows)]
    set_windows_owner_only_acl(path, false)?;
    #[cfg(not(any(unix, windows)))]
    let _ = path;
    Ok(())
}

#[cfg(windows)]
struct WindowsLocalAllocation(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for WindowsLocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer was returned by a Windows security API that
            // documents LocalFree as its matching deallocator.
            unsafe {
                let _ = windows_sys::Win32::Foundation::LocalFree(self.0);
            }
        }
    }
}

/// Apply a protected owner-only DACL to a private file or directory.
///
/// This is public so other XpressClaw crates can use the same audited Windows
/// secret-storage primitive instead of inheriting a permissive parent ACL.
#[cfg(windows)]
pub fn set_windows_owner_only_acl(path: &Path, directory: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W,
        NO_MULTIPLE_TRUSTEE, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
        TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    let mut wide_path = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide_path.contains(&0) {
        return Err(Error::Backend(format!(
            "failed to protect private path {}: path contains a NUL character",
            path.display()
        )));
    }
    wide_path.push(0);

    let mut owner: PSID = null_mut();
    let mut security_descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `wide_path` is NUL-terminated and all output pointers remain
    // valid for the duration of the call. The returned descriptor is released
    // by `WindowsLocalAllocation` below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut security_descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(windows_acl_error("read owner for", path, status));
    }
    let _security_descriptor = WindowsLocalAllocation(security_descriptor);
    if owner.is_null() {
        return Err(Error::Backend(format!(
            "failed to protect private path {}: Windows returned no owner",
            path.display()
        )));
    }

    let access = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: SET_ACCESS,
        grfInheritance: if directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: owner.cast(),
        },
    };
    let mut acl: *mut ACL = null_mut();
    // SAFETY: `access` points at the owner SID held alive by
    // `_security_descriptor`; `acl` is an out pointer released below.
    let status = unsafe { SetEntriesInAclW(1, &access, null(), &mut acl) };
    if status != ERROR_SUCCESS {
        return Err(windows_acl_error("build ACL for", path, status));
    }
    let _acl = WindowsLocalAllocation(acl.cast());

    // SAFETY: The path and ACL remain valid for this call. A protected DACL
    // removes inherited access and leaves one full-control ACE for the owner.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(windows_acl_error("set ACL on", path, status));
    }
    Ok(())
}

#[cfg(windows)]
fn windows_acl_error(action: &str, path: &Path, status: u32) -> Error {
    Error::Backend(format!(
        "failed to {action} private path {}: {}",
        path.display(),
        std::io::Error::from_raw_os_error(status as i32)
    ))
}

fn configured_mcp_servers(config: &Config, agent: &AgentConfig) -> Result<Vec<McpServer>> {
    agent
        .runner
        .mcp_servers
        .iter()
        .map(|name| {
            let server = config.mcp_servers.get(name).ok_or_else(|| {
                Error::Backend(format!(
                    "harness references MCP server '{name}', but it is not configured"
                ))
            })?;
            mcp_server_from_config(name, server)
        })
        .collect()
}

fn continuation_task_id(task: &Task) -> Option<&str> {
    dashboard_task_metrics_enabled(task).then_some(task.id.as_str())
}

fn dashboard_task_metrics_enabled(task: &Task) -> bool {
    !task.hidden && task.task_type != "IDLE"
}

fn github_review_lifecycle_enabled(task: &Task) -> bool {
    task.context
        .as_ref()
        .and_then(|context| context.get("origin"))
        .and_then(Value::as_str)
        != Some("workflow")
}

fn control_plane_url(control_plane_port: u16, container_runtime: &str, proxied: bool) -> String {
    if proxied {
        return "http://xpressclaw-proxy:9080".into();
    }
    let host = if container_runtime == "podman" {
        "host.containers.internal"
    } else {
        "host.docker.internal"
    };
    format!("http://{host}:{control_plane_port}")
}

#[derive(Clone, Copy)]
struct RunnerCallback<'a> {
    connected: bool,
    command_id: Option<&'a str>,
    port: u16,
    token: &'a str,
    container_runtime: &'a str,
    proxied: bool,
    collaboration_token: Option<&'a str>,
    thread_id: Option<&'a str>,
}

#[cfg(test)]
fn xpressclaw_control_mcp_server(
    agent_id: &str,
    task_id: Option<&str>,
    control_plane_port: u16,
    container_runtime: &str,
) -> McpServer {
    xpressclaw_control_mcp_server_for_context(
        agent_id,
        task_id,
        None,
        None,
        "/workspace",
        "/workspace",
        RunnerCallback {
            connected: false,
            command_id: None,
            port: control_plane_port,
            token: "test-control-token",
            container_runtime,
            proxied: false,
            collaboration_token: None,
            thread_id: None,
        },
    )
}

fn xpressclaw_control_mcp_server_for_context(
    agent_id: &str,
    task_id: Option<&str>,
    conversation_id: Option<&str>,
    project_id: Option<&str>,
    workspace: &str,
    repository: &str,
    callback: RunnerCallback<'_>,
) -> McpServer {
    let mut env = vec![
        EnvVariable::new(
            "XPRESSCLAW_URL",
            control_plane_url(callback.port, callback.container_runtime, callback.proxied),
        ),
        EnvVariable::new("XPRESSCLAW_AGENT_ID", agent_id),
        EnvVariable::new("XPRESSCLAW_WORKSPACE", workspace),
        EnvVariable::new("XPRESSCLAW_REPOSITORY", repository),
        EnvVariable::new(
            "XPRESSCLAW_CONTROL_TOKEN",
            if callback.connected {
                crate::connect::callback_capability(callback.token, agent_id)
            } else {
                callback.token.to_string()
            },
        ),
    ];
    if let Some(command) = callback.command_id {
        env.push(EnvVariable::new("XPRESSCLAW_CONNECT_COMMAND_ID", command));
    }
    if callback.connected {
        env.push(EnvVariable::new("XPRESSCLAW_CONNECT", "1"));
    }
    if let Some(task_id) = task_id {
        env.push(EnvVariable::new("XPRESSCLAW_TASK_ID", task_id));
        if let Some(thread_id) = callback.thread_id {
            env.push(EnvVariable::new("XPRESSCLAW_THREAD_ID", thread_id));
        }
    }
    if let Some(conversation_id) = conversation_id {
        env.push(EnvVariable::new(
            "XPRESSCLAW_CONVERSATION_ID",
            conversation_id,
        ));
    }
    if let Some(project_id) = project_id {
        env.push(EnvVariable::new("XPRESSCLAW_PROJECT_ID", project_id));
    }
    if let Some(token) = callback.collaboration_token {
        env.push(EnvVariable::new("XPRESSCLAW_LOCAL_COLLABORATION", "1"));
        env.push(EnvVariable::new("XPRESSCLAW_COLLABORATION_TOKEN", token));
    }
    // The control MCP must move in lockstep with the control plane. Runner
    // images are cached independently and can legitimately remain on an older
    // build, so execute the source embedded in this XpressClaw binary instead
    // of the image's compatibility copy.
    McpServer::Stdio(
        McpServerStdio::new("xpressclaw", BUNDLED_CONTROL_MCP_COMMAND)
            .args(vec![
                "--input-type=module".to_string(),
                "--eval".to_string(),
                BUNDLED_CONTROL_MCP_SOURCE.to_string(),
            ])
            .env(env),
    )
}

async fn configure_local_collaboration_access(
    db: &Arc<Database>,
    config: &Config,
    agent: &AgentConfig,
    spec: &mut ContainerSpec,
    docker: &DockerManager,
) -> Result<Option<String>> {
    if !config.collaboration.agent_authorized(&agent.name) {
        return Ok(None);
    }
    let installation_id = db.installation_id()?;
    let network = collaboration_network_name(&installation_id);
    let network = docker
        .installation_network_present(&network)
        .await
        .then_some(network);
    configure_local_collaboration_access_for_network(config, agent, spec, network.as_deref())
}

fn configure_local_collaboration_access_for_network(
    config: &Config,
    agent: &AgentConfig,
    spec: &mut ContainerSpec,
    network: Option<&str>,
) -> Result<Option<String>> {
    if !config.collaboration.agent_authorized(&agent.name) {
        return Ok(None);
    }
    let Some(network) = network else {
        warn!(
            agent = %agent.name,
            "local collaboration network is unavailable or not owned by this installation; continuing without collaboration tools"
        );
        return Ok(None);
    };
    let secrets = match CollaborationSecrets::load(&config.system.data_dir) {
        Ok(Some(secrets)) => secrets,
        Ok(None) => {
            warn!(
                agent = %agent.name,
                "local collaboration credentials are unavailable; continuing without collaboration tools"
            );
            return Ok(None);
        }
        Err(error) => {
            warn!(
                agent = %agent.name,
                %error,
                "local collaboration credentials could not be loaded; continuing without collaboration tools"
            );
            return Ok(None);
        }
    };
    spec.network_mode = Some(network.to_string());
    Ok(Some(secrets.capability_token_for_agent(&agent.name)))
}

fn is_absolute_container_path(path: &str) -> bool {
    // MCP servers run inside the Linux harness container, so their command
    // paths must not be interpreted using the desktop host's path semantics.
    path.starts_with('/')
}

fn mcp_server_from_config(name: &str, config: &McpServerConfig) -> Result<McpServer> {
    let headers = || {
        config
            .headers
            .iter()
            .map(|(name, value)| HttpHeader::new(name, value))
            .collect::<Vec<_>>()
    };
    match config.server_type.as_str() {
        "stdio" => {
            let command = config
                .command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .ok_or_else(|| Error::Backend(format!("MCP server '{name}' has no command")))?;
            if !is_absolute_container_path(command) {
                return Err(Error::Backend(format!(
                    "MCP server '{name}' command must be an absolute path inside the harness container"
                )));
            }
            let env = config
                .env
                .iter()
                .map(|(name, value)| EnvVariable::new(name, value))
                .collect();
            Ok(McpServer::Stdio(
                McpServerStdio::new(name, command)
                    .args(config.args.clone())
                    .env(env),
            ))
        }
        "http" => {
            let url = config
                .url
                .as_deref()
                .ok_or_else(|| Error::Backend(format!("HTTP MCP server '{name}' has no URL")))?;
            Ok(McpServer::Http(
                McpServerHttp::new(name, url).headers(headers()),
            ))
        }
        "sse" => {
            let url = config
                .url
                .as_deref()
                .ok_or_else(|| Error::Backend(format!("SSE MCP server '{name}' has no URL")))?;
            Ok(McpServer::Sse(
                McpServerSse::new(name, url).headers(headers()),
            ))
        }
        other => Err(Error::Backend(format!(
            "MCP server '{name}' has unsupported transport '{other}'"
        ))),
    }
}

struct RequestedSessionConfig {
    values: HashMap<String, Value>,
    optional_ids: HashSet<String>,
}

/// Merge defaults, task requirements, frozen explicit picker preferences, and
/// legacy explicit message options newer than those preferences. Values stay keyed by opaque ACP option
/// IDs; the adapter remains the source of truth for what each option means.
#[cfg_attr(not(test), allow(dead_code))]
fn requested_session_config(
    db: &Arc<Database>,
    agent: &AgentConfig,
    task_id: &str,
    runner_kind: &str,
    picker: Option<&crate::tasks::controls::ControlPreferences>,
) -> Result<RequestedSessionConfig> {
    requested_session_config_for_thread(db, agent, task_id, None, runner_kind, picker)
}

fn requested_session_config_for_thread(
    db: &Arc<Database>,
    agent: &AgentConfig,
    task_id: &str,
    thread_id: Option<&str>,
    runner_kind: &str,
    picker: Option<&crate::tasks::controls::ControlPreferences>,
) -> Result<RequestedSessionConfig> {
    let mut requested = agent.runner.session_config.clone();
    let mut optional_ids = requested.keys().cloned().collect::<HashSet<_>>();
    let task = TaskBoard::new(db.clone()).get(task_id)?;
    let default_thread_id = task.default_thread_id.as_deref().unwrap_or(task_id);
    let resolved_thread_id = thread_id.unwrap_or(default_thread_id);
    let is_default_thread = resolved_thread_id == default_thread_id;
    // Legacy task-level composer overrides belong to Main; secondary threads
    // may target different ACP runners and must only apply their own
    // `task_threads.session_config`.
    if is_default_thread {
        if let Some(overrides) = task
            .context
            .as_ref()
            .and_then(|context| context.get("session_config"))
            .and_then(Value::as_object)
        {
            for (key, value) in overrides {
                requested.insert(key.clone(), value.clone());
                optional_ids.remove(key);
            }
        }
    }
    if let Ok(thread) = crate::tasks::threads::TaskThreadManager::new(db.clone())
        .get_for_task(task_id, resolved_thread_id)
    {
        if let Some(overrides) = thread.session_config.as_ref().and_then(Value::as_object) {
            for (key, value) in overrides {
                requested.insert(key.clone(), value.clone());
                optional_ids.remove(key);
            }
        }
    }

    if let Some(picker) =
        picker.filter(|p| p.scope.agent_id == agent.name && p.scope.runner_kind == runner_kind)
    {
        for (id, value) in &picker.values {
            requested.insert(id.clone(), value.clone());
            optional_ids.remove(id);
        }
    }
    let effective_thread_id = thread_id
        .or(task.default_thread_id.as_deref())
        .unwrap_or(task_id);
    let latest_message_payload: Option<String> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT payload FROM session_events
             WHERE task_id = ?1 AND event_type = 'task_message_received'
               AND id > ?2
               AND COALESCE(thread_id, task_id) = ?3
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![
                task_id,
                picker.map_or(0, |p| p.after_event_id),
                effective_thread_id
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
    })?;
    if let Some(overrides) = latest_message_payload
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .as_ref()
        .and_then(|payload| payload.get("config_options"))
        .and_then(Value::as_object)
    {
        for (key, value) in overrides {
            // Legacy callers can still submit explicit message configuration.
            // Preserve preference provenance when that merely echoes the
            // untouched runner value; changed values remain requirements.
            let unchanged_preference =
                optional_ids.contains(key) && requested.get(key) == Some(value);
            requested.insert(key.clone(), value.clone());
            if !unchanged_preference {
                optional_ids.remove(key);
            }
        }
    }
    Ok(RequestedSessionConfig {
        values: requested,
        optional_ids,
    })
}

fn repository_volume_mounts(
    data_dir: &Path,
    agent_id: &str,
    repository: &RuntimeRepository,
) -> Result<Vec<VolumeMount>> {
    let mut mounts = vec![VolumeMount {
        source: repository.bootstrap_root.display().to_string(),
        target: repository.container_bootstrap.clone(),
        read_only: false,
        selinux_relabel: SelinuxRelabel::Shared,
    }];
    let dot_git = repository.active_root.join(".git");
    let linked_worktree = std::fs::symlink_metadata(&dot_git)
        .ok()
        .is_some_and(|metadata| metadata.file_type().is_file());
    if !repository.active || !linked_worktree {
        return Ok(mounts);
    }

    let git_dir = repository.git_dir.as_deref().ok_or_else(|| {
        Error::Backend("active linked worktree has no authorized Git directory".to_string())
    })?;
    let git_common_dir = repository.git_common_dir.as_deref().ok_or_else(|| {
        Error::Backend("active linked worktree has no authorized common Git directory".to_string())
    })?;
    let container_git_dir = container_descendant_path(repository, git_dir)?;
    let container_git_common_dir = container_descendant_path(repository, git_common_dir)?;
    let topology = format!(
        "{}\0{container_git_dir}\0{container_git_common_dir}",
        repository.container_root
    );
    let topology_hash = format!("{:x}", Sha256::digest(topology.as_bytes()));
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    let runtime_dir = data_dir
        .join("runtime")
        .join("git-worktrees")
        .join(agent_hash)
        .join(topology_hash);
    let _redirect_guard = GIT_WORKTREE_REDIRECT_LOCK.lock().unwrap();
    std::fs::create_dir_all(&runtime_dir).map_err(|error| {
        Error::Backend(format!(
            "failed to create linked-worktree runtime directory {}: {error}",
            runtime_dir.display()
        ))
    })?;
    if let Some(agent_dir) = runtime_dir.parent() {
        set_private_directory_permissions(agent_dir)?;
    }
    set_private_directory_permissions(&runtime_dir)?;

    let dot_git_redirect = runtime_dir.join("dot-git");
    write_private_atomic(
        &dot_git_redirect,
        format!("gitdir: {container_git_dir}\n").as_bytes(),
    )?;
    mounts.push(VolumeMount {
        source: dot_git_redirect.display().to_string(),
        target: format!("{}/.git", repository.container_root),
        read_only: true,
        selinux_relabel: SelinuxRelabel::Shared,
    });

    if git_common_dir != git_dir {
        let host_commondir = git_dir.join("commondir");
        if !std::fs::symlink_metadata(&host_commondir)
            .ok()
            .is_some_and(|metadata| metadata.file_type().is_file())
        {
            return Err(Error::Backend(format!(
                "linked worktree Git directory {} has no regular commondir file",
                git_dir.display()
            )));
        }
        let common_redirect = runtime_dir.join("commondir");
        write_private_atomic(
            &common_redirect,
            format!("{container_git_common_dir}\n").as_bytes(),
        )?;
        mounts.push(VolumeMount {
            source: common_redirect.display().to_string(),
            target: format!("{container_git_dir}/commondir"),
            read_only: true,
            selinux_relabel: SelinuxRelabel::Shared,
        });
    }

    let host_gitdir_backlink = git_dir.join("gitdir");
    if std::fs::symlink_metadata(&host_gitdir_backlink)
        .ok()
        .is_some_and(|metadata| metadata.file_type().is_file())
    {
        let gitdir_backlink = runtime_dir.join("gitdir");
        write_private_atomic(
            &gitdir_backlink,
            format!("{}/.git\n", repository.container_root).as_bytes(),
        )?;
        mounts.push(VolumeMount {
            source: gitdir_backlink.display().to_string(),
            target: format!("{container_git_dir}/gitdir"),
            read_only: true,
            selinux_relabel: SelinuxRelabel::Shared,
        });
    }
    Ok(mounts)
}

fn container_descendant_path(repository: &RuntimeRepository, host_path: &Path) -> Result<String> {
    let relative = host_path
        .strip_prefix(&repository.bootstrap_root)
        .map_err(|_| {
            Error::Backend(format!(
                "Git metadata path {} leaves the Agent workspace {}",
                host_path.display(),
                repository.bootstrap_root.display()
            ))
        })?;
    let components = relative
        .components()
        .map(|component| match component {
            std::path::Component::Normal(value) => value.to_str().ok_or_else(|| {
                Error::Backend(format!(
                    "Git metadata path {} is not valid UTF-8",
                    host_path.display()
                ))
            }),
            _ => Err(Error::Backend(format!(
                "Git metadata path {} is not a normalized workspace descendant",
                host_path.display()
            ))),
        })
        .collect::<Result<Vec<_>>>()?;
    if components.is_empty() {
        Ok(repository.container_bootstrap.clone())
    } else {
        Ok(format!(
            "{}/{}",
            repository.container_bootstrap.trim_end_matches('/'),
            components.join("/")
        ))
    }
}

fn native_runner_uses_host_user(macos_host: bool, rootless: bool) -> bool {
    // macOS UIDs belong to the host, not the Linux VM. Keep the image's user
    // so its home remains writable. Rootless engines still need container root
    // to map bind mounts to the user running the engine.
    !macos_host || rootless
}

fn build_spec(
    config: &Config,
    agent: &AgentConfig,
    kind: &str,
    docker: &DockerManager,
    repository: &RuntimeRepository,
    github: Option<&github::GithubSessionAccess>,
) -> Result<ContainerSpec> {
    let image = resolved_runner_image(&agent.runner, kind)?;
    let live_overlay = uses_live_harness_overlay(&image, kind);
    let command = acp_command_for(&agent.runner, kind, &repository.container_root)?;
    let command = if live_overlay {
        wrap_command_with_harness_runtime(command, kind)
    } else {
        command
    };
    let command = with_startup_commands(command, &agent.runner.startup_commands);
    let mut volumes = repository_volume_mounts(&config.system.data_dir, &agent.name, repository)?;
    if live_overlay {
        volumes.push(harness_runtime_mount());
    }
    for volume in &agent.volumes {
        let mount = parse_volume(volume).ok_or_else(|| {
            Error::Backend(format!(
                "invalid additional mount {volume:?}; expected source:absolute-container-path[:options] with ro, rw, z, or Z options"
            ))
        })?;
        volumes.push(mount);
    }
    if agent.runner.subscription_auth {
        volumes.extend(auth_mounts(kind));
    }
    let mut environment = vec![
        "HOME=/home/node".to_string(),
        "CI=1".to_string(),
        "NO_COLOR=1".to_string(),
        "NO_BROWSER=1".to_string(),
    ];
    if agent.runner.ssh_agent_forwarding {
        if let Some(host_ssh) = host_ssh_directory() {
            mount_host_ssh_directory(&host_ssh, &mut volumes);
        }
        if let Some(access) = discover_host_ssh_agent() {
            let forwarding = ssh_agent_forwarding(
                cfg!(target_os = "macos"),
                docker.runtime(),
                docker.is_docker_desktop(),
            );
            // Pointing SSH_AUTH_SOCK and IdentityAgent at a socket the runtime
            // cannot carry aims every ssh call in the runner at a dead socket.
            // Leaving the agent out keeps the mounted ~/.ssh key files usable,
            // which is what ADR-036 promises when no agent is available.
            match forwarding.mount_source(&access.socket) {
                None => warn!(
                    "not forwarding a host SSH agent to agent '{}': {}",
                    agent.name,
                    forwarding.unsupported_reason().unwrap_or_default()
                ),
                Some(socket_mount_source) => {
                    let retained_known_hosts =
                        prepare_retained_ssh_known_hosts(&config.system.data_dir, &agent.name)?;
                    let forwarded_config = access
                        .config
                        .as_deref()
                        .map(|contents| {
                            prepare_forwarded_ssh_config(
                                &config.system.data_dir,
                                &agent.name,
                                contents,
                            )
                        })
                        .transpose()?;
                    apply_ssh_agent_forwarding(
                        &access,
                        &socket_mount_source,
                        &retained_known_hosts,
                        forwarded_config.as_deref(),
                        &mut volumes,
                        &mut environment,
                    );
                }
            }
        }
    }
    apply_codex_mode_default(kind, &agent.runner, &mut environment);
    apply_jouzu_defaults(kind, &agent.runner, &mut environment);
    apply_muse_defaults(kind, &agent.runner, &mut environment);
    let mut runner_environment = agent.runner.environment.iter().collect::<Vec<_>>();
    runner_environment.sort_by(|left, right| left.0.cmp(right.0));
    for (name, value) in runner_environment {
        if name.trim().is_empty() || name.contains('=') {
            return Err(Error::Backend(format!(
                "invalid harness environment variable name: {name:?}"
            )));
        }
        environment.push(format!("{name}={value}"));
    }
    github::extend_git_environment(&mut environment, github);
    if agent.runner.container_engine == ContainerEngineAccess::Host {
        let socket = docker.host_engine_socket().ok_or_else(|| {
            Error::DockerNotAvailable(
                "host container-engine access requires a local Docker-compatible Unix socket"
                    .to_string(),
            )
        })?;
        volumes.push(VolumeMount {
            source: socket.display().to_string(),
            target: "/var/run/docker.sock".to_string(),
            read_only: false,
            selinux_relabel: SelinuxRelabel::None,
        });
        environment.push("DOCKER_HOST=unix:///var/run/docker.sock".to_string());
    }

    let memory_limit = agent
        .runner
        .effective_memory_limit_bytes()
        .map_err(Error::Backend)?;

    Ok(ContainerSpec {
        image,
        memory_limit,
        cpu_limit: None,
        environment,
        volumes,
        network_mode: Some("bridge".to_string()),
        expose_port: None,
        cmd: Some(command),
        working_dir: Some(repository.container_root.clone()),
        run_as_host_user: native_runner_uses_host_user(
            cfg!(target_os = "macos"),
            docker.is_rootless(),
        ),
        // Antigravity's per-session worker treats a parent at PID 1 as dead.
        // An init process keeps its ACP front alive in the worker's parent check.
        init: (kind == "antigravity").then_some(true),
    })
}

/// Codex normally applies its own workspace sandbox inside the retained
/// XpressClaw container. The container is already the project security
/// boundary, so the nested sandbox only makes ordinary development tools less
/// reliable. Keep the adapter's explicit environment override authoritative.
fn apply_codex_mode_default(
    kind: &str,
    runner: &NativeRunnerConfig,
    environment: &mut Vec<String>,
) {
    if kind == "codex" && !runner.environment.contains_key(CODEX_INITIAL_AGENT_MODE) {
        environment.push(format!(
            "{CODEX_INITIAL_AGENT_MODE}={CODEX_FULL_ACCESS_MODE}"
        ));
    }
}

/// Keep Jouzu deterministic inside pinned runner containers by disabling
/// launch-time auto-update checks and interactive Pi import prompts unless
/// the operator overrides those variables explicitly.
fn apply_jouzu_defaults(kind: &str, runner: &NativeRunnerConfig, environment: &mut Vec<String>) {
    if kind != "jouzu" {
        return;
    }
    if !runner.environment.contains_key("JOUZU_NO_UPDATE") {
        environment.push("JOUZU_NO_UPDATE=1".to_string());
    }
    if !runner.environment.contains_key("JOUZU_NO_PI_IMPORT") {
        environment.push("JOUZU_NO_PI_IMPORT=1".to_string());
    }
}

/// Muse Code's ACP server is experimental; set the ACP registry's
/// `MUSE_EXPERIMENTAL_ACP=on` unless the operator overrides it explicitly.
fn apply_muse_defaults(kind: &str, runner: &NativeRunnerConfig, environment: &mut Vec<String>) {
    if kind == "muse" && !runner.environment.contains_key("MUSE_EXPERIMENTAL_ACP") {
        environment.push("MUSE_EXPERIMENTAL_ACP=on".to_string());
    }
}

fn configure_bundled_github_mcp(
    runner: &NativeRunnerConfig,
    kind: &str,
    bundled_control_tools: bool,
    environment: &mut Vec<String>,
) -> Result<bool> {
    let attached = bundled_control_tools && !runner.mcp_servers.iter().any(|name| name == "github");
    if attached && kind == "codex" {
        const PREFIX: &str = "CODEX_CONFIG=";
        let existing_index = environment
            .iter()
            .position(|variable| variable.starts_with(PREFIX));
        let mut codex_environment = std::collections::HashMap::new();
        if let Some(index) = existing_index {
            codex_environment.insert(
                "CODEX_CONFIG".to_string(),
                environment[index][PREFIX.len()..].to_string(),
            );
        }
        // The retained container is shared by task and Conversation ACP
        // lanes, so its specification must not depend on the current lane.
        // Keep the complete, conditional guidance stable here; the scoped
        // GitHub MCP environment remains authoritative about whether an
        // ordinary task actually participates in the review lifecycle.
        github::add_codex_mcp_guidance(&mut codex_environment, true)?;
        let config = codex_environment
            .remove("CODEX_CONFIG")
            .ok_or_else(|| Error::Backend("GitHub guidance did not produce CODEX_CONFIG".into()))?;
        let variable = format!("{PREFIX}{config}");
        if let Some(index) = existing_index {
            environment[index] = variable;
        } else {
            environment.push(variable);
        }
    }
    Ok(attached)
}

fn with_startup_commands(command: Vec<String>, startup_commands: &[String]) -> Vec<String> {
    if startup_commands.is_empty() {
        return command;
    }
    let startup_commands = startup_commands
        .iter()
        .map(|command| command.trim())
        .filter(|command| !command.is_empty())
        .collect::<Vec<_>>();
    let mut initializer = Sha256::new();
    for startup_command in &startup_commands {
        initializer.update(startup_command.len().to_le_bytes());
        initializer.update(startup_command.as_bytes());
    }
    let marker = format!("/tmp/.xpressclaw-environment-{:x}", initializer.finalize());
    let mut script = format!("set -eu\nmarker={marker}\nif [ ! -e \"$marker\" ]; then\n");
    for startup_command in startup_commands {
        script.push_str("  ");
        script.push_str(startup_command);
        script.push('\n');
    }
    script.push_str("  touch \"$marker\"\nfi\nexec \"$@\"");
    let mut wrapped = vec![
        "/bin/sh".to_string(),
        "-lc".to_string(),
        script,
        "xpressclaw-startup".to_string(),
    ];
    wrapped.extend(command);
    wrapped
}

/// Path at which the runner sees the Agent workspace.
pub fn container_workspace_path(
    workspace: &Path,
    container_engine: ContainerEngineAccess,
) -> String {
    if container_engine == ContainerEngineAccess::Host && cfg!(unix) {
        workspace.display().to_string()
    } else {
        "/workspace".to_string()
    }
}

pub fn resolved_workspace(config: &Config, agent: &AgentConfig) -> PathBuf {
    let workspace = agent
        .runner
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(expand_home)
        .map(PathBuf::from)
        .unwrap_or_else(|| config.system.workspace_dir.clone());
    canonical_or_original(&workspace)
}

/// Resolve only runner paths that the Agent can write and that map back to a
/// known host directory. XpressClaw-injected credential/config mounts are not
/// part of `agent.volumes`, so they cannot become visualization sources.
fn visualization_source_roots(
    workspace: &Path,
    container_workspace: &str,
    agent: &AgentConfig,
) -> Vec<VisualizationSourceRoot> {
    let mut roots = vec![VisualizationSourceRoot::new(container_workspace, workspace)];
    for raw in &agent.volumes {
        let Some(mount) = parse_volume(raw) else {
            continue;
        };
        if mount.read_only
            || !is_absolute_runner_root(&mount.target)
            || !Path::new(&mount.source).is_absolute()
        {
            continue;
        }
        let root = VisualizationSourceRoot::new(mount.target, mount.source);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

pub fn resolved_runner_image(config: &NativeRunnerConfig, kind: &str) -> Result<String> {
    let desired_default = default_native_runner_image(kind, config.container_engine);
    let configured_image = config.image.trim();
    let built_in_image = is_managed_runner_image_for_kind(configured_image, kind);
    if configured_image.is_empty() || built_in_image {
        return desired_default.map(str::to_owned).ok_or_else(|| {
            Error::Backend(format!(
                "runner '{kind}' requires an explicit container image"
            ))
        });
    }
    Ok(configured_image.to_string())
}

/// Local tags used by development builds of the ACP runner images.
/// Release builds use an immutable published tag and never fall back to a
/// mutable local alias.
pub fn local_runner_image_alias(image: &str) -> Option<&'static str> {
    local_runner_image(image)
}

fn acp_command_for(
    config: &NativeRunnerConfig,
    kind: &str,
    container_workspace: &str,
) -> Result<Vec<String>> {
    if !config.command.is_empty() {
        return Ok(config
            .command
            .iter()
            .map(|part| part.replace("{workspace}", container_workspace))
            .collect());
    }
    agent_definition(kind)
        .map(|agent| {
            agent
                .command
                .iter()
                .map(|part| (*part).to_string())
                .collect()
        })
        .ok_or_else(|| {
            Error::Backend(format!(
                "ACP runner '{kind}' requires an explicit server command"
            ))
        })
}

fn auth_candidates(kind: &str) -> Vec<(PathBuf, &'static str, bool)> {
    let Some(home) = host_home() else {
        return Vec::new();
    };
    agent_definition(kind)
        .map(|agent| {
            agent
                .auth_mounts
                .iter()
                .map(|mount| (home.join(mount.source), mount.target, mount.read_only))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the host has a standard login location that can be mounted for the
/// selected agent product. This intentionally reports only presence, never
/// credential contents.
pub fn subscription_auth_available(kind: &str) -> bool {
    auth_candidates(kind)
        .iter()
        .any(|(source, _, _)| source.exists())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostSshAgentAccess {
    socket: PathBuf,
    generation: String,
    config: Option<Vec<u8>>,
    known_hosts: Option<PathBuf>,
}

/// Return the live host SSH-agent socket that XpressClaw would forward. The
/// path is exposed for readiness diagnostics only; discovery does not inspect
/// private-key contents.
pub fn host_ssh_agent_socket() -> Option<PathBuf> {
    discover_host_ssh_agent().map(|access| access.socket)
}

fn discover_host_ssh_agent() -> Option<HostSshAgentAccess> {
    let home = host_home();
    discover_host_ssh_agent_from(
        ssh_agent_socket_candidates(home.as_deref()),
        home.as_deref(),
    )
}

fn discover_host_ssh_agent_from(
    candidates: Vec<PathBuf>,
    home: Option<&Path>,
) -> Option<HostSshAgentAccess> {
    let socket = candidates
        .into_iter()
        .find(|candidate| live_ssh_agent_socket(candidate))?;
    let socket = socket.canonicalize().unwrap_or(socket);
    let config = home
        .and_then(|home| regular_ssh_file(home, "config").map(|config| (home, config)))
        .and_then(|(home, config)| materialize_ssh_config(&config, home));
    let known_hosts = home.and_then(|home| regular_ssh_file(home, "known_hosts"));
    let generation = ssh_forwarding_generation(&socket, config.as_deref(), known_hosts.as_deref())?;
    Some(HostSshAgentAccess {
        socket,
        generation,
        config,
        known_hosts,
    })
}

fn ssh_agent_socket_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK") {
        candidates.push(PathBuf::from(socket));
    }
    #[cfg(unix)]
    {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                // SAFETY: getuid has no preconditions and only reads process
                // credentials.
                PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
            });
        candidates.extend([
            runtime.join("gcr/ssh"),
            runtime.join("keyring/ssh"),
            runtime.join("gnupg/S.gpg-agent.ssh"),
            runtime.join("ssh-agent.socket"),
        ]);
    }
    if let Some(home) = home {
        candidates.extend([
            home.join(".1password/agent.sock"),
            home.join(".ssh/agent.sock"),
        ]);
        #[cfg(target_os = "macos")]
        candidates.extend([
            home.join("Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"),
            home.join("Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"),
        ]);
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

#[cfg(unix)]
fn live_ssh_agent_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    path.is_absolute()
        && std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && std::os::unix::net::UnixStream::connect(path).is_ok()
}

#[cfg(not(unix))]
fn live_ssh_agent_socket(_path: &Path) -> bool {
    false
}

fn materialize_ssh_config(config: &Path, home: &Path) -> Option<Vec<u8>> {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let ssh_dir = home.join(".ssh");
    let ssh_dir = ssh_dir.canonicalize().unwrap_or(ssh_dir);
    let mut stack = HashSet::new();
    let mut included = 0;
    let mut output = String::new();
    expand_ssh_config_file(
        config,
        &home,
        &ssh_dir,
        false,
        &mut stack,
        &mut included,
        &mut output,
    )?;
    Some(output.into_bytes())
}

fn expand_ssh_config_file(
    source: &Path,
    home: &Path,
    ssh_dir: &Path,
    reject_private_key: bool,
    stack: &mut HashSet<PathBuf>,
    included: &mut usize,
    output: &mut String,
) -> Option<()> {
    let source = safe_ssh_config_source(source, home, ssh_dir, reject_private_key)?;
    if !stack.insert(source.clone()) {
        warn!(path = %source.display(), "cyclic SSH Include was skipped");
        return Some(());
    }
    let result = (|| {
        let contents = std::fs::read_to_string(&source).ok()?;
        for line in contents.split_inclusive('\n') {
            let Some(patterns) = ssh_include_patterns(line) else {
                output.push_str(line);
                continue;
            };
            for pattern in patterns {
                let Some(host_pattern) = ssh_include_host_pattern(&pattern, home, ssh_dir) else {
                    warn!(pattern, "skipping an unsupported SSH Include pattern");
                    continue;
                };
                let Some(host_pattern) = host_pattern.to_str() else {
                    warn!(pattern, "skipping a non-Unicode SSH Include pattern");
                    continue;
                };
                let Ok(matches) = glob::glob(host_pattern) else {
                    warn!(pattern, "skipping an invalid SSH Include glob");
                    continue;
                };
                let mut matches = matches
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                matches.sort();
                for candidate in matches {
                    if *included >= SSH_CONFIG_INCLUDE_LIMIT {
                        warn!(
                            limit = SSH_CONFIG_INCLUDE_LIMIT,
                            "SSH Include file limit reached; remaining files were skipped"
                        );
                        continue;
                    }
                    *included += 1;
                    let before = output.len();
                    let _ = expand_ssh_config_file(
                        &candidate, home, ssh_dir, true, stack, included, output,
                    );
                    if output.len() > before && !output.ends_with('\n') {
                        output.push('\n');
                    }
                }
            }
        }
        Some(())
    })();
    stack.remove(&source);
    result
}

fn safe_ssh_config_source(
    path: &Path,
    home: &Path,
    ssh_dir: &Path,
    reject_private_key: bool,
) -> Option<PathBuf> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > SSH_CONFIG_FILE_SIZE_LIMIT {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if !path.starts_with(home) && !path.starts_with(ssh_dir) {
        warn!(path = %path.display(), "SSH Include outside the host home directory was not forwarded");
        return None;
    }
    if reject_private_key {
        let contents = std::fs::read(&path).ok()?;
        if looks_like_private_ssh_key(&path, &contents)
            || !contains_only_ssh_config_directives(&contents)
        {
            warn!(path = %path.display(), "SSH Include was not established as a safe configuration file");
            return None;
        }
    }
    Some(path)
}

fn looks_like_private_ssh_key(path: &Path, contents: &[u8]) -> bool {
    let private_key_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("id_") && !name.ends_with(".pub"));
    let private_key_header = [
        b"PRIVATE KEY-----".as_slice(),
        b"PuTTY-User-Key-File-".as_slice(),
        b"BEGIN SSH2 ENCRYPTED PRIVATE KEY".as_slice(),
        b"SSH PRIVATE KEY FILE FORMAT".as_slice(),
        b"openssh-key-v1\0".as_slice(),
    ]
    .iter()
    .any(|marker| {
        contents
            .windows(marker.len())
            .any(|window| window == *marker)
    });
    private_key_name || private_key_header
}

fn contains_only_ssh_config_directives(contents: &[u8]) -> bool {
    let Ok(contents) = std::str::from_utf8(contents) else {
        return false;
    };
    let mut found_directive = false;
    for line in contents.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let keyword_end = line
            .find(|character: char| character.is_ascii_whitespace() || character == '=')
            .unwrap_or(line.len());
        let keyword = &line[..keyword_end];
        if !SSH_CONFIG_DIRECTIVES
            .iter()
            .any(|known| keyword.eq_ignore_ascii_case(known))
        {
            return false;
        }
        found_directive = true;
    }
    found_directive
}

// Keep this conservative allowlist aligned with OpenSSH's client-side
// readconf.c keywords. Included files with an unknown first token are skipped
// instead of risking that an arbitrary secret matched by a broad glob is
// copied into the harness container. Common portable platform extensions are
// included explicitly.
const SSH_CONFIG_DIRECTIVES: &[&str] = &[
    "addkeystoagent",
    "addressfamily",
    "afstokenpassing",
    "batchmode",
    "bindaddress",
    "bindinterface",
    "canonicaldomains",
    "canonicalizefallbacklocal",
    "canonicalizehostname",
    "canonicalizemaxdots",
    "canonicalizepermittedcnames",
    "casignaturealgorithms",
    "certificatefile",
    "challengeresponseauthentication",
    "channeltimeout",
    "checkhostip",
    "cipher",
    "ciphers",
    "clearallforwardings",
    "compression",
    "compressionlevel",
    "connectionattempts",
    "connecttimeout",
    "controlmaster",
    "controlpath",
    "controlpersist",
    "dsaauthentication",
    "dynamicforward",
    "enableescapecommandline",
    "enablesshkeysign",
    "escapechar",
    "exitonforwardfailure",
    "fallbacktorsh",
    "fingerprinthash",
    "forkafterauthentication",
    "forwardagent",
    "forwardx11",
    "forwardx11timeout",
    "forwardx11trusted",
    "gatewayports",
    "globalknownhostsfile",
    "globalknownhostsfile2",
    "gssapiauthentication",
    "gssapidelegatecredentials",
    "gssapikexalgorithms",
    "gssapikeyexchange",
    "gssapirenewalforcesrekey",
    "gssapitrustdns",
    "hashknownhosts",
    "host",
    "hostbasedacceptedalgorithms",
    "hostbasedauthentication",
    "hostbasedkeytypes",
    "hostkeyalgorithms",
    "hostkeyalias",
    "hostname",
    "identityagent",
    "identityfile",
    "identityfile2",
    "identitiesonly",
    "ignoreunknown",
    "include",
    "ipqos",
    "kbdinteractiveauthentication",
    "kbdinteractivedevices",
    "keepalive",
    "kerberosauthentication",
    "kerberostgtpassing",
    "kexalgorithms",
    "knownhostscommand",
    "localcommand",
    "localforward",
    "loglevel",
    "logverbose",
    "macs",
    "match",
    "nohostauthenticationforlocalhost",
    "numberofpasswordprompts",
    "obscurekeystroketiming",
    "passwordauthentication",
    "permitlocalcommand",
    "permitremoteopen",
    "pkcs11provider",
    "port",
    "preferredauthentications",
    "protocol",
    "proxycommand",
    "proxyjump",
    "proxyusefdpass",
    "pubkeyacceptedalgorithms",
    "pubkeyacceptedkeytypes",
    "pubkeyauthentication",
    "refuseconnection",
    "rekeylimit",
    "remotecommand",
    "remoteforward",
    "requesttty",
    "requiredrsasize",
    "revokedhostkeys",
    "rhostsauthentication",
    "rhostsrsaauthentication",
    "rsaauthentication",
    "securitykeyprovider",
    "sendenv",
    "serveralivecountmax",
    "serveraliveinterval",
    "sessiontype",
    "setenv",
    "skeyauthentication",
    "smartcarddevice",
    "stdinnull",
    "streamlocalbindmask",
    "streamlocalbindunlink",
    "stricthostkeychecking",
    "syslogfacility",
    "tag",
    "tcpkeepalive",
    "tisauthentication",
    "tunnel",
    "tunneldevice",
    "updatehostkeys",
    "usekeychain",
    "useprivilegedport",
    "user",
    "userknownhostsfile",
    "userknownhostsfile2",
    "useroaming",
    "usersh",
    "verifyhostkeydns",
    "versionaddendum",
    "visualhostkey",
    "warnweakcrypto",
    "xauthlocation",
];

fn ssh_include_patterns(line: &str) -> Option<Vec<String>> {
    let line = line.trim_start();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let keyword_end = line
        .find(|character: char| character.is_ascii_whitespace() || character == '=')
        .unwrap_or(line.len());
    if !line[..keyword_end].eq_ignore_ascii_case("include") {
        return None;
    }
    let mut arguments = line[keyword_end..].trim_start();
    if let Some(rest) = arguments.strip_prefix('=') {
        arguments = rest.trim_start();
    }
    Some(split_ssh_config_arguments(arguments).unwrap_or_default())
}

fn split_ssh_config_arguments(arguments: &str) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for character in arguments.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if let Some(active_quote) = quote {
            if character == active_quote {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if character == '#' {
            break;
        } else if character.is_ascii_whitespace() {
            if !current.is_empty() {
                values.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if escaped {
        current.push('\\');
    }
    if quote.is_some() {
        return None;
    }
    if !current.is_empty() {
        values.push(current);
    }
    Some(values)
}

fn ssh_include_host_pattern(pattern: &str, home: &Path, ssh_dir: &Path) -> Option<PathBuf> {
    if let Some(relative) = pattern
        .strip_prefix("~/")
        .or_else(|| pattern.strip_prefix("%d/"))
        .or_else(|| pattern.strip_prefix("${HOME}/"))
    {
        return Some(home.join(relative));
    }
    if pattern.contains('%') || pattern.contains("${") || pattern.starts_with('~') {
        return None;
    }
    let pattern = PathBuf::from(pattern);
    if pattern.is_absolute() {
        Some(pattern)
    } else {
        Some(ssh_dir.join(pattern))
    }
}

#[cfg(unix)]
fn ssh_forwarding_generation(
    socket: &Path,
    config: Option<&[u8]>,
    known_hosts: Option<&Path>,
) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let mut digest = Sha256::new();
    for (label, path) in [("socket", Some(socket)), ("known_hosts", known_hosts)] {
        digest.update(label.as_bytes());
        if let Some(path) = path {
            let metadata = std::fs::metadata(path).ok()?;
            digest.update(path.to_string_lossy().as_bytes());
            digest.update(metadata.dev().to_le_bytes());
            digest.update(metadata.ino().to_le_bytes());
        } else {
            digest.update(b"absent");
        }
    }
    digest.update(b"config");
    if let Some(config) = config {
        digest.update(config);
    } else {
        digest.update(b"absent");
    }
    Some(format!("{:x}", digest.finalize()))
}

#[cfg(not(unix))]
fn ssh_forwarding_generation(
    _socket: &Path,
    _config: Option<&[u8]>,
    _known_hosts: Option<&Path>,
) -> Option<String> {
    None
}

fn regular_ssh_file(home: &Path, name: &str) -> Option<PathBuf> {
    let path = home.join(".ssh").join(name);
    std::fs::symlink_metadata(&path)
        .ok()
        .filter(|metadata| metadata.file_type().is_file())
        .map(|_| path)
}

fn retained_ssh_runtime_dir(data_dir: &Path, agent_id: &str) -> PathBuf {
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    data_dir
        .join("runtime")
        .join("ssh-known-hosts")
        .join(agent_hash)
}

fn prepare_retained_ssh_known_hosts(data_dir: &Path, agent_id: &str) -> Result<PathBuf> {
    let runtime_dir = retained_ssh_runtime_dir(data_dir, agent_id);
    std::fs::create_dir_all(&runtime_dir).map_err(|error| {
        Error::Backend(format!(
            "failed to create retained SSH host-key directory {}: {error}",
            runtime_dir.display()
        ))
    })?;
    set_private_directory_permissions(&runtime_dir)?;

    let known_hosts = runtime_dir.join("known_hosts");
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&known_hosts).map_err(|error| {
        Error::Backend(format!(
            "failed to create retained SSH host-key file {}: {error}",
            known_hosts.display()
        ))
    })?;
    set_private_file_permissions(&known_hosts)?;
    Ok(runtime_dir)
}

fn prepare_forwarded_ssh_config(
    data_dir: &Path,
    agent_id: &str,
    contents: &[u8],
) -> Result<PathBuf> {
    let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
    let runtime_dir = data_dir.join("runtime").join("ssh-config").join(agent_hash);
    std::fs::create_dir_all(&runtime_dir).map_err(|error| {
        Error::Backend(format!(
            "failed to create forwarded SSH configuration directory {}: {error}",
            runtime_dir.display()
        ))
    })?;
    set_private_directory_permissions(&runtime_dir)?;
    let config = runtime_dir.join("config");
    let mut effective =
        format!("Host *\n  IdentityAgent {SSH_AGENT_SOCKET_TARGET}\n  IdentitiesOnly no\n")
            .into_bytes();
    effective.extend_from_slice(contents);
    write_private_atomic(&config, &effective)?;
    Ok(config)
}

fn apply_ssh_agent_forwarding(
    access: &HostSshAgentAccess,
    socket_mount_source: &Path,
    retained_known_hosts: &Path,
    forwarded_config: Option<&Path>,
    volumes: &mut Vec<VolumeMount>,
    environment: &mut Vec<String>,
) {
    volumes.push(VolumeMount {
        source: socket_mount_source.display().to_string(),
        target: SSH_AGENT_SOCKET_TARGET.to_string(),
        read_only: false,
        // A shared label makes rootless Podman/Docker usable on SELinux hosts.
        selinux_relabel: SelinuxRelabel::Shared,
    });
    environment.push(format!("SSH_AUTH_SOCK={SSH_AGENT_SOCKET_TARGET}"));
    // Bind mounts stay attached to an inode when a socket or SSH metadata file
    // is atomically replaced at the same pathname. Including every mounted
    // source identity in the spec forces the retained container to rebind all
    // current sources on the next turn.
    environment.push(format!(
        "XPRESSCLAW_SSH_FORWARDING_GENERATION={}",
        access.generation
    ));

    volumes.push(VolumeMount {
        source: retained_known_hosts.display().to_string(),
        target: SSH_RUNTIME_DIR_TARGET.to_string(),
        read_only: false,
        selinux_relabel: SelinuxRelabel::Shared,
    });

    let mut command = String::from("ssh");
    if let Some(config) = forwarded_config {
        volumes.push(VolumeMount {
            source: config.display().to_string(),
            target: SSH_CONFIG_TARGET.to_string(),
            read_only: true,
            selinux_relabel: SelinuxRelabel::Shared,
        });
        if !volumes
            .iter()
            .any(|mount| mount.target == SSH_DEFAULT_CONFIG_TARGET)
        {
            volumes.push(VolumeMount {
                source: config.display().to_string(),
                target: SSH_DEFAULT_CONFIG_TARGET.to_string(),
                read_only: true,
                selinux_relabel: SelinuxRelabel::Shared,
            });
        }
        command.push_str(&format!(" -F {SSH_CONFIG_TARGET}"));
    }
    command.push_str(&format!(
        " -o IdentityAgent={SSH_AGENT_SOCKET_TARGET} -o IdentitiesOnly=no"
    ));
    if let Some(known_hosts) = &access.known_hosts {
        volumes.push(VolumeMount {
            source: known_hosts.display().to_string(),
            target: SSH_KNOWN_HOSTS_TARGET.to_string(),
            read_only: true,
            selinux_relabel: SelinuxRelabel::Shared,
        });
        command.push_str(&format!(
            " -o 'UserKnownHostsFile={SSH_RETAINED_KNOWN_HOSTS} {SSH_KNOWN_HOSTS_TARGET}'"
        ));
    } else {
        command.push_str(&format!(
            " -o UserKnownHostsFile={SSH_RETAINED_KNOWN_HOSTS}"
        ));
    }
    command.push_str(" -o StrictHostKeyChecking=accept-new");
    environment.push(format!("GIT_SSH_COMMAND={command}"));
}

fn mount_host_ssh_directory(host_ssh: &Path, volumes: &mut Vec<VolumeMount>) {
    if volumes.iter().any(|mount| mount.target == SSH_HOME_TARGET) {
        return;
    }
    volumes.push(VolumeMount {
        source: host_ssh.display().to_string(),
        target: SSH_HOME_TARGET.to_string(),
        read_only: false,
        selinux_relabel: SelinuxRelabel::Shared,
    });
}

fn auth_mounts(kind: &str) -> Vec<VolumeMount> {
    let mut seen_targets = std::collections::HashSet::new();
    auth_candidates(kind)
        .into_iter()
        .filter(|(source, target, _)| source.exists() && seen_targets.insert(*target))
        .map(|(source, target, read_only)| VolumeMount {
            source: source.display().to_string(),
            target: target.to_string(),
            // Native agent OAuth directories must be writable so their CLIs
            // can refresh credentials; common Git/GitHub config is read-only.
            read_only,
            selinux_relabel: SelinuxRelabel::Shared,
        })
        .collect()
}

fn host_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn host_ssh_directory() -> Option<PathBuf> {
    let directory = host_home()?.join(".ssh");
    directory
        .is_dir()
        .then(|| directory.canonicalize().unwrap_or(directory))
}

fn parse_volume(raw: &str) -> Option<VolumeMount> {
    let mut mount = VolumeMount::parse(raw)?;
    mount.source = expand_home(&mount.source);
    Some(mount)
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = host_home() {
            return home.join(rest).display().to_string();
        }
    }
    path.to_string()
}

fn canonical_or_original(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path_for_external_tool(&resolved)
}

pub(crate) fn needs_user_input(summary: &str) -> bool {
    if summary.lines().any(|line| {
        line.trim_start()
            .trim_start_matches(['`', '*', '-', '#', ' '])
            .starts_with("NEEDS_USER_INPUT:")
    }) {
        return true;
    }

    // Native products do not share a structured "ask the user" event. Treat
    // a final, direct question as waiting without requiring XpressClaw to
    // rewrite the user's task or inject its own agent protocol.
    let last_line = summary
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .trim_matches(['`', '*', '_', '#', ' ']);
    if !last_line.ends_with('?') {
        return false;
    }
    let question = last_line.to_lowercase();
    [
        "which ",
        "what ",
        "where ",
        "when ",
        "how ",
        "can you ",
        "could you ",
        "would you ",
        "should i ",
        "do you ",
        "please ",
        "i need ",
    ]
    .iter()
    .any(|signal| question.starts_with(signal) || question.contains(&format!(" {signal}")))
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated: String = value.chars().take(max_chars).collect();
    truncated.push_str("\n… output truncated …");
    truncated
}

#[cfg(test)]
mod tests {
    #[test]
    fn macos_rootful_runners_keep_the_image_user() {
        assert!(!native_runner_uses_host_user(true, false));
    }

    #[test]
    fn native_linux_and_rootless_runners_keep_host_user_mapping() {
        assert!(native_runner_uses_host_user(false, false));
        assert!(native_runner_uses_host_user(false, true));
        assert!(native_runner_uses_host_user(true, true));
    }

    #[test]
    fn macos_user_policy_changes_the_retained_container_spec() {
        let previous = ContainerSpec {
            run_as_host_user: true,
            ..Default::default()
        };
        let corrected = ContainerSpec {
            run_as_host_user: native_runner_uses_host_user(true, false),
            ..previous.clone()
        };
        assert_ne!(
            container_spec_fingerprint(&previous).unwrap(),
            container_spec_fingerprint(&corrected).unwrap(),
        );
    }

    #[tokio::test]
    async fn retained_images_require_the_selected_harness_before_recovery() {
        for (identity, built_in, allowed) in [
            (Some("codex"), true, false),
            (Some("codex"), false, false),
            (Some("claude"), true, true),
            (None, true, false),
            (None, false, true),
        ] {
            let mut labels = json!({"io.xpressclaw.protocol": BUILT_IN_RUNNER_PROTOCOL});
            if let Some(identity) = identity {
                labels["io.xpressclaw.agent"] = json!(identity);
            }
            let (docker, requests, server) =
                crate::docker::manager::tests::mock_retained_image(labels).await;
            let mut agent = AgentConfig {
                name: "agent".into(),
                ..Default::default()
            };
            agent.runner.kind = "claude".into();
            let mut spec = ContainerSpec {
                image: "selected-claude-image".into(),
                ..Default::default()
            };
            let result = retained_runner_image_ready(&docker, &agent, &mut spec, built_in).await;
            if allowed {
                assert!(result.unwrap());
                assert_eq!(spec.image, "retained-image");
            } else {
                let message = result.unwrap_err().to_string();
                assert!(message.contains("Rebuild the environment"));
                assert!(message.contains("selected claude harness"));
                assert_eq!(spec.image, "selected-claude-image");
            }
            assert!(requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.starts_with("GET ")));
            server.abort();
        }
    }

    #[tokio::test]
    async fn retained_readiness_rejects_missing_runtime_capabilities() {
        for (kind, engine, protocol) in [
            ("claude", ContainerEngineAccess::None, "old-protocol"),
            (
                "codex",
                ContainerEngineAccess::Host,
                BUILT_IN_RUNNER_PROTOCOL,
            ),
            ("pi", ContainerEngineAccess::None, BUILT_IN_RUNNER_PROTOCOL),
        ] {
            let (docker, requests, server) =
                crate::docker::manager::tests::mock_retained_image(json!({
                    "io.xpressclaw.agent": kind, "io.xpressclaw.protocol": protocol,
                }))
                .await;
            let mut agent = AgentConfig {
                name: "agent".into(),
                ..Default::default()
            };
            agent.runner.kind = kind.into();
            agent.runner.container_engine = engine;
            let error = compatible_retained_runner_image(&docker, &agent, true)
                .await
                .unwrap_err();
            assert!(error
                .to_string()
                .contains("does not support the selected harness capabilities"));
            assert!(requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.starts_with("GET ")));
            server.abort();
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker/Podman and XPRESSCLAW_RETENTION_TEST_IMAGE"]
    async fn automatic_recovery_waits_for_turns_and_rolls_back_failed_acp_initialization() {
        use futures_util::FutureExt;
        let Ok(image) = std::env::var("XPRESSCLAW_RETENTION_TEST_IMAGE") else {
            eprintln!("skipping worker recovery integration test; set XPRESSCLAW_RETENTION_TEST_IMAGE to run it");
            return;
        };
        let db = Arc::new(Database::open_memory().unwrap());
        AgentRegistry::new(db.clone())
            .ensure("agent", "codex")
            .unwrap();
        SessionManager::new(db.clone())
            .ensure("agent", None)
            .unwrap();
        db.with_conn(|conn| conn.execute("INSERT INTO work_attempts (id,session_id,runner,status,native_session_id) VALUES ('history','agent','codex','completed','native-preserved')", [])).unwrap();
        let docker = DockerManager::connect_for_installation(&db.installation_id().unwrap())
            .await
            .unwrap();
        let engine = bollard::Docker::connect_with_defaults().unwrap();
        let processes = ProjectAcpProcesses::default();
        let conversations = ConversationAcpProcesses::default();
        let lifecycle = NativeRuntimeLifecycle::default();
        let command = r#"require('readline').createInterface({input:process.stdin}).on('line',line=>{const m=JSON.parse(line);if(m.method==='initialize')console.log(JSON.stringify({jsonrpc:'2.0',id:m.id,result:{protocolVersion:1,agentCapabilities:{},authMethods:[]}}));});"#;
        let spec = ContainerSpec {
            image,
            expose_port: None,
            cmd: Some(vec!["node".into(), "-e".into(), command.into()]),
            ..Default::default()
        };
        let parent = processes
            .get_or_start(&docker, "agent", &spec, "codex")
            .await
            .unwrap();
        let mut settings = Config::default();
        let mut agent = AgentConfig {
            name: "agent".into(),
            ..Default::default()
        };
        agent
            .runner
            .environment
            .insert("UPDATED".into(), "1".into());
        agent
            .runner
            .environment
            .insert("REVOKED".into(), "secret".into());
        settings.agents.push(agent);
        let config = Arc::new(RwLock::new(Arc::new(settings)));
        let prepared_config = config.read().unwrap().clone();
        let mut snapshots = Vec::new();
        let result = std::panic::AssertUnwindSafe(async {
            let busy_turn = lifecycle.enter("agent").await;
            let requested_turn = lifecycle.enter("agent").await;
            let changed = ContainerSpec { environment: prepared_config.agents[0].runner.environment.iter().map(|(key,value)| format!("{key}={value}")).collect(), ..spec.clone() };
            let mut recovery = Box::pin(start_project_with_recovery(&db, &docker, "agent", &changed, &processes, &conversations, &lifecycle, requested_turn, &config, &prepared_config, None));
            assert!(tokio::time::timeout(Duration::from_millis(100), &mut recovery).await.is_err());
            assert!(docker.is_container_running(&parent.container_id).await);
            // Settings change while the recovery is waiting. It must not
            // launch the stale spec, and the caller must prepare afresh.
            let mut settings = (*prepared_config).clone();
            settings.agents[0].runner.environment.remove("REVOKED");
            settings.agents[0].runner.environment.insert("UPDATED".into(), "2".into());
            *config.write().unwrap() = Arc::new(settings);
            drop(busy_turn);
            assert!(recovery.await.unwrap().is_none());
            assert!(docker.is_container_running(&parent.container_id).await);
            let (requested_turn, refreshed) = enter_agent_runtime_config(&config, &lifecycle, "agent").await;
            let changed = ContainerSpec { environment: refreshed.agents[0].runner.environment.iter().map(|(key,value)| format!("{key}={value}")).collect(), ..changed };
            let (guard, updated) = start_project_with_recovery(&db, &docker, "agent", &changed, &processes, &conversations, &lifecycle, requested_turn, &config, &refreshed, None).await.unwrap().unwrap();
            docker.validate_project_configuration("agent", &changed).await.unwrap();
            assert_ne!(updated.container_id, parent.container_id);
            let environment = engine.inspect_container(&updated.container_id, None).await.unwrap().config.unwrap().env.unwrap();
            assert!(environment.contains(&"UPDATED=2".to_string()));
            assert!(!environment.contains(&"REVOKED=secret".to_string()));
            snapshots.push(engine.inspect_container(&updated.container_id, None).await.unwrap().image.unwrap());
            drop(guard);
            let fail_initialize = r#"require('readline').createInterface({input:process.stdin}).on('line',line=>{const m=JSON.parse(line);console.log(JSON.stringify({jsonrpc:'2.0',id:m.id,error:{code:-32603,message:'fixture initialization failed'}}));});"#;
            let broken = ContainerSpec { cmd: Some(vec!["node".into(), "-e".into(), fail_initialize.into()]), ..changed.clone() };
            let failed = start_project_with_recovery(&db, &docker, "agent", &broken, &processes, &conversations, &lifecycle, lifecycle.enter("agent").await, &config, &refreshed, None).await;
            assert!(failed.is_err());
            assert_eq!(docker.validate_project_configuration("agent", &changed).await.unwrap().as_deref(), Some(updated.container_id.as_str()));
            assert!(docker.is_container_running(&updated.container_id).await);
            assert_eq!(SessionManager::new(db.clone()).get_attempt("history").unwrap().native_session_id.as_deref(), Some("native-preserved"));
        }).catch_unwind().await;
        conversations.retire_agent_everywhere("agent").await;
        processes.retire_agent("agent").await;
        let _ = docker.rollback_project_recovery("agent").await;
        let _ = docker.remove_owned_workload("agent").await;
        for image in snapshots.iter().rev() {
            let _ = engine.remove_image(image, None, None).await;
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    #[ignore = "requires a memory-capable Docker/Podman engine and XPRESSCLAW_RETENTION_TEST_IMAGE"]
    async fn memory_killed_runner_reports_its_limit_in_the_task() {
        let Ok(image) = std::env::var("XPRESSCLAW_RETENTION_TEST_IMAGE") else {
            return;
        };
        for error_before_exit in [false, true] {
            check_memory_killed_runner(&image, error_before_exit).await;
        }
    }

    async fn check_memory_killed_runner(image: &str, error_before_exit: bool) {
        use crate::tasks::board::CreateTask;
        use bollard::container::KillContainerOptions;
        use futures_util::FutureExt;

        let docker =
            DockerManager::connect_for_installation(&format!("oom-test-{}", uuid::Uuid::new_v4()))
                .await
                .unwrap();
        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "agent");
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Memory ceiling".into(),
                agent_id: Some("agent".into()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "agent").unwrap();
        let item = queue.claim("agent").unwrap().unwrap();
        let attempt_id = item.attempt_id.as_deref().unwrap();
        let script = r#"
            function exhaustMemory() {
                const blocks = [];
                for (let i = 0; i < 64; i++) blocks.push(Buffer.alloc(4 * 1024 * 1024, 1));
                process.exit(1); // A runner without enforced limits must fail the test.
            }
            process.on('SIGUSR2', exhaustMemory);
            require('readline').createInterface({input:process.stdin}).on('line', line => {
                const {id, method, params} = JSON.parse(line);
                if (method === 'session/prompt') {
                    console.error('Unexpected case: {"type":"system","subtype":"permission_check_status","status":"done"}');
                    if (params.prompt[0].text === 'error first') {
                        console.log(JSON.stringify({jsonrpc:'2.0', id, error:{code:-32603, message:'worker disconnected'}}));
                        return;
                    }
                    exhaustMemory();
                }
                const result = method === 'initialize'
                    ? {protocolVersion:1, agentCapabilities:{}, authMethods:[]}
                    : {sessionId:'oom-session'};
                console.log(JSON.stringify({jsonrpc:'2.0', id, result}));
            });
        "#;
        let spec = ContainerSpec {
            image: image.to_owned(),
            memory_limit: Some(96 * 1024 * 1024),
            expose_port: None,
            cmd: Some(vec!["node".into(), "-e".into(), script.into()]),
            ..Default::default()
        };
        let check = std::panic::AssertUnwindSafe(async {
            let processes = ProjectAcpProcesses::default();
            let live = processes
                .get_or_start(&docker, "agent", &spec, "claude")
                .await
                .unwrap();
            let controls = Arc::new(AcpTurnControlBroker::new());
            controls.begin_attempt(attempt_id);
            let turn = live.process.run_turn(
                AcpTurnRuntime::new(
                    AcpEventRecorder::new(db.clone(), "agent", attempt_id, &task.id, "claude"),
                    Arc::new(AcpElicitationBroker::new()),
                    controls,
                ),
                AcpSessionStart::New,
                Path::new("/workspace"),
                if error_before_exit { "error first" } else { "Run" },
                AcpTurnOptions::default(),
            );
            let mut result = tokio::time::timeout(Duration::from_secs(45), turn)
                .await
                .expect("the killed process must release the turn");
            let diagnostic = record_container_exit_on_failure(&docker, &live.container_id, &mut result);
            if error_before_exit {
                // Deliver the request error while the actor still accepts commands,
                // then let the container die while the worker checks the failure.
                assert!(live.process.is_alive());
                let ((), signal) = tokio::join!(
                    biased;
                    diagnostic,
                    docker.client().kill_container(&live.container_id, Some(KillContainerOptions { signal: "SIGUSR2" })),
                );
                signal.unwrap();
            } else {
                diagnostic.await;
            }
            let error = result.unwrap_err().to_string();
            fail_item(&db, &item, &error, &Arc::new(ConversationEventBus::new())).unwrap();
            let attempt = SessionManager::new(db.clone())
                .get_attempt(attempt_id)
                .unwrap();
            let message = attempt.error_message.unwrap();
            assert!(
                message.contains("ran out of memory and was killed"),
                "{message}"
            );
            assert!(message.contains("96 MiB"), "{message}");
            assert!(!message.contains("permission_check_status"), "{message}");
            let messages = TaskConversation::new(db.clone())
                .get_messages(&task.id)
                .unwrap();
            assert!(messages.last().unwrap().content.contains(&message));
        })
        .catch_unwind()
        .await;
        docker.remove_owned_workload("agent").await.unwrap();
        if let Err(panic) = check {
            std::panic::resume_unwind(panic);
        }
    }

    /// Exercise the worker's actual image-update path with a live ACP process
    /// and an unlabelled agent-created container sharing its network namespace.
    #[tokio::test]
    #[ignore = "requires Docker/Podman and XPRESSCLAW_RETENTION_TEST_IMAGE"]
    async fn image_update_retains_installed_files_and_dependent_container() {
        use bollard::{
            container::{Config, CreateContainerOptions, RemoveContainerOptions},
            models::HostConfig,
            Docker,
        };
        use futures_util::{FutureExt, StreamExt};
        let Ok(image) = std::env::var("XPRESSCLAW_RETENTION_TEST_IMAGE") else {
            eprintln!("skipping retained runner integration test; set XPRESSCLAW_RETENTION_TEST_IMAGE to the built fixture image to run it");
            return;
        };
        let installation = format!("retention-test-{}", uuid::Uuid::new_v4());
        let docker = DockerManager::connect_for_installation(&installation)
            .await
            .unwrap();
        let engine = Docker::connect_with_defaults().unwrap();
        let spec = ContainerSpec { image: image.clone(), expose_port: None, cmd: Some(vec!["node".into(), "-e".into(), r#"require('readline').createInterface({input:process.stdin}).on('line',line=>{const m=JSON.parse(line);if(m.method==='initialize')console.log(JSON.stringify({jsonrpc:'2.0',id:m.id,result:{protocolVersion:1,agentCapabilities:{},authMethods:[]}}));});"#.into()]), ..Default::default() };
        let processes = ProjectAcpProcesses::default();
        let parent = processes
            .get_or_start(&docker, "agent", &spec, "codex")
            .await
            .unwrap();
        let parent_id = parent.container_id.clone();
        let child_name = format!("{installation}-experiment");
        let child = engine.create_container(Some(CreateContainerOptions { name: child_name.as_str(), platform: None }), Config {
            image: Some(image), cmd: Some(vec!["node".into(), "-e".into(), "require('http').createServer((q,s)=>s.end('experiment')).listen(19738,'127.0.0.1')".into()]),
            host_config: Some(HostConfig { network_mode: Some(format!("container:{parent_id}")), ..Default::default() }), ..Default::default()
        }).await.unwrap();
        let result = std::panic::AssertUnwindSafe(async {
            engine.start_container::<String>(&child.id, None).await.unwrap();
            async fn exec_text(docker: &DockerManager, script: &str) -> String {
                let attached = docker.open_project_process("agent", &["node".into(), "-e".into(), script.into()], None, &[]).await.unwrap();
                let output = tokio::time::timeout(Duration::from_secs(15), attached.output.collect::<Vec<_>>()).await.unwrap();
                output.into_iter().map(|frame| frame.unwrap().to_string()).collect()
            }
            let network_probe = "let n=0; function probe(){require('http').get('http://127.0.0.1:19738',r=>r.pipe(process.stdout)).on('error',e=>{if(++n<30)setTimeout(probe,100);else{console.log(e.message);process.exitCode=1;}})}probe();";
            assert_eq!(exec_text(&docker, network_probe).await, "experiment");
            exec_text(&docker, "require('fs').writeFileSync('/tmp/package-installed-later','installed')").await;
            let updated = ContainerSpec { image: "not-pulled:future-update".into(), ..spec };
            let resumed = processes.get_or_start(&docker, "agent", &updated, "codex").await.unwrap();
            assert_eq!(resumed.container_id, parent_id);
            assert!(resumed.process.same_process(&parent.process), "an image update must not restart ACP or its container");
            assert_eq!(exec_text(&docker, "console.log(require('fs').readFileSync('/tmp/package-installed-later','utf8'))").await.trim(), "installed");
            assert_eq!(exec_text(&docker, network_probe).await, "experiment");
            assert!(docker.remove_owned_workload("agent").await.unwrap_err().to_string().contains(&child_name));
            assert!(docker.is_container_running(&parent_id).await);
            assert!(docker.is_container_running(&child.id).await);
            engine.remove_container(&child.id, Some(RemoveContainerOptions { force: true, ..Default::default() })).await.unwrap();
            // A separate, explicit process recovery still preserves the
            // writable layer, even when the selected image has since changed.
            docker.stop_preserving("agent").await.unwrap();
            let recovered = processes.get_or_start(&docker, "agent", &updated, "codex").await.unwrap();
            assert_eq!(recovered.container_id, parent_id);
            assert!(!recovered.process.same_process(&parent.process));
            processes.stop_if_current(&docker, "agent", &parent.process).await.unwrap();
            assert!(docker.is_container_running(&recovered.container_id).await, "late cleanup stopped the replacement process");
            assert_eq!(exec_text(&docker, "console.log(require('fs').readFileSync('/tmp/package-installed-later','utf8'))").await.trim(), "installed");
        }).catch_unwind().await;
        let _ = engine
            .remove_container(
                &child.id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        docker.remove_owned_workload("agent").await.unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    #[tokio::test]
    async fn stages_non_image_uploads_outside_the_container_workspace() {
        let mut prompt = super::AgentPrompt {
            content: "Inspect uploads".into(),
            attachments: vec![
                super::PromptImageAttachment {
                    name: "資料".repeat(100) + ".bin",
                    mime_type: "application/octet-stream".into(),
                    data: vec![0, 255, 1],
                },
                super::PromptImageAttachment {
                    name: "image.png".into(),
                    mime_type: "image/png".into(),
                    data: vec![1, 2],
                },
            ],
        };
        let mut staged = Vec::new();
        super::stage_prompt_files(&mut prompt, "/workspace/product", |request| {
            staged.push(request);
            std::future::ready(Ok(
                serde_json::json!({"path":"/var/tmp/xpressclaw-uploads-test/upload.bin"}),
            ))
        })
        .await
        .unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0]["operation"], "stage");
        assert_eq!(staged[0]["workspace"], "/workspace/product");
        assert_eq!(staged[0]["data"], "AP8B");
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].mime_type, "image/png");
        let metadata: serde_json::Value =
            serde_json::from_str(&prompt.content[prompt.content.find('{').unwrap()..]).unwrap();
        assert_eq!(
            metadata["path"],
            "/var/tmp/xpressclaw-uploads-test/upload.bin"
        );
        assert_eq!(metadata["mime_type"], "application/octet-stream");
        assert_eq!(metadata["name"], "資料".repeat(100) + ".bin");
    }
    use super::*;

    fn run_git(repository: &Path, arguments: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repository)
            .args(arguments)
            .status()
            .unwrap();
        assert!(status.success(), "git {arguments:?} failed");
    }

    fn add_test_agent(db: &Arc<Database>, agent_id: &str) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (id, name, backend, config) VALUES (?1, ?1, 'native', '{}')",
                [agent_id],
            )
        })
        .unwrap();
    }

    #[test]
    fn opencode_nested_repository_becomes_cwd_and_accepts_bundled_github_mcp() {
        let workspace = tempfile::tempdir().unwrap();
        let repository = workspace.path().join("product");
        std::fs::create_dir_all(&repository).unwrap();
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["init", "--quiet"])
            .status()
            .unwrap()
            .success());
        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "opencode-agent");
        let manager = AgentRepositoryManager::new(db);
        manager
            .apply_boundary("opencode-agent", workspace.path())
            .unwrap();
        let inspection = manager.inspect("opencode-agent", workspace.path()).unwrap();
        let mut agent = AgentConfig {
            name: "opencode-agent".into(),
            backend: "opencode".into(),
            ..AgentConfig::default()
        };
        agent.runner.kind = "opencode".into();
        agent.runner.workspace = Some(workspace.path().display().to_string());
        let runtime = RuntimeRepository::from_inspection(inspection, &agent);
        assert_eq!(runtime.container_bootstrap, "/workspace");
        assert_eq!(runtime.container_root, "/workspace/product");

        let mut environment = Vec::new();
        assert!(
            configure_bundled_github_mcp(&agent.runner, "opencode", true, &mut environment,)
                .unwrap()
        );
        let control = xpressclaw_control_mcp_server_for_context(
            &agent.name,
            Some("task"),
            None,
            Some("project"),
            &runtime.container_bootstrap,
            &runtime.container_root,
            RunnerCallback {
                connected: false,
                command_id: None,
                port: 8935,
                token: "control",
                container_runtime: "docker",
                proxied: false,
                collaboration_token: None,
                thread_id: Some("thread-1"),
            },
        );
        let McpServer::Stdio(control) = control else {
            panic!("control MCP must use stdio");
        };
        assert!(control.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_REPOSITORY" && variable.value == "/workspace/product"
        }));
        assert!(control.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_THREAD_ID" && variable.value == "thread-1"
        }));

        let github = github::mcp_server(&github::GithubMcpContext {
            control_plane_url: "http://host.docker.internal:8935".into(),
            control_plane_token: agent_callback_capability("control", &agent.name),
            agent_id: agent.name.clone(),
            workspace: runtime.container_bootstrap,
            active_repository: Some(runtime.container_root),
            task_id: Some("task".into()),
            thread_id: None,
            review_lifecycle: true,
        });
        let McpServer::Stdio(github) = github else {
            panic!("GitHub MCP must use stdio");
        };
        assert!(github.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_REPOSITORY" && variable.value == "/workspace/product"
        }));
        assert!(github
            .env
            .iter()
            .any(|variable| variable.name == "XPRESSCLAW_TASK_ID" && variable.value == "task"));
        assert!(github.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_GITHUB_REVIEW_LIFECYCLE" && variable.value == "1"
        }));
        assert!(github
            .env
            .iter()
            .all(|variable| variable.name != "GH_TOKEN" && variable.name != "GH_REPO"));
    }

    #[test]
    fn linked_worktree_mounts_translate_git_metadata_into_the_container() {
        let workspace = tempfile::tempdir().unwrap();
        let primary = workspace.path().join("primary");
        std::fs::create_dir_all(&primary).unwrap();
        run_git(&primary, &["init", "-q"]);
        run_git(
            &primary,
            &[
                "-c",
                "user.name=XpressClaw Tests",
                "-c",
                "user.email=tests@xpressclaw.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
        );
        let linked = workspace.path().join("feature");
        run_git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        let original_dot_git = std::fs::read_to_string(linked.join(".git")).unwrap();
        assert!(original_dot_git.starts_with("gitdir: "));
        assert!(!original_dot_git.contains("/workspace/primary"));

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "opencode-agent");
        let manager = AgentRepositoryManager::new(db);
        let inspection = manager
            .select("opencode-agent", workspace.path(), "feature")
            .unwrap()
            .inspection;
        let mut agent = AgentConfig {
            name: "opencode-agent".into(),
            backend: "opencode".into(),
            ..AgentConfig::default()
        };
        agent.runner.kind = "opencode".into();
        agent.runner.workspace = Some(workspace.path().display().to_string());
        let runtime = RuntimeRepository::from_inspection(inspection, &agent);
        let data_dir = tempfile::tempdir().unwrap();

        let mounts = repository_volume_mounts(data_dir.path(), &agent.name, &runtime).unwrap();
        assert_eq!(mounts.len(), 4);
        assert!(mounts.iter().any(|mount| {
            mount.source
                == workspace
                    .path()
                    .canonicalize()
                    .unwrap()
                    .display()
                    .to_string()
                && mount.target == "/workspace"
                && !mount.read_only
        }));
        let expected = [
            (
                "/workspace/feature/.git",
                "gitdir: /workspace/primary/.git/worktrees/feature\n",
            ),
            (
                "/workspace/primary/.git/worktrees/feature/commondir",
                "/workspace/primary/.git\n",
            ),
            (
                "/workspace/primary/.git/worktrees/feature/gitdir",
                "/workspace/feature/.git\n",
            ),
        ];
        for (target, contents) in expected {
            let mount = mounts.iter().find(|mount| mount.target == target).unwrap();
            assert!(mount.read_only);
            assert_eq!(mount.selinux_relabel, SelinuxRelabel::Shared);
            assert_eq!(std::fs::read_to_string(&mount.source).unwrap(), contents);
        }
        assert_eq!(
            std::fs::read_to_string(linked.join(".git")).unwrap(),
            original_dot_git
        );
    }

    #[test]
    fn agent_runtime_cleanup_is_idempotent_and_preserves_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let agent_id = "atlas";
        let agent_hash = format!("{:x}", Sha256::digest(agent_id.as_bytes()));
        for runtime_kind in ["pi-mcp", "ssh-known-hosts", "ssh-config", "git-worktrees"] {
            let runtime_dir = data_dir
                .join("runtime")
                .join(runtime_kind)
                .join(&agent_hash);
            std::fs::create_dir_all(&runtime_dir).unwrap();
            std::fs::write(runtime_dir.join("generated.conf"), "owned").unwrap();
        }
        let workspace = data_dir.join("workspaces").join(agent_id);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("user-source.txt"), "preserve").unwrap();

        remove_agent_runtime_state(&data_dir, agent_id).unwrap();
        remove_agent_runtime_state(&data_dir, agent_id).unwrap();

        for runtime_kind in ["pi-mcp", "ssh-known-hosts", "ssh-config", "git-worktrees"] {
            assert!(!data_dir
                .join("runtime")
                .join(runtime_kind)
                .join(&agent_hash)
                .exists());
        }
        assert_eq!(
            std::fs::read_to_string(workspace.join("user-source.txt")).unwrap(),
            "preserve"
        );
    }

    #[tokio::test]
    async fn retiring_conversations_removes_all_registered_acp_lanes() {
        let processes = ConversationAcpProcesses::default();
        processes.slot("conversation-one", "atlas");
        processes.slot("conversation-one", "reviewer");
        processes.slot("conversation-two", "atlas");
        processes.slot("conversation-two", "reviewer");
        assert_eq!(processes.slot_count(), 4);

        assert_eq!(processes.retire_agent_everywhere("atlas").await, 2);
        assert_eq!(processes.slot_count(), 2);
        assert_eq!(processes.retire_conversation("conversation-one").await, 1);
        assert_eq!(processes.slot_count(), 1);
        assert_eq!(
            processes.retire_agent("conversation-two", "reviewer").await,
            1
        );
        assert_eq!(processes.slot_count(), 0);
    }

    #[tokio::test]
    async fn maintenance_releases_finished_workers_without_aborting_running_dispatches() {
        let db = Arc::new(Database::open_memory().unwrap());
        AgentRegistry::new(db.clone())
            .ensure("atlas", "codex")
            .unwrap();
        AgentRegistry::new(db.clone())
            .ensure("other", "codex")
            .unwrap();
        db.with_conn(|conn| {
            conn.execute("INSERT INTO tasks(id,title) VALUES ('task','already completed')", [])?;
            conn.execute("INSERT INTO task_queue(id,task_id,agent_id,status) VALUES (1,'task','atlas','failed'), (2,'task','atlas','running'), (3,'task','other','failed')", [])?;
            conn.execute("INSERT INTO conversations(id,title) VALUES ('chat','finished chat')", [])?;
            conn.execute("INSERT INTO conversation_turns(id,conversation_id,agent_id,status) VALUES ('turn','chat','atlas','completed')", [])?;
            Ok::<_, Error>(())
        }).unwrap();
        let lifecycle = Arc::new(NativeRuntimeLifecycle::default());
        async fn worker(
            lifecycle: &Arc<NativeRuntimeLifecycle>,
            agent: &str,
            source: NativeWorkerSource,
        ) -> tokio::task::JoinHandle<()> {
            let (registration, cancellation) = lifecycle.register_worker(agent, source);
            let lease = lifecycle.enter(agent).await;
            tokio::spawn(async move {
                let _registration = registration;
                let _ = Abortable::new(
                    async move {
                        let _lease = lease;
                        std::future::pending::<()>().await;
                    },
                    cancellation,
                )
                .await;
            })
        }
        let finished = worker(&lifecycle, "atlas", NativeWorkerSource::Task(1)).await;
        let active = worker(&lifecycle, "atlas", NativeWorkerSource::Task(2)).await;
        let other = worker(&lifecycle, "other", NativeWorkerSource::Task(3)).await;
        let chat = worker(
            &lifecycle,
            "atlas",
            NativeWorkerSource::Conversation("turn".into()),
        )
        .await;
        assert_eq!(lifecycle.release_finished_workers(&db, "atlas").unwrap(), 2);
        tokio::time::timeout(Duration::from_secs(1), finished)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), chat)
            .await
            .unwrap()
            .unwrap();
        assert!(!active.is_finished());
        assert!(!other.is_finished());
        assert!(lifecycle.try_quiesce_agent("atlas").is_none());
        db.with_conn(|conn| {
            conn.execute("UPDATE task_queue SET status='completed' WHERE id=2", [])
        })
        .unwrap();
        assert_eq!(lifecycle.release_finished_workers(&db, "atlas").unwrap(), 1);
        tokio::time::timeout(Duration::from_secs(1), active)
            .await
            .unwrap()
            .unwrap();
        assert!(lifecycle.try_quiesce_agent("atlas").is_some());
        assert_eq!(lifecycle.release_finished_workers(&db, "other").unwrap(), 1);
        tokio::time::timeout(Duration::from_secs(1), other)
            .await
            .unwrap()
            .unwrap();
        assert!(lifecycle.workers.lock().unwrap().is_empty());
        let (registration, cancellation) =
            lifecycle.register_worker("atlas", NativeWorkerSource::Task(1));
        let transaction = lifecycle.quiesce_agents(&["atlas".into()]).await;
        assert_eq!(lifecycle.release_finished_workers(&db, "atlas").unwrap(), 0);
        drop(transaction);
        assert_eq!(lifecycle.release_finished_workers(&db, "atlas").unwrap(), 1);
        assert!(Abortable::new(std::future::pending::<()>(), cancellation)
            .await
            .is_err());
        drop(registration);
    }

    #[tokio::test]
    async fn runtime_quiescence_waits_for_only_the_selected_agents() {
        let lifecycle = Arc::new(NativeRuntimeLifecycle::default());
        let active = lifecycle.enter("atlas").await;
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        let quiescing = lifecycle.clone();
        tokio::spawn(async move {
            let guards = quiescing.quiesce_agents(&["atlas".to_string()]).await;
            let _ = sender.send(guards);
        });
        tokio::task::yield_now().await;
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        let other_agent = tokio::time::timeout(Duration::from_secs(1), lifecycle.enter("reviewer"))
            .await
            .expect("an unrelated Agent must not be blocked");
        drop(other_agent);

        drop(active);
        let guards = tokio::time::timeout(Duration::from_secs(1), receiver)
            .await
            .expect("quiescence should acquire after active work exits")
            .expect("quiescence task should return its guards");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), lifecycle.enter("atlas"))
                .await
                .is_err(),
            "new work must wait while destructive cleanup holds the barrier"
        );
        drop(guards);
        tokio::time::timeout(Duration::from_secs(1), lifecycle.enter("atlas"))
            .await
            .expect("new work should resume after cleanup releases the barrier");
    }

    #[tokio::test]
    async fn claimed_work_snapshots_config_after_runtime_maintenance() {
        let lifecycle = Arc::new(NativeRuntimeLifecycle::default());
        let initial = Config {
            agents: vec![AgentConfig {
                name: "atlas".to_string(),
                runner: NativeRunnerConfig {
                    image: "ghcr.io/xpressai/xpressclaw-runner-codex@sha256:old".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let config = Arc::new(RwLock::new(Arc::new(initial)));
        let maintenance = lifecycle
            .try_quiesce_agent("atlas")
            .expect("idle Agent should enter maintenance");

        let worker_config = config.clone();
        let worker_lifecycle = lifecycle.clone();
        let worker = tokio::spawn(async move {
            let (_guard, snapshot) =
                enter_agent_runtime_config(&worker_config, &worker_lifecycle, "atlas").await;
            snapshot.agents[0].runner.image.clone()
        });
        tokio::task::yield_now().await;
        assert!(
            !worker.is_finished(),
            "claimed work must wait at the runtime boundary"
        );

        let mut updated = config.read().unwrap().as_ref().clone();
        updated.agents[0].runner.image =
            "ghcr.io/xpressai/xpressclaw-runner-codex@sha256:new".to_string();
        *config.write().unwrap() = Arc::new(updated);
        drop(maintenance);

        assert_eq!(
            worker.await.unwrap(),
            "ghcr.io/xpressai/xpressclaw-runner-codex@sha256:new"
        );
    }

    #[tokio::test]
    async fn conversation_prompt_stops_at_its_claimed_trigger_and_explains_reply_delivery() {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO projects (id, name) VALUES ('p', 'Project')",
                [],
            )?;
            conn.execute(
                "INSERT INTO agents (id, name, backend, config, project_id)
                 VALUES ('atlas', 'Atlas', 'native', '{}', 'p')",
                [],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        let manager = ConversationManager::new(db.clone());
        let conversation = manager
            .create_in_project(
                Some("p"),
                &crate::conversations::CreateConversation {
                    title: Some("Race check".into()),
                    icon: None,
                    participant_ids: vec!["atlas".into()],
                },
            )
            .unwrap();
        let first = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "First context".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let trigger = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "Claimed request".into(),
                    message_type: None,
                },
            )
            .unwrap();
        manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "Arrived after claim".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let turn = ConversationTurn {
            id: "turn".into(),
            conversation_id: conversation.id.clone(),
            agent_id: "atlas".into(),
            trigger_message_id: Some(trigger.id),
            status: "running".into(),
            result_message_id: None,
            error_message: None,
            context_used: None,
            context_size: None,
            queued_at: "now".into(),
            started_at: None,
            completed_at: None,
            response_queued_at: None,
            response_started_at: None,
        };
        let agent = AgentConfig {
            name: "atlas".into(),
            runner: NativeRunnerConfig {
                project_name: Some("Atlas".into()),
                ..Default::default()
            },
            ..Default::default()
        };

        let prompt = build_conversation_prompt(
            &manager,
            &conversation,
            &turn,
            &agent,
            &AcpSessionStart::New,
            None,
        )
        .unwrap();
        assert!(prompt.contains("First context"));
        assert!(prompt.contains("Claimed request"));
        assert!(!prompt.contains("Arrived after claim"));
        assert!(prompt.contains(
            "Your normal final response is automatically delivered to this project conversation; use it for your one final reply."
        ));
        assert!(prompt.contains(
            "Reserve send_conversation_message for genuine interim updates or publishing workspace files while you continue working."
        ));
        assert!(prompt.contains("Never use the tool to duplicate your final response."));

        manager
            .add_attachment(first.id, "old.pdf", "application/pdf", b"old", None)
            .unwrap();
        manager
            .add_attachment(
                trigger.id,
                "input.pdf",
                "application/pdf",
                b"%PDF-1.7",
                None,
            )
            .unwrap();
        manager
            .add_attachment(
                trigger.id,
                "image.png",
                "image/png",
                b"\x89PNG\r\n\x1a\n",
                None,
            )
            .unwrap();
        let mut attached_prompt = AgentPrompt {
            content: prompt,
            attachments: conversation_prompt_attachments(&manager, &turn).unwrap(),
        };
        let mut staged = vec![];
        stage_prompt_files(&mut attached_prompt, "/workspace/product", |request| {
            staged.push(request);
            std::future::ready(Ok(
                json!({"path":"/var/tmp/xpressclaw-uploads-test/input.pdf"}),
            ))
        })
        .await
        .unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0]["name"], "input.pdf");
        assert_eq!(staged[0]["data"], "JVBERi0xLjc=");
        assert!(attached_prompt
            .content
            .contains("/var/tmp/xpressclaw-uploads-test/input.pdf"));
        assert_eq!(attached_prompt.attachments.len(), 1);
        assert_eq!(attached_prompt.attachments[0].mime_type, "image/png");
        assert_eq!(attached_prompt.attachments[0].name, "image.png");

        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO conversation_agent_sessions
                 (conversation_id, agent_id, status)
                 VALUES (?1, 'atlas', 'queued')",
                [&conversation.id],
            )?;
            conn.execute(
                "INSERT INTO conversation_turns
                 (id, conversation_id, agent_id, trigger_message_id, status)
                 VALUES ('cancelled-turn', ?1, 'atlas', ?2, 'cancelled')",
                rusqlite::params![conversation.id, first.id],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        let queue = ConversationTurnQueue::new(db);
        assert!(queue
            .session(&conversation.id, "atlas")
            .unwrap()
            .native_session_id
            .is_none());
        let boundary = conversation_prompt_boundary(&queue, &turn, &AcpSessionStart::New).unwrap();
        assert_eq!(boundary, Some(first.id));
        let incremental_prompt = build_conversation_prompt(
            &manager,
            &conversation,
            &turn,
            &agent,
            &AcpSessionStart::New,
            boundary,
        )
        .unwrap();
        assert!(!incremental_prompt.contains("First context"));
        assert!(incremental_prompt.contains("Claimed request"));
        assert!(!incremental_prompt.contains("Arrived after claim"));
    }

    #[test]
    fn fresh_conversation_session_rebuilds_visible_completed_history_after_deletion() {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO projects (id, name) VALUES ('p', 'Project')",
                [],
            )?;
            conn.execute(
                "INSERT INTO agents (id, name, backend, config, project_id)
                 VALUES ('atlas', 'Atlas', 'native', '{}', 'p')",
                [],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        let manager = ConversationManager::new(db.clone());
        let conversation = manager
            .create_in_project(
                Some("p"),
                &crate::conversations::CreateConversation {
                    title: Some("Rebuild history".into()),
                    icon: None,
                    participant_ids: vec!["atlas".into()],
                },
            )
            .unwrap();
        let deleted = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "Remove obsolete context".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let retained = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "Retain completed request".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let queue = ConversationTurnQueue::new(db);
        assert!(queue
            .enqueue(&conversation.id, "atlas", retained.id)
            .unwrap());
        let completed = queue.claim_next().unwrap().unwrap();
        let response = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "agent".into(),
                    sender_id: "atlas".into(),
                    sender_name: Some("Atlas".into()),
                    content: "Retained completed response".into(),
                    message_type: None,
                },
            )
            .unwrap();
        queue
            .complete(&completed, "completed-session", response.id)
            .unwrap();

        manager
            .delete_message(&conversation.id, deleted.id)
            .unwrap();
        assert!(queue
            .session(&conversation.id, "atlas")
            .unwrap()
            .native_session_id
            .is_none());
        let newest = manager
            .send_message(
                &conversation.id,
                &SendMessage {
                    sender_type: "user".into(),
                    sender_id: "local".into(),
                    sender_name: Some("You".into()),
                    content: "Newest request".into(),
                    message_type: None,
                },
            )
            .unwrap();
        let turn = ConversationTurn {
            id: "fresh-turn".into(),
            conversation_id: conversation.id.clone(),
            agent_id: "atlas".into(),
            trigger_message_id: Some(newest.id),
            status: "running".into(),
            result_message_id: None,
            error_message: None,
            context_used: None,
            context_size: None,
            queued_at: "now".into(),
            started_at: None,
            completed_at: None,
            response_queued_at: None,
            response_started_at: None,
        };
        let agent = AgentConfig {
            name: "atlas".into(),
            runner: NativeRunnerConfig {
                project_name: Some("Atlas".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let session_start = AcpSessionStart::New;
        let boundary = conversation_prompt_boundary(&queue, &turn, &session_start).unwrap();
        assert_eq!(boundary, None);
        let prompt = build_conversation_prompt(
            &manager,
            &conversation,
            &turn,
            &agent,
            &session_start,
            boundary,
        )
        .unwrap();
        assert!(!prompt.contains("Remove obsolete context"));
        assert!(prompt.contains("Retain completed request"));
        assert!(prompt.contains("Retained completed response"));
        assert!(prompt.contains("Newest request"));

        let resumed = AcpSessionStart::Resume("completed-session".into());
        let resumed_boundary = conversation_prompt_boundary(&queue, &turn, &resumed).unwrap();
        assert_eq!(resumed_boundary, Some(retained.id));
        let resumed_prompt = build_conversation_prompt(
            &manager,
            &conversation,
            &turn,
            &agent,
            &resumed,
            resumed_boundary,
        )
        .unwrap();
        assert!(!resumed_prompt.contains("Retain completed request"));
        assert!(!resumed_prompt.contains("Retained completed response"));
        assert!(resumed_prompt.contains("Newest request"));
    }

    fn connected_prompt_fixture() -> (
        Arc<Database>,
        crate::connect::ConnectJournal,
        crate::connect::Command,
    ) {
        use crate::connect::{Binding, Command, ConnectJournal, TurnPayload};
        let db = Arc::new(Database::open_memory().unwrap());
        crate::agents::registry::AgentRegistry::new(db.clone())
            .ensure("atlas", "native")
            .unwrap();
        let journal = ConnectJournal::new(db.clone());
        let binding = Binding {
            id: uuid::Uuid::new_v4().to_string(),
            local_project_id: "atlas".into(),
            local_agent_id: "atlas".into(),
            project_id: "cloud".into(),
            agent_name: "atlas".into(),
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
                text: "Obsolete request: deploy the old build".into(),
                history: vec!["Obsolete platform context".into()],
            },
            expires_at: "2099-01-01T00:00:00Z".into(),
            cancel_requested: false,
        };
        (db, journal, command)
    }

    #[test]
    fn connected_task_prompts_exclude_prior_unstarted_commands() {
        for outcome in [
            "cancelled",
            "expired",
            "failed",
            "recovered",
            "interrupted",
            "completed",
        ] {
            let (db, journal, mut command) = connected_prompt_fixture();
            let now = chrono::Utc::now().timestamp();
            let first = journal.admit("instance", &command, now + 90, now).unwrap();
            let first_attempt = first.attempt_id.as_deref().unwrap();
            let sessions = SessionManager::new(db.clone());
            let queue = TaskQueue::new(db.clone());
            match outcome {
                "cancelled" => {
                    journal.stop_task(&command.id, None).unwrap();
                }
                "expired" => {
                    journal.stop_task(&command.id, Some(now + 91)).unwrap();
                }
                "recovered" => {
                    journal.recover().unwrap();
                }
                status => {
                    // A worker can fail/stop after claiming but before preparing.
                    let item = queue.claim("atlas").unwrap().unwrap();
                    let prompt = build_prompt(&db, &item, first_attempt).unwrap();
                    db.with_conn(|conn| {
                        conn.execute(
                            "UPDATE work_attempts SET prompt=?2 WHERE id=?1",
                            rusqlite::params![first_attempt, prompt.content],
                        )
                    })
                    .unwrap();
                    sessions
                        .transition_attempt(
                            first_attempt,
                            status,
                            "Stopped before startup",
                            None,
                            None,
                        )
                        .unwrap();
                    assert!(
                        finish_terminal_dispatch_after_worker_exit(&db, &item, status).unwrap()
                    );
                }
            }
            assert!(sessions
                .get_attempt(first_attempt)
                .unwrap()
                .started_at
                .is_none());
            journal.collect("instance").unwrap();
            journal.acknowledge("instance", &command.id).unwrap();
            command.id = uuid::Uuid::new_v4().to_string();
            command.payload.text = "Only inspect the new build; do not deploy".into();
            command.payload.history = vec!["Current authorized platform context".into()];
            let next = journal.admit("instance", &command, now + 180, now).unwrap();
            assert_eq!(first.task_id, next.task_id);
            let item = queue.claim("atlas").unwrap().unwrap();
            let mut prompt = build_prompt(&db, &item, next.attempt_id.as_deref().unwrap()).unwrap();
            // Fresh native sessions must not restore an obsolete interrupted prompt.
            prepend_unresumed_interrupted_prompt(
                &db,
                &item,
                next.attempt_id.as_deref().unwrap(),
                &mut prompt,
            )
            .unwrap();
            assert_eq!(prompt.content, "Recent platform history:\nCurrent authorized platform context\n\nCurrent request:\nOnly inspect the new build; do not deploy", "{outcome}");
            assert!(prompt.attachments.is_empty());
            let messages = TaskConversation::new(db.clone())
                .get_messages(item.task_id.as_str())
                .unwrap();
            assert_eq!(messages.len(), 2);
            assert!(messages[0].content.contains("Obsolete request"));
            assert!(messages[1].content.contains("Only inspect the new build"));
        }
    }

    #[test]
    fn delegation_recovery_prompt_preserves_pending_guidance_without_replaying_work() {
        use crate::{agents::registry::AgentRegistry, tasks::board::CreateTask};
        for with_guidance in [false, true] {
            let db = Arc::new(Database::open_memory().unwrap());
            AgentRegistry::new(db.clone())
                .ensure("atlas", "native")
                .unwrap();
            let board = TaskBoard::new(db.clone());
            let parent = board
                .create(&CreateTask {
                    title: "Original benchmark".into(),
                    description: Some("Launch 1190 cases".into()),
                    agent_id: Some("atlas".into()),
                    ..Default::default()
                })
                .unwrap();
            let queue = TaskQueue::new(db.clone());
            let (_, initial) = TaskConversation::new(db.clone())
                .add_user_message_with_attachments_and_enqueue(
                    &parent.id,
                    Some("atlas"),
                    "Launch 1190 cases",
                    &[],
                )
                .unwrap();
            let initial = initial.unwrap();
            SessionManager::new(db.clone())
                .transition_attempt(
                    initial.attempt_id.as_deref().unwrap(),
                    "running",
                    "Benchmark launched",
                    None,
                    None,
                )
                .unwrap();
            SessionManager::new(db.clone())
                .transition_attempt(
                    initial.attempt_id.as_deref().unwrap(),
                    "interrupted",
                    "Restart",
                    None,
                    None,
                )
                .unwrap();
            queue.fail(initial.id, "Restart").unwrap();
            let child = board
                .create(&CreateTask {
                    title: "Independent review".into(),
                    agent_id: Some("atlas".into()),
                    parent_task_id: Some(parent.id.clone()),
                    ..Default::default()
                })
                .unwrap();
            let child_turn = queue.enqueue(&child.id, "atlas").unwrap();
            SessionManager::new(db.clone())
                .transition_attempt(
                    child_turn.attempt_id.as_deref().unwrap(),
                    "failed",
                    "Setup failed",
                    None,
                    Some("Container settings differ; tools preserved"),
                )
                .unwrap();
            queue.fail(child_turn.id, "Setup failed").unwrap();
            board.update_status(&child.id, "blocked", None).unwrap();
            if with_guidance {
                TaskConversation::new(db.clone())
                    .add_user_message_with_attachments_and_enqueue(
                        &parent.id,
                        Some("atlas"),
                        "Benchmark is done. Do not restart it.",
                        &[],
                    )
                    .unwrap();
            }
            let item = queue.claim("atlas").unwrap().unwrap();
            assert_eq!(item.task_id, parent.id);
            let attempt = item.attempt_id.as_deref().unwrap();
            let mut prompt = build_prompt(&db, &item, attempt).unwrap();
            prepend_unresumed_interrupted_prompt(&db, &item, attempt, &mut prompt).unwrap();
            assert!(prompt.content.contains(&child.id));
            assert!(prompt
                .content
                .contains("Container settings differ; tools preserved"));
            assert!(!prompt.content.contains("Launch 1190 cases"));
            assert_eq!(
                prompt
                    .content
                    .contains("Benchmark is done. Do not restart it."),
                with_guidance
            );
            // Missing notification never falls back to the original benchmark.
            db.conn()
                .execute(
                    "DELETE FROM task_messages WHERE task_id=?1 AND role='system'",
                    [&parent.id],
                )
                .unwrap();
            assert!(build_prompt(&db, &item, attempt).is_err());
            // Resolution after claim must preserve the live response and user
            // guidance, without requiring/replaying the obsolete failure text.
            board.update_status(&child.id, "completed", None).unwrap();
            assert!(queue.claim("atlas").unwrap().is_none());
            assert_eq!(queue.get(item.id).unwrap().status, "running");
            let mut prompt = build_prompt(&db, &item, attempt).unwrap();
            prepend_unresumed_interrupted_prompt(&db, &item, attempt, &mut prompt).unwrap();
            assert!(prompt.content.contains("no longer current"));
            assert!(!prompt.content.contains("Container settings differ"));
            assert!(!prompt.content.contains("Launch 1190 cases"));
            assert_eq!(
                prompt
                    .content
                    .contains("Benchmark is done. Do not restart it."),
                with_guidance
            );
        }
    }

    #[test]
    fn delegation_recovery_keeps_workflow_prompts_and_later_guidance_separate() {
        use crate::{agents::registry::AgentRegistry, tasks::board::CreateTask};
        let db = Arc::new(Database::open_memory().unwrap());
        AgentRegistry::new(db.clone())
            .ensure("atlas", "native")
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let parent = board
            .create(&CreateTask {
                title: "Parent".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let child = board
            .create(&CreateTask {
                title: "Review".into(),
                agent_id: Some("atlas".into()),
                parent_task_id: Some(parent.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let (fixed, workflow) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &parent.id,
                Some("atlas"),
                "Exclusive workflow check",
                &[],
            )
            .unwrap();
        let workflow = workflow.unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO workflows(id,name,yaml_content) VALUES('wf','wf','');
            INSERT INTO workflow_instances(id,workflow_id) VALUES('run','wf');",
            )
            .unwrap();
        db.conn().execute("INSERT INTO workflow_step_executions(id,instance_id,flow_name,step_id,status,continuation_attempt_id,continuation_prompt_message_id) VALUES('step','run','main','check','running',?1,?2)",rusqlite::params![workflow.attempt_id,fixed.id]).unwrap();
        board.update_status(&child.id, "blocked", None).unwrap();
        let queue = TaskQueue::new(db.clone());
        let recovery = queue.claim("atlas").unwrap().unwrap();
        assert_ne!(recovery.id, workflow.id);
        let attempt = recovery.attempt_id.as_deref().unwrap();
        let prompt = build_prompt(&db, &recovery, attempt).unwrap();
        assert!(prompt.content.contains(&child.id));
        assert!(!prompt.content.contains("Exclusive workflow check"));
        assert_eq!(queue.get(workflow.id).unwrap().status, "queued");
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(attempt, "running", "Handling notification", None, None)
            .unwrap();
        sessions
            .transition_attempt(attempt, "completed", "Notification handled", None, None)
            .unwrap();
        queue.complete(recovery.id, "Handled").unwrap();
        board.update_status(&child.id, "completed", None).unwrap();
        let resumed = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(resumed.id, workflow.id);
        assert_eq!(
            build_prompt(&db, &resumed, resumed.attempt_id.as_deref().unwrap())
                .unwrap()
                .content,
            "Exclusive workflow check"
        );
        sessions
            .transition_attempt(
                resumed.attempt_id.as_deref().unwrap(),
                "running",
                "Workflow running",
                None,
                None,
            )
            .unwrap();
        let (_, later) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &parent.id,
                Some("atlas"),
                "Only the later guidance",
                &[],
            )
            .unwrap();
        let later = later.unwrap();
        sessions
            .transition_attempt(
                resumed.attempt_id.as_deref().unwrap(),
                "completed",
                "Workflow finished",
                None,
                None,
            )
            .unwrap();
        queue.complete(resumed.id, "Done").unwrap();
        assert_eq!(
            build_prompt(&db, &later, later.attempt_id.as_deref().unwrap())
                .unwrap()
                .content,
            "Only the later guidance"
        );
    }

    #[test]
    fn connected_task_prompt_requires_its_owned_trigger_message() {
        for damage in [
            "missing_boundary",
            "deleted_message",
            "foreign_message",
            "non_user_message",
        ] {
            let (db, journal, command) = connected_prompt_fixture();
            let now = chrono::Utc::now().timestamp();
            let admitted = journal.admit("instance", &command, now + 90, now).unwrap();
            let item = TaskQueue::new(db.clone()).claim("atlas").unwrap().unwrap();
            let attempt_id = admitted.attempt_id.as_deref().unwrap();
            db.with_conn(|conn| {
                let trigger: i64 = conn.query_row("SELECT trigger_message_id FROM work_attempts WHERE id=?1", [attempt_id], |row| row.get(0))?;
                match damage {
                    "missing_boundary" => { conn.execute("UPDATE work_attempts SET trigger_message_id=NULL WHERE id=?1", [attempt_id])?; }
                    "deleted_message" => { conn.execute("DELETE FROM task_messages WHERE id=?1", [trigger])?; }
                    "foreign_message" => {
                        conn.execute("INSERT INTO tasks (id,title) VALUES ('foreign-task','Other assignment')", [])?;
                        conn.execute("UPDATE task_messages SET task_id='foreign-task' WHERE id=?1", [trigger])?;
                    }
                    _ => { conn.execute("UPDATE task_messages SET role='assistant' WHERE id=?1", [trigger])?; }
                }
                Ok::<_,Error>(())
            }).unwrap();
            assert!(
                build_prompt(&db, &item, attempt_id).is_err(),
                "{damage} must not replay the task description"
            );
        }
    }

    #[test]
    fn authentication_retry_replays_message_guidance_and_attachments_once() {
        use crate::tasks::attachments::DecodedImageAttachment;
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let sessions = SessionManager::new(db.clone());
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "An older task title".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Already handled",
                &[],
            )
            .unwrap();
        let prior = queue.claim("atlas").unwrap().unwrap();
        sessions
            .transition_attempt(
                prior.attempt_id.as_deref().unwrap(),
                "preparing",
                "Preparing",
                None,
                None,
            )
            .unwrap();
        sessions
            .transition_attempt(
                prior.attempt_id.as_deref().unwrap(),
                "completed",
                "Done",
                None,
                None,
            )
            .unwrap();
        queue.complete(prior.id, "Done").unwrap();

        conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Inspect this screenshot",
                &[DecodedImageAttachment {
                    name: "screen.png".into(),
                    mime_type: "image/png".into(),
                    data: b"original image".to_vec(),
                }],
            )
            .unwrap();
        let (guidance, coalesced) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Focus on the login error",
                &[],
            )
            .unwrap();
        assert!(coalesced.is_none());
        let mut failed = queue.claim("atlas").unwrap().unwrap();
        let expected = build_prompt(&db, &failed, failed.attempt_id.as_deref().unwrap()).unwrap();
        assert_eq!(
            expected.content,
            "Inspect this screenshot\n\nFocus on the login error"
        );
        for _ in 0..2 {
            let failed_id = failed.attempt_id.as_deref().unwrap();
            sessions
                .transition_attempt(failed_id, "preparing", "Preparing", None, None)
                .unwrap();
            assert!(sessions
                .get_attempt(failed_id)
                .unwrap()
                .started_at
                .is_some());
            sessions
                .transition_attempt(
                    failed_id,
                    "failed",
                    "Sign in required",
                    None,
                    Some("backend error: ACP turn failed: Authentication required"),
                )
                .unwrap();
            queue.fail(failed.id, "Authentication required").unwrap();
            board.update_status(&task.id, "in_progress", None).unwrap();
            let retried = queue.ensure_enqueued(&task.id, "atlas").unwrap().unwrap();
            assert!(queue.ensure_enqueued(&task.id, "atlas").unwrap().is_none());
            failed = queue.claim("atlas").unwrap().unwrap();
            assert_eq!(failed.id, retried.id);
            let retry_id = failed.attempt_id.as_deref().unwrap();
            let prompt = build_prompt(&db, &failed, retry_id).unwrap();
            assert_eq!(prompt.content, expected.content);
            assert_eq!(prompt.attachments.len(), 1);
            assert_eq!(prompt.attachments[0].data, b"original image");
            assert_eq!(
                sessions.get_attempt(retry_id).unwrap().trigger_message_id,
                Some(guidance.id)
            );
        }
        let retry_id = failed.attempt_id.as_deref().unwrap();
        sessions
            .transition_attempt(retry_id, "preparing", "Preparing", None, None)
            .unwrap();
        sessions
            .transition_attempt(retry_id, "completed", "Done", None, None)
            .unwrap();
        queue.complete(failed.id, "Done").unwrap();
        conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "A new request after recovery",
                &[],
            )
            .unwrap();
        let next = queue.claim("atlas").unwrap().unwrap();
        let next_prompt = build_prompt(&db, &next, next.attempt_id.as_deref().unwrap()).unwrap();
        assert_eq!(next_prompt.content, "A new request after recovery");
        assert!(next_prompt.attachments.is_empty());
        assert_eq!(conversation.get_messages(&task.id).unwrap().len(), 4);
    }

    #[test]
    fn task_prompts_stop_at_owned_trigger_and_break_prior_attempt_ties() {
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let task = board
            .create(&CreateTask {
                title: "Keep response boundaries separate".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let first_message = conversation
            .add_message(&task.id, "user", "Run the fixed workflow check.")
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let first = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                first_message.id,
                &first_message.timestamp,
            )
            .unwrap()
            .unwrap();
        let claimed_first = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed_first.id, first.id);

        // The later message owns a separate response attempt. It arrives
        // before the first attempt builds its prompt and before that attempt's
        // started_at timestamp, exercising both durable message-ID bounds.
        let later_message = conversation
            .add_message(&task.id, "user", "This guidance belongs to the next turn.")
            .unwrap();
        let later = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                later_message.id,
                &later_message.timestamp,
            )
            .unwrap()
            .unwrap();

        let first_attempt_id = first.attempt_id.as_deref().unwrap();
        let first_prompt = build_prompt(&db, &claimed_first, first_attempt_id).unwrap();
        assert_eq!(first_prompt.content, "Run the fixed workflow check.");
        SessionManager::new(db.clone())
            .transition_attempt(first_attempt_id, "preparing", "Preparing", None, None)
            .unwrap();

        assert!(queue.claim("atlas").unwrap().is_none());
        SessionManager::new(db.clone())
            .transition_attempt(first_attempt_id, "completed", "Complete", None, None)
            .unwrap();
        queue.complete(first.id, "Complete").unwrap();
        let claimed_later = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed_later.id, later.id);
        let later_prompt =
            build_prompt(&db, &claimed_later, later.attempt_id.as_deref().unwrap()).unwrap();
        assert_eq!(
            later_prompt.content,
            "This guidance belongs to the next turn."
        );
        let later_attempt_id = later.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(later_attempt_id, "preparing", "Preparing", None, None)
            .unwrap();

        // SQLite's CURRENT_TIMESTAMP has one-second precision. Force the two
        // prior attempts to tie so row order must select the immediate one as
        // the lower message boundary for a third response.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET created_at = '2026-09-01 12:00:00'
                 WHERE id IN (?1, ?2)",
                rusqlite::params![first_attempt_id, later_attempt_id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let newest_message = conversation
            .add_message(&task.id, "user", "Only this belongs to the third turn.")
            .unwrap();
        let newest = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                newest_message.id,
                &newest_message.timestamp,
            )
            .unwrap()
            .unwrap();
        assert!(queue.claim("atlas").unwrap().is_none());
        SessionManager::new(db.clone())
            .transition_attempt(later_attempt_id, "completed", "Complete", None, None)
            .unwrap();
        queue.complete(later.id, "Complete").unwrap();
        let claimed_newest = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed_newest.id, newest.id);
        let newest_prompt =
            build_prompt(&db, &claimed_newest, newest.attempt_id.as_deref().unwrap()).unwrap();
        assert_eq!(
            newest_prompt.content,
            "Only this belongs to the third turn."
        );
    }

    #[test]
    fn successful_continuation_refreshes_the_queue_before_completing_its_task() {
        use crate::tasks::board::CreateTask;
        use crate::workflows::definition::WorkflowDefinition;
        use crate::workflows::engine::WorkflowEngine;
        use crate::workflows::instance::InstanceManager;
        use crate::workflows::manager::{CreateWorkflow, WorkflowManager};

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let yaml = r#"
name: consecutive-continuations
flows:
  main:
    steps:
      - id: first_check
        type: continue
        prompt: Run the first check.
      - id: second_check
        type: continue
        prompt: Run the second check.
"#;
        let definition = WorkflowDefinition::parse(yaml).unwrap();
        let workflows = WorkflowManager::new(db.clone());
        let workflow = workflows
            .create(&CreateWorkflow {
                name: definition.name,
                description: definition.description,
                yaml_content: yaml.into(),
            })
            .unwrap();
        workflows.set_default_for_tasks(&workflow.id, true).unwrap();

        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Run both checks".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
        let engine = WorkflowEngine::new(db.clone());
        let instances = InstanceManager::new(db.clone());
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        board
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let first_execution = instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "first_check")
            .unwrap();
        let first_attempt_id = first_execution.continuation_attempt_id.unwrap();
        let first_item = queue.claim("atlas").unwrap().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                &first_attempt_id,
                "running",
                "Running first check",
                None,
                None,
            )
            .unwrap();
        board
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: first_item.id,
                attempt_id: &first_attempt_id,
                completion_summary: "First check complete",
                content: "First check complete",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();

        let completed = finalize_successful_task_attempt(
            &db,
            &task.id,
            "atlas",
            &first_attempt_id,
            "First check complete",
        )
        .unwrap();

        assert!(completed.is_empty());
        assert!(queue.has_queued_for_task(&task.id).unwrap());
        assert_eq!(
            board.get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::InProgress
        );
        let executions = instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "second_check")
                .count(),
            1
        );
        assert_eq!(
            TaskConversation::new(db)
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(
                    |message| message.role == "user" && message.content == "Run the second check."
                )
                .count(),
            1
        );
    }

    #[test]
    fn finalize_successful_attempt_marks_owning_thread_waiting_for_input() {
        use crate::tasks::board::CreateTask;
        use crate::tasks::conversation::FinalAssistantAttempt;
        use crate::tasks::threads::{CreateTaskThread, TaskThreadManager};

        let db = Arc::new(Database::open_memory().unwrap());
        let agents = crate::agents::registry::AgentRegistry::new(db.clone());
        agents.ensure("planner", "native").unwrap();
        agents.ensure("coder", "native").unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO projects (id, name) VALUES ('shared', 'Shared');
                 UPDATE agents SET project_id = 'shared' WHERE id IN ('planner', 'coder');",
            )
        })
        .unwrap();
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let threads = TaskThreadManager::new(db.clone());

        let task = board
            .create(&CreateTask {
                title: "Ask clarifying question".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        let coder_thread = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Coder".into()),
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        queue
            .enqueue_for_thread(&task.id, &coder_thread.id, "coder")
            .unwrap();
        let item = queue.claim("coder").unwrap().unwrap();
        let attempt_id = item.attempt_id.clone().unwrap();
        let question = "Should I target staging or production?";
        TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: item.id,
                attempt_id: &attempt_id,
                completion_summary: question,
                content: question,
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            threads
                .get_for_task(&task.id, &coder_thread.id)
                .unwrap()
                .status,
            "waiting_for_input"
        );
        let completed =
            finalize_successful_task_attempt(&db, &task.id, "coder", &attempt_id, question)
                .unwrap();
        assert!(completed.is_empty());
        assert_eq!(
            board.get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::WaitingForInput
        );
        assert_eq!(
            threads
                .get_for_task(&task.id, &coder_thread.id)
                .unwrap()
                .status,
            "waiting_for_input"
        );
        assert_eq!(
            threads
                .get_for_task(&task.id, task.default_thread_id.as_deref().unwrap())
                .unwrap()
                .status,
            "idle"
        );
    }

    fn setup_default_completion_gate_task() -> (Arc<Database>, Task, String) {
        use crate::tasks::board::CreateTask;
        use crate::workflows::engine::WorkflowEngine;
        use crate::workflows::manager::{CreateWorkflow, WorkflowManager};

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let workflows = WorkflowManager::new(db.clone());
        let workflow = workflows
            .create(&CreateWorkflow {
                name: "completion-gated-check".into(),
                description: None,
                yaml_content: r#"
name: completion-gated-check
flows:
  main:
    steps:
      - id: check
        type: continue
        prompt: Run the completion-gated check.
"#
                .into(),
            })
            .unwrap();
        workflows.set_default_for_tasks(&workflow.id, true).unwrap();

        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Finish only after every completion gate".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let instance_id = WorkflowEngine::new(db.clone())
            .attach_default_workflows_to_task(&task.id)
            .unwrap()[0]
            .clone();
        (db, task, instance_id)
    }

    fn finish_default_completion_gate_attempt(db: &Arc<Database>, task: &Task) -> Vec<Task> {
        let item = start_default_completion_gate_attempt(db, task);
        finish_claimed_default_completion_gate_attempt(db, task, &item)
    }

    fn start_default_completion_gate_attempt(db: &Arc<Database>, task: &Task) -> QueueItem {
        let queue = TaskQueue::new(db.clone());
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let item = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(item.id, queued.id);
        let attempt_id = item.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(attempt_id, "running", "Working", None, None)
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        item
    }

    fn finish_claimed_default_completion_gate_attempt(
        db: &Arc<Database>,
        task: &Task,
        item: &QueueItem,
    ) -> Vec<Task> {
        let attempt_id = item.attempt_id.as_deref().unwrap();
        TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: item.id,
                attempt_id,
                completion_summary: "Initial work complete",
                content: "Initial work complete",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        finalize_successful_task_attempt(db, &task.id, "atlas", attempt_id, "Initial work complete")
            .unwrap()
    }

    fn assert_default_source_gate_is_still_waiting(
        db: &Arc<Database>,
        task: &Task,
        instance_id: &str,
    ) {
        use crate::workflows::instance::InstanceManager;

        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::InProgress
        );
        assert!(!TaskQueue::new(db.clone())
            .has_active_response_for_task(&task.id)
            .unwrap());
        let executions = InstanceManager::new(db.clone())
            .list_step_executions(instance_id)
            .unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].step_id, "__source_task__");
        assert_eq!(executions[0].status, "running");
        assert!(TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap()
            .iter()
            .all(|message| message.content != "Run the completion-gated check."));
    }

    #[test]
    fn default_source_waits_for_blocking_subtasks() {
        use crate::tasks::board::CreateTask;

        let (db, task, instance_id) = setup_default_completion_gate_task();
        // Delegate while the parent is running; an existing blocking child
        // must prevent a fresh parent turn from being claimed.
        let item = start_default_completion_gate_attempt(&db, &task);
        let blocker = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Blocking child".into(),
                parent_task_id: Some(task.id.clone()),
                ..Default::default()
            })
            .unwrap();

        assert!(finish_claimed_default_completion_gate_attempt(&db, &task, &item).is_empty());

        assert_eq!(
            TaskBoard::new(db.clone()).get(&blocker.id).unwrap().status,
            crate::tasks::board::TaskStatus::Pending
        );
        assert_default_source_gate_is_still_waiting(&db, &task, &instance_id);
    }

    #[test]
    fn default_source_waits_for_pending_github_review() {
        use crate::workers::github_review::{GithubReviewGate, GithubReviewManager};

        let (db, task, instance_id) = setup_default_completion_gate_task();
        let reviews = GithubReviewManager::new(db.clone());
        reviews
            .register(
                &task.id,
                "atlas",
                "XpressAI/xpressclaw",
                "https://github.com/XpressAI/xpressclaw/pull/204",
            )
            .unwrap();

        assert!(finish_default_completion_gate_attempt(&db, &task).is_empty());

        assert_eq!(reviews.gate(&task.id).unwrap(), GithubReviewGate::Waiting);
        assert_default_source_gate_is_still_waiting(&db, &task, &instance_id);
    }

    const WORKFLOW_QUESTION: &str = "NEEDS_USER_INPUT: Which screen should I review?";

    fn save_workflow_question(
        db: &Arc<Database>,
        task: &Task,
        before_commit: impl FnOnce(),
    ) -> String {
        let queue = TaskQueue::new(db.clone());
        let question_item = queue.claim("atlas").unwrap().unwrap();
        let question_attempt_id = question_item.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(
                question_attempt_id,
                "running",
                "Running completion-gated check",
                None,
                None,
            )
            .unwrap();
        let board = TaskBoard::new(db.clone());
        board
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        before_commit();
        let question = WORKFLOW_QUESTION;
        conversation
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: question_item.id,
                attempt_id: question_attempt_id,
                completion_summary: question,
                content: question,
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();

        question_attempt_id.to_owned()
    }

    #[test]
    fn sibling_failure_preserves_main_workflow_question_and_its_answer() {
        use crate::tasks::threads::{CreateTaskThread, TaskThreadManager};
        use crate::workflows::instance::InstanceManager;

        for agent in ["coder", "atlas"] {
            let (db, task, instance_id) = setup_default_completion_gate_task();
            add_test_agent(&db, "coder");
            finish_default_completion_gate_attempt(&db, &task);
            let question = save_workflow_question(&db, &task, || {});
            finalize_successful_task_attempt(&db, &task.id, "atlas", &question, WORKFLOW_QUESTION)
                .unwrap();
            let threads = TaskThreadManager::new(db.clone());
            let sibling = threads
                .create(
                    &task.id,
                    &CreateTaskThread {
                        agent_id: Some(agent.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            let queue = TaskQueue::new(db.clone());
            queue
                .enqueue_for_thread(&task.id, &sibling.id, agent)
                .unwrap();
            let turn = queue.claim(agent).unwrap().unwrap();
            fail_item(
                &db,
                &turn,
                "sibling error",
                &Arc::new(ConversationEventBus::new()),
            )
            .unwrap();

            let instances = InstanceManager::new(db.clone());
            let check = || {
                instances
                    .list_step_executions(&instance_id)
                    .unwrap()
                    .into_iter()
                    .find(|step| step.step_id == "check")
                    .unwrap()
            };
            assert_eq!(threads.get(&sibling.id).unwrap().status, "blocked");
            assert_eq!(threads.get(&task.id).unwrap().status, "waiting_for_input");
            assert_eq!(
                instances.get_instance(&instance_id).unwrap().status,
                "running"
            );
            assert_eq!(
                check().continuation_attempt_id.as_deref(),
                Some(question.as_str())
            );
            assert!(check().output.is_none());

            let (_, answer) = TaskConversation::new(db.clone())
                .add_user_message_with_attachments_and_enqueue(
                    &task.id,
                    Some("atlas"),
                    "Review the settings screen.",
                    &[],
                )
                .unwrap();
            let answer = answer.unwrap();
            assert_eq!(check().continuation_attempt_id, answer.attempt_id);
            let claimed = queue.claim("atlas").unwrap().unwrap();
            assert_eq!(claimed.id, answer.id);
            finish_claimed_default_completion_gate_attempt(&db, &task, &claimed);
            assert_eq!(check().status, "completed");
            assert_eq!(check().output.as_deref(), Some("Initial work complete"));
        }
    }

    #[test]
    fn workflow_failure_fallback_waits_only_for_its_own_thread() {
        use crate::tasks::threads::{CreateTaskThread, TaskThreadManager};
        use crate::workflows::instance::InstanceManager;

        let (db, task, instance_id) = setup_default_completion_gate_task();
        add_test_agent(&db, "coder");
        let branch = TaskThreadManager::new(db.clone())
            .create(
                &task.id,
                &CreateTaskThread {
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE workflow_step_executions SET thread_id=?1 WHERE instance_id=?2",
                [&branch.id, &instance_id],
            )
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let instances = InstanceManager::new(db.clone());
        let events = Arc::new(ConversationEventBus::new());
        let main = start_default_completion_gate_attempt(&db, &task);
        queue
            .enqueue_for_thread(&task.id, &branch.id, "coder")
            .unwrap();
        let first = queue.claim("coder").unwrap().unwrap();
        queue
            .enqueue_for_thread(&task.id, &branch.id, "coder")
            .unwrap();
        fail_item(&db, &first, "superseded error", &events).unwrap();
        assert_eq!(
            instances.get_instance(&instance_id).unwrap().status,
            "running"
        );

        let last = queue.claim("coder").unwrap().unwrap();
        fail_item(&db, &last, "final error", &events).unwrap();
        assert_eq!(
            instances.get_instance(&instance_id).unwrap().status,
            "failed"
        );
        let source = instances
            .list_step_executions(&instance_id)
            .unwrap()
            .remove(0);
        assert_eq!(source.output.as_deref(), Some("final error"));
        assert_eq!(queue.get(main.id).unwrap().status, "running");
    }

    #[test]
    fn sibling_failure_cannot_release_a_source_gate_on_restart() {
        use crate::tasks::threads::TaskThreadManager;
        use crate::workflows::engine::WorkflowEngine;
        use crate::workflows::instance::InstanceManager;

        let (db, task, instance_id) = setup_default_completion_gate_task();
        let sibling = TaskThreadManager::new(db.clone())
            .create(&task.id, &Default::default())
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue
            .enqueue_for_thread(&task.id, &sibling.id, "atlas")
            .unwrap();
        let turn = queue.claim("atlas").unwrap().unwrap();
        // Simulate a crash after saving the failure but before workflow delivery.
        SessionManager::new(db.clone())
            .transition_attempt(
                turn.attempt_id.as_deref().unwrap(),
                "failed",
                "Failed",
                None,
                Some("sibling error"),
            )
            .unwrap();
        queue.fail(turn.id, "sibling error").unwrap();
        TaskBoard::new(db.clone())
            .refresh_execution_status(&task.id, TaskStatus::Blocked)
            .unwrap();
        WorkflowEngine::new(db.clone()).recover().unwrap();
        let instances = InstanceManager::new(db);
        assert_eq!(
            instances.get_instance(&instance_id).unwrap().status,
            "running"
        );
        assert_eq!(
            instances.list_step_executions(&instance_id).unwrap()[0].status,
            "running"
        );
    }

    #[test]
    fn failed_answer_queued_before_worker_callback_releases_continuation() {
        check_failed_answer(false);
    }

    #[test]
    fn failed_answer_queued_before_question_commit_uses_same_thread_fallback() {
        check_failed_answer(true);
    }

    fn check_failed_answer(before_commit: bool) {
        use crate::workflows::instance::InstanceManager;

        let (db, task, instance_id) = setup_default_completion_gate_task();
        finish_default_completion_gate_attempt(&db, &task);

        let queue = TaskQueue::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        let board = TaskBoard::new(db.clone());
        let conversation = TaskConversation::new(db.clone());

        // Only an answer queued after the question commits can adopt the
        // execution directly. An earlier answer needs the failure fallback.
        let enqueue_answer = || {
            conversation
                .add_user_message_with_attachments_and_enqueue(
                    &task.id,
                    Some("atlas"),
                    "Review the Agent Work screen.",
                    &[],
                )
                .unwrap()
                .1
                .unwrap()
        };
        let mut early_answer = None;
        let question_attempt_id = save_workflow_question(&db, &task, || {
            early_answer = before_commit.then(enqueue_answer);
        });
        let answer_item = early_answer.unwrap_or_else(enqueue_answer);
        let answer_attempt_id = answer_item.attempt_id.as_deref().unwrap();
        let continuation = InstanceManager::new(db.clone())
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "check")
            .unwrap();
        assert_eq!(
            continuation.continuation_attempt_id.as_deref(),
            Some(if before_commit {
                question_attempt_id.as_str()
            } else {
                answer_attempt_id
            })
        );

        assert!(finalize_successful_task_attempt(
            &db,
            &task.id,
            "atlas",
            &question_attempt_id,
            WORKFLOW_QUESTION,
        )
        .unwrap()
        .is_empty());
        assert_eq!(board.get(&task.id).unwrap().status.as_str(), "in_progress");

        let claimed_answer = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed_answer.id, answer_item.id);
        sessions
            .transition_attempt(
                answer_attempt_id,
                "running",
                "Answering completion-gated check",
                None,
                None,
            )
            .unwrap();
        fail_item(
            &db,
            &claimed_answer,
            "answer attempt failed",
            &Arc::new(ConversationEventBus::new()),
        )
        .unwrap();

        assert!(!queue.has_active_response_for_task(&task.id).unwrap());
        assert_eq!(board.get(&task.id).unwrap().status.as_str(), "blocked");
        assert_eq!(
            InstanceManager::new(db.clone())
                .get_instance(&instance_id)
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            InstanceManager::new(db)
                .get_step_execution(&continuation.id)
                .unwrap()
                .status,
            "failed"
        );
    }

    #[test]
    fn default_continuation_reopens_a_child_before_parent_roll_up() {
        use crate::tasks::board::CreateTask;
        use crate::workflows::engine::WorkflowEngine;
        use crate::workflows::instance::InstanceManager;
        use crate::workflows::manager::{CreateWorkflow, WorkflowManager};

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let workflows = WorkflowManager::new(db.clone());
        let workflow = workflows
            .create(&CreateWorkflow {
                name: "final-check".into(),
                description: None,
                yaml_content: r#"
name: final-check
flows:
  main:
    steps:
      - id: check
        type: continue
        prompt: Run the final check.
"#
                .into(),
            })
            .unwrap();
        workflows.set_default_for_tasks(&workflow.id, true).unwrap();

        let board = TaskBoard::new(db.clone());
        let parent = board
            .create(&CreateTask {
                title: "Unassigned parent".into(),
                ..Default::default()
            })
            .unwrap();
        let child = board
            .create(&CreateTask {
                title: "Assigned child".into(),
                agent_id: Some("atlas".into()),
                parent_task_id: Some(parent.id.clone()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let engine = WorkflowEngine::new(db.clone());
        let instance_id = engine.attach_default_workflows_to_task(&child.id).unwrap()[0].clone();
        let queue = TaskQueue::new(db.clone());
        let queued = queue.enqueue(&child.id, "atlas").unwrap();
        let item = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(item.id, queued.id);
        let attempt_id = item.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(attempt_id, "running", "Working", None, None)
            .unwrap();
        board
            .update_status(&child.id, "in_progress", Some("atlas"))
            .unwrap();
        TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &child.id,
                queue_id: item.id,
                attempt_id,
                completion_summary: "Initial work complete",
                content: "Initial work complete",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();

        let completed = finalize_successful_task_attempt(
            &db,
            &child.id,
            "atlas",
            attempt_id,
            "Initial work complete",
        )
        .unwrap();

        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].id, child.id);
        assert_eq!(
            board.get(&child.id).unwrap().status,
            crate::tasks::board::TaskStatus::Pending
        );
        assert_eq!(
            board.get(&parent.id).unwrap().status,
            crate::tasks::board::TaskStatus::Pending
        );
        assert!(!board.subtasks_complete(&parent.id).unwrap());
        assert!(queue.has_active_response_for_task(&child.id).unwrap());
        let executions = InstanceManager::new(db)
            .list_step_executions(&instance_id)
            .unwrap();
        assert_eq!(executions[0].step_id, "__source_task__");
        assert_eq!(executions[0].status, "completed");
        assert_eq!(executions[1].step_id, "check");
        assert_eq!(executions[1].status, "running");
    }

    #[test]
    fn mcp_commands_use_container_path_semantics() {
        assert!(is_absolute_container_path("/opt/project/mcp-server"));
        assert!(!is_absolute_container_path("npx"));
        assert!(!is_absolute_container_path(r"C:\tools\mcp-server.exe"));
    }

    #[test]
    fn converts_selected_mcp_servers_to_acp_session_configuration() {
        let stdio = mcp_server_from_config(
            "project-tools",
            &McpServerConfig {
                command: Some("/opt/project/mcp-server".into()),
                args: vec!["--stdio".into()],
                env: [("PROJECT_ROOT".into(), "/workspace".into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        )
        .unwrap();
        let McpServer::Stdio(stdio) = stdio else {
            panic!("expected stdio MCP configuration");
        };
        assert_eq!(stdio.name, "project-tools");
        assert_eq!(stdio.command, PathBuf::from("/opt/project/mcp-server"));
        assert_eq!(stdio.args, ["--stdio"]);
        assert_eq!(stdio.env.len(), 1);

        let http = mcp_server_from_config(
            "metrics",
            &McpServerConfig {
                server_type: "http".into(),
                url: Some("https://mcp.example.test/rpc".into()),
                headers: [("Authorization".into(), "Bearer test".into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        )
        .unwrap();
        let McpServer::Http(http) = http else {
            panic!("expected HTTP MCP configuration");
        };
        assert_eq!(http.name, "metrics");
        assert_eq!(http.url, "https://mcp.example.test/rpc");
        assert_eq!(http.headers.len(), 1);

        let error = mcp_server_from_config(
            "host-only",
            &McpServerConfig {
                command: Some("npx".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("absolute path inside the harness container"));
    }

    #[test]
    fn converts_acp_servers_to_pi_proxy_and_script_configuration() {
        let encoded = pi_mcp_config(&[
            McpServer::Stdio(
                McpServerStdio::new("xpressclaw", "/usr/local/bin/node")
                    .args(vec!["control.mjs".into()])
                    .env(vec![EnvVariable::new("XPRESSCLAW_TASK_ID", "task-123")]),
            ),
            McpServer::Http(
                McpServerHttp::new("github", "https://github.example.test/mcp")
                    .headers(vec![HttpHeader::new("Authorization", "Bearer secret")]),
            ),
            McpServer::Sse(McpServerSse::new(
                "project-search",
                "https://search.example.test/sse",
            )),
        ])
        .unwrap();
        let config: Value = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(
            config["mcpServers"]["xpressclaw"]["command"],
            "/usr/local/bin/node"
        );
        assert_eq!(
            config["mcpServers"]["xpressclaw"]["env"]["XPRESSCLAW_TASK_ID"],
            "task-123"
        );
        assert_eq!(
            config["mcpServers"]["github"]["httpTransport"],
            "streamable-http"
        );
        assert_eq!(
            config["mcpServers"]["github"]["headers"]["Authorization"],
            "Bearer secret"
        );
        assert_eq!(
            config["mcpServers"]["project-search"]["httpTransport"],
            "sse"
        );
        assert_eq!(config["mcpServers"]["xpressclaw"]["directTools"], true);
        assert_eq!(config["mcpServers"]["github"]["directTools"], true);
        assert!(config["mcpServers"]["project-search"]["directTools"].is_null());
    }

    #[test]
    fn pi_mcp_bridge_uses_private_unicode_safe_runtime_configuration() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut spec = ContainerSpec {
            environment: vec![
                "PI_ACP_PI_COMMAND=/custom/pi".into(),
                "XPRESSCLAW_PI_MCP_CONFIG=/custom/config.json".into(),
            ],
            ..Default::default()
        };
        let servers = [McpServer::Stdio(McpServerStdio::new(
            "xpressclaw",
            "/usr/local/bin/node",
        ))];

        let bridge =
            configure_pi_mcp_bridge(data_dir.path(), "エリ-pi", None, &servers, &mut spec).unwrap();
        let config_dir = pi_mcp_config_dir(data_dir.path(), "エリ-pi");
        let leaf = config_dir.file_name().unwrap().to_string_lossy();
        assert!(leaf.chars().all(|character| character.is_ascii_hexdigit()));
        assert!(!config_dir.display().to_string().contains("エリ"));
        assert!(bridge.signature.starts_with("pi-mcp:"));
        assert!(bridge.process_environment.is_empty());

        let mount = spec
            .volumes
            .iter()
            .find(|mount| mount.target == PI_MCP_CONFIG_DIR_TARGET)
            .unwrap();
        assert_eq!(mount.source, config_dir.display().to_string());
        assert!(mount.read_only);
        assert_eq!(mount.selinux_relabel, SelinuxRelabel::Shared);
        assert!(spec
            .environment
            .contains(&format!("PI_ACP_PI_COMMAND={PI_MCP_WRAPPER}")));
        assert!(spec
            .environment
            .contains(&format!("XPRESSCLAW_PI_MCP_CONFIG={PI_MCP_CONFIG_TARGET}")));
        assert_eq!(
            spec.environment
                .iter()
                .filter(|variable| variable.starts_with("PI_ACP_PI_COMMAND="))
                .count(),
            1
        );

        let config_path = config_dir.join("config.json");
        assert!(config_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        #[cfg(windows)]
        {
            assert_windows_owner_only_acl(&config_dir, true);
            assert_windows_owner_only_acl(&config_path, false);
        }
    }

    #[test]
    fn pi_conversation_processes_use_isolated_mcp_configuration_files() {
        let data_dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (first, second) = std::thread::scope(|scope| {
            let launch = |conversation_id: &'static str, barrier: Arc<std::sync::Barrier>| {
                let data_dir = data_dir.path();
                scope.spawn(move || {
                    let mut spec = ContainerSpec::default();
                    let servers = [McpServer::Stdio(
                        McpServerStdio::new("xpressclaw", "/usr/local/bin/node").env(vec![
                            EnvVariable::new("XPRESSCLAW_CONVERSATION_ID", conversation_id),
                        ]),
                    )];
                    barrier.wait();
                    let bridge = configure_pi_mcp_bridge(
                        data_dir,
                        "エリ-pi",
                        Some(conversation_id),
                        &servers,
                        &mut spec,
                    )
                    .unwrap();
                    (conversation_id, bridge, spec)
                })
            };
            let first = launch("conversation-one", barrier.clone());
            let second = launch("conversation-two", barrier);
            (first.join().unwrap(), second.join().unwrap())
        });

        let config_dir = pi_mcp_config_dir(data_dir.path(), "エリ-pi");
        let config_for = |conversation_id: &str| {
            let scope_hash = format!("{:x}", Sha256::digest(conversation_id.as_bytes()));
            config_dir
                .join("processes")
                .join(scope_hash)
                .join("config.json")
        };
        for (conversation_id, bridge, spec) in [&first, &second] {
            let config: Value =
                serde_json::from_slice(&std::fs::read(config_for(conversation_id)).unwrap())
                    .unwrap();
            assert_eq!(
                config["mcpServers"]["xpressclaw"]["env"]["XPRESSCLAW_CONVERSATION_ID"],
                *conversation_id
            );
            assert_eq!(bridge.process_environment.len(), 1);
            assert!(bridge.process_environment[0].contains("/processes/"));
            assert!(spec
                .environment
                .contains(&format!("XPRESSCLAW_PI_MCP_CONFIG={PI_MCP_CONFIG_TARGET}")));
        }
        assert_ne!(first.1.process_environment, second.1.process_environment);
        assert_eq!(
            container_spec_fingerprint(&first.2).unwrap(),
            container_spec_fingerprint(&second.2).unwrap()
        );
        let bootstrap: Value =
            serde_json::from_slice(&std::fs::read(config_dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(bootstrap["mcpServers"], json!({}));
    }

    #[cfg(windows)]
    fn assert_windows_owner_only_acl(path: &Path, directory: bool) {
        use std::mem::size_of;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::{addr_of, null_mut};

        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{
            AclSizeInformation, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
            ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, CONTAINER_INHERIT_ACE,
            DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        };
        use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

        let wide_path = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `wide_path` is NUL-terminated and the output pointers are
        // valid. The returned descriptor owns `owner` and `dacl` and is kept
        // alive until all assertions finish.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        let _descriptor = WindowsLocalAllocation(descriptor);
        assert!(!owner.is_null());
        assert!(!dacl.is_null());

        let mut control = 0;
        let mut revision = 0;
        // SAFETY: `descriptor` remains valid through `_descriptor`.
        assert_ne!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);

        let mut information = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` remains valid through `_descriptor` and the output
        // buffer has the exact type and size requested.
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&mut information as *mut ACL_SIZE_INFORMATION).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        assert_eq!(information.AceCount, 1);

        let mut raw_ace = null_mut();
        // SAFETY: The DACL has one ACE, as asserted above, and `raw_ace` is a
        // valid output pointer.
        assert_ne!(unsafe { GetAce(dacl, 0, &mut raw_ace) }, 0);
        // SAFETY: `SetEntriesInAclW` created this sole ACE from an
        // `EXPLICIT_ACCESS_W`, so it is an ACCESS_ALLOWED_ACE.
        let ace = unsafe { &*raw_ace.cast::<ACCESS_ALLOWED_ACE>() };
        assert_eq!(ace.Header.AceType, 0);
        assert_eq!(ace.Mask, FILE_ALL_ACCESS);
        assert_eq!(
            u32::from(ace.Header.AceFlags),
            if directory {
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            } else {
                0
            }
        );
        // SAFETY: `SidStart` is the variable-length SID at the end of the ACE,
        // and both it and `owner` remain valid through `_descriptor`.
        let ace_sid = addr_of!(ace.SidStart).cast_mut().cast();
        assert_ne!(unsafe { EqualSid(owner, ace_sid) }, 0);
    }

    #[test]
    fn pi_mcp_bridge_rejects_mounts_overlapping_its_reserved_target() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut spec = ContainerSpec {
            volumes: vec![VolumeMount {
                source: "/tmp/custom".into(),
                target: "/run/xpressclaw".into(),
                read_only: false,
                selinux_relabel: SelinuxRelabel::None,
            }],
            ..Default::default()
        };

        let error =
            configure_pi_mcp_bridge(data_dir.path(), "pi", None, &[], &mut spec).unwrap_err();
        assert!(error
            .to_string()
            .contains("reserves container mount target"));
        assert!(!pi_mcp_config_dir(data_dir.path(), "pi").exists());
    }

    #[test]
    fn connected_mcp_never_receives_the_root_callback_secret() {
        let McpServer::Stdio(server) = xpressclaw_control_mcp_server_for_context(
            "atlas",
            None,
            Some("conversation"),
            Some("project"),
            "/workspace",
            "/workspace",
            RunnerCallback {
                connected: true,
                command_id: Some("command"),
                port: 1234,
                token: "root-secret",
                container_runtime: "docker",
                proxied: false,
                collaboration_token: None,
                thread_id: None,
            },
        ) else {
            panic!("stdio");
        };
        let credential = server
            .env
            .iter()
            .find(|v| v.name == "XPRESSCLAW_CONTROL_TOKEN")
            .unwrap();
        assert_ne!(credential.value, "root-secret");
        assert!(crate::connect::verify_callback_capability(
            "root-secret",
            "atlas",
            &credential.value
        ));
        assert!(!crate::repositories::verify_agent_callback_capability(
            "root-secret",
            "atlas",
            &credential.value
        ));
    }

    #[test]
    fn scopes_the_bundled_control_mcp_to_the_current_project() {
        let server = xpressclaw_control_mcp_server("dgx-codex", Some("task-123"), 9123, "docker");
        let McpServer::Stdio(server) = server else {
            panic!("expected stdio MCP configuration");
        };

        assert_eq!(server.name, "xpressclaw");
        assert_eq!(server.command, PathBuf::from(BUNDLED_CONTROL_MCP_COMMAND));
        assert_eq!(
            &server.args[..2],
            ["--input-type=module".to_string(), "--eval".to_string()]
        );
        assert!(server.args[2].contains("continuation_task_id"));
        assert!(server.args[2].ends_with("await main();\n"));
        assert!(server.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_URL"
                && variable.value == "http://host.docker.internal:9123"
        }));
        assert!(server.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_AGENT_ID" && variable.value == "dgx-codex"
        }));
        assert!(server.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_TASK_ID" && variable.value == "task-123"
        }));
        assert!(server.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_CONTROL_TOKEN" && variable.value == "test-control-token"
        }));
        assert!(server.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_REPOSITORY" && variable.value == "/workspace"
        }));

        let McpServer::Stdio(podman) =
            xpressclaw_control_mcp_server("dgx-codex", Some("task-123"), 9123, "podman")
        else {
            panic!("expected stdio MCP configuration");
        };
        assert!(podman.env.iter().any(|variable| {
            variable.name == "XPRESSCLAW_URL"
                && variable.value == "http://host.containers.internal:9123"
        }));

        let McpServer::Stdio(idle) =
            xpressclaw_control_mcp_server("dgx-codex", None, 9123, "docker")
        else {
            panic!("expected stdio MCP configuration");
        };
        assert!(!idle
            .env
            .iter()
            .any(|variable| variable.name == "XPRESSCLAW_TASK_ID"));
    }

    #[test]
    fn hidden_idle_tasks_do_not_bind_scheduled_wakeups() {
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        crate::agents::registry::AgentRegistry::new(db.clone())
            .ensure("atlas", "native")
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let visible = board
            .create(&CreateTask {
                title: "Visible work".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let idle = board
            .create_idle_task("atlas", "Look for proactive work")
            .unwrap();

        assert_eq!(continuation_task_id(&visible), Some(visible.id.as_str()));
        assert_eq!(continuation_task_id(&idle), None);
        assert!(dashboard_task_metrics_enabled(&visible));
        assert!(!dashboard_task_metrics_enabled(&idle));

        db.with_conn(|conn| conn.execute("UPDATE tasks SET hidden = 0 WHERE id = ?1", [&idle.id]))
            .unwrap();
        let visible_idle = board.get(&idle.id).unwrap();
        assert!(!visible_idle.hidden);
        assert_eq!(visible_idle.task_type, "IDLE");
        assert!(!dashboard_task_metrics_enabled(&visible_idle));
    }

    #[test]
    fn picker_preferences_are_frozen_scoped_and_not_observed_defaults() {
        use crate::{
            sessions::NewEvent,
            tasks::{
                board::CreateTask,
                controls::{self, ControlScope},
            },
        };
        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", None).unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Preferences".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({"session_config":{"required":true}})),
                ..Default::default()
            })
            .unwrap();
        sessions.append_event("atlas",NewEvent{attempt_id:None,task_id:Some(&task.id),source_type:"user",source_id:None,event_type:"task_message_received",summary:"Legacy selection",payload:json!({"config_options":{"model":"old","unselected":"must-not-replay"}})}).unwrap();
        let scope = ControlScope {
            agent_id: "atlas".into(),
            runner_kind: "pi".into(),
        };
        let first = controls::save_preferences(
            &db,
            &task.id,
            scope.clone(),
            None,
            HashMap::from([("model".into(), json!("sol"))]),
            HashSet::new(),
        )
        .unwrap();
        let frozen = controls::preferences(&db, &task.id).unwrap().unwrap();
        let second = controls::save_preferences(
            &db,
            &task.id,
            scope,
            Some(&first.revision),
            HashMap::from([("model".into(), json!("qwen"))]),
            HashSet::new(),
        )
        .unwrap();
        let agent = AgentConfig {
            name: "atlas".into(),
            runner: NativeRunnerConfig {
                session_config: HashMap::from([("default_only".into(), json!(true))]),
                ..Default::default()
            },
            ..Default::default()
        };
        let earlier = requested_session_config(&db, &agent, &task.id, "pi", Some(&frozen)).unwrap();
        assert_eq!(earlier.values["model"], "sol");
        assert_eq!(earlier.values["required"], true);
        assert!(!earlier.values.contains_key("unselected"));
        assert_eq!(earlier.optional_ids, HashSet::from(["default_only".into()]));
        let later = requested_session_config(&db, &agent, &task.id, "pi", Some(&second)).unwrap();
        assert_eq!(later.values["model"], "qwen");
        let changed_runner =
            requested_session_config(&db, &agent, &task.id, "codex", Some(&second)).unwrap();
        assert!(!changed_runner.values.contains_key("model"));
        let other = AgentConfig {
            name: "other".into(),
            ..agent
        };
        assert!(
            !requested_session_config(&db, &other, &task.id, "pi", Some(&second))
                .unwrap()
                .values
                .contains_key("model")
        );
    }

    #[test]
    fn message_controls_override_workflow_and_harness_session_defaults() {
        use crate::sessions::NewEvent;
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Configurable turn".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({
                    "session_config": {
                        "mode": "plan",
                        "thought_level": "medium"
                    }
                })),
                ..Default::default()
            })
            .unwrap();
        sessions
            .append_event(
                "atlas",
                NewEvent {
                    attempt_id: None,
                    task_id: Some(&task.id),
                    source_type: "user",
                    source_id: None,
                    event_type: "task_message_received",
                    summary: "Change controls",
                    payload: json!({
                        "config_options": {
                            "mode": "build",
                            "model": "fast",
                            "effort": "low",
                            "approval_policy": true
                        }
                    }),
                },
            )
            .unwrap();

        let agent = AgentConfig {
            runner: NativeRunnerConfig {
                session_config: [
                    ("mode".into(), json!("default")),
                    ("model".into(), json!("fast")),
                    ("effort".into(), json!("low")),
                    ("approval_policy".into(), json!(false)),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let requested = requested_session_config(&db, &agent, &task.id, "pi", None).unwrap();
        assert_eq!(requested.values.get("model"), Some(&json!("fast")));
        assert_eq!(requested.values.get("effort"), Some(&json!("low")));
        assert_eq!(
            requested.values.get("thought_level"),
            Some(&json!("medium"))
        );
        assert_eq!(requested.values.get("mode"), Some(&json!("build")));
        assert_eq!(requested.values.get("approval_policy"), Some(&json!(true)));
        // UI-echoed harness preferences stay optional. Workflow controls and
        // changed message controls remain requirements.
        assert_eq!(
            requested.optional_ids,
            HashSet::from(["effort".into(), "model".into()])
        );
    }

    #[test]
    fn resolves_legacy_claude_backend_to_native_cli() {
        let agent = AgentConfig {
            backend: "claude-sdk".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_runner_kind(&agent).unwrap(), "claude");
    }

    #[test]
    fn does_not_confuse_copilot_with_pi() {
        let agent = AgentConfig {
            backend: "copilot-cli".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_runner_kind(&agent).unwrap(), "github-copilot");
    }

    #[test]
    fn resolves_deepseek_harness_aliases_to_the_builtin_runner() {
        for backend in ["deepseek-harness", "dsh", "dsh-acp"] {
            let agent = AgentConfig {
                backend: backend.to_string(),
                ..Default::default()
            };
            assert_eq!(resolve_runner_kind(&agent).unwrap(), "deepseek-harness");
        }

        let agent = AgentConfig {
            runner: NativeRunnerConfig {
                kind: "dsh".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(resolve_runner_kind(&agent).unwrap(), "deepseek-harness");
    }

    #[test]
    fn explicit_custom_kind_is_not_reclassified_as_a_builtin() {
        let agent = AgentConfig {
            backend: "codex".into(),
            runner: NativeRunnerConfig {
                kind: "codex-proxy".into(),
                command: vec!["codex-proxy".into(), "acp".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let kind = resolve_runner_kind(&agent).unwrap();
        assert_eq!(kind, "codex-proxy");
        assert!(agent_definition(&kind).is_none());
    }

    #[test]
    fn recognizes_explicit_native_questions() {
        assert!(needs_user_input(
            "I need one decision.\n\nNEEDS_USER_INPUT: Which database should I use?"
        ));
        assert!(needs_user_input(
            "**NEEDS_USER_INPUT: Which database should I use?**"
        ));
        assert!(needs_user_input(
            "I can continue once you decide.\n\nWhich database should I use?"
        ));
        assert!(needs_user_input(
            "The options are ready. Would you like the compact layout?"
        ));
        assert!(!needs_user_input("Implemented and tested. No blockers."));
        assert!(!needs_user_input("Implemented the requested FAQ page."));
    }

    #[test]
    fn expands_custom_command_placeholders() {
        let config = NativeRunnerConfig {
            command: vec!["runner".into(), "--cwd={workspace}".into()],
            ..Default::default()
        };
        assert_eq!(
            acp_command_for(&config, "custom", "/workspace").unwrap(),
            vec!["runner", "--cwd=/workspace"]
        );
    }

    #[test]
    fn wraps_acp_command_with_one_time_project_environment_startup() {
        let wrapped = with_startup_commands(
            vec!["qwen".into(), "--acp".into()],
            &["npm ci".into(), "docker compose up -d".into()],
        );
        assert_eq!(&wrapped[..2], ["/bin/sh", "-lc"]);
        assert!(wrapped[2].contains("/tmp/.xpressclaw-environment-"));
        assert!(wrapped[2].contains("  npm ci\n  docker compose up -d"));
        assert!(wrapped[2].contains("touch \"$marker\""));
        assert!(wrapped[2].ends_with("exec \"$@\""));
        assert_eq!(&wrapped[4..], ["qwen", "--acp"]);
    }

    #[test]
    fn starts_the_builtin_acp_servers() {
        let config = NativeRunnerConfig::default();
        assert_eq!(
            acp_command_for(&config, "antigravity", "/workspace").unwrap(),
            vec!["agy", "acp", "--process-per-session"]
        );
        assert_eq!(
            acp_command_for(&config, "codex", "/workspace").unwrap(),
            vec!["codex-acp"]
        );
        assert_eq!(
            acp_command_for(&config, "claude", "/workspace").unwrap(),
            vec!["claude-agent-acp"]
        );
        assert_eq!(
            acp_command_for(&config, "opencode", "/workspace").unwrap(),
            vec!["opencode", "acp"]
        );
        assert_eq!(
            acp_command_for(&config, "jouzu", "/workspace").unwrap(),
            vec!["jouzu", "acp"]
        );
        assert_eq!(
            acp_command_for(&config, "deepseek-harness", "/workspace").unwrap(),
            vec!["dsh-acp"]
        );
        assert_eq!(
            acp_command_for(&config, "muse", "/workspace").unwrap(),
            vec!["muse", "acp"]
        );
    }

    #[test]
    fn muse_defaults_enable_experimental_acp_unless_overridden() {
        let mut environment = Vec::new();
        apply_muse_defaults("muse", &NativeRunnerConfig::default(), &mut environment);
        assert_eq!(environment, vec!["MUSE_EXPERIMENTAL_ACP=on".to_string()]);

        let mut environment = Vec::new();
        let mut runner = NativeRunnerConfig::default();
        runner
            .environment
            .insert("MUSE_EXPERIMENTAL_ACP".to_string(), "off".to_string());
        apply_muse_defaults("muse", &runner, &mut environment);
        assert!(environment.is_empty());

        let mut environment = Vec::new();
        apply_muse_defaults("codex", &NativeRunnerConfig::default(), &mut environment);
        assert!(environment.is_empty());
    }

    #[test]
    fn jouzu_mcp_config_serializes_stdio_and_http_and_rejects_sse() {
        let encoded = jouzu_mcp_config(&[
            McpServer::Stdio(
                McpServerStdio::new("xpressclaw", "/usr/local/bin/node")
                    .args(vec!["/opt/xpressclaw/mcp-xpressclaw.mjs".into()])
                    .env(vec![EnvVariable::new("XPRESSCLAW_TASK_ID", "task-123")]),
            ),
            McpServer::Stdio(
                McpServerStdio::new("github", "/usr/local/bin/node")
                    .args(vec!["/opt/xpressclaw/mcp-github.mjs".into()]),
            ),
            McpServer::Http(
                McpServerHttp::new("docs", "https://docs.example.test/mcp")
                    .headers(vec![HttpHeader::new("Authorization", "Bearer secret")]),
            ),
        ])
        .unwrap();
        let config: Value = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(
            config["mcpServers"]["xpressclaw"]["command"],
            "/usr/local/bin/node"
        );
        assert_eq!(config["mcpServers"]["xpressclaw"]["exposure"], "direct");
        assert_eq!(config["mcpServers"]["github"]["exposure"], "direct");
        assert_eq!(
            config["mcpServers"]["docs"]["url"],
            "https://docs.example.test/mcp"
        );
        assert_eq!(
            config["mcpServers"]["docs"]["headers"]["Authorization"],
            "Bearer secret"
        );
        assert!(config["mcpServers"]["docs"]["exposure"].is_null());
        assert!(config["mcpServers"]["docs"]["httpTransport"].is_null());

        let sse_error = jouzu_mcp_config(&[McpServer::Sse(McpServerSse::new(
            "legacy-sse",
            "https://search.example.test/sse",
        ))])
        .unwrap_err();
        assert!(sse_error.to_string().contains("legacy SSE"));
    }

    #[test]
    fn jouzu_mcp_bridge_mounts_private_config_rewrites_cmd_and_cleans_up() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut spec = ContainerSpec {
            cmd: Some(vec!["jouzu".into(), "acp".into()]),
            ..Default::default()
        };
        let servers = [McpServer::Stdio(McpServerStdio::new(
            "xpressclaw",
            "/usr/local/bin/node",
        ))];

        let bridge =
            configure_jouzu_mcp_bridge(data_dir.path(), "jouzu-agent", None, &servers, &mut spec)
                .unwrap();
        assert!(bridge.signature.starts_with("jouzu-mcp:"));
        assert!(bridge.process_environment.is_empty());
        assert_eq!(
            spec.cmd.as_deref(),
            Some(&[JOUZU_MCP_WRAPPER.to_string(), "acp".to_string()][..])
        );
        assert!(spec.environment.contains(&format!(
            "XPRESSCLAW_JOUZU_MCP_CONFIG={JOUZU_MCP_CONFIG_TARGET}"
        )));
        let mount = spec
            .volumes
            .iter()
            .find(|mount| mount.target == JOUZU_MCP_CONFIG_DIR_TARGET)
            .unwrap();
        assert!(mount.read_only);

        let mut startup_spec = ContainerSpec {
            cmd: Some(with_startup_commands(
                vec!["jouzu".into(), "acp".into()],
                &["echo hi".into()],
            )),
            ..Default::default()
        };
        let scoped = configure_jouzu_mcp_bridge(
            data_dir.path(),
            "jouzu-agent",
            Some("conv-1"),
            &servers,
            &mut startup_spec,
        )
        .unwrap();
        assert_eq!(scoped.process_environment.len(), 1);
        assert!(scoped.process_environment[0]
            .starts_with("XPRESSCLAW_JOUZU_MCP_CONFIG=/run/xpressclaw/jouzu-mcp/processes/"));
        let wrapped = startup_spec.cmd.unwrap();
        assert_eq!(&wrapped[4..], [JOUZU_MCP_WRAPPER, "acp"]);

        remove_agent_runtime_state(data_dir.path(), "jouzu-agent").unwrap();
        assert!(!jouzu_mcp_config_dir(data_dir.path(), "jouzu-agent").exists());
    }

    #[test]
    fn apply_jouzu_defaults_sets_non_interactive_flags_unless_overridden() {
        let mut env = Vec::new();
        apply_jouzu_defaults("jouzu", &NativeRunnerConfig::default(), &mut env);
        assert!(env.contains(&"JOUZU_NO_UPDATE=1".to_string()));
        assert!(env.contains(&"JOUZU_NO_PI_IMPORT=1".to_string()));

        let mut custom = NativeRunnerConfig::default();
        custom
            .environment
            .insert("JOUZU_NO_UPDATE".into(), "0".into());
        let mut overridden = Vec::new();
        apply_jouzu_defaults("jouzu", &custom, &mut overridden);
        assert!(!overridden
            .iter()
            .any(|entry| entry.starts_with("JOUZU_NO_UPDATE=")));
        assert!(overridden.contains(&"JOUZU_NO_PI_IMPORT=1".to_string()));
    }

    #[tokio::test]
    async fn antigravity_launch_settings_recover_legacy_pid_one_environments() {
        let root = tempfile::tempdir().unwrap();
        let repository = RuntimeRepository {
            bootstrap_root: root.path().into(),
            active_root: root.path().into(),
            active: false,
            git_dir: None,
            git_common_dir: None,
            container_bootstrap: "/workspace".into(),
            container_root: "/workspace".into(),
        };
        let (docker, _, server) =
            crate::docker::manager::tests::mock_retained_image(json!({})).await;
        for kind in ["antigravity", "agy", "codex"] {
            let mut agent = AgentConfig::default();
            agent.runner.kind = kind.into();
            agent.runner.subscription_auth = false;
            agent.runner.ssh_agent_forwarding = false;
            agent.runner.startup_commands = vec!["true".into()];
            let kind = resolve_runner_kind(&agent).unwrap();
            let spec = build_spec(
                &Config::default(),
                &agent,
                &kind,
                &docker,
                &repository,
                None,
            )
            .unwrap();
            let mut legacy = spec.clone();
            legacy.init = None;
            let changed = retained_process_fingerprint(&spec).unwrap()
                != retained_process_fingerprint(&legacy).unwrap();
            assert_eq!(changed, kind == "antigravity");
            assert_eq!(spec.init, (kind == "antigravity").then_some(true));
        }
        server.abort();
    }

    #[tokio::test]
    async fn build_spec_applies_harness_overlay_inside_startup_and_skips_custom_images() {
        let root = tempfile::tempdir().unwrap();
        let repository = RuntimeRepository {
            bootstrap_root: root.path().into(),
            active_root: root.path().into(),
            active: false,
            git_dir: None,
            git_common_dir: None,
            container_bootstrap: "/workspace".into(),
            container_root: "/workspace".into(),
        };
        let (docker, _, server) =
            crate::docker::manager::tests::mock_retained_image(json!({})).await;

        let mut managed = AgentConfig::default();
        managed.runner.kind = "codex".into();
        managed.runner.subscription_auth = false;
        managed.runner.ssh_agent_forwarding = false;
        managed.runner.startup_commands = vec!["export PATH=/custom:$PATH".into()];
        let managed_spec = build_spec(
            &Config::default(),
            &managed,
            "codex",
            &docker,
            &repository,
            None,
        )
        .unwrap();
        let cmd = managed_spec.cmd.as_ref().unwrap();
        assert_eq!(cmd[3], "xpressclaw-startup");
        assert_eq!(cmd[7], "xpressclaw-harness");
        assert_eq!(cmd[8], "codex-acp");
        assert!(managed_spec
            .volumes
            .iter()
            .any(|v| v.source == crate::harness_runtime::HARNESS_RUNTIME_VOLUME && v.read_only));

        let mut custom_image = managed.clone();
        custom_image.runner.image = "myorg/custom-codex:v1".into();
        let custom_spec = build_spec(
            &Config::default(),
            &custom_image,
            "codex",
            &docker,
            &repository,
            None,
        )
        .unwrap();
        let custom_cmd = custom_spec.cmd.as_ref().unwrap();
        assert_eq!(custom_cmd[3], "xpressclaw-startup");
        assert_eq!(custom_cmd[4], "codex-acp");
        assert!(!custom_cmd.iter().any(|arg| arg == "xpressclaw-harness"));
        assert!(!custom_spec
            .volumes
            .iter()
            .any(|v| v.source == crate::harness_runtime::HARNESS_RUNTIME_VOLUME));

        // Default memory limit is 2 GiB (fits inside default Podman VM).
        assert_eq!(managed_spec.memory_limit, Some(2 * 1024 * 1024 * 1024));

        // Explicit per-agent memory limit is applied in bytes.
        let mut high_mem = managed.clone();
        high_mem.runner.memory_limit_mb = Some(8192);
        let high_mem_spec = build_spec(
            &Config::default(),
            &high_mem,
            "codex",
            &docker,
            &repository,
            None,
        )
        .unwrap();
        assert_eq!(high_mem_spec.memory_limit, Some(8 * 1024 * 1024 * 1024));

        // Explicit 0 removes the per-container memory cap (unlimited).
        let mut unlimited = managed.clone();
        unlimited.runner.memory_limit_mb = Some(0);
        let unlimited_spec = build_spec(
            &Config::default(),
            &unlimited,
            "codex",
            &docker,
            &repository,
            None,
        )
        .unwrap();
        assert_eq!(unlimited_spec.memory_limit, None);

        // Values below 512 MiB are rejected.
        let mut too_small = managed.clone();
        too_small.runner.memory_limit_mb = Some(256);
        assert!(build_spec(
            &Config::default(),
            &too_small,
            "codex",
            &docker,
            &repository,
            None,
        )
        .is_err());

        server.abort();
    }

    #[test]
    fn codex_defaults_to_full_access_inside_its_project_container() {
        let runner = NativeRunnerConfig::default();
        let mut environment = vec!["HOME=/home/node".to_string()];

        apply_codex_mode_default("codex", &runner, &mut environment);

        assert!(environment
            .iter()
            .any(|value| value == "INITIAL_AGENT_MODE=agent-full-access"));
    }

    #[test]
    fn explicit_codex_mode_overrides_the_container_default() {
        let runner = NativeRunnerConfig {
            environment: [("INITIAL_AGENT_MODE".into(), "agent".into())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let mut environment = vec!["HOME=/home/node".to_string()];

        apply_codex_mode_default("codex", &runner, &mut environment);
        environment.extend(
            runner
                .environment
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );

        assert_eq!(
            environment
                .iter()
                .filter(|value| value.starts_with("INITIAL_AGENT_MODE="))
                .collect::<Vec<_>>(),
            ["INITIAL_AGENT_MODE=agent"]
        );
    }

    #[test]
    fn other_harnesses_do_not_receive_a_codex_mode() {
        let runner = NativeRunnerConfig::default();
        let mut environment = vec!["HOME=/home/node".to_string()];

        apply_codex_mode_default("claude", &runner, &mut environment);

        assert!(!environment
            .iter()
            .any(|value| value.starts_with("INITIAL_AGENT_MODE=")));
    }

    #[cfg(unix)]
    #[test]
    fn shares_host_ssh_files_and_forwards_a_live_agent_when_enabled() {
        let root = std::env::temp_dir().join(format!(
            "xpressclaw-ssh-forwarding-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ssh_dir = root.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(ssh_dir.join("config.d")).unwrap();
        std::fs::create_dir_all(ssh_dir.join("nested")).unwrap();
        std::fs::write(
            ssh_dir.join("config"),
            "Include \"~/.ssh/config.d/*\"\nHost work\n  HostName git.example\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("config.d/20-work.conf"),
            "Include nested/*.conf\nHost included\n  HostName included.example\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("nested/30-extra.conf"),
            "Host nested\n  HostName nested.example\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("config.d/90-secret.conf"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nnever mount this\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("config.d/80-putty.ppk"),
            "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\nComment: secret\nPublic-Lines: 1\npublic\nPrivate-Lines: 1\nprivate\nPrivate-MAC: secret\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("config.d/85-ssh2.key"),
            "---- BEGIN SSH2 ENCRYPTED PRIVATE KEY ----\nnever mount this\n---- END SSH2 ENCRYPTED PRIVATE KEY ----\n",
        )
        .unwrap();
        std::fs::write(ssh_dir.join("known_hosts"), "git.example ssh-ed25519 key\n").unwrap();
        std::fs::write(ssh_dir.join("id_ed25519"), "never mount this").unwrap();
        let socket = root.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let access = discover_host_ssh_agent_from(vec![socket.clone()], Some(&root)).unwrap();
        assert_eq!(access.socket, socket);
        assert!(!access.generation.is_empty());
        let materialized_config = std::str::from_utf8(access.config.as_deref().unwrap()).unwrap();
        assert!(materialized_config.contains("Host included"));
        assert!(materialized_config.contains("Host nested"));
        assert!(!materialized_config.contains("Include"));
        assert!(!materialized_config.contains("PRIVATE KEY"));
        assert!(!materialized_config.contains("PuTTY-User-Key-File"));
        assert!(!materialized_config.contains("Private-MAC"));
        assert!(
            materialized_config.find("Host nested").unwrap()
                < materialized_config.find("Host included").unwrap()
        );
        assert!(
            materialized_config.find("Host included").unwrap()
                < materialized_config.find("Host work").unwrap()
        );
        let retained_known_hosts =
            prepare_retained_ssh_known_hosts(&root.join("data"), "エリ-codex").unwrap();
        let forwarded_config = prepare_forwarded_ssh_config(
            &root.join("data"),
            "エリ-codex",
            access.config.as_deref().unwrap(),
        )
        .unwrap();
        let effective_config = std::fs::read_to_string(&forwarded_config).unwrap();
        assert!(effective_config.starts_with(&format!(
            "Host *\n  IdentityAgent {SSH_AGENT_SOCKET_TARGET}\n  IdentitiesOnly no\n"
        )));
        assert!(effective_config.ends_with(materialized_config));

        let mut volumes = Vec::new();
        let mut environment = Vec::new();
        mount_host_ssh_directory(&ssh_dir, &mut volumes);
        apply_ssh_agent_forwarding(
            &access,
            &socket,
            &retained_known_hosts,
            Some(&forwarded_config),
            &mut volumes,
            &mut environment,
        );

        assert!(volumes.iter().any(|mount| {
            mount.source == ssh_dir.display().to_string()
                && mount.target == SSH_HOME_TARGET
                && !mount.read_only
                && mount.selinux_relabel == SelinuxRelabel::Shared
        }));
        assert!(volumes.iter().any(|mount| {
            mount.source == socket.display().to_string()
                && mount.target == SSH_AGENT_SOCKET_TARGET
                && !mount.read_only
                && mount.selinux_relabel == SelinuxRelabel::Shared
        }));
        assert!(volumes.iter().any(|mount| {
            mount.source == forwarded_config.display().to_string()
                && mount.target == SSH_CONFIG_TARGET
                && mount.read_only
        }));
        assert!(volumes.iter().any(|mount| {
            mount.source == forwarded_config.display().to_string()
                && mount.target == SSH_DEFAULT_CONFIG_TARGET
                && mount.read_only
        }));
        assert!(volumes
            .iter()
            .any(|mount| mount.target == SSH_KNOWN_HOSTS_TARGET && mount.read_only));
        assert!(volumes.iter().any(|mount| {
            mount.source == retained_known_hosts.display().to_string()
                && mount.target == SSH_RUNTIME_DIR_TARGET
                && !mount.read_only
                && mount.selinux_relabel == SelinuxRelabel::Shared
        }));
        assert!(environment
            .iter()
            .any(|entry| entry == &format!("SSH_AUTH_SOCK={SSH_AGENT_SOCKET_TARGET}")));
        let git_ssh = environment
            .iter()
            .find(|entry| entry.starts_with("GIT_SSH_COMMAND="))
            .unwrap();
        assert!(git_ssh.contains(SSH_AGENT_SOCKET_TARGET));
        assert!(git_ssh.contains(SSH_CONFIG_TARGET));
        assert!(git_ssh.contains(SSH_KNOWN_HOSTS_TARGET));
        assert!(git_ssh.contains(SSH_RETAINED_KNOWN_HOSTS));
        assert!(git_ssh.contains("StrictHostKeyChecking=accept-new"));

        let retained_file = retained_known_hosts.join("known_hosts");
        std::fs::write(&retained_file, "learned.example ssh-ed25519 learned\n").unwrap();
        let after_recreation =
            prepare_retained_ssh_known_hosts(&root.join("data"), "エリ-codex").unwrap();
        assert_eq!(after_recreation, retained_known_hosts);
        assert_eq!(
            std::fs::read_to_string(after_recreation.join("known_hosts")).unwrap(),
            "learned.example ssh-ed25519 learned\n"
        );
        let leaf = retained_known_hosts.file_name().unwrap().to_string_lossy();
        assert!(leaf.chars().all(|character| character.is_ascii_hexdigit()));
        assert!(!retained_known_hosts.display().to_string().contains("エリ"));
        assert_ne!(
            retained_known_hosts,
            retained_ssh_runtime_dir(&root.join("data"), "another-agent")
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&retained_known_hosts)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&retained_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&forwarded_config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!forwarded_config.display().to_string().contains("エリ"));

        let first_generation = access.generation;
        let replacement_include = ssh_dir.join("config.d/20-work.next");
        std::fs::write(
            &replacement_include,
            "Include nested/*.conf\nHost included\n  HostName replacement.example\n",
        )
        .unwrap();
        std::fs::rename(replacement_include, ssh_dir.join("config.d/20-work.conf")).unwrap();
        let replaced_include =
            discover_host_ssh_agent_from(vec![socket.clone()], Some(&root)).unwrap();
        assert_ne!(replaced_include.generation, first_generation);

        let replacement_config = ssh_dir.join("config.next");
        std::fs::write(
            &replacement_config,
            "Include ~/.ssh/config.d/*\nHost work\n  HostName replacement.example\n",
        )
        .unwrap();
        std::fs::rename(replacement_config, ssh_dir.join("config")).unwrap();
        let replaced_config =
            discover_host_ssh_agent_from(vec![socket.clone()], Some(&root)).unwrap();
        assert_ne!(replaced_config.generation, replaced_include.generation);

        let replacement_known_hosts = ssh_dir.join("known_hosts.next");
        std::fs::write(
            &replacement_known_hosts,
            "replacement.example ssh-ed25519 key\n",
        )
        .unwrap();
        std::fs::rename(replacement_known_hosts, ssh_dir.join("known_hosts")).unwrap();
        let replaced_known_hosts =
            discover_host_ssh_agent_from(vec![socket.clone()], Some(&root)).unwrap();
        assert_ne!(replaced_known_hosts.generation, replaced_config.generation);

        drop(listener);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_ssh_configuration_symlinks() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "xpressclaw-ssh-symlink-test-{}",
            std::process::id()
        ));
        let ssh_dir = root.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let private_key = ssh_dir.join("id_ed25519");
        std::fs::write(&private_key, "never mount this").unwrap();
        symlink(&private_key, ssh_dir.join("config")).unwrap();

        assert_eq!(regular_ssh_file(&root, "config"), None);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_non_socket_ssh_agent_candidate() {
        let candidate =
            std::env::temp_dir().join(format!("xpressclaw-not-an-agent-{}", std::process::id()));
        std::fs::write(&candidate, "not a socket").unwrap();
        assert!(discover_host_ssh_agent_from(vec![candidate.clone()], None).is_none());
        std::fs::remove_file(candidate).unwrap();
    }

    #[test]
    fn codex_runner_gets_github_guidance_only_when_bundled_mcp_is_attached() {
        let runner = NativeRunnerConfig::default();
        let mut environment = vec!["HOME=/home/node".to_string()];

        assert!(configure_bundled_github_mcp(&runner, "codex", true, &mut environment).unwrap());
        let config: Value = serde_json::from_str(
            environment
                .iter()
                .find_map(|variable| variable.strip_prefix("CODEX_CONFIG="))
                .unwrap(),
        )
        .unwrap();
        assert!(config["developer_instructions"]
            .as_str()
            .unwrap()
            .contains("GitHub runtime"));

        let mut custom_image_environment = vec![
            "HOME=/home/node".to_string(),
            r#"CODEX_CONFIG={"developer_instructions":"Use the image's shell gh."}"#.to_string(),
        ];
        let original_custom_environment = custom_image_environment.clone();
        assert!(!configure_bundled_github_mcp(
            &runner,
            "codex",
            false,
            &mut custom_image_environment
        )
        .unwrap());
        assert_eq!(custom_image_environment, original_custom_environment);

        let mut bootstrap_environment = Vec::new();
        assert!(
            configure_bundled_github_mcp(&runner, "codex", true, &mut bootstrap_environment)
                .unwrap()
        );

        let configured_runner = NativeRunnerConfig {
            mcp_servers: vec!["github".to_string()],
            ..Default::default()
        };
        let mut configured_environment = Vec::new();
        assert!(!configure_bundled_github_mcp(
            &configured_runner,
            "codex",
            true,
            &mut configured_environment
        )
        .unwrap());
    }

    #[test]
    fn codex_github_guidance_keeps_the_shared_container_lane_neutral() {
        let runner = NativeRunnerConfig::default();
        let mut task = ContainerSpec::default();
        let mut conversation = ContainerSpec::default();

        assert!(
            configure_bundled_github_mcp(&runner, "codex", true, &mut task.environment,).unwrap()
        );
        assert!(configure_bundled_github_mcp(
            &runner,
            "codex",
            true,
            &mut conversation.environment,
        )
        .unwrap());

        assert_eq!(task.environment, conversation.environment);
        assert_eq!(
            container_spec_fingerprint(&task).unwrap(),
            container_spec_fingerprint(&conversation).unwrap()
        );
    }

    #[test]
    fn local_collaboration_network_and_capability_are_assigned_per_agent() {
        let db = Arc::new(Database::open_memory().unwrap());
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.system.data_dir = data_dir.path().to_path_buf();
        config.collaboration.enabled = true;
        config.collaboration.authorized_agents = vec!["allowed".to_string()];
        let expected_token = CollaborationSecrets::generate();
        expected_token.save(data_dir.path()).unwrap();

        let allowed = AgentConfig {
            name: "allowed".to_string(),
            ..Default::default()
        };
        let expected_network = collaboration_network_name(&db.installation_id().unwrap());
        let mut allowed_spec = ContainerSpec::default();
        let token = configure_local_collaboration_access_for_network(
            &config,
            &allowed,
            &mut allowed_spec,
            Some(&expected_network),
        )
        .unwrap();
        assert_eq!(
            token.as_deref(),
            Some(
                expected_token
                    .capability_token_for_agent("allowed")
                    .as_str()
            )
        );
        assert_ne!(
            token.as_deref(),
            Some(
                expected_token
                    .capability_token_for_agent("another-agent")
                    .as_str()
            )
        );
        assert_eq!(
            allowed_spec.network_mode.as_deref(),
            Some(expected_network.as_str())
        );

        let mut missing_network_spec = ContainerSpec {
            network_mode: Some("ordinary-network".to_string()),
            ..Default::default()
        };
        assert!(configure_local_collaboration_access_for_network(
            &config,
            &allowed,
            &mut missing_network_spec,
            None,
        )
        .unwrap()
        .is_none());
        assert_eq!(
            missing_network_spec.network_mode.as_deref(),
            Some("ordinary-network")
        );

        let unassigned = AgentConfig {
            name: "unassigned".to_string(),
            ..Default::default()
        };
        let mut unassigned_spec = ContainerSpec {
            network_mode: Some("existing-network".to_string()),
            ..Default::default()
        };
        assert!(configure_local_collaboration_access_for_network(
            &config,
            &unassigned,
            &mut unassigned_spec,
            Some(&expected_network),
        )
        .unwrap()
        .is_none());
        assert_eq!(
            unassigned_spec.network_mode.as_deref(),
            Some("existing-network")
        );

        std::fs::remove_file(CollaborationSecrets::path(data_dir.path())).unwrap();
        let mut ordinary_turn_spec = ContainerSpec {
            network_mode: Some("ordinary-network".to_string()),
            ..Default::default()
        };
        assert!(configure_local_collaboration_access_for_network(
            &config,
            &allowed,
            &mut ordinary_turn_spec,
            Some(&expected_network),
        )
        .unwrap()
        .is_none());
        assert_eq!(
            ordinary_turn_spec.network_mode.as_deref(),
            Some("ordinary-network")
        );

        std::fs::create_dir_all(data_dir.path().join("collaboration")).unwrap();
        std::fs::write(
            CollaborationSecrets::path(data_dir.path()),
            "not valid collaboration credentials",
        )
        .unwrap();
        let mut malformed_credentials_spec = ContainerSpec::default();
        let original_network = malformed_credentials_spec.network_mode.clone();
        assert!(configure_local_collaboration_access_for_network(
            &config,
            &allowed,
            &mut malformed_credentials_spec,
            Some(&expected_network),
        )
        .unwrap()
        .is_none());
        assert_eq!(malformed_credentials_spec.network_mode, original_network);
    }

    #[test]
    fn reset_collaboration_access_keeps_task_and_conversation_specs_usable() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.system.data_dir = data_dir.path().to_path_buf();
        config.collaboration.enabled = false;
        config.collaboration.authorized_agents.clear();
        let agent = AgentConfig {
            name: "formerly-assigned".to_string(),
            ..Default::default()
        };

        for network in ["task-network", "conversation-network"] {
            let mut spec = ContainerSpec {
                network_mode: Some(network.to_string()),
                ..Default::default()
            };
            assert!(configure_local_collaboration_access_for_network(
                &config,
                &agent,
                &mut spec,
                Some("collaboration-network"),
            )
            .unwrap()
            .is_none());
            assert_eq!(spec.network_mode.as_deref(), Some(network));
        }
    }

    #[test]
    fn startup_interrupt_preserves_original_messages_and_images() {
        use crate::tasks::attachments::DecodedImageAttachment;
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let task = board
            .create(&CreateTask {
                title: "Inspect the screenshot".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        TaskConversation::new(db.clone())
            .add_message_with_attachments(
                &task.id,
                "user",
                "Original request",
                &[DecodedImageAttachment {
                    name: "screen.png".into(),
                    mime_type: "image/png".into(),
                    data: b"original image".to_vec(),
                }],
            )
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
        let first = queue.claim("atlas").unwrap().unwrap();
        let first_attempt_id = first.attempt_id.as_deref().unwrap();
        let first_prompt = build_prompt(&db, &first, first_attempt_id).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET prompt = ?1 WHERE id = ?2",
                rusqlite::params![first_prompt.content, first_attempt_id],
            )
        })
        .unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                first_attempt_id,
                "interrupted",
                "Stopped during startup",
                None,
                None,
            )
            .unwrap();
        queue.complete(first.id, "interrupted").unwrap();
        TaskConversation::new(db.clone())
            .add_message(&task.id, "user", "New guidance")
            .unwrap();
        let continuation = queue
            .enqueue_continuation(&task.id, "atlas")
            .unwrap()
            .unwrap();
        let continuation_attempt_id = continuation.attempt_id.as_deref().unwrap();

        let mut prompt = build_prompt(&db, &continuation, continuation_attempt_id).unwrap();
        prepend_unresumed_interrupted_prompt(
            &db,
            &continuation,
            continuation_attempt_id,
            &mut prompt,
        )
        .unwrap();

        assert_eq!(prompt.content, "Original request\n\nNew guidance");
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].name, "screen.png");
        assert_eq!(prompt.attachments[0].data, b"original image");
    }

    #[test]
    fn task_prompts_explain_plan_and_durable_delegation_semantics() {
        let mut prompt = "Implement the requested change".to_string();
        append_plan_lifecycle_guidance(&mut prompt);
        append_plan_lifecycle_guidance(&mut prompt);

        assert!(prompt.contains("current-turn checklists"));
        assert!(prompt.contains("do not leave speculative review"));
        assert!(prompt.contains("Use create_task with this task as parent"));
        assert_eq!(prompt.matches(PLAN_LIFECYCLE_GUIDANCE).count(), 1);
    }

    #[test]
    fn connected_task_sessions_do_not_leak_into_local_work() {
        use crate::connect::{Binding, Command, ConnectJournal, TurnPayload};
        use crate::tasks::board::CreateTask;
        let db = Arc::new(Database::open_memory().unwrap());
        crate::agents::registry::AgentRegistry::new(db.clone())
            .ensure("atlas", "native")
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let local = board
            .create(&CreateTask {
                title: "Local task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let local_item = queue.enqueue(&local.id, "atlas").unwrap();
        db.with_conn(|conn|conn.execute("UPDATE work_attempts SET status='completed',runner='codex',native_session_id='local-session' WHERE id=?1",[local_item.attempt_id.as_deref().unwrap()])).unwrap();
        queue.complete(local_item.id, "done").unwrap();
        let journal = ConnectJournal::new(db.clone());
        let binding = Binding {
            id: uuid::Uuid::new_v4().to_string(),
            local_project_id: "atlas".into(),
            local_agent_id: "atlas".into(),
            project_id: "cloud".into(),
            agent_name: "atlas".into(),
            generation: 1,
            active: true,
        };
        journal.bind("instance", &binding).unwrap();
        let command = Command {
            version: 1,
            id: uuid::Uuid::new_v4().to_string(),
            binding,
            kind: "task_turn".into(),
            work_id: "123".into(),
            source_conversation_id: None,
            payload: TurnPayload {
                text: "Implement assigned work".into(),
                history: vec![],
            },
            expires_at: "2099-01-01T00:00:00Z".into(),
            cancel_requested: false,
        };
        let now = chrono::Utc::now().timestamp();
        let execution = journal.admit("instance", &command, now + 90, now).unwrap();
        let connected = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(
            session_start(&db, &connected, "codex").unwrap(),
            AcpSessionStart::New
        );
        db.with_conn(|conn|conn.execute("UPDATE work_attempts SET status='completed',runner='codex',native_session_id='connected-session' WHERE id=?1",[execution.attempt_id.as_deref().unwrap()])).unwrap();
        queue.complete(connected.id, "done").unwrap();
        let next = board
            .create(&CreateTask {
                title: "Another local task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let item = queue.enqueue(&next.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &item, "codex").unwrap(),
            AcpSessionStart::Fork("local-session".into())
        );
    }

    #[test]
    fn antigravity_media_failure_blocks_work_and_avoids_inheriting_the_rejected_session() {
        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        let task = board
            .create(&crate::tasks::board::CreateTask {
                title: "Read a document".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let first = queue.enqueue(&task.id, "atlas").unwrap();
        let first_id = first.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='shared',
                 status='completed', result='Ready' WHERE id=?1",
                [first_id],
            )
        })
        .unwrap();
        queue.complete(first.id, "Ready").unwrap();
        let item = queue.enqueue(&task.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &item, "antigravity").unwrap(),
            AcpSessionStart::Resume("shared".into())
        );
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, item.id);
        let attempt_id = item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='shared'
                 WHERE id=?1",
                [attempt_id],
            )
        })
        .unwrap();
        let error = antigravity::failure(antigravity::INVALID_MEDIA).to_string();
        fail_item(&db, &item, &error, &Arc::new(ConversationEventBus::new())).unwrap();
        assert_eq!(queue.get(item.id).unwrap().status, "failed");
        let attempt = sessions.get_attempt(attempt_id).unwrap();
        assert_eq!(attempt.status, "failed");
        assert_eq!(attempt.error_message.as_deref(), Some(error.as_str()));
        assert_eq!(board.get(&task.id).unwrap().status, TaskStatus::Blocked);
        let retry = queue.ensure_enqueued(&task.id, "atlas").unwrap().unwrap();
        assert_eq!(
            session_start(&db, &retry, "antigravity").unwrap(),
            AcpSessionStart::New
        );
        assert_eq!(
            antigravity::task_session(&db, "atlas", AcpSessionStart::Fork("shared".into()))
                .unwrap(),
            AcpSessionStart::New
        );
        assert_eq!(
            antigravity::task_session(&db, "atlas", AcpSessionStart::Fork("other".into())).unwrap(),
            AcpSessionStart::Fork("other".into())
        );

        // Older builds persisted this exact warning as a successful result.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET status='completed', error_message=NULL, result=?1
                 WHERE id=?2",
                rusqlite::params![antigravity::INVALID_MEDIA, attempt_id],
            )
        })
        .unwrap();
        assert_eq!(
            session_start(&db, &retry, "antigravity").unwrap(),
            AcpSessionStart::New
        );
    }

    #[test]
    fn antigravity_rejected_session_restores_text_only_task_context_without_reattaching_media() {
        use crate::tasks::attachments::DecodedImageAttachment;
        use crate::tasks::board::CreateTask;
        use crate::tasks::threads::{CreateTaskThread, TaskThreadManager};

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let conversation = TaskConversation::new(db.clone());
        let event_bus = Arc::new(ConversationEventBus::new());
        let media_error = antigravity::failure(antigravity::INVALID_MEDIA).to_string();

        // 1. Shared session: turn 1 succeeds, turn 2 with a document + rejected image fails,
        //    and turn 3 guidance ("try again using extracted text") switches to a fresh session
        //    with full text-only context and no reattached media.
        let task = board
            .create(&CreateTask {
                title: "Summarize contract".into(),
                description: Some("Review workspace/contract.docx for key obligations".into()),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let turn1 = queue.enqueue(&task.id, "atlas").unwrap();
        let turn1_id = turn1.attempt_id.as_deref().unwrap();
        conversation
            .add_message(&task.id, "assistant", "Located workspace/contract.docx.")
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='shared',
                 status='completed', started_at=CURRENT_TIMESTAMP, completed_at=CURRENT_TIMESTAMP,
                 result='Located workspace/contract.docx.' WHERE id=?1",
                [turn1_id],
            )
        })
        .unwrap();
        queue
            .complete(turn1.id, "Located workspace/contract.docx.")
            .unwrap();

        let bad_png = DecodedImageAttachment {
            name: "broken.png".into(),
            mime_type: "image/png".into(),
            data: b"\x89PNGbad".to_vec(),
        };
        let uploaded_docx = DecodedImageAttachment {
            name: "appendix.docx".into(),
            mime_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .into(),
            data: b"PK\x03\x04docx".to_vec(),
        };
        let (_, turn2) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Inspect appendix.docx and broken.png",
                &[bad_png.clone(), uploaded_docx],
            )
            .unwrap();
        let turn2 = turn2.unwrap();
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, turn2.id);
        let turn2_id = turn2.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts
                 SET runner='antigravity', native_session_id='shared',
                     started_at=CURRENT_TIMESTAMP,
                     prompt=?2
                 WHERE id=?1",
                rusqlite::params![
                    turn2_id,
                    "Inspect appendix.docx and broken.png\n\nAttached file (inspect with your file tools): {\"mime_type\":\"application/vnd.openxmlformats-officedocument.wordprocessingml.document\",\"name\":\"appendix.docx\",\"path\":\"/var/tmp/xpressclaw-uploads-abc/appendix.docx\"}"
                ],
            )
        })
        .unwrap();
        fail_item(&db, &turn2, &media_error, &event_bus).unwrap();

        // User sends text-only follow-up guidance.
        let (_, turn3) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "try again using extracted text",
                &[],
            )
            .unwrap();
        let turn3 = turn3.unwrap();
        let turn3_id = turn3.attempt_id.as_deref().unwrap();
        let (start3, prompt3) =
            prepare_task_session_and_prompt(&db, &turn3, turn3_id, "antigravity").unwrap();
        assert_eq!(start3, AcpSessionStart::New);
        assert!(
            prompt3.attachments.is_empty(),
            "rejected media from prior turns must not be reattached"
        );
        assert!(prompt3.content.contains("Summarize contract"));
        assert!(prompt3
            .content
            .contains("Review workspace/contract.docx for key obligations"));
        assert!(prompt3.content.contains("Located workspace/contract.docx."));
        assert!(prompt3
            .content
            .contains("Inspect appendix.docx and broken.png"));
        assert!(prompt3
            .content
            .contains("[attached file (not reattached): broken.png | image/png | 7 bytes]"));
        assert!(prompt3.content.contains("appendix.docx"));
        assert!(prompt3
            .content
            .contains("/var/tmp/xpressclaw-uploads-abc/appendix.docx"));
        assert!(prompt3.content.contains("try again using extracted text"));

        // Completing turn 3 on a fresh clean session resumes incremental prompting on turn 4.
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, turn3.id);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='fresh-clean',
                 status='completed', started_at=CURRENT_TIMESTAMP, completed_at=CURRENT_TIMESTAMP,
                 result='Extracted summary.' WHERE id=?1",
                [turn3_id],
            )
        })
        .unwrap();
        queue.complete(turn3.id, "Extracted summary.").unwrap();

        let (_, turn4) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Now list the dates",
                &[],
            )
            .unwrap();
        let turn4 = turn4.unwrap();
        let turn4_id = turn4.attempt_id.as_deref().unwrap();
        let (start4, prompt4) =
            prepare_task_session_and_prompt(&db, &turn4, turn4_id, "antigravity").unwrap();
        assert_eq!(start4, AcpSessionStart::Resume("fresh-clean".into()));
        assert_eq!(prompt4.content, "Now list the dates");
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, turn4.id);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET status='completed', completed_at=CURRENT_TIMESTAMP,
                 result='Dates listed.' WHERE id=?1",
                [turn4_id],
            )
        })
        .unwrap();
        queue.complete(turn4.id, "Dates listed.").unwrap();

        // 2. First-turn media failure (no prior completed session) + Retry without a new message
        //    AND follow-up with a brand-new attachment: must restore context without reattaching
        //    the failed attempt's image, while keeping any new attachment on the follow-up.
        let task2 = board
            .create(&CreateTask {
                title: "Inspect diagram".into(),
                description: Some("Read workspace/spec.docx".into()),
                agent_id: Some("atlas".into()),
                context: Some(json!({"session_mode": "new"})),
                ..Default::default()
            })
            .unwrap();
        conversation
            .add_message_with_attachments(
                &task2.id,
                "user",
                "Check this uploaded diagram",
                std::slice::from_ref(&bad_png),
            )
            .unwrap();
        let first_failed = queue.enqueue(&task2.id, "atlas").unwrap();
        let first_failed_id = first_failed.attempt_id.as_deref().unwrap();
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, first_failed.id);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='bad-first',
                 started_at=CURRENT_TIMESTAMP WHERE id=?1",
                [first_failed_id],
            )
        })
        .unwrap();
        fail_item(&db, &first_failed, &media_error, &event_bus).unwrap();

        // Retry without a new user message must keep context and clear rejected media.
        let retry_turn = queue.ensure_enqueued(&task2.id, "atlas").unwrap().unwrap();
        let retry_id = retry_turn.attempt_id.as_deref().unwrap();
        let (retry_start, retry_prompt) =
            prepare_task_session_and_prompt(&db, &retry_turn, retry_id, "antigravity").unwrap();
        assert_eq!(retry_start, AcpSessionStart::New);
        assert!(retry_prompt.attachments.is_empty());
        assert!(retry_prompt.content.contains("Read workspace/spec.docx"));
        assert!(retry_prompt.content.contains("Check this uploaded diagram"));
        assert!(retry_prompt
            .content
            .contains("[attached file (not reattached): broken.png | image/png | 7 bytes]"));

        // Slash command right after media rejection stays untouched.
        let _ = queue.claim("atlas").unwrap();
        queue.fail(retry_turn.id, "superseded").unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET status='cancelled' WHERE id=?1",
                [retry_id],
            )
        })
        .unwrap();
        let (_, slash_turn) = conversation
            .add_user_message_with_attachments_and_enqueue(&task2.id, Some("atlas"), "/usage", &[])
            .unwrap();
        let slash_turn = slash_turn.unwrap();
        let slash_id = slash_turn.attempt_id.as_deref().unwrap();
        let (_, slash_prompt) =
            prepare_task_session_and_prompt(&db, &slash_turn, slash_id, "antigravity").unwrap();
        assert_eq!(slash_prompt.content, "/usage");
        let _ = queue.claim("atlas").unwrap();
        queue.fail(slash_turn.id, "superseded").unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET status='cancelled' WHERE id=?1",
                [slash_id],
            )
        })
        .unwrap();

        // Follow-up with a brand-new image attaches only the new image, not broken.png.
        let fixed_png = DecodedImageAttachment {
            name: "fixed.png".into(),
            mime_type: "image/png".into(),
            data: b"\x89PNGok".to_vec(),
        };
        let (_, followup_turn) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task2.id,
                Some("atlas"),
                "Try with this fixed image",
                &[fixed_png],
            )
            .unwrap();
        let followup_turn = followup_turn.unwrap();
        let followup_id = followup_turn.attempt_id.as_deref().unwrap();
        let (followup_start, followup_prompt) =
            prepare_task_session_and_prompt(&db, &followup_turn, followup_id, "antigravity")
                .unwrap();
        assert_eq!(followup_start, AcpSessionStart::New);
        assert_eq!(followup_prompt.attachments.len(), 1);
        assert_eq!(followup_prompt.attachments[0].name, "fixed.png");
        assert!(followup_prompt
            .content
            .contains("Check this uploaded diagram"));
        assert!(followup_prompt
            .content
            .contains("Try with this fixed image"));

        // 3. Explicit forked thread from a thread whose session failed with INVALID_MEDIA
        //    restores the source thread's text-only context without reattaching source media.
        let threads = TaskThreadManager::new(db.clone());
        let main_thread_id = threads.resolve_default_thread_id(&task2.id).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET status='completed', error_message=NULL, result=?1
                 WHERE id=?2",
                rusqlite::params![antigravity::INVALID_MEDIA, first_failed_id],
            )
        })
        .unwrap();
        let fork_thread = threads
            .create(
                &task2.id,
                &CreateTaskThread {
                    title: Some("Text-only fork".into()),
                    fork_source_thread_id: Some(main_thread_id),
                    ..Default::default()
                },
            )
            .unwrap();
        let (_, fork_turn) = conversation
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &task2.id,
                Some(&fork_thread.id),
                Some("atlas"),
                "Continue with plain text only",
                &[],
            )
            .unwrap();
        let fork_turn = fork_turn.unwrap();
        let fork_id = fork_turn.attempt_id.as_deref().unwrap();
        let (fork_start, fork_prompt) =
            prepare_task_session_and_prompt(&db, &fork_turn, fork_id, "antigravity").unwrap();
        assert_eq!(fork_start, AcpSessionStart::New);
        assert!(fork_prompt.attachments.is_empty());
        assert!(fork_prompt.content.contains("Check this uploaded diagram"));
        assert!(fork_prompt
            .content
            .contains("[attached file (not reattached): broken.png | image/png | 7 bytes]"));
        assert!(fork_prompt
            .content
            .contains("Continue with plain text only"));

        // 4. Unrelated brand-new task that avoids inheriting a rejected project session
        //    keeps its own prompt and attachments without cross-task context leakage.
        let unrelated = board
            .create(&CreateTask {
                title: "Fix login button".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let own_png = DecodedImageAttachment {
            name: "login.png".into(),
            mime_type: "image/png".into(),
            data: b"\x89PNGlogin".to_vec(),
        };
        let (_, unrelated_turn) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &unrelated.id,
                Some("atlas"),
                "Align the login button",
                &[own_png],
            )
            .unwrap();
        let unrelated_turn = unrelated_turn.unwrap();
        let unrelated_id = unrelated_turn.attempt_id.as_deref().unwrap();
        let (unrelated_start, unrelated_prompt) =
            prepare_task_session_and_prompt(&db, &unrelated_turn, unrelated_id, "antigravity")
                .unwrap();
        assert_eq!(unrelated_start, AcpSessionStart::New);
        assert_eq!(unrelated_prompt.content, "Align the login button");
        assert_eq!(unrelated_prompt.attachments.len(), 1);
        assert_eq!(unrelated_prompt.attachments[0].name, "login.png");

        // 5. Explicit Retry of a media-rejected attempt with a trigger_message_id:
        //    ensure_enqueued copies the failed attempt's trigger_message_id, so the retry
        //    must still treat that message as consumed prior context and never reattach its media.
        let task_retry = board
            .create(&CreateTask {
                title: "Analyze triggered diagram".into(),
                description: Some("Check docs/architecture.docx".into()),
                agent_id: Some("atlas".into()),
                context: Some(json!({"session_mode": "new"})),
                ..Default::default()
            })
            .unwrap();
        let (triggered_msg, triggered_fail) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task_retry.id,
                Some("atlas"),
                "Analyze uploaded diagram",
                std::slice::from_ref(&bad_png),
            )
            .unwrap();
        let triggered_fail = triggered_fail.unwrap();
        let triggered_fail_id = triggered_fail.attempt_id.as_deref().unwrap();
        // Cancel queued items left from earlier sections before claiming task_retry.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status='cancelled' WHERE id != ?1 AND status='queued'",
                [triggered_fail.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status='cancelled' WHERE id != ?1 AND status='queued'",
                [triggered_fail_id],
            )
        })
        .unwrap();
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, triggered_fail.id);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner='antigravity', native_session_id='bad-triggered',
                 started_at=CURRENT_TIMESTAMP WHERE id=?1",
                [triggered_fail_id],
            )
        })
        .unwrap();
        fail_item(&db, &triggered_fail, &media_error, &event_bus).unwrap();

        let explicit_retry = queue
            .ensure_enqueued(&task_retry.id, "atlas")
            .unwrap()
            .unwrap();
        let explicit_retry_id = explicit_retry.attempt_id.as_deref().unwrap();
        let copied_trigger: Option<i64> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT trigger_message_id FROM work_attempts WHERE id = ?1",
                    [explicit_retry_id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(copied_trigger, Some(triggered_msg.id));
        let (explicit_retry_start, explicit_retry_prompt) =
            prepare_task_session_and_prompt(&db, &explicit_retry, explicit_retry_id, "antigravity")
                .unwrap();
        assert_eq!(explicit_retry_start, AcpSessionStart::New);
        assert!(
            explicit_retry_prompt.attachments.is_empty(),
            "explicit retry with copied trigger_message_id must not reattach rejected media"
        );
        assert!(explicit_retry_prompt
            .content
            .contains("Check docs/architecture.docx"));
        assert!(explicit_retry_prompt
            .content
            .contains("Analyze uploaded diagram"));
        assert!(explicit_retry_prompt
            .content
            .contains("[attached file (not reattached): broken.png | image/png | 7 bytes]"));

        // 6. Cross-task thread fork storing BOTH fork_source_task_id and fork_source_thread_id
        //    (matching POST /tasks/{id}/fork) must resolve history, request, and staged files
        //    under the source task ID rather than failing with TaskNotFound.
        let source_secondary = threads
            .create(
                &task2.id,
                &CreateTaskThread {
                    title: Some("Secondary review".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let (_, sec_turn) = conversation
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &task2.id,
                Some(&source_secondary.id),
                Some("atlas"),
                "Review secondary.docx",
                std::slice::from_ref(&bad_png),
            )
            .unwrap();
        let sec_turn = sec_turn.unwrap();
        let sec_turn_id = sec_turn.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts
                 SET runner='antigravity', native_session_id='sec-rejected',
                     status='completed', started_at=CURRENT_TIMESTAMP, completed_at=CURRENT_TIMESTAMP,
                     result=?2,
                     prompt=?3
                 WHERE id=?1",
                rusqlite::params![
                    sec_turn_id,
                    antigravity::INVALID_MEDIA,
                    "Review secondary.docx\n\nAttached file (inspect with your file tools): {\"mime_type\":\"application/vnd.openxmlformats-officedocument.wordprocessingml.document\",\"name\":\"secondary.docx\",\"path\":\"/var/tmp/xpressclaw-uploads-sec/secondary.docx\"}"
                ],
            )
        })
        .unwrap();
        let cross_fork = board
            .create(&CreateTask {
                title: "Fork: Secondary review".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({
                    "origin": "task_fork",
                    "fork_source_task_id": task2.id,
                    "fork_source_thread_id": source_secondary.id,
                })),
                ..Default::default()
            })
            .unwrap();
        let (_, cross_fork_turn) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &cross_fork.id,
                Some("atlas"),
                "Extract secondary text cleanly",
                &[],
            )
            .unwrap();
        let cross_fork_turn = cross_fork_turn.unwrap();
        let cross_fork_id = cross_fork_turn.attempt_id.as_deref().unwrap();
        let (cross_fork_start, cross_fork_prompt) =
            prepare_task_session_and_prompt(&db, &cross_fork_turn, cross_fork_id, "antigravity")
                .unwrap();
        assert_eq!(cross_fork_start, AcpSessionStart::New);
        assert!(cross_fork_prompt.attachments.is_empty());
        assert!(cross_fork_prompt
            .content
            .contains("Read workspace/spec.docx"));
        assert!(cross_fork_prompt.content.contains("Review secondary.docx"));
        assert!(cross_fork_prompt
            .content
            .contains("/var/tmp/xpressclaw-uploads-sec/secondary.docx"));
        assert!(cross_fork_prompt
            .content
            .contains("[attached file (not reattached): broken.png | image/png | 7 bytes]"));
        assert!(cross_fork_prompt
            .content
            .contains("Extract secondary text cleanly"));
    }

    #[test]
    fn selects_fork_resume_and_fresh_conversation_contexts() {
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        SessionManager::new(db.clone())
            .ensure("atlas", Some("atlas"))
            .unwrap();
        let first = board
            .create(&CreateTask {
                title: "First turn".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let first_item = queue.enqueue(&first.id, "atlas").unwrap();
        let first_attempt = first_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:01' WHERE id = ?1",
                [first_attempt],
            )
        })
        .unwrap();
        SessionManager::new(db.clone())
            .set_native_session(first_attempt, "thread-1")
            .unwrap();

        let failed = board
            .create(&CreateTask {
                title: "Failed setup".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let failed_item = queue.enqueue(&failed.id, "atlas").unwrap();
        let failed_attempt = failed_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex' WHERE id = ?1",
                [failed_attempt],
            )
        })
        .unwrap();
        SessionManager::new(db.clone())
            .set_native_session(failed_attempt, "failed-thread")
            .unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                failed_attempt,
                "failed",
                "Setup failed",
                None,
                Some("bad config"),
            )
            .unwrap();

        let regular = board
            .create(&CreateTask {
                title: "Continue project".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let regular_item = queue.enqueue(&regular.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &regular_item, "codex").unwrap(),
            AcpSessionStart::Fork("thread-1".into())
        );

        let fresh = board
            .create(&CreateTask {
                title: "Start clean".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "session_mode": "new" })),
                ..Default::default()
            })
            .unwrap();
        let fresh_item = queue.enqueue(&fresh.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &fresh_item, "codex").unwrap(),
            AcpSessionStart::New
        );

        let dependent = board
            .create(&CreateTask {
                title: "Continue prerequisite".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "session_mode": "new" })),
                ..Default::default()
            })
            .unwrap();
        board.add_dependency(&dependent.id, &first.id).unwrap();
        let dependent_item = queue.enqueue(&dependent.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &dependent_item, "codex").unwrap(),
            AcpSessionStart::Fork("thread-1".into())
        );

        let regular_attempt = regular_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:01' WHERE id = ?1",
                [regular_attempt],
            )
        })
        .unwrap();
        SessionManager::new(db.clone())
            // Legacy attempts can share a mutable ACP session ID. Attempt
            // identity still distinguishes the current task from an old one.
            .set_native_session(regular_attempt, "thread-1")
            .unwrap();

        let active_follow_up = queue.enqueue(&regular.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &active_follow_up, "codex").unwrap(),
            AcpSessionStart::Resume("thread-1".into())
        );

        let old_task_follow_up = queue.enqueue(&first.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &old_task_follow_up, "codex").unwrap(),
            AcpSessionStart::Fork("thread-1".into())
        );

        // Rebuilding destroys unmounted harness storage. Ordinary follow-ups,
        // project forks, and dependency forks must all start fresh afterward.
        SessionManager::new(db.clone())
            .invalidate_native_sessions("atlas")
            .unwrap();
        for item in [
            regular_item,
            dependent_item,
            active_follow_up,
            old_task_follow_up,
        ] {
            assert_eq!(
                session_start(&db, &item, "codex").unwrap(),
                AcpSessionStart::New
            );
        }
    }

    #[test]
    fn in_task_threads_isolate_prompts_and_support_session_forking() {
        use crate::tasks::board::CreateTask;
        use crate::tasks::threads::{CreateTaskThread, TaskThreadManager, THREAD_KIND_FORK};

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("Atlas")).unwrap();
        let threads = TaskThreadManager::new(db.clone());
        let conv = TaskConversation::new(db.clone());
        let queue = TaskQueue::new(db.clone());

        let task = board
            .create(&CreateTask {
                title: "Design and implement".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();

        // Main thread completes Turn 1 with native session 'main-thread-acp'.
        let (_, main_q) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &task.id,
                Some(&task.id),
                Some("atlas"),
                "Main thread question",
                &[],
            )
            .unwrap();
        let main_item = main_q.unwrap();
        let main_attempt = main_item.attempt_id.as_deref().unwrap();
        assert_eq!(
            build_prompt(&db, &main_item, main_attempt).unwrap().content,
            "Main thread question"
        );
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:01' WHERE id = ?1",
                [main_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(main_attempt, "main-thread-acp")
            .unwrap();

        // Fork thread inside the same task branches from Main's native session
        // and only sees its own user prompt, not Main's.
        let forked = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Fork: Alternate approach".into()),
                    kind: Some(THREAD_KIND_FORK.into()),
                    agent_id: Some("atlas".into()),
                    fork_source_thread_id: Some(task.id.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        let (_, fork_q) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &task.id,
                Some(&forked.id),
                Some("atlas"),
                "Explore option B",
                &[],
            )
            .unwrap();
        let fork_item = fork_q.unwrap();
        let fork_attempt = fork_item.attempt_id.as_deref().unwrap();
        assert_eq!(
            session_start(&db, &fork_item, "codex").unwrap(),
            AcpSessionStart::IsolatedFork("main-thread-acp".into())
        );
        assert_eq!(
            build_prompt(&db, &fork_item, fork_attempt).unwrap().content,
            "Explore option B"
        );

        // Fresh thread inside the same task starts a brand new ACP session.
        let fresh = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("QA".into()),
                    agent_id: Some("atlas".into()),
                    context: Some(json!({ "session_mode": "new" })),
                    ..Default::default()
                },
            )
            .unwrap();
        let fresh_item = queue
            .enqueue_for_thread(&task.id, &fresh.id, "atlas")
            .unwrap();
        assert_eq!(
            session_start(&db, &fresh_item, "codex").unwrap(),
            AcpSessionStart::New
        );
    }

    #[test]
    fn explicit_task_fork_targets_source_session_and_respects_invalidation() {
        use crate::tasks::board::CreateTask;

        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("atlas", Some("atlas")).unwrap();
        let queue = TaskQueue::new(db.clone());

        let source = board
            .create(&CreateTask {
                title: "Source task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let source_item = queue.enqueue(&source.id, "atlas").unwrap();
        let source_attempt = source_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:01' WHERE id = ?1",
                [source_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(source_attempt, "source-thread")
            .unwrap();

        // A newer unrelated task becomes the project's active session.
        let newer = board
            .create(&CreateTask {
                title: "Newer unrelated task".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let newer_item = queue.enqueue(&newer.id, "atlas").unwrap();
        let newer_attempt = newer_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:02' WHERE id = ?1",
                [newer_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(newer_attempt, "newer-thread")
            .unwrap();

        let forked = board
            .create(&CreateTask {
                title: "Fork: Source task".into(),
                description: Some("Explore option B".into()),
                agent_id: Some("atlas".into()),
                context: Some(json!({
                    "origin": "task_fork",
                    "fork_source_task_id": source.id,
                    "fork_source_task_title": source.title,
                })),
                ..Default::default()
            })
            .unwrap();
        let fork_turn_1 = queue.enqueue(&forked.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &fork_turn_1, "codex").unwrap(),
            AcpSessionStart::Fork("source-thread".into())
        );
        // Runner mismatch must not fall through to an unrelated project session.
        assert_eq!(
            session_start(&db, &fork_turn_1, "claude").unwrap(),
            AcpSessionStart::New
        );

        // Once the forked task completes its first turn, follow-ups resume its own session.
        let fork_attempt = fork_turn_1.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex', status = 'completed',
                    completed_at = '2026-01-01 00:00:03' WHERE id = ?1",
                [fork_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(fork_attempt, "forked-thread")
            .unwrap();
        let fork_turn_2 = queue.enqueue(&forked.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &fork_turn_2, "codex").unwrap(),
            AcpSessionStart::Resume("forked-thread".into())
        );

        // After container rebuild / invalidation, a fresh fork from source starts New
        // rather than leaking a stale session ID or unrelated project session.
        sessions.invalidate_native_sessions("atlas").unwrap();
        let forked_after_rebuild = board
            .create(&CreateTask {
                title: "Fork after rebuild".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({
                    "origin": "task_fork",
                    "fork_source_task_id": source.id,
                    "fork_source_task_title": source.title,
                })),
                ..Default::default()
            })
            .unwrap();
        let after_rebuild_item = queue.enqueue(&forked_after_rebuild.id, "atlas").unwrap();
        assert_eq!(
            session_start(&db, &after_rebuild_item, "codex").unwrap(),
            AcpSessionStart::New
        );
    }

    #[test]
    fn scheduled_wakeup_resumes_the_armed_tasks_codex_conversation() {
        use crate::tasks::board::CreateTask;
        use crate::tasks::scheduler::{CreateOneShotSchedule, ScheduleManager};

        let db = Arc::new(Database::open_memory().unwrap());
        crate::agents::registry::AgentRegistry::new(db.clone())
            .ensure("dgx-codex", "codex")
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        sessions.ensure("dgx-codex", Some("DGX")).unwrap();
        let original = board
            .create(&CreateTask {
                title: "Run the DGX experiment".into(),
                agent_id: Some("dgx-codex".into()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let original_item = queue.enqueue(&original.id, "dgx-codex").unwrap();
        let original_attempt = original_item.attempt_id.as_deref().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET runner = 'codex' WHERE id = ?1",
                [original_attempt],
            )
        })
        .unwrap();
        sessions
            .set_native_session(original_attempt, "codex-thread-1")
            .unwrap();
        sessions
            .transition_attempt(
                original_attempt,
                "completed",
                "Waiting",
                Some("Waiting"),
                None,
            )
            .unwrap();
        queue.complete(original_item.id, "Waiting").unwrap();

        let schedules = ScheduleManager::new(db.clone());
        let wakeup = schedules
            .create_one_shot(&CreateOneShotSchedule {
                name: "Check DGX".into(),
                run_at: None,
                delay_seconds: Some(5 * 60 * 60),
                agent_id: "dgx-codex".into(),
                title: "Resume the DGX experiment".into(),
                description: Some("Inspect the results and continue the active goal.".into()),
                continuation_task_id: Some(original.id.clone()),
                continuation_thread_id: None,
                conversation_id: None,
                quota_gate: None,
            })
            .unwrap();
        let wakeup_task = schedules
            .trigger(&wakeup.id, &board)
            .unwrap()
            .into_task()
            .unwrap();
        let wakeup_item = queue
            .list(Some("dgx-codex"), Some("queued"), 10)
            .unwrap()
            .into_iter()
            .find(|item| item.task_id == wakeup_task.id)
            .unwrap();

        assert_eq!(wakeup_task.id, original.id);
        assert_eq!(
            session_start(&db, &wakeup_item, "codex").unwrap(),
            AcpSessionStart::Resume("codex-thread-1".into())
        );
        let messages = TaskConversation::new(db)
            .get_messages(&original.id)
            .unwrap();
        assert!(messages.iter().any(|message| {
            message
                .content
                .contains("Inspect the results and continue the active goal.")
        }));
    }

    #[test]
    fn selects_a_minimal_image_for_each_native_runner() {
        for kind in ["codex", "claude", "opencode", "deepseek-harness"] {
            assert_eq!(
                default_native_runner_image(kind, ContainerEngineAccess::None),
                agent_definition(kind).map(|agent| agent.minimal_image)
            );
        }
        assert_eq!(
            default_native_runner_image("custom", ContainerEngineAccess::None),
            None
        );
    }

    #[test]
    fn host_engine_mode_selects_a_docker_cli_image_and_same_path_workspace() {
        let config = NativeRunnerConfig {
            kind: "codex".into(),
            image: "ghcr.io/xpressai/xpressclaw-runner-codex:latest".into(),
            container_engine: ContainerEngineAccess::Host,
            ..Default::default()
        };
        assert_eq!(
            resolved_runner_image(&config, "codex").unwrap(),
            default_native_runner_image("codex", ContainerEngineAccess::Host).unwrap()
        );
        let workspace = Path::new("/home/me/project");
        assert_eq!(
            container_workspace_path(workspace, ContainerEngineAccess::Host),
            if cfg!(unix) {
                "/home/me/project"
            } else {
                "/workspace"
            }
        );
    }

    #[test]
    fn host_engine_mode_migrates_a_local_minimal_alias() {
        let config = NativeRunnerConfig {
            kind: "codex".into(),
            image: "xpressclaw-runner-codex:latest".into(),
            container_engine: ContainerEngineAccess::Host,
            ..Default::default()
        };
        assert_eq!(
            resolved_runner_image(&config, "codex").unwrap(),
            default_native_runner_image("codex", ContainerEngineAccess::Host).unwrap()
        );
    }

    #[test]
    fn managed_commit_image_moves_to_the_current_release_default() {
        let config = NativeRunnerConfig {
            kind: "codex".into(),
            image: concat!(
                "ghcr.io/xpressai/xpressclaw-runner-codex:",
                "0123456789abcdef0123456789abcdef01234567"
            )
            .into(),
            ..Default::default()
        };
        assert_eq!(
            resolved_runner_image(&config, "codex").unwrap(),
            default_native_runner_image("codex", ContainerEngineAccess::None).unwrap()
        );
    }

    #[test]
    fn parses_read_only_and_read_write_volume_mounts() {
        let read_only = parse_volume("/tmp/reference:/workspace/reference:ro").unwrap();
        assert_eq!(read_only.source, "/tmp/reference");
        assert_eq!(read_only.target, "/workspace/reference");
        assert!(read_only.read_only);

        let read_write = parse_volume("/tmp/project:/workspace/project").unwrap();
        assert_eq!(read_write.source, "/tmp/project");
        assert_eq!(read_write.target, "/workspace/project");
        assert!(!read_write.read_only);

        let selinux_shared = parse_volume("/tmp/shared:/workspace/shared:ro,z").unwrap();
        assert!(selinux_shared.read_only);
        assert_eq!(selinux_shared.selinux_relabel, SelinuxRelabel::Shared);

        let selinux_private = parse_volume("/tmp/private:/workspace/private:Z").unwrap();
        assert!(!selinux_private.read_only);
        assert_eq!(selinux_private.selinux_relabel, SelinuxRelabel::Private);

        assert!(parse_volume("/tmp/cache:/workspace/cache:cached").is_none());
    }

    #[test]
    fn visualization_roots_include_only_explicit_writable_agent_mounts() {
        let host = tempfile::tempdir().unwrap();
        let project = host.path().join("project");
        let reference = host.path().join("reference");
        let output = host.path().join("output");
        let relative_target = host.path().join("relative-target");
        let agent = AgentConfig {
            volumes: vec![
                format!("{}:/workspace/reference:ro", reference.display()),
                format!("{}:/workspace/output:rw", output.display()),
                format!("{}:relative-target:rw", relative_target.display()),
                "relative-host:/workspace/relative-host:rw".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            visualization_source_roots(&project, "/workspace", &agent),
            vec![
                VisualizationSourceRoot::new("/workspace", project),
                VisualizationSourceRoot::new("/workspace/output", output),
            ]
        );
    }

    #[test]
    fn development_builds_keep_the_prototype_local_aliases() {
        let expected_minimal =
            (crate::acp::RUNNER_IMAGE_TAG == "latest").then_some("xpressclaw-runner-codex:latest");
        let expected_host = (crate::acp::RUNNER_IMAGE_TAG == "latest")
            .then_some("xpressclaw-runner-codex-docker:latest");
        assert_eq!(
            local_runner_image_alias("ghcr.io/xpressai/xpressclaw-runner-codex:latest"),
            expected_minimal
        );
        assert_eq!(
            local_runner_image_alias("ghcr.io/xpressai/xpressclaw-runner-codex-docker:latest"),
            expected_host
        );
        assert_eq!(local_runner_image_alias("example/custom:latest"), None);
    }

    #[test]
    fn terminal_pre_execution_checkpoints_finalize_claimed_dispatches() {
        for checkpoint in ["Preparing runner", "Pulling image", "Starting process"] {
            let db = Arc::new(Database::open_memory().unwrap());
            add_test_agent(&db, "atlas");
            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO tasks (id,title,agent_id) VALUES ('task','Task','atlas')",
                    [],
                )
            })
            .unwrap();
            let queue = TaskQueue::new(db.clone());
            let item = queue.enqueue("task", "atlas").unwrap();
            queue.claim("atlas").unwrap().unwrap();
            let sessions = SessionManager::new(db.clone());
            let attempt = item.attempt_id.as_deref().unwrap();
            sessions
                .transition_attempt(attempt, "cancelled", "Cancelled", None, None)
                .unwrap();
            // A startup checkpoint cannot revive an attempt stopped while it
            // was waiting for repository/image/process preparation.
            let current = sessions
                .transition_attempt(attempt, "preparing", checkpoint, None, None)
                .unwrap();
            assert!(
                finish_terminal_dispatch_after_worker_exit(&db, &item, &current.status).unwrap()
            );
            assert_eq!(queue.get(item.id).unwrap().status, "failed");
            assert_eq!(sessions.get_attempt(attempt).unwrap().status, "cancelled");
        }
    }

    #[test]
    fn cancelled_dispatch_releases_only_after_the_worker_exits() {
        let db = Arc::new(Database::open_memory().unwrap());
        add_test_agent(&db, "atlas");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title, agent_id) VALUES ('task-1', 'Cancel me', 'atlas')",
                [],
            )
            .unwrap();
        });
        let queue = TaskQueue::new(db.clone());
        let item = queue.enqueue("task-1", "atlas").unwrap();
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, item.id);
        let attempt_id = item.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .set_container(attempt_id, "container-still-running")
            .unwrap();
        sessions
            .transition_attempt(attempt_id, "cancelled", "Cancelled", None, None)
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE tasks SET status = 'cancelled' WHERE id = 'task-1'",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();

        fail_item(
            &db,
            &item,
            "container disappeared",
            &Arc::new(ConversationEventBus::new()),
        )
        .unwrap();

        assert_eq!(queue.get(item.id).unwrap().status, "running");
        sessions.clear_container(attempt_id).unwrap();
        fail_item(
            &db,
            &item,
            "container disappeared",
            &Arc::new(ConversationEventBus::new()),
        )
        .unwrap();

        assert_eq!(
            sessions.get_attempt(attempt_id).unwrap().status,
            "cancelled"
        );
        assert_eq!(
            TaskBoard::new(db.clone())
                .get("task-1")
                .unwrap()
                .status
                .as_str(),
            "cancelled"
        );
        assert_eq!(queue.get(item.id).unwrap().status, "failed");
        assert_eq!(
            queue.get(item.id).unwrap().harness_response.as_deref(),
            Some("cancelled")
        );
    }

    #[test]
    fn native_results_return_to_conversation_history() {
        let db = Arc::new(Database::open_memory().unwrap());
        let registry = crate::agents::registry::AgentRegistry::new(db.clone());
        registry.ensure("atlas", "generic").unwrap();
        registry.ensure("reviewer", "generic").unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE agents SET project_id = 'atlas' WHERE id = 'reviewer'",
                [],
            )
        })
        .unwrap();
        let conversations = ConversationManager::new(db.clone());
        let conversation = conversations
            .create(&crate::conversations::CreateConversation {
                title: Some("Native session".to_string()),
                icon: None,
                participant_ids: vec!["atlas".to_string(), "reviewer".to_string()],
            })
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&crate::tasks::board::CreateTask {
                backlog: false,
                start_after: None,
                title: "Reply".to_string(),
                description: Some("Reply from the native worker".to_string()),
                agent_id: Some("atlas".to_string()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: Some(conversation.id.clone()),
                priority: None,
                context: None,
            })
            .unwrap();
        let item = TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let published_file = crate::message_artifacts::PublishedFileAttachment {
            name: format!("{}.pptx", "📊".repeat(64)),
            mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                .into(),
            data: b"pptx bytes".to_vec(),
        };

        publish_conversation_result(
            &db,
            &Arc::new(ConversationEventBus::new()),
            &item,
            "Atlas",
            "@[AGENT:reviewer:Reviewer] Native result",
            "attempt",
            ConversationResultArtifacts {
                visualizations: &[],
                published_files: &[published_file],
            },
        );

        let messages = conversations
            .get_messages(&conversation.id, 10, None)
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].sender_type, "agent");
        assert_eq!(messages[0].message_type, "task_result");
        assert_eq!(
            messages[0].linked_task_id.as_deref(),
            Some(task.id.as_str())
        );
        assert_eq!(
            messages[0].content,
            "@[AGENT:reviewer:Reviewer] Native result"
        );
        let attachments = conversations.attachments(messages[0].id).unwrap();
        assert_eq!(attachments.len(), 1);
        assert!(attachments[0].name.len() <= 255);
        assert!(attachments[0].name.ends_with(".pptx"));
        assert_eq!(
            attachments[0].source_task_id.as_deref(),
            Some(task.id.as_str())
        );
        let (_, data) = conversations
            .attachment_data(&conversation.id, &attachments[0].id)
            .unwrap();
        assert_eq!(data, b"pptx bytes");
        let turns = ConversationTurnQueue::new(db)
            .list_for_conversation(&conversation.id, 10)
            .unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].agent_id, "reviewer");
    }

    #[test]
    fn rewrite_jouzu_wrapper_handles_direct_harness_and_startup_wrappers() {
        let mut direct = vec!["jouzu".to_string(), "acp".to_string()];
        rewrite_jouzu_wrapper_command(&mut direct);
        assert_eq!(direct[0], JOUZU_MCP_WRAPPER);
        assert_eq!(direct[1], "acp");

        let mut harness_wrapped = wrap_command_with_harness_runtime(
            vec!["jouzu".to_string(), "acp".to_string()],
            "jouzu",
        );
        rewrite_jouzu_wrapper_command(&mut harness_wrapped);
        assert_eq!(harness_wrapped[3], "xpressclaw-harness");
        assert_eq!(harness_wrapped[4], JOUZU_MCP_WRAPPER);
        assert_eq!(harness_wrapped[5], "acp");

        let mut startup_then_harness = wrap_command_with_harness_runtime(
            vec![
                "/bin/sh".to_string(),
                "-lc".to_string(),
                "echo hi; exec \"$@\"".to_string(),
                "xpressclaw-startup".to_string(),
                "jouzu".to_string(),
                "acp".to_string(),
            ],
            "jouzu",
        );
        rewrite_jouzu_wrapper_command(&mut startup_then_harness);
        assert_eq!(startup_then_harness[3], "xpressclaw-harness");
        assert_eq!(startup_then_harness[7], "xpressclaw-startup");
        assert_eq!(startup_then_harness[8], JOUZU_MCP_WRAPPER);
        assert_eq!(startup_then_harness[9], "acp");

        let mut harness_then_startup = vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "echo hi; exec \"$@\"".to_string(),
            "xpressclaw-startup".to_string(),
        ];
        harness_then_startup.extend(wrap_command_with_harness_runtime(
            vec!["jouzu".to_string(), "acp".to_string()],
            "jouzu",
        ));
        rewrite_jouzu_wrapper_command(&mut harness_then_startup);
        assert_eq!(harness_then_startup[3], "xpressclaw-startup");
        assert_eq!(harness_then_startup[7], "xpressclaw-harness");
        assert_eq!(harness_then_startup[8], JOUZU_MCP_WRAPPER);
        assert_eq!(harness_then_startup[9], "acp");
    }
}
