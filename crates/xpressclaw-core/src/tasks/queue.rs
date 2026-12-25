use std::sync::Arc;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use tracing::debug;
use uuid::Uuid;

use crate::dashboard::finalize_inactive_git_baselines;
use crate::db::Database;
use crate::error::{Error, Result};
use crate::projects::ensure_project_accepts_work;
use crate::sessions::SessionManager;

// Conditions that hold a queued attempt back. Each is the tail of a
// `SELECT ... FROM ...` over the candidate's `task_queue q` and
// `work_attempts candidate` rows. `claim_at` requires none to match, and
// `queued_wait` reports the first that does, so the two cannot drift apart.

/// A prerequisite task is not completed yet (blocker: `dependency`).
const UNFINISHED_DEPENDENCY: &str = "FROM task_dependencies d
    JOIN tasks dependency ON dependency.id = d.depends_on_id
    WHERE d.task_id = q.task_id AND dependency.status != 'completed'";

/// Another attempt in the same session is still active (blocker: `active`).
const ACTIVE_SESSION_TURN: &str = "FROM work_attempts active
    WHERE active.session_id = candidate.session_id
      AND active.id != candidate.id
      AND active.status IN ('preparing', 'running', 'waiting_for_input', 'review')";

/// The agent is already running other queued work (blocker: `active_dispatch`).
const ACTIVE_AGENT_DISPATCH: &str = "FROM task_queue active_dispatch
    JOIN work_attempts active_owner ON active_owner.id = active_dispatch.attempt_id
    WHERE active_dispatch.agent_id = q.agent_id
      AND active_dispatch.status = 'running'
      AND (
          active_owner.status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
          OR active_owner.container_id IS NOT NULL
      )";

/// The agent's lane is reserved while another task's pull request awaits
/// review (ADR-035; blocker: `monitored_task`).
const REVIEW_RESERVATION: &str = "FROM task_pull_requests monitored_pr
    JOIN tasks monitored_task ON monitored_task.id = monitored_pr.task_id
    WHERE monitored_pr.agent_id = q.agent_id
      AND monitored_pr.task_id != q.task_id
      AND monitored_pr.status IN ('waiting', 'attention')
      AND monitored_task.status NOT IN ('completed', 'cancelled')";

/// Why a queued attempt has not started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueWaitKind {
    /// A prerequisite task is unfinished.
    Dependency,
    /// The agent's lane is reserved by another task's pull-request review.
    ReviewReservation,
    /// The agent is working on another task.
    AgentBusy,
    /// An earlier turn of the same session is still active.
    SessionTurn,
}

/// The first condition holding a queued attempt back, with the task causing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWait {
    pub kind: QueueWaitKind,
    pub task_id: Option<String>,
    pub task_title: Option<String>,
    pub message: String,
}

impl QueueWait {
    fn new(kind: QueueWaitKind, task_id: Option<String>, task_title: Option<String>) -> Self {
        let title = task_title
            .as_deref()
            .map(|title| format!("\u{201c}{title}\u{201d}"))
            .unwrap_or_else(|| "another task".into());
        let message = match kind {
            QueueWaitKind::Dependency => format!("Waiting for prerequisite {title} to complete"),
            QueueWaitKind::ReviewReservation => {
                format!("Waiting for the pull-request review on {title}")
            }
            QueueWaitKind::AgentBusy => format!("Waiting for the Agent to finish {title}"),
            QueueWaitKind::SessionTurn => {
                "Waiting for the Agent's current turn in this session".into()
            }
        };
        Self {
            kind,
            task_id,
            task_title,
            message,
        }
    }
}

/// A queued task item for native attempt dispatch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: i64,
    pub task_id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub agent_id: String,
    pub status: String,
    pub queued_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub harness_response: Option<String>,
    pub attempt_id: Option<String>,
}

/// SQLite-backed task queue for dispatching work to harness containers.
pub struct TaskQueue {
    db: Arc<Database>,
}

impl TaskQueue {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    pub(crate) fn ensure_locally_scheduled(
        conn: &rusqlite::Connection,
        task_id: &str,
    ) -> Result<()> {
        let connected: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM connect_work WHERE kind='task_turn' AND local_id=?1)",
            [task_id],
            |r| r.get(0),
        )?;
        if connected {
            return Err(Error::Task(
                "This task is scheduled by Xpress AI; continue it on the platform".into(),
            ));
        }
        Ok(())
    }

    /// Enqueue a task's default thread for an agent.
    pub fn enqueue(&self, task_id: &str, agent_id: &str) -> Result<QueueItem> {
        let item = self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let item = Self::enqueue_in_transaction(&transaction, task_id, agent_id)?;
            transaction.commit()?;
            Ok::<_, Error>(item)
        })?;
        debug!(task_id, agent_id, queue_id = item.id, "enqueued task");
        Ok(item)
    }

    /// Enqueue a specific thread inside a task for an agent.
    pub fn enqueue_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        let item = self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let item = Self::enqueue_for_thread_in_transaction(
                &transaction,
                task_id,
                thread_id,
                agent_id,
            )?;
            transaction.commit()?;
            Ok::<_, Error>(item)
        })?;
        debug!(
            task_id,
            thread_id,
            agent_id,
            queue_id = item.id,
            "enqueued task thread"
        );
        Ok(item)
    }

    /// Create a queue item and its initial attempt inside a caller-owned
    /// transaction. Conversation work uses this so dispatch cannot survive a
    /// failed linked-message publication.
    pub(crate) fn enqueue_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        Self::ensure_locally_scheduled(transaction, task_id)?;
        let thread_id =
            crate::tasks::threads::TaskThreadManager::ensure_default_thread_in_transaction(
                transaction,
                task_id,
            )?;
        Self::enqueue_authorized_for_thread_in_transaction(
            transaction,
            task_id,
            &thread_id,
            agent_id,
        )
    }

    pub(crate) fn enqueue_for_thread_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        Self::ensure_locally_scheduled(transaction, task_id)?;
        let resolved = crate::tasks::threads::TaskThreadManager::resolve_thread_id_in_transaction(
            transaction,
            task_id,
            Some(thread_id),
        )?;
        Self::enqueue_authorized_for_thread_in_transaction(
            transaction,
            task_id,
            &resolved,
            agent_id,
        )
    }

    /// Only Connect admission may bypass local scheduling policy, after
    /// validating its command, binding, and lease in this same transaction.
    pub(crate) fn enqueue_platform_task_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        let thread_id =
            crate::tasks::threads::TaskThreadManager::ensure_default_thread_in_transaction(
                transaction,
                task_id,
            )?;
        Self::enqueue_authorized_for_thread_in_transaction(
            transaction,
            task_id,
            &thread_id,
            agent_id,
        )
    }

    fn enqueue_authorized_for_thread_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        ensure_task_project_accepts_work(transaction, task_id)?;
        if let Some(item) = transaction
            .query_row(
                "SELECT * FROM task_queue
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND status = 'queued'
                 ORDER BY id LIMIT 1",
                rusqlite::params![task_id, thread_id],
                |row| Ok(row_to_item(row)),
            )
            .optional()?
            .transpose()?
        {
            Self::preserve_queued_response(transaction, item.attempt_id.as_deref())?;
            return Ok(item);
        }
        Self::enqueue_new_for_thread_in_transaction(transaction, task_id, thread_id, agent_id)
    }

    fn enqueue_new_for_thread_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
    ) -> Result<QueueItem> {
        Self::create_queued_attempt(transaction, task_id, thread_id, agent_id, None)
    }

    fn create_queued_attempt(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
        existing_queue_id: Option<i64>,
    ) -> Result<QueueItem> {
        let (title, description, context, task_project_id, default_thread_id, task_agent_id) =
            transaction.query_row(
                "SELECT title, description, context, project_id, default_thread_id, agent_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )?;
        // Enforce project isolation inside the writer transaction, and prevent
        // cancelled or mismatched secondary threads from enqueuing work.
        // Main (the default thread) may be reopened on a cancelled task by a
        // new user reply or connected command, and claim-time ELIGIBLE still
        // enforces effective assignment on every thread.
        let agent_project: Option<String> = transaction
            .query_row(
                "SELECT project_id FROM agents WHERE id = ?1",
                [agent_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let thread_meta: Option<(String, String, Option<String>, Option<String>)> = transaction
            .query_row(
                "SELECT kind, status, agent_id, context FROM task_threads
                 WHERE id = ?1 AND task_id = ?2",
                rusqlite::params![thread_id, task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let is_workflow_step_thread = thread_meta.as_ref().is_some_and(|(kind, _, _, _)| {
            kind == crate::tasks::threads::THREAD_KIND_WORKFLOW_STEP
        });
        if is_workflow_step_thread {
            let workflow_project_id: Option<String> = thread_meta
                .as_ref()
                .and_then(|(_, _, _, raw)| raw.as_deref())
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .and_then(|v| {
                    v.get("project_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
            if let (Some(wp), Some(ap)) = (workflow_project_id.as_deref(), agent_project.as_deref())
            {
                if wp != ap {
                    return Err(Error::Task(format!(
                        "Agent '{agent_id}' belongs to a different Project than workflow thread '{thread_id}'"
                    )));
                }
            }
        } else if let (Some(tp), Some(ap)) = (task_project_id.as_deref(), agent_project.as_deref())
        {
            if tp != ap {
                return Err(Error::Task(format!(
                    "Agent '{agent_id}' belongs to a different Project than task '{task_id}'"
                )));
            }
        }
        let is_default_thread = default_thread_id.as_deref().unwrap_or(task_id) == thread_id;
        if !is_default_thread {
            if let Some((_, thread_status, thread_agent, _)) = thread_meta {
                if thread_status == "cancelled" {
                    return Err(Error::Task(format!(
                        "thread '{thread_id}' is cancelled and cannot enqueue work"
                    )));
                }
                if let Some(effective) = thread_agent.as_deref().or(task_agent_id.as_deref()) {
                    if effective != agent_id {
                        return Err(Error::Task(format!(
                            "Agent '{agent_id}' does not match thread '{thread_id}' assignment '{effective}'"
                        )));
                    }
                }
            }
        }
        let context = context
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
        let kind = context
            .as_ref()
            .and_then(|value| value.get("kind"))
            .and_then(|value| value.as_str())
            .unwrap_or("task");
        let source_type = context
            .as_ref()
            .and_then(|value| value.get("origin"))
            .and_then(|value| value.as_str())
            .unwrap_or("task");
        let source_id = context
            .as_ref()
            .and_then(|value| value.get("source_id"))
            .and_then(|value| value.as_str())
            .unwrap_or(task_id);
        let prompt = match description {
            Some(description) if !description.trim().is_empty() => {
                format!("{title}\n\n{description}")
            }
            _ => title,
        };

        let queue_id = if let Some(id) = existing_queue_id {
            transaction.execute(
                "UPDATE task_queue SET thread_id=?1, agent_id=?2, status='queued', started_at=NULL WHERE id=?3",
                rusqlite::params![thread_id, agent_id, id],
            )?;
            id
        } else {
            transaction.execute(
                "INSERT INTO task_queue (task_id, thread_id, agent_id, status) VALUES (?1, ?2, ?3, 'queued')",
                rusqlite::params![task_id, thread_id, agent_id],
            )?;
            transaction.last_insert_rowid()
        };
        let attempt_id = Uuid::new_v4().to_string();
        transaction.execute(
            "INSERT OR IGNORE INTO logical_sessions (id, agent_id) VALUES (?1, ?1)",
            [agent_id],
        )?;
        transaction.execute(
            "INSERT INTO work_attempts
             (id, session_id, task_id, thread_id, queue_id, kind, runner, status, prompt,
              response_queued_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'auto', 'queued', ?7, CURRENT_TIMESTAMP)",
            rusqlite::params![attempt_id, agent_id, task_id, thread_id, queue_id, kind, prompt],
        )?;
        transaction.execute(
            "UPDATE task_queue SET attempt_id = ?1 WHERE id = ?2",
            rusqlite::params![attempt_id, queue_id],
        )?;
        if is_default_thread {
            transaction.execute(
                "UPDATE tasks SET session_id = ?1, active_attempt_id = ?2,
                    updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                rusqlite::params![agent_id, attempt_id, task_id],
            )?;
        } else {
            transaction.execute(
                "UPDATE tasks SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                [task_id],
            )?;
        }
        crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
            transaction,
            thread_id,
            "queued",
            Some(&attempt_id),
        )?;
        transaction.execute(
            "UPDATE logical_sessions SET status = 'queued', updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1 AND status != 'running'",
            [agent_id],
        )?;
        transaction.execute(
            "INSERT INTO session_events
             (session_id, attempt_id, task_id, thread_id, source_type, source_id,
              event_type, summary, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'attempt_queued', 'Work queued', ?7)",
            rusqlite::params![
                agent_id,
                attempt_id,
                task_id,
                thread_id,
                source_type,
                source_id,
                serde_json::json!({ "runner": "auto", "kind": kind, "queue_id": queue_id })
                    .to_string(),
            ],
        )?;
        transaction.execute(
            "UPDATE logical_sessions
             SET latest_summary = 'Work queued', updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1",
            [agent_id],
        )?;

        transaction
            .query_row(
                "SELECT * FROM task_queue WHERE id = ?1",
                [queue_id],
                |row| Ok(row_to_item(row)),
            )
            .map_err(Error::from)?
    }

    /// Ensure a task has exactly one dispatchable queue item. Workflow
    /// recovery uses this after persisting task ownership but before (or after
    /// an interrupted) initial dispatch. A retry retains the failed attempt's
    /// message boundary so its guidance and attachments are replayed.
    pub fn ensure_enqueued(&self, task_id: &str, agent_id: &str) -> Result<Option<QueueItem>> {
        self.ensure_enqueued_for_thread(task_id, None, agent_id)
    }

    /// Ensure a specific thread (or the task's default thread when `None`) has
    /// dispatchable work, preserving a failed attempt's `trigger_message_id` on
    /// that thread so retries replay the right prompt and attachments.
    pub fn ensure_enqueued_for_thread(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        agent_id: &str,
    ) -> Result<Option<QueueItem>> {
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let resolved_thread_id =
                crate::tasks::threads::TaskThreadManager::resolve_thread_id_in_transaction(
                    &transaction, task_id, thread_id,
                )?;
            let inactive_workflow: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_step_executions e
                 JOIN workflow_instances i ON i.id = e.instance_id
                 WHERE e.task_id = ?1 AND COALESCE(e.thread_id, e.task_id) = ?2
                   AND e.task_id IS NOT i.source_task_id
                   AND (i.status != 'running' OR e.status != 'running'))",
                rusqlite::params![task_id, resolved_thread_id],
                |row| row.get(0),
            )?;
            if inactive_workflow {
                transaction.commit()?;
                return Ok(None);
            }
            Self::ensure_locally_scheduled(&transaction, task_id)?;
            ensure_task_project_accepts_work(&transaction, task_id)?;
            if thread_id.is_some() {
                // Explicit retries reopen the task only if admission succeeds.
                let changed = transaction.execute(
                    "UPDATE tasks SET status='in_progress', completed_at=NULL, updated_at=CURRENT_TIMESTAMP
                     WHERE id=?1 AND backlog=0 AND EXISTS (
                         SELECT 1 FROM task_threads th
                         WHERE th.id=?2 AND th.task_id=tasks.id
                           AND COALESCE(th.agent_id,tasks.agent_id)=?3
                           AND (th.status!='cancelled' OR th.id=COALESCE(tasks.default_thread_id,tasks.id))
                     )",
                    rusqlite::params![task_id, resolved_thread_id, agent_id],
                )?;
                if changed == 0 {
                    return Err(Error::Task("The thread is cancelled, on the backlog or has changed assignment".into()));
                }
            }
            let active = transaction
                .query_row(
                    "SELECT * FROM task_queue
                     WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                       AND status IN ('queued', 'running')
                     ORDER BY id DESC LIMIT 1",
                    rusqlite::params![task_id, resolved_thread_id],
                    |row| Ok(row_to_item(row)),
                )
                .optional()?
                .transpose()?;
            if let Some(item) = active {
                // A deleted logical session can leave a queue row with no attempt.
                // Repair the same row before releasing the writer lock.
                let repaired = if let Some(attempt_id) = item.attempt_id.as_deref() {
                    Self::preserve_queued_response(&transaction, Some(attempt_id))?;
                    None
                } else {
                    Some(Self::create_queued_attempt(
                        &transaction, task_id, &resolved_thread_id, agent_id, Some(item.id),
                    )?)
                };
                transaction.commit()?;
                return Ok::<_, Error>(repaired);
            }
            let previous_trigger_message_id: Option<i64> = transaction
                .query_row(
                    "SELECT CASE WHEN status = 'failed' THEN trigger_message_id END
                     FROM work_attempts
                     WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    rusqlite::params![task_id, resolved_thread_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            // Publish the attempt and its input boundary together, before
            // the dispatcher can claim the retry.
            let item = Self::enqueue_for_thread_in_transaction(
                &transaction,
                task_id,
                &resolved_thread_id,
                agent_id,
            )?;
            if let Some(message_id) = previous_trigger_message_id {
                transaction.execute(
                    "UPDATE work_attempts SET trigger_message_id = ?1 WHERE id = ?2",
                    rusqlite::params![message_id, item.attempt_id.as_deref()],
                )?;
            }
            transaction.commit()?;
            Ok(Some(item))
        })
    }

    /// Enqueue one continuation turn unless the task already has a queued
    /// turn. A running turn is intentionally not considered a duplicate: the
    /// continuation waits behind it and receives any messages sent meanwhile.
    pub fn enqueue_continuation(&self, task_id: &str, agent_id: &str) -> Result<Option<QueueItem>> {
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            Self::ensure_locally_scheduled(&transaction, task_id)?;
            ensure_task_project_accepts_work(&transaction, task_id)?;
            let thread_id =
                crate::tasks::threads::TaskThreadManager::ensure_default_thread_in_transaction(
                    &transaction,
                    task_id,
                )?;
            let existing =
                Self::coalescible_queued_attempt_for_thread(&transaction, task_id, &thread_id)?;
            let created = if let Some(attempt_id) = existing {
                Self::preserve_queued_response(&transaction, attempt_id.as_deref())?;
                None
            } else {
                Some(Self::enqueue_new_for_thread_in_transaction(
                    &transaction,
                    task_id,
                    &thread_id,
                    agent_id,
                )?)
            };
            transaction.commit()?;
            Ok::<_, Error>(created)
        })
    }

    /// Enqueue (or coalesce into) the response cycle triggered by a user
    /// message, retaining an explicit association instead of inferring the
    /// timer anchor from unrelated task history.
    pub fn enqueue_continuation_for_thread_message(
        &self,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<Option<QueueItem>> {
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let item = Self::enqueue_continuation_for_thread_message_in_transaction(
                &transaction,
                task_id,
                thread_id,
                agent_id,
                message_id,
                message_timestamp,
            )?;
            transaction.commit()?;
            Ok::<_, Error>(item)
        })
    }

    pub fn enqueue_continuation_for_message(
        &self,
        task_id: &str,
        agent_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<Option<QueueItem>> {
        let created = self.db.with_conn(|conn| {
            // Reserve the writer before looking for a coalescible continuation.
            // Otherwise the dispatcher can claim that row between the lookup
            // and trigger update, leaving this message attached to no response.
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let item = Self::enqueue_continuation_for_message_in_transaction(
                &transaction,
                task_id,
                agent_id,
                message_id,
                message_timestamp,
            )?;
            transaction.commit()?;
            Ok::<_, Error>(item)
        })?;

        if let Some(item) = created.as_ref() {
            debug!(
                task_id,
                agent_id,
                queue_id = item.id,
                "enqueued task continuation"
            );
        }
        Ok(created)
    }

    /// Enqueue or coalesce a message-triggered continuation in a caller-owned
    /// transaction. The message itself may therefore share one commit with a
    /// workflow step execution.
    pub(crate) fn enqueue_continuation_for_message_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        agent_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<Option<QueueItem>> {
        let thread_id =
            crate::tasks::threads::TaskThreadManager::ensure_default_thread_in_transaction(
                transaction,
                task_id,
            )?;
        Self::enqueue_continuation_for_thread_message_in_transaction(
            transaction,
            task_id,
            &thread_id,
            agent_id,
            message_id,
            message_timestamp,
        )
    }

    pub(crate) fn enqueue_continuation_for_thread_message_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        agent_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<Option<QueueItem>> {
        Self::ensure_locally_scheduled(transaction, task_id)?;
        ensure_task_project_accepts_work(transaction, task_id)?;
        // Capture whether the target thread was waiting for user input before
        // enqueueing overwrites its status to `queued`, so a waiting workflow
        // continuation is still adopted when a sibling thread keeps the task
        // `in_progress`.
        let thread_was_waiting: bool = transaction
            .query_row(
                "SELECT th.status = 'waiting_for_input'
                 FROM task_threads th
                 JOIN tasks t ON t.id = th.task_id
                 JOIN task_messages m ON m.task_id = t.id
                 WHERE th.id = ?1 AND t.id = ?2 AND m.id = ?3 AND m.role = 'user'
                   AND COALESCE(m.thread_id, t.default_thread_id, t.id) = th.id
                   AND CASE WHEN th.id = COALESCE(t.default_thread_id,t.id)
                            THEN COALESCE(t.agent_id, th.agent_id)
                            ELSE COALESCE(th.agent_id, t.agent_id) END = ?4",
                rusqlite::params![thread_id, task_id, message_id, agent_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                Error::Task("Message or assignment does not match the target thread".into())
            })?;
        let queued_attempt_id =
            Self::coalescible_queued_attempt_for_thread(transaction, task_id, thread_id)?;

        let (created, response_attempt_id) = match queued_attempt_id {
            Some(Some(attempt_id)) => {
                Self::associate_response_trigger_in_transaction(
                    transaction,
                    &attempt_id,
                    message_id,
                    message_timestamp,
                )?;
                (None, attempt_id)
            }
            Some(None) => {
                return Err(Error::Task(format!(
                    "queued continuation for task {task_id} has no work attempt"
                )));
            }
            None => {
                let item = Self::enqueue_new_for_thread_in_transaction(
                    transaction,
                    task_id,
                    thread_id,
                    agent_id,
                )?;
                let attempt_id = item.attempt_id.clone().ok_or_else(|| {
                    Error::Task(format!(
                        "queued continuation for task {task_id} has no work attempt"
                    ))
                })?;
                Self::associate_response_trigger_in_transaction(
                    transaction,
                    &attempt_id,
                    message_id,
                    message_timestamp,
                )?;
                (Some(item), attempt_id)
            }
        };
        // This response now also owns a reply or scheduled message, even if
        // a delegation notification originally created it.
        Self::preserve_queued_response(transaction, Some(&response_attempt_id))?;
        Self::adopt_waiting_workflow_continuation_in_transaction(
            transaction,
            task_id,
            thread_id,
            &response_attempt_id,
            thread_was_waiting,
        )?;
        // Reopen a terminal or parked task in the same commit that makes its
        // response dispatchable. The route's earlier task snapshot may have
        // raced with workflow cancellation or another terminal transition.
        transaction.execute(
            "UPDATE tasks
             SET status = CASE
                     WHEN status IN ('completed', 'cancelled', 'waiting_for_input', 'blocked')
                     THEN 'pending' ELSE status END,
                 completed_at = CASE
                     WHEN status IN ('completed', 'cancelled', 'waiting_for_input', 'blocked')
                     THEN NULL ELSE completed_at END,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1",
            [task_id],
        )?;
        Ok(created)
    }

    /// A user response to a question asked by a same-task workflow
    /// continuation or stage thread remains part of that execution. Move the
    /// durable ownership marker from the completed question turn to the newly
    /// queued answer turn on the same thread before reopening the task.
    fn adopt_waiting_workflow_continuation_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        response_attempt_id: &str,
        thread_was_waiting: bool,
    ) -> Result<()> {
        let waiting = transaction
            .query_row(
                "SELECT execution.id, execution.continuation_attempt_id,
                        COALESCE(attempt.result, attempt.error_message, '')
                 FROM workflow_step_executions execution
                 JOIN workflow_instances instance ON instance.id = execution.instance_id
                 JOIN work_attempts attempt
                   ON attempt.id = execution.continuation_attempt_id
                 JOIN tasks task ON task.id = execution.task_id
                 LEFT JOIN task_threads thread
                   ON thread.id = COALESCE(execution.thread_id, task.default_thread_id, task.id)
                 WHERE execution.task_id = ?1
                   AND COALESCE(execution.thread_id, task.default_thread_id, task.id) = ?2
                   AND execution.status = 'running'
                   AND instance.status = 'running'
                   AND (?3 OR thread.status = 'waiting_for_input' OR execution.thread_id IS NOT NULL OR task.status = 'waiting_for_input')
                   AND attempt.status = 'completed'
                 ORDER BY execution.started_at ASC, execution.rowid ASC
                 LIMIT 1",
                rusqlite::params![task_id, thread_id, thread_was_waiting],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((execution_id, previous_attempt_id, output)) = waiting else {
            return Ok(());
        };
        if !crate::workers::native::needs_user_input(&output) {
            return Ok(());
        }
        transaction.execute(
            "UPDATE workflow_step_executions
             SET continuation_attempt_id = ?1
             WHERE id = ?2 AND continuation_attempt_id = ?3 AND status = 'running'",
            rusqlite::params![response_attempt_id, execution_id, previous_attempt_id],
        )?;
        Ok(())
    }

    /// Recovery notifications may share ordinary pending guidance, but must not
    /// acquire a workflow continuation or an old assignment's queued response.
    pub(super) fn enqueue_delegation_notification_for_thread_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        target_thread_id: &str,
        agent_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<String> {
        Self::ensure_locally_scheduled(transaction, task_id)?;
        ensure_task_project_accepts_work(transaction, task_id)?;
        let queued: Option<String> = transaction
            .query_row(
                "SELECT q.attempt_id FROM task_queue q
             JOIN work_attempts a ON a.id=q.attempt_id
             WHERE q.task_id=?1 AND q.agent_id=?2 AND a.session_id=?2
               AND COALESCE(q.thread_id, q.task_id)=?3
               AND COALESCE(a.thread_id, a.task_id)=?3
               AND q.status='queued' AND a.status='queued'
               AND NOT EXISTS (SELECT 1 FROM workflow_step_executions e
                   WHERE e.continuation_attempt_id=q.attempt_id)
             ORDER BY q.id DESC LIMIT 1",
                rusqlite::params![task_id, agent_id, target_thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let attempt_id = match queued {
            Some(id) => id,
            None => {
                let id = Self::enqueue_new_for_thread_in_transaction(
                    transaction,
                    task_id,
                    target_thread_id,
                    agent_id,
                )?
                .attempt_id
                .ok_or_else(|| Error::Task("Recovery response has no attempt".into()))?;
                transaction.execute("INSERT INTO task_delegation_automatic_responses(response_attempt_id) VALUES(?1)", [&id])?;
                id
            }
        };
        Self::associate_response_trigger_in_transaction(
            transaction,
            &attempt_id,
            message_id,
            message_timestamp,
        )?;
        Ok(attempt_id)
    }

    /// Only the adopted response is no longer disposable. Automatic sibling
    /// responses still need to retire when their delegated result goes stale.
    fn preserve_queued_response(
        transaction: &rusqlite::Transaction<'_>,
        attempt_id: Option<&str>,
    ) -> Result<()> {
        transaction.execute(
            "DELETE FROM task_delegation_automatic_responses WHERE response_attempt_id = ?1",
            [attempt_id],
        )?;
        Ok(())
    }

    /// Find the newest queued response that may absorb another user message.
    /// A workflow continuation owns its attempt exclusively: otherwise a user
    /// message could become part of that attempt and be discarded when only
    /// the workflow run is cancelled.
    fn coalescible_queued_attempt_for_thread(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Option<String>>> {
        transaction
            .query_row(
                "SELECT queue.attempt_id
                 FROM task_queue queue
                 WHERE queue.task_id = ?1
                   AND COALESCE(queue.thread_id, queue.task_id) = ?2
                   AND queue.status = 'queued'
                   AND NOT EXISTS (
                       SELECT 1 FROM workflow_step_executions execution
                       WHERE execution.continuation_attempt_id = queue.attempt_id
                   )
                 ORDER BY queue.id DESC LIMIT 1",
                rusqlite::params![task_id, thread_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(Error::from)
    }

    fn associate_response_trigger_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        attempt_id: &str,
        message_id: i64,
        message_timestamp: &str,
    ) -> Result<()> {
        let updated = transaction.execute(
            "UPDATE work_attempts
             SET response_queued_at = CASE
                    WHEN COALESCE(trigger_message_id, 0) <= ?1 THEN ?2
                    ELSE response_queued_at END,
                 trigger_message_id = MAX(COALESCE(trigger_message_id, 0), ?1)
             WHERE id = ?3",
            rusqlite::params![message_id, message_timestamp, attempt_id],
        )?;
        if updated != 1 {
            return Err(Error::Task(format!(
                "queued continuation attempt {attempt_id} was not found"
            )));
        }
        Ok(())
    }

    /// Add GitHub review feedback and enqueue a continuation for the task's
    /// current assignment as one atomic unit.
    ///
    /// GitHub review polling performs network I/O before it knows a follow-up
    /// is necessary. The task may be reassigned or cancelled during that
    /// await, so callers must not reuse the agent or status from their older
    /// polling snapshot here. A terminal task returns `None` without adding a
    /// message or creating work.
    #[cfg(test)]
    pub(crate) fn enqueue_review_follow_up_for_current_agent(
        &self,
        task_id: &str,
        message: &str,
    ) -> Result<Option<(String, Option<QueueItem>)>> {
        self.enqueue_review_follow_up_for_thread(task_id, None, None, message)
    }

    /// Enqueue review feedback for a specific monitored pull request, re-reading
    /// the pull request's current status and thread ownership inside the writer
    /// transaction so a stale poll never delivers feedback to Main after the PR
    /// or its owning thread was cancelled or satisfied.
    pub(crate) fn enqueue_review_follow_up_for_pr(
        &self,
        pr: &crate::workers::github_review::TaskPullRequest,
        message: &str,
    ) -> Result<Option<(String, Option<QueueItem>)>> {
        self.enqueue_review_follow_up_inner(
            &pr.task_id,
            Some(pr),
            pr.thread_id.as_deref(),
            Some(&pr.agent_id),
            message,
        )
    }

    #[cfg(test)]
    pub(crate) fn enqueue_review_follow_up_for_thread(
        &self,
        task_id: &str,
        preferred_thread_id: Option<&str>,
        preferred_agent_id: Option<&str>,
        message: &str,
    ) -> Result<Option<(String, Option<QueueItem>)>> {
        self.enqueue_review_follow_up_inner(
            task_id,
            None,
            preferred_thread_id,
            preferred_agent_id,
            message,
        )
    }

    fn enqueue_review_follow_up_inner(
        &self,
        task_id: &str,
        pull_request: Option<&crate::workers::github_review::TaskPullRequest>,
        preferred_thread_id: Option<&str>,
        preferred_agent_id: Option<&str>,
        message: &str,
    ) -> Result<Option<(String, Option<QueueItem>)>> {
        let outcome = self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            Self::ensure_locally_scheduled(&transaction, task_id)?;
            ensure_task_project_accepts_work(&transaction, task_id)?;
            let pr_thread_id: Option<String> = preferred_thread_id
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let pr_agent_id: Option<String> = preferred_agent_id
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if let Some(pr) = pull_request {
                if !pr.is_current(&transaction)? {
                    return Ok::<_, Error>(None);
                }
            }
            let (task_agent_id, default_thread_id, title, description, context, status): (
                Option<String>,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
                String,
            ) = transaction.query_row(
                "SELECT agent_id, default_thread_id, title, description, context, status
                 FROM tasks WHERE id = ?1",
                [task_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?;
            if matches!(status.as_str(), "completed" | "cancelled") {
                transaction.commit()?;
                return Ok::<_, Error>(None);
            }
            let default_thread_id = default_thread_id.unwrap_or_else(|| task_id.to_string());
            let (agent_id, thread_id) = if let Some(tid) = pr_thread_id.as_deref() {
                // An explicitly thread-owned PR must NEVER fall back to Main or
                // another thread if its owning thread was cancelled or deleted.
                let row: Option<(String, Option<String>, String)> = transaction
                    .query_row(
                        "SELECT id, agent_id, status FROM task_threads
                         WHERE id = ?1 AND task_id = ?2",
                        rusqlite::params![tid, task_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((id, thread_agent, thread_status)) = row else {
                    transaction.commit()?;
                    return Ok::<_, Error>(None);
                };
                if matches!(thread_status.as_str(), "cancelled" | "completed") {
                    transaction.commit()?;
                    return Ok::<_, Error>(None);
                }
                let effective = if id == default_thread_id {
                    task_agent_id
                        .clone()
                        .filter(|a| !a.trim().is_empty())
                        .or_else(|| thread_agent.filter(|a| !a.trim().is_empty()))
                } else {
                    thread_agent
                        .filter(|a| !a.trim().is_empty())
                        .or_else(|| task_agent_id.clone().filter(|a| !a.trim().is_empty()))
                };
                let Some(agent_id) = effective else {
                    return Err(Error::Task(
                        "cannot queue review feedback for an unassigned thread".into(),
                    ));
                };
                (agent_id, id)
            } else if let Some(preferred) = pr_agent_id.as_deref() {
                let matched = transaction
                    .query_row(
                        "SELECT id FROM task_threads
                         WHERE task_id = ?1 AND agent_id = ?2 AND status NOT IN ('cancelled')
                         ORDER BY CASE WHEN id = ?3 THEN 0 ELSE 1 END,
                                  created_at DESC, id DESC
                         LIMIT 1",
                        rusqlite::params![task_id, preferred, default_thread_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                if let Some(thread_id) = matched {
                    (preferred.to_string(), thread_id)
                } else {
                    let agent_id = task_agent_id
                        .filter(|agent_id| !agent_id.trim().is_empty())
                        .ok_or_else(|| {
                            Error::Task(
                                "cannot queue review feedback for an unassigned task".into(),
                            )
                        })?;
                    (agent_id, default_thread_id.clone())
                }
            } else {
                let agent_id = task_agent_id
                    .filter(|agent_id| !agent_id.trim().is_empty())
                    .ok_or_else(|| {
                        Error::Task("cannot queue review feedback for an unassigned task".into())
                    })?;
                (agent_id, default_thread_id.clone())
            };
            // Automated feedback is not an answer. Keep the review cursor
            // pending until the user has resumed this particular thread.
            if transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_threads WHERE task_id=?1 AND id=?2 AND status='waiting_for_input')",
                rusqlite::params![task_id, thread_id], |row| row.get::<_, bool>(0),
            )? {
                return Ok(None);
            }
            let is_default_thread = thread_id == default_thread_id;
            transaction.execute(
                "INSERT INTO task_messages (task_id, thread_id, role, content) VALUES (?1, ?2, 'user', ?3)",
                rusqlite::params![task_id, thread_id, message],
            )?;
            let message_id = transaction.last_insert_rowid();
            let message_timestamp: String = transaction.query_row(
                "SELECT timestamp FROM task_messages WHERE id = ?1",
                [message_id],
                |row| row.get(0),
            )?;
            if let Some(attempt_id) =
                Self::coalescible_queued_attempt_for_thread(&transaction, task_id, &thread_id)?
            {
                let attempt_id = attempt_id.ok_or_else(|| {
                    Error::Task(format!(
                        "queued continuation for task {task_id} has no work attempt"
                    ))
                })?;
                Self::associate_response_trigger_in_transaction(
                    &transaction,
                    &attempt_id,
                    message_id,
                    &message_timestamp,
                )?;
                Self::preserve_queued_response(&transaction, Some(&attempt_id))?;
                transaction.execute(
                    "UPDATE tasks SET status = 'in_progress', completed_at = NULL,
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [task_id],
                )?;
                transaction.commit()?;
                return Ok::<_, Error>(Some((agent_id, None)));
            }

            transaction.execute(
                "INSERT INTO task_queue (task_id, thread_id, agent_id, status) VALUES (?1, ?2, ?3, 'queued')",
                rusqlite::params![task_id, thread_id, agent_id],
            )?;
            let queue_id = transaction.last_insert_rowid();
            let context = context
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
            let kind = context
                .as_ref()
                .and_then(|value| value.get("kind"))
                .and_then(|value| value.as_str())
                .unwrap_or("task");
            let source_type = context
                .as_ref()
                .and_then(|value| value.get("origin"))
                .and_then(|value| value.as_str())
                .unwrap_or("task");
            let source_id = context
                .as_ref()
                .and_then(|value| value.get("source_id"))
                .and_then(|value| value.as_str())
                .unwrap_or(task_id);
            let prompt = match description {
                Some(description) if !description.trim().is_empty() => {
                    format!("{title}\n\n{description}")
                }
                _ => title,
            };
            let attempt_id = Uuid::new_v4().to_string();
            transaction.execute(
                "INSERT OR IGNORE INTO logical_sessions (id, agent_id) VALUES (?1, ?1)",
                [&agent_id],
            )?;
            transaction.execute(
                "INSERT INTO work_attempts
                 (id, session_id, task_id, thread_id, queue_id, kind, runner, status, prompt,
                  trigger_message_id, response_queued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'auto', 'queued', ?7, ?8, ?9)",
                rusqlite::params![
                    attempt_id,
                    agent_id,
                    task_id,
                    thread_id,
                    queue_id,
                    kind,
                    prompt,
                    message_id,
                    message_timestamp
                ],
            )?;
            transaction.execute(
                "UPDATE task_queue SET attempt_id = ?1 WHERE id = ?2",
                rusqlite::params![attempt_id, queue_id],
            )?;
            if is_default_thread {
                transaction.execute(
                    "UPDATE tasks SET session_id = ?1, active_attempt_id = ?2,
                        status = 'in_progress', completed_at = NULL,
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                    rusqlite::params![agent_id, attempt_id, task_id],
                )?;
            } else {
                transaction.execute(
                    "UPDATE tasks SET status = 'in_progress', completed_at = NULL,
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [task_id],
                )?;
            }
            crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
                &transaction,
                &thread_id,
                "queued",
                Some(&attempt_id),
            )?;
            transaction.execute(
                "UPDATE logical_sessions SET status = 'queued', updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?1 AND status != 'running'",
                [&agent_id],
            )?;
            transaction.execute(
                "INSERT INTO session_events
                 (session_id, attempt_id, task_id, thread_id, source_type, source_id,
                  event_type, summary, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'attempt_queued', 'Work queued', ?7)",
                rusqlite::params![
                    agent_id,
                    attempt_id,
                    task_id,
                    thread_id,
                    source_type,
                    source_id,
                    serde_json::json!({ "runner": "auto", "kind": kind, "queue_id": queue_id })
                        .to_string(),
                ],
            )?;
            transaction.execute(
                "UPDATE logical_sessions
                 SET latest_summary = 'Work queued', updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?1",
                [&agent_id],
            )?;
            transaction.commit()?;
            Ok(Some((agent_id, Some(queue_id))))
        })?;

        let Some((agent_id, queue_id)) = outcome else {
            return Ok(None);
        };
        let item = queue_id.map(|queue_id| self.get(queue_id)).transpose()?;
        Ok(Some((agent_id, item)))
    }

    /// Whether a continuation is waiting behind the current turn.
    pub fn has_queued_for_thread(&self, task_id: &str, thread_id: Option<&str>) -> Result<bool> {
        self.db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_queue q JOIN tasks t ON t.id=q.task_id
                 WHERE q.task_id=?1 AND q.status='queued'
                   AND COALESCE(q.thread_id,t.default_thread_id,t.id)=COALESCE(?2,t.default_thread_id,t.id))",
                rusqlite::params![task_id,thread_id],
                |row| row.get(0),
            )?)
        })
    }

    pub fn has_queued_for_task(&self, task_id: &str) -> Result<bool> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM task_queue WHERE task_id = ?1 AND status = 'queued'
                )",
                [task_id],
                |row| row.get(0),
            )
            .map_err(Error::from)
        })
    }

    /// Whether this task still owns queued or in-flight response work. Queue
    /// rows are included because a running row may deliberately outlive its
    /// terminal attempt while retaining the dispatch lease on a container.
    pub fn has_active_response_for_task(&self, task_id: &str) -> Result<bool> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM task_queue
                    WHERE task_id = ?1 AND status IN ('queued', 'running')
                 ) OR EXISTS(
                    SELECT 1 FROM work_attempts
                    WHERE task_id = ?1
                      AND status IN ('queued', 'preparing', 'running',
                                     'waiting_for_input', 'review')
                 )",
                [task_id],
                |row| row.get(0),
            )
            .map_err(Error::from)
        })
    }

    /// Get a queue item by ID.
    pub fn get(&self, id: i64) -> Result<QueueItem> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT * FROM task_queue WHERE id = ?1")?;
            stmt.query_row([id], |row| Ok(row_to_item(row)))
                .map_err(|_| Error::Task(format!("queue item {id} not found")))
        })?
    }

    /// Claim the next queued item and publish its preparation checkpoint atomically.
    /// The worker owns started_at because prompt recovery uses it to track which
    /// commands entered execution.
    pub fn claim(&self, agent_id: &str) -> Result<Option<QueueItem>> {
        self.claim_at(Some(agent_id), chrono::Utc::now())
    }

    /// Claim the oldest queued item across all logical sessions.
    ///
    /// Dispatch is serialized per project even though several retained ACP
    /// project processes may run concurrently.
    pub fn claim_next(&self) -> Result<Option<QueueItem>> {
        self.claim_at(None, chrono::Utc::now())
    }

    /// Explain why a queued attempt has not started, using the same
    /// conditions `claim_at` checks. `None` means nothing specific holds it
    /// back; it is waiting for dispatcher capacity.
    pub fn queued_wait(&self, attempt_id: &str) -> Result<Option<QueueWait>> {
        // Ordered by what the user can act on: prerequisites, then a review
        // reservation, then the Agent's other work.
        let checks = [
            (
                QueueWaitKind::Dependency,
                "dependency.id",
                UNFINISHED_DEPENDENCY,
            ),
            (
                QueueWaitKind::ReviewReservation,
                "monitored_task.id",
                REVIEW_RESERVATION,
            ),
            (
                QueueWaitKind::AgentBusy,
                "active_dispatch.task_id",
                ACTIVE_AGENT_DISPATCH,
            ),
            (
                QueueWaitKind::SessionTurn,
                "active.task_id",
                ACTIVE_SESSION_TURN,
            ),
        ];
        self.db.with_conn(|conn| {
            for (kind, blocker, condition) in checks {
                let found: Option<Option<String>> = conn
                    .query_row(
                        &format!(
                            "SELECT (SELECT {blocker} {condition} LIMIT 1)
                             FROM task_queue q
                             JOIN work_attempts candidate ON candidate.id = q.attempt_id
                             WHERE q.attempt_id = ?1 AND q.status = 'queued'
                               AND candidate.status = 'queued'
                               AND EXISTS (SELECT 1 {condition})"
                        ),
                        [attempt_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(task_id) = found else {
                    continue;
                };
                let task_title = match task_id.as_deref() {
                    Some(id) => conn
                        .query_row("SELECT title FROM tasks WHERE id = ?1", [id], |row| {
                            row.get(0)
                        })
                        .optional()?,
                    None => None,
                };
                return Ok(Some(QueueWait::new(kind, task_id, task_title)));
            }
            Ok(None)
        })
    }

    /// `queued_wait` for a specific thread's oldest queued attempt, if it has one.
    pub fn queued_wait_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<QueueWait>> {
        let attempt_id: Option<String> = self.db.with_conn(|conn| {
            Ok::<_, Error>(
                conn.query_row(
                    "SELECT attempt_id FROM task_queue
                     WHERE task_id = ?1
                       AND COALESCE(thread_id, task_id) = ?2
                       AND status = 'queued' AND attempt_id IS NOT NULL
                     ORDER BY queued_at, id LIMIT 1",
                    rusqlite::params![task_id, thread_id],
                    |row| row.get(0),
                )
                .optional()?,
            )
        })?;
        match attempt_id {
            Some(attempt_id) => self.queued_wait(&attempt_id),
            None => Ok(None),
        }
    }

    /// `queued_wait` for the task's oldest queued attempt, if it has one.
    pub fn queued_wait_for_task(&self, task_id: &str) -> Result<Option<QueueWait>> {
        let attempt_id: Option<String> = self.db.with_conn(|conn| {
            Ok::<_, Error>(
                conn.query_row(
                    "SELECT attempt_id FROM task_queue
                     WHERE task_id = ?1 AND status = 'queued' AND attempt_id IS NOT NULL
                     ORDER BY queued_at, id LIMIT 1",
                    [task_id],
                    |row| row.get(0),
                )
                .optional()?,
            )
        })?;
        match attempt_id {
            Some(attempt_id) => self.queued_wait(&attempt_id),
            None => Ok(None),
        }
    }

    pub(crate) fn claim_at(
        &self,
        agent_id: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<QueueItem>> {
        self.db
            .with_conn(|conn| {
                let tx = rusqlite::Transaction::new_unchecked(
                    conn,
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                super::delegation_notifications::reconcile_in_transaction(&tx)?;
                let id: Option<i64> = tx
                    .query_row(
                        &format!(
                            "SELECT q.id FROM task_queue q
                         JOIN tasks t ON t.id = q.task_id
                         JOIN work_attempts candidate ON candidate.id = q.attempt_id
                         WHERE q.status = 'queued'
                           AND ({eligible})
                           AND (?2 IS NULL OR q.agent_id = ?2)
                           AND candidate.status = 'queued'
                           AND (NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=q.task_id)
                             OR EXISTS (SELECT 1 FROM connect_commands c JOIN connect_bindings b ON b.id=c.binding_id
                                JOIN agents bound ON bound.id=b.local_agent_id AND bound.project_id=b.local_project_id
                                WHERE c.attempt_id=candidate.id AND c.status='accepted' AND c.lease_until > unixepoch(?1)
                                  AND b.active=1 AND b.generation=c.binding_generation AND b.local_agent_id=q.agent_id AND t.agent_id=q.agent_id AND b.local_project_id=t.project_id))
                           AND NOT EXISTS (SELECT 1 {unfinished_dependency})
                           AND NOT EXISTS (SELECT 1 {active_session_turn})
                           AND NOT EXISTS (SELECT 1 {active_agent_dispatch})
                           AND NOT EXISTS (SELECT 1 {review_reservation})
                         ORDER BY t.priority DESC, t.position, q.queued_at, q.id LIMIT 1",
                            eligible = super::planning::ELIGIBLE.replace("{recovery_grant}", &super::delegation_notifications::recovery_grant_sql()),
                            unfinished_dependency = UNFINISHED_DEPENDENCY,
                            active_session_turn = ACTIVE_SESSION_TURN,
                            active_agent_dispatch = ACTIVE_AGENT_DISPATCH,
                            review_reservation = REVIEW_RESERVATION,
                        ),
                        rusqlite::params![
                            now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                            agent_id
                        ],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = id {
                    let changed = tx.execute(
                        "UPDATE task_queue SET status = 'running', started_at = CURRENT_TIMESTAMP
                         WHERE id = ?1 AND status = 'queued'",
                        [id],
                    )?;
                    if changed == 1 {
                        // Claim, preparation state, and its first event share
                        // one commit, before workspace or container I/O begins.
                        tx.execute(
                            "UPDATE work_attempts SET status = 'preparing'
                             WHERE id = (SELECT attempt_id FROM task_queue WHERE id = ?1)",
                            [id],
                        )?;
                        tx.execute(
                            "UPDATE logical_sessions SET status = 'running',
                                latest_summary = 'Checking workspace before runner startup',
                                updated_at = CURRENT_TIMESTAMP
                             WHERE id = (SELECT session_id FROM work_attempts
                                WHERE id = (SELECT attempt_id FROM task_queue WHERE id = ?1))",
                            [id],
                        )?;
                        tx.execute(
                            "INSERT INTO session_events
                             (session_id, attempt_id, task_id, thread_id, source_type, source_id,
                              event_type, summary, payload)
                             SELECT session_id, id, task_id, thread_id, 'runner', runner,
                                 'attempt_preparing', 'Checking workspace before runner startup',
                                 '{\"status\":\"preparing\",\"phase\":\"workspace\"}'
                             FROM work_attempts WHERE id = (SELECT attempt_id FROM task_queue WHERE id = ?1)",
                            [id],
                        )?;
                        tx.execute(
                            "UPDATE task_threads
                             SET status = 'in_progress',
                                 active_attempt_id = (SELECT attempt_id FROM task_queue WHERE id = ?1),
                                 updated_at = CURRENT_TIMESTAMP
                             WHERE id = (SELECT COALESCE(thread_id, task_id) FROM task_queue WHERE id = ?1)",
                            [id],
                        )?;
                        tx.execute(
                            "UPDATE tasks SET parent_review_required=1 WHERE id=(SELECT task_id FROM task_queue WHERE id=?1)
                             AND blocks_parent=1 AND hidden=0 AND provenance!='native_plan'
                             AND EXISTS (SELECT 1 FROM tasks parent
                                LEFT JOIN task_threads origin
                                  ON origin.id=json_extract(tasks.context,'$.parent_thread_id')
                                 AND origin.task_id=parent.id AND origin.status!='cancelled'
                                JOIN agents owner ON owner.id=COALESCE(origin.agent_id,parent.agent_id)
                                WHERE parent.id=tasks.parent_task_id AND parent.project_id=tasks.project_id
                                  AND owner.project_id=parent.project_id AND parent.status NOT IN ('completed','cancelled')
                                  AND parent.hidden=0 AND parent.provenance!='native_plan'
                                  AND NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=parent.id))
                             AND NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=tasks.id)
                             AND NOT EXISTS (SELECT 1 FROM workflow_step_executions e JOIN workflow_instances i ON i.id=e.instance_id
                                              WHERE e.task_id=tasks.id AND e.task_id IS NOT i.source_task_id)",
                            [id],
                        )?;
                        tx.commit()?;
                        return Ok(Some(id));
                    }
                }
                tx.commit()?;
                Ok(None)
            })
            .and_then(|id| id.map(|id| self.get(id)).transpose())
    }

    /// Requeue work that was in flight when the control plane stopped. Any
    /// corresponding project containers are stopped by the server before
    /// dispatch begins, so the same logical attempt can be safely resumed from
    /// queued state without leaving a task permanently stuck as in-progress.
    pub fn recover_in_progress(&self) -> Result<usize> {
        let finalized = self.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let finalized = tx.execute(
                "UPDATE task_queue
                 SET status = CASE
                     WHEN (SELECT status FROM work_attempts WHERE id = task_queue.attempt_id) = 'completed'
                         THEN 'completed'
                     ELSE 'failed'
                 END,
                 completed_at = COALESCE(completed_at, CURRENT_TIMESTAMP),
                 harness_response = COALESCE(
                     harness_response,
                     (SELECT COALESCE(result, error_message, status)
                      FROM work_attempts WHERE id = task_queue.attempt_id)
                 )
                 WHERE status = 'running'
                   AND EXISTS (
                       SELECT 1 FROM work_attempts terminal
                       WHERE terminal.id = task_queue.attempt_id
                         AND terminal.status IN ('completed', 'failed', 'cancelled', 'interrupted')
                   )",
                [],
            )?;
            tx.execute(
                "UPDATE work_attempts SET container_id = NULL
                 WHERE container_id IS NOT NULL
                   AND status IN ('completed', 'failed', 'cancelled', 'interrupted')",
                [],
            )?;
            finalize_inactive_git_baselines(&tx, None)?;
            tx.commit()?;
            Ok::<_, Error>(finalized)
        })?;
        if finalized > 0 {
            debug!(finalized, "recovered terminal queue dispatches");
        }

        let orphaned: Vec<(i64, String, String, String, Option<String>)> =
            self.db.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT q.id, a.id, a.session_id, q.task_id, COALESCE(a.thread_id, q.thread_id)
                 FROM task_queue q
                 JOIN work_attempts a ON a.id = q.attempt_id
                 WHERE q.status = 'running'
                   AND a.status IN (
                       'queued', 'preparing', 'running', 'waiting_for_input', 'review'
                   )",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .filter_map(|row| row.ok())
                    .collect();
                Ok::<_, Error>(rows)
            })?;

        if orphaned.is_empty() {
            return Ok(0);
        }

        self.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            for (queue_id, attempt_id, session_id, task_id, thread_id) in &orphaned {
                tx.execute(
                    "UPDATE task_queue SET status = 'queued', started_at = NULL,
                        completed_at = NULL WHERE id = ?1",
                    [queue_id],
                )?;
                tx.execute(
                    "UPDATE work_attempts SET status = 'queued', container_id = NULL,
                        started_at = NULL, completed_at = NULL, error_message = NULL,
                        response_queued_at = CURRENT_TIMESTAMP, response_started_at = NULL
                     WHERE id = ?1",
                    [attempt_id],
                )?;
                tx.execute(
                    "UPDATE tasks SET status = 'pending', completed_at = NULL,
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [task_id],
                )?;
                let resolved_tid = thread_id.as_deref().unwrap_or(task_id.as_str());
                crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
                    &tx,
                    resolved_tid,
                    "queued",
                    Some(attempt_id),
                )?;
                tx.execute(
                    "UPDATE logical_sessions SET status = 'queued',
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [session_id],
                )?;
            }
            finalize_inactive_git_baselines(&tx, None)?;
            tx.commit()?;
            Ok::<_, Error>(())
        })?;

        let sessions = SessionManager::new(self.db.clone());
        for (_, attempt_id, session_id, task_id, thread_id) in &orphaned {
            let _ = sessions.append_event_for_thread(
                session_id,
                thread_id.as_deref(),
                crate::sessions::NewEvent {
                    attempt_id: Some(attempt_id),
                    task_id: Some(task_id),
                    source_type: "system",
                    source_id: Some("startup-recovery"),
                    event_type: "attempt_requeued",
                    summary: "Interrupted work requeued after restart",
                    payload: serde_json::json!({}),
                },
            );
        }

        Ok(orphaned.len())
    }

    /// Mark a queue item as completed with the harness response.
    pub fn complete(&self, id: i64, response: &str) -> Result<QueueItem> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', completed_at = CURRENT_TIMESTAMP, harness_response = ?1 WHERE id = ?2",
                rusqlite::params![response, id],
            )
        })?;

        self.get(id)
    }

    /// Mark a queue item as failed.
    pub fn fail(&self, id: i64, error: &str) -> Result<QueueItem> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP, harness_response = ?1 WHERE id = ?2",
                rusqlite::params![error, id],
            )
        })?;

        self.get(id)
    }

    /// Finalize a running dispatch whose linked attempt is already terminal
    /// and no longer owns a container. This is the worker-exit counterpart to
    /// cancellation cleanup: failed container stops retain the running row as
    /// a lease, then the row becomes releasable when the worker clears the
    /// container marker after it actually exits.
    pub fn finalize_released_terminal_dispatch(&self, id: i64) -> Result<QueueItem> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue
                 SET status = CASE
                         WHEN (SELECT status FROM work_attempts
                               WHERE id = task_queue.attempt_id) = 'completed'
                             THEN 'completed'
                         ELSE 'failed'
                     END,
                     completed_at = COALESCE(completed_at, CURRENT_TIMESTAMP),
                     harness_response = COALESCE(
                         harness_response,
                         (SELECT COALESCE(result, error_message, status)
                          FROM work_attempts WHERE id = task_queue.attempt_id)
                     )
                 WHERE id = ?1 AND status = 'running'
                   AND EXISTS (
                       SELECT 1 FROM work_attempts terminal
                       WHERE terminal.id = task_queue.attempt_id
                         AND terminal.status IN (
                             'completed', 'failed', 'cancelled', 'interrupted'
                         )
                         AND terminal.container_id IS NULL
                   )",
                [id],
            )
        })?;

        self.get(id)
    }

    /// List queue items, optionally filtered by agent and/or status.
    pub fn list(
        &self,
        agent_id: Option<&str>,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<QueueItem>> {
        self.db.with_conn(|conn| {
            let mut sql = "SELECT * FROM task_queue WHERE 1=1".to_string();
            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

            if let Some(aid) = agent_id {
                sql.push_str(" AND agent_id = ?");
                params.push(Box::new(aid.to_string()));
            }
            if let Some(s) = status {
                sql.push_str(" AND status = ?");
                params.push(Box::new(s.to_string()));
            }
            sql.push_str(" ORDER BY queued_at DESC LIMIT ?");
            params.push(Box::new(limit));

            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let items = stmt
                .query_map(param_refs.as_slice(), |row| Ok(row_to_item(row)))
                .map_err(|e| Error::Database(e.to_string()))?
                .filter_map(|r| r.ok())
                .filter_map(|r| r.ok())
                .collect();

            Ok(items)
        })
    }

    /// Count of queued items for an agent.
    pub fn pending_count(&self, agent_id: &str) -> Result<i64> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT COUNT(*) FROM task_queue WHERE agent_id = ?1 AND status = 'queued'",
            )?;
            stmt.query_row([agent_id], |row| row.get(0))
                .map_err(|e| Error::Database(e.to_string()))
        })
    }
}

fn ensure_task_project_accepts_work(conn: &rusqlite::Connection, task_id: &str) -> Result<()> {
    let project_id = conn
        .query_row(
            "SELECT project_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .ok_or_else(|| Error::TaskNotFound {
            id: task_id.to_string(),
        })?;
    if let Some(project_id) = project_id.as_deref() {
        ensure_project_accepts_work(conn, project_id)?;
    }
    Ok(())
}

fn row_to_item(row: &rusqlite::Row) -> Result<QueueItem> {
    Ok(QueueItem {
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        thread_id: row.get("thread_id").unwrap_or(None),
        agent_id: row.get("agent_id")?,
        status: row.get("status")?,
        queued_at: row.get("queued_at")?,
        started_at: row.get("started_at")?,
        completed_at: row.get("completed_at")?,
        harness_response: row.get("harness_response")?,
        attempt_id: row.get("attempt_id").unwrap_or(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::board::{CreateTask, TaskBoard, TaskStatus};

    fn setup() -> (Arc<Database>, TaskQueue) {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (id, name, backend, config) VALUES ('atlas', 'Atlas', 'native', '{}')",
                [],
            )
        })
        .unwrap();
        let queue = TaskQueue::new(db.clone());
        (db, queue)
    }

    #[test]
    fn claim_checks_the_owner_of_legacy_and_explicit_thread_rows() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Legacy".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        queue.enqueue(&task.id, "atlas").unwrap();
        db.conn()
            .execute_batch(
                "UPDATE task_queue SET thread_id=NULL;
             UPDATE work_attempts SET thread_id=NULL;
             UPDATE tasks SET agent_id='reassigned';",
            )
            .unwrap();
        assert!(queue.claim_next().unwrap().is_none());
        db.conn()
            .execute("UPDATE tasks SET agent_id='atlas'", [])
            .unwrap();
        assert!(queue.claim_next().unwrap().is_some());

        let (db, queue) = setup();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Removed owner".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        queue.enqueue(&task.id, "atlas").unwrap();
        db.conn()
            .execute("DELETE FROM agents WHERE id='atlas'", [])
            .unwrap();
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn repairing_an_orphaned_secondary_dispatch_preserves_thread_and_main_ownership() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        db.conn().execute("INSERT INTO agents (id,name,backend,config) VALUES ('coder','Coder','native','{}')", []).unwrap();
        let task = board
            .create(&CreateTask {
                title: "Recover".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let threads = crate::tasks::threads::TaskThreadManager::new(db.clone());
        let branch = threads
            .create(
                &task.id,
                &crate::tasks::threads::CreateTaskThread {
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let main = queue.enqueue(&task.id, "atlas").unwrap();
        let orphan = queue
            .enqueue_for_thread(&task.id, &branch.id, "coder")
            .unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions.delete("coder").unwrap();
        let repaired = queue
            .ensure_enqueued_for_thread(&task.id, Some(&branch.id), "coder")
            .unwrap()
            .unwrap();
        assert_eq!(repaired.id, orphan.id);
        let attempt = sessions
            .get_attempt(repaired.attempt_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(attempt.thread_id.as_deref(), Some(branch.id.as_str()));
        assert_eq!(
            threads.get(&branch.id).unwrap().active_attempt_id,
            repaired.attempt_id
        );
        assert_eq!(
            threads.get(&task.id).unwrap().active_attempt_id,
            main.attempt_id
        );
        assert_eq!(queue.claim("coder").unwrap().unwrap().id, orphan.id);
    }

    #[test]
    fn claim_records_preparation_before_any_async_startup() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Cold runner".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        let sessions = SessionManager::new(db.clone());
        let attempt = sessions
            .get_attempt(queued.attempt_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(claimed.status, "running");
        assert_eq!(attempt.status, "preparing");
        // Claiming does not mean the worker has started: connected-task
        // prompt recovery uses this timestamp to exclude unstarted commands.
        assert!(attempt.started_at.is_none());
        assert!(attempt.response_started_at.is_none());
        assert!(attempt.container_id.is_none());
        assert_eq!(sessions.get("atlas").unwrap().status, "running");
        let events = sessions.list_events("atlas", None, 100).unwrap();
        let event = events
            .iter()
            .find(|event| event.event_type == "attempt_preparing")
            .unwrap();
        assert_eq!(event.attempt_id, queued.attempt_id);
        assert_eq!(event.summary, "Checking workspace before runner startup");
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn failed_preparation_event_rolls_back_the_queue_claim() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Cold runner".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let item = queue.enqueue(&task.id, "atlas").unwrap();
        db.conn().execute_batch("CREATE TRIGGER reject_preparing BEFORE INSERT ON session_events
            WHEN NEW.event_type = 'attempt_preparing' BEGIN SELECT RAISE(FAIL, 'event unavailable'); END;").unwrap();
        assert!(queue.claim_next().is_err());
        let unclaimed = queue.get(item.id).unwrap();
        assert_eq!(unclaimed.status, "queued");
        assert!(unclaimed.started_at.is_none());
        let sessions = SessionManager::new(db.clone());
        assert_eq!(
            sessions
                .get_attempt(item.attempt_id.as_deref().unwrap())
                .unwrap()
                .status,
            "queued"
        );
        assert_eq!(sessions.get("atlas").unwrap().status, "queued");
        db.conn()
            .execute_batch("DROP TRIGGER reject_preparing")
            .unwrap();
        assert_eq!(queue.claim_next().unwrap().unwrap().id, item.id);
    }

    #[test]
    fn test_enqueue_and_claim() {
        let (db, queue) = setup();

        // Create a task first (for foreign key)
        let board = TaskBoard::new(db);
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Test task".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        // Enqueue
        let item = queue.enqueue(&task.id, "atlas").unwrap();
        assert_eq!(item.status, "queued");
        assert_eq!(item.agent_id, "atlas");

        // Claim
        let claimed = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed.id, item.id);
        assert_eq!(claimed.status, "running");
        assert!(claimed.started_at.is_some());

        // No more items to claim
        assert!(queue.claim("atlas").unwrap().is_none());
    }

    #[test]
    fn ensure_enqueued_does_not_duplicate_active_dispatch() {
        let (db, queue) = setup();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Owned workflow task".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        let first = queue.ensure_enqueued(&task.id, "atlas").unwrap().unwrap();
        assert!(queue.ensure_enqueued(&task.id, "atlas").unwrap().is_none());
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, first.id);
        assert!(queue.ensure_enqueued(&task.id, "atlas").unwrap().is_none());
        let dispatches: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM task_queue WHERE task_id = ?1",
                    [&task.id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(dispatches, 1);
    }

    #[test]
    fn recovers_interrupted_native_attempts() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Interrupted task".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(claimed.id, queued.id);
        let attempt_id = claimed.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(attempt_id, "running", "Working", None, None)
            .unwrap();
        board
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO dashboard_git_baselines
                     (work_kind, work_id, workspace, baseline_json, git_state)
                 VALUES ('attempt', ?1, '/tmp/recovered-task', '{}', 'available')",
                [attempt_id],
            )
        })
        .unwrap();

        assert_eq!(queue.recover_in_progress().unwrap(), 1);
        assert_eq!(queue.get(queued.id).unwrap().status, "queued");
        assert_eq!(board.get(&task.id).unwrap().status.as_str(), "pending");
        let overview = SessionManager::new(db.clone()).overview("atlas").unwrap();
        assert_eq!(overview.session.status, "queued");
        assert!(overview
            .recent_events
            .iter()
            .any(|event| event.event_type == "attempt_requeued"));
        assert!(db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT finalized_at FROM dashboard_git_baselines
                     WHERE work_kind = 'attempt' AND work_id = ?1",
                    [attempt_id],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .unwrap()
            .is_some());
    }

    #[test]
    fn recovery_finalizes_terminal_dispatch_and_releases_container_lease() {
        let (db, queue) = setup();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Finished before restart".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        let attempt_id = claimed.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db);
        sessions
            .set_container(attempt_id, "retained-project-container")
            .unwrap();
        sessions
            .transition_attempt(attempt_id, "completed", "Done", Some("result"), None)
            .unwrap();

        assert_eq!(queue.recover_in_progress().unwrap(), 0);
        assert_eq!(queue.get(queued.id).unwrap().status, "completed");
        assert!(sessions
            .get_attempt(attempt_id)
            .unwrap()
            .container_id
            .is_none());
    }

    #[test]
    fn waiting_attempt_serializes_the_logical_session() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let first_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Needs an answer".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let second_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Queued behind the answer".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let first_item = queue.enqueue(&first_task.id, "atlas").unwrap();
        let second_item = queue.enqueue(&second_task.id, "atlas").unwrap();

        let claimed = queue.claim_next().unwrap().unwrap();
        let waiting_attempt_id = claimed.attempt_id.as_deref().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                waiting_attempt_id,
                "waiting_for_input",
                "Waiting for an answer",
                None,
                None,
            )
            .unwrap();

        assert!(queue.claim_next().unwrap().is_none());
        let unclaimed_id = if claimed.id == first_item.id {
            second_item.id
        } else {
            first_item.id
        };
        assert_eq!(queue.get(unclaimed_id).unwrap().status, "queued");

        SessionManager::new(db)
            .transition_attempt(
                waiting_attempt_id,
                "completed",
                "Answer received",
                Some("done"),
                None,
            )
            .unwrap();
        assert_eq!(queue.claim_next().unwrap().unwrap().id, unclaimed_id);
    }

    #[test]
    fn running_dispatch_holds_project_lease_until_container_cleanup_finishes() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let first_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Cancel this turn".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let second_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Run after cleanup".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let first = queue.enqueue(&first_task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(claimed.id, first.id);
        let second = queue.enqueue(&second_task.id, "atlas").unwrap();

        let sessions = SessionManager::new(db);
        sessions
            .set_container(
                claimed.attempt_id.as_deref().unwrap(),
                "retained-project-container",
            )
            .unwrap();
        sessions
            .transition_attempt(
                claimed.attempt_id.as_deref().unwrap(),
                "cancelled",
                "Cancellation requested",
                None,
                None,
            )
            .unwrap();

        // The terminal attempt no longer provides the ordinary session lock,
        // but its running dispatch keeps the shared Agent container leased
        // until the cancellation path has stopped it.
        assert!(queue.claim_next().unwrap().is_none());
        sessions
            .clear_container(claimed.attempt_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(queue.claim_next().unwrap().unwrap().id, second.id);
    }

    #[test]
    fn atomic_attempt_cancellation_blocks_review_enqueue_before_cleanup() {
        use crate::workers::github_review::{GithubReviewGate, GithubReviewManager};

        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Cancel while GitHub is polling".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let reviews = GithubReviewManager::new(db.clone());
        reviews
            .register(
                &task.id,
                "atlas",
                "XpressAI/example",
                "https://github.com/XpressAI/example/pull/7",
            )
            .unwrap();
        queue.enqueue(&task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        let attempt_id = claimed.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(attempt_id, "running", "Working", None, None)
            .unwrap();

        let cancelled = sessions
            .cancel_task_attempts(&task.id, "Work cancelled by user")
            .unwrap()
            .unwrap();

        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, attempt_id);
        assert_eq!(cancelled[0].status, "cancelled");
        assert_eq!(board.get(&task.id).unwrap().status, TaskStatus::Cancelled);
        assert_eq!(reviews.gate(&task.id).unwrap(), GithubReviewGate::None);
        assert!(queue
            .enqueue_review_follow_up_for_current_agent(&task.id, "New review feedback")
            .unwrap()
            .is_none());
        let queued_follow_ups: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM task_queue WHERE task_id = ?1 AND status = 'queued'",
                    [&task.id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(queued_follow_ups, 0);
    }

    #[test]
    fn task_cancellation_retires_feedback_enqueued_before_the_transaction() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Cancel after a stale active-attempt read".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        queue.enqueue(&task.id, "atlas").unwrap();
        let running = queue.claim_next().unwrap().unwrap();
        let running_attempt = running.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(running_attempt, "running", "Working", None, None)
            .unwrap();

        // This is the interleaving from the review: cancellation previously
        // read the running attempt, then feedback replaced active_attempt_id
        // with a newly queued continuation before cancellation committed.
        let (_, queued) = queue
            .enqueue_review_follow_up_for_current_agent(&task.id, "New review feedback")
            .unwrap()
            .unwrap();
        let queued = queued.unwrap();
        let queued_attempt = queued.attempt_id.as_deref().unwrap();

        let cancelled = sessions
            .cancel_task_attempts(&task.id, "Work cancelled by user")
            .unwrap()
            .unwrap();

        assert_eq!(cancelled.len(), 2);
        assert_eq!(
            sessions.get_attempt(running_attempt).unwrap().status,
            "cancelled"
        );
        assert_eq!(
            sessions.get_attempt(queued_attempt).unwrap().status,
            "cancelled"
        );
        assert_eq!(queue.get(running.id).unwrap().status, "running");
        assert_eq!(queue.get(queued.id).unwrap().status, "failed");
        assert_eq!(board.get(&task.id).unwrap().status, TaskStatus::Cancelled);
        let active_attempt_id: Option<String> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT active_attempt_id FROM tasks WHERE id = ?1",
                    [&task.id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert!(active_attempt_id.is_none());
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn claimed_dispatch_serializes_project_before_container_startup() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db);
        for title in ["First turn", "Second turn"] {
            let task = board
                .create(&CreateTask {
                    backlog: false,
                    start_after: None,
                    title: title.into(),
                    description: None,
                    agent_id: Some("atlas".into()),
                    parent_task_id: None,
                    sop_id: None,
                    conversation_id: None,
                    priority: None,
                    context: None,
                })
                .unwrap();
            queue.enqueue(&task.id, "atlas").unwrap();
        }

        // The first claim changes the dispatch row before its worker has time
        // to transition the attempt or attach the shared Agent container.
        assert!(queue.claim_next().unwrap().is_some());
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn pending_pr_review_reserves_agent_lane_but_allows_same_task_follow_up() {
        use crate::workers::github_review::GithubReviewManager;

        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let review_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Await PR review".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let next_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Must wait for review".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        GithubReviewManager::new(db.clone())
            .register(
                &review_task.id,
                "atlas",
                "XpressAI/example",
                "https://github.com/XpressAI/example/pull/7",
            )
            .unwrap();
        let waiting = queue.enqueue(&next_task.id, "atlas").unwrap();
        assert!(queue.claim_next().unwrap().is_none());

        let follow_up = queue
            .enqueue_continuation(&review_task.id, "atlas")
            .unwrap()
            .unwrap();
        assert_eq!(queue.claim_next().unwrap().unwrap().id, follow_up.id);
        assert_eq!(queue.get(waiting.id).unwrap().status, "queued");
    }

    fn create_for(board: &TaskBoard, agent: &str, title: &str) -> crate::tasks::board::Task {
        board
            .create(&CreateTask {
                title: title.into(),
                agent_id: Some(agent.into()),
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn queued_wait_names_the_review_holding_the_agent_lane() {
        use crate::workers::github_review::GithubReviewManager;

        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let review_task = create_for(&board, "atlas", "Await PR review");
        let next_task = create_for(&board, "atlas", "Must wait for review");
        GithubReviewManager::new(db.clone())
            .register(
                &review_task.id,
                "atlas",
                "XpressAI/example",
                "https://github.com/XpressAI/example/pull/7",
            )
            .unwrap();
        queue.enqueue(&next_task.id, "atlas").unwrap();
        assert!(queue.claim_next().unwrap().is_none());

        let wait = queue.queued_wait_for_task(&next_task.id).unwrap().unwrap();
        assert_eq!(wait.kind, QueueWaitKind::ReviewReservation);
        assert_eq!(wait.task_id.as_deref(), Some(review_task.id.as_str()));
        assert_eq!(wait.task_title.as_deref(), Some("Await PR review"));
        assert_eq!(
            wait.message,
            "Waiting for the pull-request review on \u{201c}Await PR review\u{201d}"
        );
    }

    #[test]
    fn queued_wait_names_the_task_the_agent_is_running() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let running = create_for(&board, "atlas", "Long build");
        let next_task = create_for(&board, "atlas", "Next request");
        queue.enqueue(&running.id, "atlas").unwrap();
        assert_eq!(queue.claim_next().unwrap().unwrap().task_id, running.id);
        queue.enqueue(&next_task.id, "atlas").unwrap();
        assert!(queue.claim_next().unwrap().is_none());

        let wait = queue.queued_wait_for_task(&next_task.id).unwrap().unwrap();
        assert_eq!(wait.kind, QueueWaitKind::AgentBusy);
        assert_eq!(wait.task_id.as_deref(), Some(running.id.as_str()));
    }

    #[test]
    fn queued_wait_is_none_when_only_capacity_remains() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = create_for(&board, "atlas", "Ready to run");
        queue.enqueue(&task.id, "atlas").unwrap();

        // Nothing specific holds it back, and the dispatcher would claim it.
        assert_eq!(queue.queued_wait_for_task(&task.id).unwrap(), None);
        assert_eq!(queue.claim_next().unwrap().unwrap().task_id, task.id);
        assert_eq!(queue.queued_wait_for_task(&task.id).unwrap(), None);
    }

    #[test]
    fn terminal_pull_request_releases_lane_while_task_has_remaining_work() {
        use crate::workers::github_review::GithubReviewManager;

        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let review_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Await PR review".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let next_task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Run after review".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        GithubReviewManager::new(db.clone())
            .register(
                &review_task.id,
                "atlas",
                "XpressAI/example",
                "https://github.com/XpressAI/example/pull/7",
            )
            .unwrap();
        let next = queue.enqueue(&next_task.id, "atlas").unwrap();
        assert!(queue.claim_next().unwrap().is_none());
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_pull_requests SET status = 'approved' WHERE task_id = ?1",
                [&review_task.id],
            )?;
            Ok::<_, crate::error::Error>(())
        })
        .unwrap();
        assert_eq!(
            board.get(&review_task.id).unwrap().status,
            TaskStatus::InProgress
        );
        assert_eq!(queue.claim_next().unwrap().unwrap().id, next.id);
    }

    #[test]
    fn recovers_waiting_attempts_after_restart() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Waiting when the server stopped".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let queued = queue.enqueue(&task.id, "atlas").unwrap();
        let claimed = queue.claim_next().unwrap().unwrap();
        let attempt_id = claimed.attempt_id.as_deref().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(
                attempt_id,
                "waiting_for_input",
                "Waiting for an answer",
                None,
                None,
            )
            .unwrap();
        sessions
            .set_container(attempt_id, "stopped-container")
            .unwrap();
        board
            .update_status(&task.id, "waiting_for_input", Some("atlas"))
            .unwrap();

        assert_eq!(queue.recover_in_progress().unwrap(), 1);
        assert_eq!(queue.get(queued.id).unwrap().status, "queued");
        assert_eq!(board.get(&task.id).unwrap().status.as_str(), "pending");
        let recovered = sessions.get_attempt(attempt_id).unwrap();
        assert_eq!(recovered.status, "queued");
        assert!(recovered.container_id.is_none());
        assert_eq!(sessions.overview("atlas").unwrap().session.status, "queued");
    }

    #[test]
    fn test_complete_and_fail() {
        let (db, queue) = setup();

        let board = TaskBoard::new(db);
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Complete test".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        let item = queue.enqueue(&task.id, "atlas").unwrap();
        let completed = queue
            .complete(item.id, "Task completed successfully")
            .unwrap();
        assert_eq!(completed.status, "completed");
        assert!(completed.harness_response.is_some());
    }

    #[test]
    fn test_pending_count() {
        let (db, queue) = setup();

        let board = TaskBoard::new(db);
        let t1 = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "T1".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();
        let t2 = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "T2".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        queue.enqueue(&t1.id, "atlas").unwrap();
        queue.enqueue(&t2.id, "atlas").unwrap();

        assert_eq!(queue.pending_count("atlas").unwrap(), 2);

        queue.claim("atlas").unwrap();
        assert_eq!(queue.pending_count("atlas").unwrap(), 1);
    }

    #[test]
    fn coalesces_messages_into_one_queued_continuation() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Conversation".into(),
                description: None,
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: None,
            })
            .unwrap();

        let first = queue.enqueue(&task.id, "atlas").unwrap();
        assert!(queue
            .enqueue_continuation(&task.id, "atlas")
            .unwrap()
            .is_none());
        let running = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(running.id, first.id);

        let conversation = crate::tasks::conversation::TaskConversation::new(db.clone());
        let first_message = conversation
            .add_message(&task.id, "user", "First follow-up")
            .unwrap();
        let continuation = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                first_message.id,
                &first_message.timestamp,
            )
            .unwrap()
            .unwrap();
        assert_ne!(continuation.id, first.id);
        assert!(queue.has_queued_for_task(&task.id).unwrap());
        let second_message = conversation
            .add_message(&task.id, "user", "More context")
            .unwrap();
        assert!(queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                second_message.id,
                &second_message.timestamp,
            )
            .unwrap()
            .is_none());
        assert_eq!(queue.pending_count("atlas").unwrap(), 1);
        let attempt = SessionManager::new(db)
            .get_attempt(continuation.attempt_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(attempt.trigger_message_id, Some(second_message.id));
        assert_eq!(
            attempt.response_queued_at.as_deref(),
            Some(second_message.timestamp.as_str())
        );
    }

    #[test]
    fn adopts_waiting_workflow_continuation_when_task_is_in_progress_on_sibling_thread() {
        let (db, queue) = setup();
        let board = TaskBoard::new(db.clone());
        let threads = crate::tasks::threads::TaskThreadManager::new(db.clone());
        let sessions = SessionManager::new(db.clone());
        let conversation = crate::tasks::conversation::TaskConversation::new(db.clone());

        let task = board
            .create(&CreateTask {
                title: "Multi-thread workflow question".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let main_thread_id = threads.resolve_default_thread_id(&task.id).unwrap();
        let secondary = threads
            .create(
                &task.id,
                &crate::tasks::threads::CreateTaskThread {
                    title: Some("Side investigation".into()),
                    agent_id: Some("atlas".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Main's workflow continuation asked a question (`waiting_for_input`),
        // while a sibling thread keeps the task itself `in_progress`.
        sessions.ensure("atlas", None).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO workflows (id, name, yaml_content)
                 VALUES ('wf-1', 'Test WF', 'name: Test WF')",
                [],
            )?;
            conn.execute(
                "INSERT INTO workflow_instances (id, workflow_id, status)
                 VALUES ('inst-1', 'wf-1', 'running')",
                [],
            )?;
            conn.execute(
                "INSERT INTO work_attempts
                    (id, session_id, task_id, thread_id, runner, status, result)
                 VALUES ('question-attempt', 'atlas', ?1, ?2, 'codex', 'completed',
                         'Which option do you prefer?')",
                rusqlite::params![task.id, main_thread_id],
            )?;
            conn.execute(
                "INSERT INTO workflow_step_executions
                    (id, instance_id, flow_name, step_id, task_id, thread_id, status,
                     continuation_attempt_id, started_at)
                 VALUES ('exec-1', 'inst-1', 'main', 'step-1', ?1, ?2, 'running',
                         'question-attempt', CURRENT_TIMESTAMP)",
                rusqlite::params![task.id, main_thread_id],
            )?;
            conn.execute(
                "UPDATE task_threads SET status = 'waiting_for_input' WHERE id = ?1",
                [&main_thread_id],
            )?;
            conn.execute(
                "UPDATE task_threads SET status = 'in_progress' WHERE id = ?1",
                [&secondary.id],
            )?;
            conn.execute(
                "UPDATE tasks SET status = 'in_progress' WHERE id = ?1",
                [&task.id],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();

        let reply = conversation
            .add_message_for_thread(&task.id, &main_thread_id, "user", "Use option A")
            .unwrap();
        let queued = queue
            .enqueue_continuation_for_thread_message(
                &task.id,
                &main_thread_id,
                "atlas",
                reply.id,
                &reply.timestamp,
            )
            .unwrap()
            .unwrap();
        let adopted: Option<String> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT continuation_attempt_id FROM workflow_step_executions WHERE id = 'exec-1'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(adopted, queued.attempt_id);
    }
}
