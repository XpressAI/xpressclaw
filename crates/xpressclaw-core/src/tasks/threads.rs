//! First-class Task Threads (ADR-050).
//!
//! A Task represents one durable Work Item on the board; a TaskThread represents
//! one ACP execution conversation inside that Task (with its own agent, runner,
//! native ACP session, messages, work attempts, and optional model overrides).

use std::sync::Arc;

use chrono::Utc;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::db::Database;
use crate::error::{Error, Result};
use crate::projects::ensure_project_accepts_work;
use crate::tasks::queue::TaskQueue;

pub const THREAD_KIND_MAIN: &str = "main";
pub const THREAD_KIND_THREAD: &str = "thread";
pub const THREAD_KIND_FORK: &str = "fork";
pub const THREAD_KIND_WORKFLOW_STEP: &str = "workflow_step";

pub(crate) const VALID_THREAD_KINDS: &[&str] = &[
    THREAD_KIND_MAIN,
    THREAD_KIND_THREAD,
    THREAD_KIND_FORK,
    THREAD_KIND_WORKFLOW_STEP,
];

pub(crate) const VALID_THREAD_STATUSES: &[&str] = &[
    "idle",
    "queued",
    "in_progress",
    "waiting_for_input",
    "blocked",
    "completed",
    "cancelled",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskThread {
    pub id: String,
    pub task_id: String,
    pub title: String,
    pub kind: String,
    pub agent_id: Option<String>,
    pub status: String,
    pub fork_source_thread_id: Option<String>,
    pub workflow_step_execution_id: Option<String>,
    pub session_config: Option<Value>,
    pub context: Option<Value>,
    pub active_attempt_id: Option<String>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateTaskThread {
    pub title: Option<String>,
    pub kind: Option<String>,
    pub agent_id: Option<String>,
    pub fork_source_thread_id: Option<String>,
    pub workflow_step_execution_id: Option<String>,
    pub session_config: Option<Value>,
    pub context: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateTaskThread {
    pub title: Option<String>,
    pub status: Option<String>,
    pub agent_id: Option<String>,
    pub session_config: Option<Value>,
    pub context: Option<Value>,
}

pub struct TaskThreadManager {
    db: Arc<Database>,
}

impl TaskThreadManager {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Ensure `task_id` has a default `main` thread row (returning its ID).
    /// Existing rows created via `TaskBoard::create` or Migration V60 already
    /// have one; this helper also heals rows inserted directly in tests.
    pub(crate) fn ensure_default_thread_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
    ) -> Result<String> {
        struct TaskSeedRow {
            default_thread_id: Option<String>,
            agent_id: Option<String>,
            status: String,
            active_attempt_id: Option<String>,
            created_at: String,
            updated_at: String,
            completed_at: Option<String>,
        }
        let task_row = tx
            .query_row(
                "SELECT default_thread_id, agent_id, status, active_attempt_id,
                        created_at, updated_at, completed_at
                 FROM tasks WHERE id = ?1",
                [task_id],
                |row| {
                    Ok(TaskSeedRow {
                        default_thread_id: row.get(0)?,
                        agent_id: row.get(1)?,
                        status: row.get(2)?,
                        active_attempt_id: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                        completed_at: row.get(6)?,
                    })
                },
            )
            .optional()?;

        let Some(TaskSeedRow {
            default_thread_id,
            agent_id,
            status,
            active_attempt_id,
            created_at,
            updated_at,
            completed_at,
        }) = task_row
        else {
            return Err(Error::TaskNotFound {
                id: task_id.to_string(),
            });
        };

        if let Some(existing_id) = default_thread_id.as_deref() {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1 AND task_id = ?2)",
                rusqlite::params![existing_id, task_id],
                |row| row.get(0),
            )?;
            if exists {
                return Ok(existing_id.to_string());
            }
        }

        let thread_status = if status == "pending" {
            "idle"
        } else {
            status.as_str()
        };
        tx.execute(
            "INSERT OR IGNORE INTO task_threads (
                 id, task_id, title, kind, agent_id, status, active_attempt_id,
                 sort_order, created_at, updated_at, completed_at
             ) VALUES (?1, ?2, 'Main', 'main', ?3, ?4, ?5, 0, ?6, ?7, ?8)",
            rusqlite::params![
                task_id,
                task_id,
                agent_id,
                thread_status,
                active_attempt_id,
                created_at,
                updated_at,
                completed_at,
            ],
        )?;
        tx.execute(
            "UPDATE tasks SET default_thread_id = ?1 WHERE id = ?2 AND default_thread_id IS NULL",
            rusqlite::params![task_id, task_id],
        )?;
        Ok(task_id.to_string())
    }

    /// Resolve an optional requested `thread_id` for `task_id`, validating
    /// ownership when explicit or falling back to `default_thread_id`.
    pub(crate) fn resolve_thread_id_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        requested_thread_id: Option<&str>,
    ) -> Result<String> {
        let Some(thread_id) = requested_thread_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Self::ensure_default_thread_in_transaction(tx, task_id);
        };
        if thread_id == task_id {
            return Self::ensure_default_thread_in_transaction(tx, task_id);
        }
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1 AND task_id = ?2)",
            rusqlite::params![thread_id, task_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(Error::TaskNotFound {
                id: format!("{task_id}/threads/{thread_id}"),
            });
        }
        Ok(thread_id.to_string())
    }

    /// Resolve a `thread_id` on a read connection without requiring a write tx.
    pub(crate) fn resolve_thread_id_read(
        conn: &rusqlite::Connection,
        task_id: &str,
        requested_thread_id: Option<&str>,
    ) -> Result<String> {
        if let Some(thread_id) = requested_thread_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1 AND task_id = ?2)",
                rusqlite::params![thread_id, task_id],
                |row| row.get(0),
            )?;
            if exists {
                return Ok(thread_id.to_string());
            }
            if thread_id == task_id {
                let task_exists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1)",
                    [task_id],
                    |row| row.get(0),
                )?;
                if task_exists {
                    return Ok(task_id.to_string());
                }
            }
            return Err(Error::TaskNotFound {
                id: format!("{task_id}/threads/{thread_id}"),
            });
        }

        let default_id: Option<Option<String>> = conn
            .query_row(
                "SELECT default_thread_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?;
        match default_id {
            None => Err(Error::TaskNotFound {
                id: task_id.to_string(),
            }),
            Some(Some(id)) => Ok(id),
            Some(None) => Ok(task_id.to_string()),
        }
    }

    pub fn resolve_default_thread_id(&self, task_id: &str) -> Result<String> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let id = Self::ensure_default_thread_in_transaction(&tx, task_id)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn list(&self, task_id: &str) -> Result<Vec<TaskThread>> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let _ = Self::ensure_default_thread_in_transaction(&tx, task_id)?;
        let threads = {
            let mut stmt = tx.prepare(
                "SELECT id, task_id, title, kind, agent_id, status,
                        fork_source_thread_id, workflow_step_execution_id,
                        session_config, context, active_attempt_id, sort_order,
                        created_at, updated_at, completed_at
                 FROM task_threads
                 WHERE task_id = ?1
                 ORDER BY sort_order ASC, created_at ASC, rowid ASC",
            )?;
            let rows = stmt
                .query_map([task_id], row_to_thread)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        tx.commit()?;
        Ok(threads)
    }

    pub fn get(&self, thread_id: &str) -> Result<TaskThread> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, task_id, title, kind, agent_id, status,
                        fork_source_thread_id, workflow_step_execution_id,
                        session_config, context, active_attempt_id, sort_order,
                        created_at, updated_at, completed_at
                 FROM task_threads WHERE id = ?1",
                [thread_id],
                row_to_thread,
            )
            .optional()?
            .ok_or_else(|| Error::TaskNotFound {
                id: thread_id.to_string(),
            })
        })
    }

    pub fn get_for_task(&self, task_id: &str, thread_id: &str) -> Result<TaskThread> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let resolved = Self::resolve_thread_id_in_transaction(&tx, task_id, Some(thread_id))?;
        let thread = tx
            .query_row(
                "SELECT id, task_id, title, kind, agent_id, status,
                        fork_source_thread_id, workflow_step_execution_id,
                        session_config, context, active_attempt_id, sort_order,
                        created_at, updated_at, completed_at
                 FROM task_threads WHERE id = ?1 AND task_id = ?2",
                rusqlite::params![resolved, task_id],
                row_to_thread,
            )
            .optional()?
            .ok_or_else(|| Error::TaskNotFound {
                id: format!("{task_id}/threads/{thread_id}"),
            })?;
        tx.commit()?;
        Ok(thread)
    }

    pub fn create(&self, task_id: &str, req: &CreateTaskThread) -> Result<TaskThread> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let thread = Self::create_in_transaction(&tx, task_id, req)?;
        tx.commit()?;
        Ok(thread)
    }

    pub(crate) fn create_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        req: &CreateTaskThread,
    ) -> Result<TaskThread> {
        TaskQueue::ensure_locally_scheduled(tx, task_id)?;
        let _ = Self::ensure_default_thread_in_transaction(tx, task_id)?;

        let (task_project_id, task_agent_id): (Option<String>, Option<String>) = tx
            .query_row(
                "SELECT project_id, agent_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| Error::TaskNotFound {
                id: task_id.to_string(),
            })?;

        if let Some(project_id) = task_project_id.as_deref() {
            ensure_project_accepts_work(tx, project_id)?;
        }

        let kind = req
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(THREAD_KIND_THREAD);
        if kind == THREAD_KIND_MAIN || !VALID_THREAD_KINDS.contains(&kind) {
            return Err(Error::Task(format!("invalid thread kind: {kind}")));
        }

        let agent_id = req
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or(task_agent_id);

        if let Some(agent_id) = agent_id.as_deref() {
            if kind != THREAD_KIND_WORKFLOW_STEP {
                super::board::ensure_task_agent_project(tx, task_id, agent_id)?;
            } else {
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1)",
                    [agent_id],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Err(Error::AgentNotFound {
                        name: agent_id.to_string(),
                    });
                }
            }
        }

        if let Some(source_id) = req
            .fork_source_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let source_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1 AND task_id = ?2)",
                rusqlite::params![source_id, task_id],
                |row| row.get(0),
            )?;
            if !source_exists {
                return Err(Error::TaskNotFound {
                    id: format!("{task_id}/threads/{source_id}"),
                });
            }
        }

        if req
            .title
            .as_deref()
            .is_some_and(|title| title.trim().len() > 500)
        {
            return Err(Error::Task("Thread title exceeds 500 bytes".into()));
        }
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM task_threads WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )?;

        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Thread {}", next_order + 1));

        let id = Uuid::new_v4().to_string();
        let now = Utc::now()
            .naive_utc()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let session_config_json = req
            .session_config
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let context_json = req
            .context
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        tx.execute(
            "INSERT INTO task_threads (
                 id, task_id, title, kind, agent_id, status,
                 fork_source_thread_id, workflow_step_execution_id,
                 session_config, context, sort_order, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle', ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            rusqlite::params![
                id,
                task_id,
                title,
                kind,
                agent_id,
                req.fork_source_thread_id,
                req.workflow_step_execution_id,
                session_config_json,
                context_json,
                next_order,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![now, task_id],
        )?;

        tx.query_row(
            "SELECT id, task_id, title, kind, agent_id, status,
                    fork_source_thread_id, workflow_step_execution_id,
                    session_config, context, active_attempt_id, sort_order,
                    created_at, updated_at, completed_at
             FROM task_threads WHERE id = ?1",
            [&id],
            row_to_thread,
        )
        .map_err(Error::from)
    }

    pub fn update(
        &self,
        task_id: &str,
        thread_id: &str,
        req: &UpdateTaskThread,
    ) -> Result<TaskThread> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        TaskQueue::ensure_locally_scheduled(&tx, task_id)?;
        let resolved_id = Self::resolve_thread_id_in_transaction(&tx, task_id, Some(thread_id))?;

        let (task_project_id, default_thread_id): (Option<String>, Option<String>) = tx.query_row(
            "SELECT project_id, default_thread_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        if let Some(status) = req.status.as_deref() {
            if !VALID_THREAD_STATUSES.contains(&status) {
                return Err(Error::Task(format!("invalid thread status: {status}")));
            }
        }

        if let Some(agent_id) = req
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if let Some(project_id) = task_project_id.as_deref() {
                ensure_project_accepts_work(&tx, project_id)?;
            }
            super::board::ensure_task_agent_project(&tx, task_id, agent_id)?;
        }

        let now = Utc::now()
            .naive_utc()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();

        if let Some(title) = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if title.len() > 500 {
                return Err(Error::Task("Thread title exceeds 500 bytes".into()));
            }
            tx.execute(
                "UPDATE task_threads SET title = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![title, now, resolved_id],
            )?;
        }
        if let Some(status) = req.status.as_deref() {
            if matches!(status, "completed" | "cancelled") {
                let has_active_work: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM task_queue
                        WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                          AND status IN ('queued', 'running')
                     ) OR EXISTS(
                        SELECT 1 FROM work_attempts
                        WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                          AND status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')
                     )",
                    rusqlite::params![task_id, resolved_id],
                    |row| row.get(0),
                )?;
                if has_active_work {
                    return Err(Error::Task(format!(
                        "cannot mark thread as '{status}' while work is active; stop or wait for the active turn first"
                    )));
                }
                if status == "completed" {
                    let has_active_pull_request: bool = tx.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM task_pull_requests
                            WHERE task_id = ?1
                              AND COALESCE(thread_id, task_id) = ?2
                              AND status IN ('waiting', 'attention')
                         )",
                        rusqlite::params![task_id, resolved_id],
                        |row| row.get(0),
                    )?;
                    if has_active_pull_request {
                        return Err(Error::Task(
                            "cannot mark thread as 'completed' while pull-request review monitoring is active"
                                .into(),
                        ));
                    }
                } else if status == "cancelled" {
                    // Delete pre-publication sentinels owned by this thread so
                    // cancelled gates cannot permanently block future PRs, and
                    // retire any active PR review monitor atomically so
                    // cancelling a secondary thread never transfers its PR
                    // feedback onto Main.
                    tx.execute(
                        "DELETE FROM task_pull_requests
                         WHERE task_id = ?1
                           AND COALESCE(thread_id, task_id) = ?2
                           AND number = 0",
                        rusqlite::params![task_id, resolved_id],
                    )?;
                    tx.execute(
                        "UPDATE task_pull_requests
                         SET status = 'cancelled',
                             next_poll_at = NULL,
                             last_checked_at = ?1,
                             last_error = NULL
                         WHERE task_id = ?2
                           AND COALESCE(thread_id, task_id) = ?3
                           AND status IN ('waiting', 'attention')",
                        rusqlite::params![Utc::now().to_rfc3339(), task_id, resolved_id],
                    )?;
                }
            }
            tx.execute(
                "UPDATE task_threads
                 SET status = ?1,
                     completed_at = CASE WHEN ?1 = 'completed' THEN ?2 ELSE NULL END,
                     active_attempt_id = CASE WHEN ?1 IN ('completed', 'cancelled') THEN NULL ELSE active_attempt_id END,
                     updated_at = ?2
                 WHERE id = ?3",
                rusqlite::params![status, now, resolved_id],
            )?;
        }
        if let Some(agent_id) = req.agent_id.as_deref() {
            let trimmed = agent_id.trim();
            let agent_val = (!trimmed.is_empty()).then_some(trimmed);
            let current_agent_id: Option<String> = tx.query_row(
                "SELECT agent_id FROM task_threads WHERE id = ?1",
                [&resolved_id],
                |row| row.get(0),
            )?;
            if current_agent_id.as_deref() != agent_val {
                let has_active_work: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM task_queue
                        WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                          AND status IN ('queued', 'running')
                     ) OR EXISTS(
                        SELECT 1 FROM work_attempts
                        WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                          AND status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')
                     )",
                    rusqlite::params![task_id, resolved_id],
                    |row| row.get(0),
                )?;
                if has_active_work {
                    return Err(Error::Task(
                        "cannot reassign thread while work is active; stop or wait for the active turn first"
                            .into(),
                    ));
                }
                let has_active_pull_request: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM task_pull_requests
                        WHERE task_id = ?1
                          AND COALESCE(thread_id, task_id) = ?2
                          AND status IN ('waiting', 'attention')
                     )",
                    rusqlite::params![task_id, resolved_id],
                    |row| row.get(0),
                )?;
                if has_active_pull_request {
                    return Err(Error::Task(
                        "cannot change or clear thread assignment while pull-request review monitoring is active"
                            .into(),
                    ));
                }
            }
            tx.execute(
                "UPDATE task_threads SET agent_id = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![agent_val, now, resolved_id],
            )?;
            if default_thread_id.as_deref() == Some(resolved_id.as_str()) {
                tx.execute(
                    "UPDATE tasks SET agent_id = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![agent_val, now, task_id],
                )?;
            }
        }
        if let Some(session_config) = req.session_config.as_ref() {
            let encoded = serde_json::to_string(session_config)?;
            tx.execute(
                "UPDATE task_threads SET session_config = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![encoded, now, resolved_id],
            )?;
        }
        if let Some(context) = req.context.as_ref() {
            let encoded = serde_json::to_string(context)?;
            tx.execute(
                "UPDATE task_threads SET context = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![encoded, now, resolved_id],
            )?;
        }

        if req.status.is_some() {
            super::board::TaskBoard::refresh_execution_status_on_conn(
                &tx,
                task_id,
                super::board::TaskStatus::Pending,
            )?;
        }
        let updated = tx.query_row(
            "SELECT id, task_id, title, kind, agent_id, status,
                    fork_source_thread_id, workflow_step_execution_id,
                    session_config, context, active_attempt_id, sort_order,
                    created_at, updated_at, completed_at
             FROM task_threads WHERE id = ?1",
            [&resolved_id],
            row_to_thread,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    /// An ACP turn can finish by asking a question. The attempt is terminal
    /// while its thread still needs input. Check under the same writer lock
    /// as the action that would close the conversation.
    pub(crate) fn has_pending_input(
        conn: &rusqlite::Connection,
        task_id: &str,
        except_thread: Option<&str>,
    ) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_threads
             WHERE task_id = ?1 AND status = 'waiting_for_input' AND id IS NOT ?2)",
            rusqlite::params![task_id, except_thread],
            |row| row.get(0),
        )?)
    }

    /// Close all non-terminal threads under `task_id` when a user marks the
    /// parent Task completed or cancelled, ensuring no dangling blocked or
    /// needs-attention threads remain.
    pub(crate) fn close_open_threads_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        terminal_status: &str,
        now: &str,
    ) -> Result<()> {
        tx.execute(
            "UPDATE task_threads
             SET status = ?1,
                 active_attempt_id = NULL,
                 completed_at = CASE WHEN ?1 = 'completed' THEN COALESCE(completed_at, ?2) ELSE completed_at END,
                 updated_at = ?2
             WHERE task_id = ?3 AND status NOT IN ('completed', 'cancelled')",
            rusqlite::params![terminal_status, now, task_id],
        )?;
        Ok(())
    }

    /// Update a thread's durable status to reflect a work-attempt lifecycle
    /// transition, preserving any remaining queued/active successor attempt on
    /// that thread when an older attempt retires.
    pub(crate) fn sync_thread_status_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        thread_id: &str,
        attempt_status: &str,
        attempt_id: Option<&str>,
    ) -> Result<()> {
        Self::sync_thread_status_on_conn(tx, thread_id, attempt_status, attempt_id)
    }

    pub(crate) fn sync_thread_status_on_conn(
        conn: &rusqlite::Connection,
        thread_id: &str,
        attempt_status: &str,
        attempt_id: Option<&str>,
    ) -> Result<()> {
        let is_terminal = matches!(
            attempt_status,
            "completed" | "interrupted" | "failed" | "cancelled"
        );
        if is_terminal || attempt_status == "queued" {
            // Keep the running turn visible while its successor is queued.
            let remaining_attempt: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM work_attempts
                     WHERE COALESCE(thread_id, task_id) = ?1
                       AND id != COALESCE(?2, '')
                       AND status IN ('running', 'preparing', 'review', 'waiting_for_input', 'queued')
                     ORDER BY CASE status
                                  WHEN 'running' THEN 0
                                  WHEN 'preparing' THEN 1
                                  WHEN 'review' THEN 2
                                  WHEN 'waiting_for_input' THEN 3
                                  WHEN 'queued' THEN 4
                                  ELSE 5
                              END,
                              created_at DESC,
                              id DESC
                     LIMIT 1",
                    rusqlite::params![thread_id, attempt_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((next_attempt_id, next_status)) = remaining_attempt {
                let mapped = match next_status.as_str() {
                    "queued" => "queued",
                    "preparing" | "running" | "review" => "in_progress",
                    "waiting_for_input" => "waiting_for_input",
                    _ => "in_progress",
                };
                conn.execute(
                    "UPDATE task_threads
                     SET status = ?1,
                         active_attempt_id = ?2, completed_at = NULL,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?3",
                    rusqlite::params![mapped, next_attempt_id, thread_id],
                )?;
                return Ok(());
            }
            if is_terminal {
                let remaining_queued: Option<(String, Option<String>)> = conn
                    .query_row(
                        "SELECT status, attempt_id FROM task_queue
                     WHERE COALESCE(thread_id, task_id) = ?1
                       AND status IN ('running', 'queued')
                       AND COALESCE(attempt_id, '') != COALESCE(?2, '')
                     ORDER BY CASE status WHEN 'running' THEN 0 ELSE 1 END, id DESC
                     LIMIT 1",
                        rusqlite::params![thread_id, attempt_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((queue_status, queue_attempt_id)) = remaining_queued {
                    let mapped = if queue_status == "running" {
                        "in_progress"
                    } else {
                        "queued"
                    };
                    conn.execute(
                        "UPDATE task_threads
                     SET status = ?1,
                         active_attempt_id = ?2,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?3",
                        rusqlite::params![mapped, queue_attempt_id, thread_id],
                    )?;
                    return Ok(());
                }
            }
        }
        let active_pr_status: Option<String> = if attempt_status == "cancelled" {
            conn.query_row(
                "SELECT CASE
                            WHEN EXISTS(
                                SELECT 1 FROM task_pull_requests pr
                                JOIN tasks t ON t.id = pr.task_id
                                WHERE COALESCE(pr.thread_id, t.default_thread_id, pr.task_id) = ?1
                                  AND pr.status = 'attention'
                            ) THEN 'waiting_for_input'
                            WHEN EXISTS(
                                SELECT 1 FROM task_pull_requests pr
                                JOIN tasks t ON t.id = pr.task_id
                                WHERE COALESCE(pr.thread_id, t.default_thread_id, pr.task_id) = ?1
                                  AND pr.number > 0
                                  AND pr.status = 'waiting'
                            ) THEN 'idle'
                            ELSE NULL
                        END",
                [thread_id],
                |row| row.get(0),
            )?
        } else {
            None
        };
        let thread_status = match attempt_status {
            "queued" => "queued",
            "preparing" | "running" | "review" => "in_progress",
            "waiting_for_input" => "waiting_for_input",
            "failed" => "blocked",
            "cancelled" => active_pr_status.as_deref().unwrap_or("cancelled"),
            "completed" | "interrupted" => "idle",
            _ => return Ok(()),
        };
        let active_attempt = (!is_terminal).then_some(attempt_id).flatten();
        conn.execute(
            "UPDATE task_threads
             SET status = CASE
                     WHEN status IN ('completed', 'cancelled')
                          AND ?1 IN ('idle', 'waiting_for_input') THEN status
                     ELSE ?1
                 END,
                 active_attempt_id = ?2,
                 completed_at = CASE WHEN ?2 IS NOT NULL THEN NULL ELSE completed_at END,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            rusqlite::params![thread_status, active_attempt, thread_id],
        )?;
        Ok(())
    }

    /// Batch-query `(total_threads, active_threads)` per task ID for board/list
    /// summaries in a single SQL query (ADR-050).
    pub fn summarize_counts(
        &self,
        task_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (i64, i64)>> {
        if task_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = std::iter::repeat_n("?", task_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT task_id,
                    COUNT(*) AS thread_count,
                    SUM(CASE WHEN status IN ('queued', 'in_progress', 'waiting_for_input') THEN 1 ELSE 0 END) AS active_count
             FROM task_threads
             WHERE task_id IN ({placeholders})
             GROUP BY task_id"
        );
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = task_ids
                .iter()
                .map(|id| id as &dyn rusqlite::ToSql)
                .collect();
            let rows = stmt.query_map(params.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
                ))
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }
}

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskThread> {
    let session_config_raw: Option<String> = row.get(8)?;
    let context_raw: Option<String> = row.get(9)?;
    Ok(TaskThread {
        id: row.get(0)?,
        task_id: row.get(1)?,
        title: row.get(2)?,
        kind: row.get(3)?,
        agent_id: row.get(4)?,
        status: row.get(5)?,
        fork_source_thread_id: row.get(6)?,
        workflow_step_execution_id: row.get(7)?,
        session_config: session_config_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        context: context_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        active_attempt_id: row.get(10)?,
        sort_order: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        completed_at: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::board::{CreateTask, TaskBoard};

    fn setup_db() -> Arc<Database> {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO projects (id, name) VALUES ('proj-1', 'Core'), ('proj-2', 'Other')",
                [],
            )?;
            conn.execute(
                "INSERT INTO agents (id, name, backend, config, project_id)
                 VALUES ('planner', 'Planner', 'native', '{}', 'proj-1'),
                        ('coder', 'Coder', 'native', '{}', 'proj-1'),
                        ('other', 'Other', 'native', '{}', 'proj-2')",
                [],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        db
    }

    #[test]
    fn task_creation_auto_creates_default_main_thread_and_supports_multi_agent_threads() {
        let db = setup_db();
        let board = TaskBoard::new(db.clone());
        let threads = TaskThreadManager::new(db.clone());

        let task = board
            .create(&CreateTask {
                title: "Multi-thread design".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(task.default_thread_id.as_deref(), Some(task.id.as_str()));

        let listed = threads.list(&task.id).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, task.id);
        assert_eq!(listed[0].title, "Main");
        assert_eq!(listed[0].kind, THREAD_KIND_MAIN);
        assert_eq!(listed[0].agent_id.as_deref(), Some("planner"));

        // Add an Implementer thread targeting a different agent in the same project.
        let impl_thread = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Implement".into()),
                    agent_id: Some("coder".into()),
                    session_config: Some(serde_json::json!({ "model": "opus-5.6" })),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(impl_thread.title, "Implement");
        assert_eq!(impl_thread.kind, THREAD_KIND_THREAD);
        assert_eq!(impl_thread.agent_id.as_deref(), Some("coder"));
        assert_eq!(impl_thread.sort_order, 1);

        // Reject an agent from another project.
        assert!(threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Cross-project".into()),
                    agent_id: Some("other".into()),
                    ..Default::default()
                },
            )
            .is_err());

        assert_eq!(threads.list(&task.id).unwrap().len(), 2);
    }

    #[test]
    fn retiring_the_only_waiting_thread_clears_attention_and_failed_retry_stays_atomic() {
        let db = setup_db();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Question".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        let threads = TaskThreadManager::new(db.clone());
        let branch = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let set_status = |status: &str| {
            threads
                .update(
                    &task.id,
                    &branch.id,
                    &UpdateTaskThread {
                        status: Some(status.into()),
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        set_status("waiting_for_input");
        assert_eq!(board.list_attention(Some("coder")).unwrap().len(), 1);
        assert!(board.list_attention(Some("planner")).unwrap().is_empty());
        set_status("cancelled");
        assert!(board.list_attention(None).unwrap().is_empty());
        let previous = board.get(&task.id).unwrap();
        let queue = TaskQueue::new(db);
        assert!(queue
            .ensure_enqueued_for_thread(&task.id, Some(&branch.id), "coder")
            .is_err());
        assert_eq!(previous.revision, board.get(&task.id).unwrap().revision);
        assert!(!queue.has_queued_for_task(&task.id).unwrap());
    }

    #[test]
    fn thread_guidance_preserves_current_attempt_and_uses_the_matching_message() {
        use crate::tasks::conversation::TaskConversation;
        let db = setup_db();
        let board = TaskBoard::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Parallel work".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        let threads = TaskThreadManager::new(db.clone());
        let thread = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        let chat = TaskConversation::new(db.clone());
        queue
            .enqueue_for_thread(&task.id, &thread.id, "coder")
            .unwrap();
        let active = queue.claim("coder").unwrap().unwrap();
        let (_, next) = chat
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &task.id,
                Some(&thread.id),
                Some("coder"),
                "next",
                &[],
            )
            .unwrap();
        let current = threads.get(&thread.id).unwrap();
        assert_eq!(current.status, "in_progress");
        assert_eq!(current.active_attempt_id, active.attempt_id);
        assert!(!queue.has_queued_for_thread(&task.id, None).unwrap());
        let unrelated = chat.add_message(&task.id, "user", "planner only").unwrap();
        assert!(queue
            .enqueue_continuation_for_thread_message(
                &task.id,
                &thread.id,
                "coder",
                unrelated.id,
                &unrelated.timestamp
            )
            .is_err());
        let sessions = crate::sessions::SessionManager::new(db.clone());
        sessions
            .transition_attempt(
                active.attempt_id.as_deref().unwrap(),
                "interrupted",
                "Stopped",
                None,
                None,
            )
            .unwrap();
        queue.complete(active.id, "Stopped").unwrap();
        assert_eq!(
            threads.get(&thread.id).unwrap().active_attempt_id,
            next.unwrap().attempt_id
        );
        sessions
            .cancel_task_attempts(&task.id, "Cancelled")
            .unwrap();
        board
            .refresh_execution_status(&task.id, crate::tasks::board::TaskStatus::Pending)
            .unwrap();
        assert_eq!(
            board.get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Cancelled
        );
    }

    #[test]
    fn cancelling_attempt_preserves_thread_owning_active_pr_monitor() {
        let db = setup_db();
        let board = TaskBoard::new(db.clone());
        let threads = TaskThreadManager::new(db.clone());
        let sessions = crate::sessions::SessionManager::new(db.clone());
        let queue = crate::tasks::queue::TaskQueue::new(db.clone());

        let task = board
            .create(&CreateTask {
                title: "Secondary thread PR task".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        let secondary = threads
            .create(
                &task.id,
                &CreateTaskThread {
                    title: Some("Implementation".into()),
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let queued = queue
            .enqueue_for_thread(&task.id, &secondary.id, "coder")
            .unwrap();
        let claimed = queue.claim("coder").unwrap().unwrap();
        assert_eq!(claimed.id, queued.id);
        let attempt_id = claimed.attempt_id.unwrap();

        // Register an active PR monitor owned by the secondary thread.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO task_pull_requests
                    (task_id, agent_id, thread_id, owner, repo, number, url, status,
                     started_at, expires_at, next_poll_at, poll_interval_seconds)
                 VALUES (?1, 'coder', ?2, 'XpressAI', 'xpressclaw', 42,
                         'https://github.com/XpressAI/xpressclaw/pull/42', 'waiting',
                         CURRENT_TIMESTAMP, datetime('now', '+1 day'), CURRENT_TIMESTAMP, 60)",
                rusqlite::params![task.id, secondary.id],
            )
        })
        .unwrap();

        // Cancelling only the live attempt must keep the secondary thread open
        // so its PR monitor remains owned by `coder` rather than drifting to Main.
        sessions
            .transition_attempt(
                &attempt_id,
                "cancelled",
                "Work cancelled by user",
                None,
                None,
            )
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'failed' WHERE id = ?1",
                [claimed.id],
            )
        })
        .unwrap();

        let reloaded = threads.get(&secondary.id).unwrap();
        assert_eq!(reloaded.status, "idle");
        assert_eq!(reloaded.active_attempt_id, None);

        let reviews = crate::workers::github_review::GithubReviewManager::new(db.clone());
        assert_eq!(
            reviews.gate(&task.id).unwrap(),
            crate::workers::github_review::GithubReviewGate::Waiting
        );
        let (pr_agent, pr_thread, pr_status): (String, Option<String>, String) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT agent_id, thread_id, status FROM task_pull_requests
                     WHERE task_id = ?1 AND number = 42",
                    [&task.id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap();
        assert_eq!(pr_agent, "coder");
        assert_eq!(pr_thread.as_deref(), Some(secondary.id.as_str()));
        assert_eq!(pr_status, "waiting");

        // When the owned PR requires user attention, cancelling a follow-up
        // attempt preserves the thread in `waiting_for_input`.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_pull_requests SET status = 'attention'
                 WHERE task_id = ?1 AND number = 42",
                [&task.id],
            )
        })
        .unwrap();
        let queued2 = queue
            .enqueue_for_thread(&task.id, &secondary.id, "coder")
            .unwrap();
        let claimed2 = queue.claim("coder").unwrap().unwrap();
        assert_eq!(claimed2.id, queued2.id);
        sessions
            .transition_attempt(
                claimed2.attempt_id.as_deref().unwrap(),
                "cancelled",
                "Work cancelled by user",
                None,
                None,
            )
            .unwrap();
        let reloaded_attention = threads.get(&secondary.id).unwrap();
        assert_eq!(reloaded_attention.status, "waiting_for_input");
        assert_eq!(reloaded_attention.active_attempt_id, None);
    }
}
