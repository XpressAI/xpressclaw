use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use xpressclaw_core::budget::rate_limiter::RateLimiter;
use xpressclaw_core::config::Config;
use xpressclaw_core::config::InstanceConfig;
use xpressclaw_core::conversations::event_bus::ConversationEventBus;
use xpressclaw_core::db::Database;
use xpressclaw_core::docker::manager::DockerManager;
use xpressclaw_core::llm::router::LlmRouter;
use xpressclaw_core::sessions::WorkAttempt;
use xpressclaw_core::tools::mcp_manager::McpManager;
use xpressclaw_core::workers::acp::{AcpElicitationBroker, AcpInterruptMode, AcpTurnControlBroker};
use xpressclaw_core::workers::native::{
    ConversationAcpProcesses, NativeRuntimeLifecycle, ProjectAcpProcesses,
};
use zeroize::Zeroizing;

use crate::auth::InstanceAuth;

/// Shared application state passed to all Axum handlers.
///
/// Fields that can change at runtime (config reload, setup completion)
/// are wrapped in `Arc<RwLock<>>` so all cloned handles see updates.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<Arc<Config>>>,
    pub db: Arc<Database>,
    pub llm_router: Arc<RwLock<Option<Arc<LlmRouter>>>>,
    pub rate_limiter: Arc<RwLock<Arc<RateLimiter>>>,
    /// Path to the config file (for setup wizard to write to).
    pub config_path: PathBuf,
    /// Whether initial setup has been completed.
    pub setup_complete: Arc<RwLock<bool>>,
    /// MCP tool server manager.
    pub mcp_manager: Arc<McpManager>,
    /// Per-conversation event broadcast channels (ADR-019).
    pub event_bus: Arc<ConversationEventBus>,
    /// Shared, cached host resource sampler. Only dashboard requests use it.
    pub resource_monitor:
        Arc<std::sync::Mutex<xpressclaw_core::system::resources::ResourceMonitor>>,
    /// Shared, cached harness quota & rate-limit service.
    pub usage_service: Arc<xpressclaw_core::usage::UsageService>,
    /// Shared, non-destructive live harness runtime manager (volume overlays,
    /// upstream version checks, and host CLI mismatch detection).
    pub harness_runtime: Arc<xpressclaw_core::harness_runtime::HarnessRuntimeManager>,
    /// Shared Docker connection (reused across all requests).
    pub docker: Arc<RwLock<Option<Arc<DockerManager>>>>,
    /// Live ACP forms waiting for a response from the task UI.
    pub elicitations: Arc<AcpElicitationBroker>,
    /// Live signals that let queued user guidance interrupt an ACP prompt.
    pub turn_controls: Arc<AcpTurnControlBroker>,
    /// Retained per-Conversation ACP lanes shared with the native dispatcher.
    pub conversation_processes: Arc<ConversationAcpProcesses>,
    /// Retained task ACP connections, also used by prompt-free model controls.
    pub project_processes: Arc<ProjectAcpProcesses>,
    /// Bound runner callback port, also needed when sign-in prepares a new container.
    pub runner_callback_port: Arc<std::sync::atomic::AtomicU16>,
    /// Serialize explicit picker edits/CAS across browser clients, not turns.
    pub task_controls_lock: Arc<tokio::sync::Mutex<()>>,
    /// Per-Agent barrier shared by native dispatchers and destructive Project
    /// lifecycle operations.
    pub native_runtime_lifecycle: Arc<NativeRuntimeLifecycle>,
    /// Serialize writes that replace the file-backed and in-memory
    /// configuration so handlers cannot persist and apply stale snapshots.
    pub config_write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serialize project storage scans, retention updates, and cleanup.
    pub storage_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serialize explicit Git-backed Project sync operations so fetch and
    /// publish cannot race through the same temporary Git store state.
    pub project_sync_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serialize Docker lifecycle reconciliation for the local collaboration
    /// stack. Every clone shares this lock, so fixed container, network, and
    /// volume names cannot be concurrently recreated or removed.
    pub collaboration_lifecycle_lock: Arc<tokio::sync::Mutex<()>>,
    /// Listener/authentication values effective for this running process.
    /// Saved configuration may differ until the next restart.
    pub effective_instance: Arc<InstanceConfig>,
    /// Active TLS runtime metadata when the public listener serves HTTPS.
    pub tls_info: Arc<RwLock<Option<crate::tls::TlsRuntimeInfo>>>,
    /// Process-local browser sessions and credential verifier/token.
    pub auth: Arc<InstanceAuth>,
    /// Runtime synchronization status for the XpressClaw Mobile relay.
    pub mobile_status: Arc<RwLock<crate::mobile::MobileSyncStatus>>,
    /// Signal to wake the XpressClaw Mobile background sync loop immediately.
    pub mobile_wakeup: Arc<tokio::sync::Notify>,
}

impl AppState {
    /// Create a new AppState. Wraps mutable fields in RwLock.
    pub fn new(
        config: Arc<Config>,
        db: Arc<Database>,
        llm_router: Option<Arc<LlmRouter>>,
        config_path: PathBuf,
        setup_complete: bool,
    ) -> Self {
        let effective_instance = config.instance.clone();
        let instance_id = db
            .installation_id()
            .unwrap_or_else(|_| "unknown-instance".to_string());
        let auth = Arc::new(InstanceAuth::disabled(instance_id));
        Self::new_inner(
            config,
            db,
            llm_router,
            config_path,
            setup_complete,
            effective_instance,
            auth,
        )
    }

    /// Production constructor with the listener/auth settings selected by the
    /// CLI and an optional token supplied by the detached launcher.
    pub fn new_with_instance(
        config: Arc<Config>,
        db: Arc<Database>,
        llm_router: Option<Arc<LlmRouter>>,
        config_path: PathBuf,
        setup_complete: bool,
        effective_instance: InstanceConfig,
        supplied_startup_token: Option<Zeroizing<String>>,
    ) -> anyhow::Result<Self> {
        let instance_id = db.installation_id()?;
        let auth = Arc::new(InstanceAuth::load(
            &config.system.data_dir,
            instance_id,
            effective_instance.authentication_enabled,
            supplied_startup_token,
        )?);
        Ok(Self::new_inner(
            config,
            db,
            llm_router,
            config_path,
            setup_complete,
            effective_instance,
            auth,
        ))
    }

    fn new_inner(
        config: Arc<Config>,
        db: Arc<Database>,
        llm_router: Option<Arc<LlmRouter>>,
        config_path: PathBuf,
        setup_complete: bool,
        effective_instance: InstanceConfig,
        auth: Arc<InstanceAuth>,
    ) -> Self {
        let rate_limiter = Arc::new(RateLimiter::new(config.clone()));
        let harness_runtime =
            Arc::new(xpressclaw_core::harness_runtime::HarnessRuntimeManager::new(db.clone()));
        Self {
            config: Arc::new(RwLock::new(config)),
            db,
            llm_router: Arc::new(RwLock::new(llm_router)),
            rate_limiter: Arc::new(RwLock::new(rate_limiter)),
            config_path,
            setup_complete: Arc::new(RwLock::new(setup_complete)),
            mcp_manager: Arc::new(McpManager::new()),
            event_bus: Arc::new(ConversationEventBus::new()),
            resource_monitor: Arc::new(std::sync::Mutex::new(Default::default())),
            usage_service: Arc::new(xpressclaw_core::usage::UsageService::new()),
            harness_runtime,
            docker: Arc::new(RwLock::new(None)),
            elicitations: Arc::new(AcpElicitationBroker::new()),
            turn_controls: Arc::new(AcpTurnControlBroker::new()),
            conversation_processes: Arc::new(ConversationAcpProcesses::default()),
            project_processes: Arc::new(ProjectAcpProcesses::default()),
            runner_callback_port: Arc::new(std::sync::atomic::AtomicU16::new(0)),
            task_controls_lock: Arc::new(tokio::sync::Mutex::new(())),
            native_runtime_lifecycle: Arc::new(NativeRuntimeLifecycle::default()),
            config_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            storage_lock: Arc::new(tokio::sync::Mutex::new(())),
            project_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            collaboration_lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
            effective_instance: Arc::new(effective_instance),
            tls_info: Arc::new(RwLock::new(None)),
            auth,
            mobile_status: Arc::new(RwLock::new(crate::mobile::MobileSyncStatus::default())),
            mobile_wakeup: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Read the current config.
    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    /// Read the active public-listener TLS metadata, if HTTPS is enabled.
    pub fn tls_info(&self) -> Option<crate::tls::TlsRuntimeInfo> {
        self.tls_info.read().unwrap().clone()
    }

    /// Record the active public-listener TLS metadata.
    pub fn set_tls_info(&self, info: Option<crate::tls::TlsRuntimeInfo>) {
        *self.tls_info.write().unwrap() = info;
    }

    /// Read the current LLM router.
    pub fn llm_router(&self) -> Option<Arc<LlmRouter>> {
        self.llm_router.read().unwrap().clone()
    }

    /// Get the rate limiter.
    pub fn rate_limiter(&self) -> Arc<RateLimiter> {
        self.rate_limiter.read().unwrap().clone()
    }

    /// Get the shared Docker connection, creating it on first use.
    /// Returns None if Docker is unavailable.
    pub async fn docker(&self) -> Option<Arc<DockerManager>> {
        // Fast path: already connected
        {
            let guard = self.docker.read().unwrap();
            if let Some(ref d) = *guard {
                return Some(d.clone());
            }
        }
        // Slow path: try to connect
        let installation_id = self.db.installation_id().ok()?;
        match DockerManager::connect_for_installation(&installation_id).await {
            Ok(d) => {
                let d = Arc::new(d);
                *self.docker.write().unwrap() = Some(d.clone());
                Some(d)
            }
            Err(_) => None,
        }
    }

    /// Check if setup is complete.
    pub fn is_setup_complete(&self) -> bool {
        *self.setup_complete.read().unwrap()
    }

    /// Update config and LLM router after setup/reload.
    pub fn apply_config(&self, config: Arc<Config>, llm_router: Option<Arc<LlmRouter>>) {
        let rate_limiter = Arc::new(RateLimiter::new(config.clone()));
        *self.config.write().unwrap() = config;
        *self.llm_router.write().unwrap() = llm_router;
        *self.rate_limiter.write().unwrap() = rate_limiter;
        *self.setup_complete.write().unwrap() = true;
        self.db.bump_ui_domains(
            xpressclaw_core::db::ui_domains::AGENTS
                | xpressclaw_core::db::ui_domains::PROJECTS
                | xpressclaw_core::db::ui_domains::SESSIONS
                | xpressclaw_core::db::ui_domains::WORKFLOWS,
        );
    }

    /// Recover a harness that ignores cooperative cancellation after its tools
    /// finish. Reuse explicit interruption so the queued guidance is preserved.
    pub fn monitor_guidance_interrupt(&self, attempt_id: String) {
        let state = self.clone();
        tokio::spawn(async move {
            if !state
                .turn_controls
                .interruption_timed_out(&attempt_id, std::time::Duration::from_secs(30))
                .await
            {
                return;
            }
            let sessions = xpressclaw_core::sessions::SessionManager::new(state.db.clone());
            let Ok(attempt) = sessions.get_attempt(&attempt_id) else {
                return;
            };
            if !matches!(
                attempt.status.as_str(),
                "preparing" | "running" | "waiting_for_input" | "review"
            ) {
                return;
            }
            let Some(task_id) = attempt.task_id.as_deref() else {
                return;
            };
            if !xpressclaw_core::tasks::queue::TaskQueue::new(state.db.clone())
                .has_queued_for_thread(task_id, attempt.thread_id.as_deref())
                .unwrap_or(false)
            {
                return;
            }
            tracing::warn!(
                attempt_id,
                task_id,
                "harness did not acknowledge cancellation; interrupting for queued user guidance"
            );
            let _ = sessions.append_event(
                &attempt.session_id,
                xpressclaw_core::sessions::NewEvent {
                    attempt_id: Some(&attempt_id),
                    task_id: Some(task_id),
                    source_type: "acp",
                    source_id: Some(&attempt.runner),
                    event_type: "interruption_timeout",
                    summary: "Agent did not acknowledge interruption; recovering queued guidance",
                    payload: serde_json::json!({"grace_seconds":30}),
                },
            );
            if let Err(error) = state.interrupt_attempt(&attempt_id).await {
                tracing::warn!(attempt_id, %error, "failed to interrupt unresponsive harness");
            }
        });
    }

    /// Signal only the attempts retired by the cancellation transaction. A
    /// failed stop leaves the running dispatch and container marker together
    /// until the worker exits or startup recovery takes over.
    pub(crate) async fn cleanup_cancelled_attempts(
        &self,
        attempts: &[WorkAttempt],
        reason: &str,
    ) -> xpressclaw_core::error::Result<()> {
        for attempt in attempts {
            self.turn_controls
                .request_interrupt(&attempt.id, AcpInterruptMode::Immediate);
            self.elicitations.cancel_attempt(&attempt.id);
        }
        let docker = if attempts.iter().any(|a| a.container_id.is_some()) {
            self.docker().await
        } else {
            None
        };
        self.release_cancelled_dispatches(attempts, reason, docker.as_deref())
            .await
    }

    pub(crate) async fn release_cancelled_dispatches(
        &self,
        attempts: &[WorkAttempt],
        reason: &str,
        docker: Option<&DockerManager>,
    ) -> xpressclaw_core::error::Result<()> {
        use xpressclaw_core::sessions::SessionManager;
        let sessions = SessionManager::new(self.db.clone());
        for attempt in attempts {
            if attempt.container_id.is_some() {
                // Worker exit may already have released this lease while we
                // waited for the engine or stopped a sibling container.
                let current = sessions.get_attempt(&attempt.id)?;
                if current.container_id != attempt.container_id {
                    continue;
                }
                let Some(docker) = docker else { continue };
                if let Err(error) = docker.stop_preserving(&attempt.session_id).await {
                    tracing::warn!(attempt_id = attempt.id, %error, "retaining cancelled dispatch until worker exit");
                    continue;
                }
            }
            sessions.release_cancelled_dispatch(attempt, reason)?;
        }
        Ok(())
    }

    /// Stop one worker attempt without cancelling its task. Any queued user
    /// messages remain runnable; otherwise the task returns to pending.
    pub async fn interrupt_attempt(
        &self,
        attempt_id: &str,
    ) -> xpressclaw_core::error::Result<xpressclaw_core::sessions::WorkAttempt> {
        use xpressclaw_core::sessions::SessionManager;
        use xpressclaw_core::tasks::board::TaskBoard;
        use xpressclaw_core::tasks::queue::TaskQueue;

        let sessions = SessionManager::new(self.db.clone());
        let attempt = sessions.get_attempt(attempt_id)?;
        if matches!(
            attempt.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) {
            return Ok(attempt);
        }

        self.turn_controls
            .request_interrupt(attempt_id, AcpInterruptMode::Immediate);
        self.elicitations.cancel_attempt(attempt_id);

        // Re-read after signalling so a container launched concurrently with
        // the request is still stopped. Terminal transitions are immutable,
        // so a late worker update cannot revive this attempt afterwards.
        let current = sessions.get_attempt(attempt_id)?;
        if matches!(
            current.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) {
            return Ok(current);
        }
        if current.container_id.is_some() {
            let docker = self.docker().await.ok_or_else(|| {
                xpressclaw_core::error::Error::DockerNotAvailable(
                    "cannot stop the active agent container".to_string(),
                )
            })?;
            docker.stop_preserving(&current.session_id).await?;
            sessions.clear_container(attempt_id)?;
        }

        // The worker may have completed while its container was stopping.
        let current = sessions.get_attempt(attempt_id)?;
        if matches!(
            current.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) {
            return Ok(current);
        }
        let interrupted = sessions.transition_attempt(
            attempt_id,
            "interrupted",
            "Agent interrupted by user",
            None,
            None,
        )?;
        if interrupted.status != "interrupted" {
            return Ok(interrupted);
        }
        let queue = TaskQueue::new(self.db.clone());
        if let Some(queue_id) = current.queue_id {
            queue.complete(queue_id, "interrupted by user")?;
        }
        if let Some(task_id) = current.task_id.as_deref() {
            TaskBoard::new(self.db.clone()).refresh_execution_status(
                task_id,
                xpressclaw_core::tasks::board::TaskStatus::Pending,
            )?;
        }
        sessions.refresh_status(&current.session_id)?;
        Ok(interrupted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cloned_state_serializes_collaboration_lifecycle_operations() {
        let state = AppState::new(
            Arc::new(Config::default()),
            Arc::new(Database::open_memory().unwrap()),
            None,
            PathBuf::from("test.yaml"),
            true,
        );
        let concurrent_request = state.clone();
        let first = state.collaboration_lifecycle_lock.lock().await;
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            concurrent_request.collaboration_lifecycle_lock.lock(),
        )
        .await
        .is_err());
        drop(first);
        let _second = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            concurrent_request.collaboration_lifecycle_lock.lock(),
        )
        .await
        .expect("the next lifecycle operation should proceed after release");
    }
}
