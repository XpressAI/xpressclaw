//! Event-driven logical sessions and their isolated native work attempts.
//!
//! A session is the durable task context for one Agent. Native harnesses own
//! their instructions and subagents; every invocation is represented by a work
//! attempt that contributes structured events and artifacts to the timeline.

use std::sync::Arc;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::Database;
use crate::error::{Error, Result};
use crate::projects::ensure_project_accepts_work;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalSession {
    pub id: String,
    pub agent_id: String,
    pub title: Option<String>,
    pub status: String,
    pub latest_summary: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkAttempt {
    pub id: String,
    pub session_id: String,
    pub task_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub queue_id: Option<i64>,
    pub kind: String,
    pub runner: String,
    pub status: String,
    pub prompt: String,
    pub native_session_id: Option<String>,
    pub container_id: Option<String>,
    pub result: Option<String>,
    pub error_message: Option<String>,
    /// Acknowledged notices remain dismissed independently of browser storage.
    #[serde(default)]
    pub error_dismissed_at: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub context_used: Option<i64>,
    pub context_size: Option<i64>,
    /// User message that triggered this response cycle, when applicable.
    pub trigger_message_id: Option<i64>,
    /// UTC timestamp at which this response cycle entered the queue.
    pub response_queued_at: Option<String>,
    /// UTC timestamp at which the agent began the active response phase.
    pub response_started_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEvent {
    pub id: i64,
    pub session_id: String,
    pub attempt_id: Option<String>,
    pub task_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub source_type: String,
    pub source_id: Option<String>,
    pub event_type: String,
    pub summary: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptArtifact {
    pub id: String,
    pub attempt_id: String,
    pub session_id: String,
    pub artifact_type: String,
    pub title: String,
    pub content: Option<String>,
    pub uri: Option<String>,
    pub metadata: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionOverview {
    pub session: LogicalSession,
    pub active_attempts: Vec<WorkAttempt>,
    pub queued_attempts: Vec<WorkAttempt>,
    pub recent_attempts: Vec<WorkAttempt>,
    pub recent_events: Vec<SessionEvent>,
    pub artifacts: Vec<AttemptArtifact>,
    #[serde(default)]
    pub active_task_count: usize,
}

/// Native work history scoped to one task. This is the task page's semantic
/// activity feed: attempts and structured events, never raw terminal output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskActivity {
    pub attempts: Vec<WorkAttempt>,
    pub events: Vec<SessionEvent>,
    pub has_more_before: bool,
    pub has_more_after: bool,
}

#[derive(Debug, Clone)]
pub struct NewEvent<'a> {
    pub attempt_id: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub source_type: &'a str,
    pub source_id: Option<&'a str>,
    pub event_type: &'a str,
    pub summary: &'a str,
    pub payload: Value,
}

pub struct SessionManager {
    db: Arc<Database>,
}

impl SessionManager {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Ensure that the durable Agent task session exists. IDs retain the
    /// legacy registry key shape so existing task and workflow references stay
    /// valid, but titles are always refreshed from the current project path.
    pub fn ensure(&self, session_id: &str, title: Option<&str>) -> Result<LogicalSession> {
        self.db.with_conn(|conn| {
            let project_id = conn
                .query_row(
                    "SELECT project_id FROM agents WHERE id = ?1",
                    [session_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .ok_or_else(|| Error::AgentNotFound {
                    name: session_id.to_string(),
                })?;
            if let Some(project_id) = project_id.as_deref() {
                ensure_project_accepts_work(conn, project_id)?;
            }
            let existing_title = conn
                .query_row(
                    "SELECT title FROM logical_sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;
            if let Some(existing_title) = existing_title {
                if title.is_none() || existing_title.as_deref() == title {
                    return Ok(());
                }
            }

            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let project_id = transaction
                .query_row(
                    "SELECT project_id FROM agents WHERE id = ?1",
                    [session_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .ok_or_else(|| Error::AgentNotFound {
                    name: session_id.to_string(),
                })?;
            if let Some(project_id) = project_id.as_deref() {
                ensure_project_accepts_work(&transaction, project_id)?;
            }
            transaction.execute(
                "INSERT OR IGNORE INTO logical_sessions (id, agent_id, title) VALUES (?1, ?1, ?2)",
                rusqlite::params![session_id, title],
            )?;
            if title.is_some() {
                transaction.execute(
                    "UPDATE logical_sessions SET title = ?1 WHERE id = ?2 AND title IS NOT ?1",
                    rusqlite::params![title, session_id],
                )?;
            }
            transaction.commit()?;
            Ok::<_, Error>(())
        })?;
        self.get(session_id)
    }

    pub fn get(&self, session_id: &str) -> Result<LogicalSession> {
        self.db.with_conn(|conn| {
            let mut session = conn
                .query_row(
                    "SELECT id, agent_id, title, status, latest_summary, created_at, updated_at
                 FROM logical_sessions WHERE id = ?1",
                    [session_id],
                    row_to_session,
                )
                .map_err(|_| Error::AgentNotFound {
                    name: session_id.to_string(),
                })?;
            // Stored status is a cache. Reads must reflect current unresolved
            // work, including tasks cancelled/completed since an earlier failure.
            session.status = self.derive_status_with_conn(conn, session_id)?;
            Ok(session)
        })
    }

    pub fn active_task_count(&self, session_id: &str) -> Result<usize> {
        self.db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM tasks
                 WHERE agent_id = ?1 AND hidden = 0 AND backlog = 0
                   AND status IN ('pending', 'in_progress')",
                [session_id],
                |row| row.get(0),
            )?;
            Ok(count.max(0) as usize)
        })
    }

    pub fn overview_summary(&self, session_id: &str) -> Result<SessionOverview> {
        let session = self.get(session_id)?;
        Ok(SessionOverview {
            active_attempts: self.list_attempts(session_id, Some("running"), 20)?,
            queued_attempts: self.list_attempts(session_id, Some("queued"), 20)?,
            recent_attempts: Vec::new(),
            recent_events: Vec::new(),
            artifacts: Vec::new(),
            active_task_count: self.active_task_count(session_id)?,
            session,
        })
    }

    pub fn overview(&self, session_id: &str) -> Result<SessionOverview> {
        let session = self.get(session_id)?;
        Ok(SessionOverview {
            active_attempts: self.list_attempts(session_id, Some("running"), 20)?,
            queued_attempts: self.list_attempts(session_id, Some("queued"), 20)?,
            recent_attempts: self.list_attempts(session_id, None, 30)?,
            recent_events: self.list_events(session_id, None, 100)?,
            artifacts: self.list_artifacts(session_id, 50)?,
            active_task_count: self.active_task_count(session_id)?,
            session,
        })
    }

    pub fn append_event(&self, session_id: &str, event: NewEvent<'_>) -> Result<SessionEvent> {
        self.append_event_for_thread(session_id, None, event)
    }

    pub fn append_event_for_thread(
        &self,
        session_id: &str,
        explicit_thread_id: Option<&str>,
        event: NewEvent<'_>,
    ) -> Result<SessionEvent> {
        let payload = serde_json::to_string(&event.payload)?;
        let id = self.db.with_conn(|conn| {
            let thread_id: Option<String> = explicit_thread_id
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .filter(|tid| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1)",
                        [tid],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
                })
                .map(str::to_string)
                .or_else(|| {
                    if let Some(attempt_id) = event.attempt_id {
                        conn.query_row(
                            "SELECT thread_id FROM work_attempts WHERE id = ?1",
                            [attempt_id],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .flatten()
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    event.task_id.and_then(|task_id| {
                        conn.query_row(
                            "SELECT COALESCE(default_thread_id, id) FROM tasks WHERE id = ?1",
                            [task_id],
                            |row| row.get::<_, String>(0),
                        )
                        .ok()
                        .filter(|tid| {
                            conn.query_row(
                                "SELECT EXISTS(SELECT 1 FROM task_threads WHERE id = ?1)",
                                [tid],
                                |row| row.get::<_, bool>(0),
                            )
                            .unwrap_or(false)
                        })
                    })
                });
            conn.execute(
                "INSERT INTO session_events
                 (session_id, attempt_id, task_id, thread_id, source_type, source_id, event_type, summary, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    session_id,
                    event.attempt_id,
                    event.task_id,
                    thread_id,
                    event.source_type,
                    event.source_id,
                    event.event_type,
                    event.summary,
                    payload,
                ],
            )?;
            conn.execute(
                "UPDATE logical_sessions
                 SET latest_summary = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
                rusqlite::params![event.summary, session_id],
            )?;
            Ok::<_, Error>(conn.last_insert_rowid())
        })?;
        self.get_event(id)
    }

    pub fn get_event(&self, id: i64) -> Result<SessionEvent> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                        event_type, summary, payload, created_at, thread_id
                 FROM session_events WHERE id = ?1",
                [id],
                row_to_event,
            )
            .map_err(|e| Error::Database(e.to_string()))
        })
    }

    pub fn list_events(
        &self,
        session_id: &str,
        after: Option<i64>,
        limit: i64,
    ) -> Result<Vec<SessionEvent>> {
        self.list_events_filtered(session_id, after, None, limit)
    }

    /// Raw ACP tool-call payloads recorded for one task, newest first. Their
    /// locations and working directories show where the task edited files.
    pub fn task_tool_call_payloads(&self, task_id: &str, limit: i64) -> Result<Vec<Value>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT payload FROM session_events
                 WHERE task_id = ?1 AND event_type IN ('tool_call', 'tool_call_update')
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let payloads = stmt
                .query_map(rusqlite::params![task_id, limit], |row| {
                    row.get::<_, String>(0)
                })?
                .filter_map(|row| row.ok())
                .filter_map(|payload| serde_json::from_str(&payload).ok())
                .collect();
            Ok(payloads)
        })
    }

    pub fn list_events_filtered(
        &self,
        session_id: &str,
        after: Option<i64>,
        event_type: Option<&str>,
        limit: i64,
    ) -> Result<Vec<SessionEvent>> {
        let event_type = event_type.map(str::trim).filter(|value| !value.is_empty());
        self.db.with_conn(|conn| {
            let (sql, pivot) = match (after, event_type.is_some()) {
                (Some(after_id), false) => (
                    "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                            event_type, summary, payload, created_at, thread_id
                     FROM session_events WHERE session_id = ?1 AND id > ?2
                     ORDER BY id ASC LIMIT ?3",
                    after_id,
                ),
                (None, false) => (
                    "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                            event_type, summary, payload, created_at, thread_id
                     FROM session_events WHERE session_id = ?1 AND id > ?2
                     ORDER BY id DESC LIMIT ?3",
                    -1,
                ),
                (Some(after_id), true) => (
                    "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                            event_type, summary, payload, created_at, thread_id
                     FROM session_events WHERE session_id = ?1 AND id > ?2 AND event_type = ?4
                     ORDER BY id ASC LIMIT ?3",
                    after_id,
                ),
                (None, true) => (
                    "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                            event_type, summary, payload, created_at, thread_id
                     FROM session_events WHERE session_id = ?1 AND id > ?2 AND event_type = ?4
                     ORDER BY id DESC LIMIT ?3",
                    -1,
                ),
            };
            let mut stmt = conn.prepare(sql)?;
            let mut events: Vec<_> = if let Some(kind) = event_type {
                stmt.query_map(
                    rusqlite::params![session_id, pivot, limit, kind],
                    row_to_event,
                )?
                .filter_map(|row| row.ok())
                .collect()
            } else {
                stmt.query_map(rusqlite::params![session_id, pivot, limit], row_to_event)?
                    .filter_map(|row| row.ok())
                    .collect()
            };
            if after.is_none() {
                events.reverse();
            }
            Ok(events)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_attempt(
        &self,
        session_id: &str,
        task_id: &str,
        queue_id: i64,
        runner: &str,
        kind: &str,
        source_type: &str,
        source_id: Option<&str>,
        prompt: &str,
    ) -> Result<WorkAttempt> {
        let id = Uuid::new_v4().to_string();
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let project_id = transaction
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
                ensure_project_accepts_work(&transaction, project_id)?;
            }
            transaction.execute(
                "INSERT OR IGNORE INTO logical_sessions (id, agent_id, title)
                 VALUES (?1, ?1, NULL)",
                [session_id],
            )?;
            transaction.execute(
                "INSERT INTO work_attempts
                 (id, session_id, task_id, queue_id, kind, runner, status, prompt,
                  response_queued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, CURRENT_TIMESTAMP)",
                rusqlite::params![id, session_id, task_id, queue_id, kind, runner, prompt],
            )?;
            transaction.execute(
                "UPDATE task_queue SET attempt_id = ?1 WHERE id = ?2",
                rusqlite::params![id, queue_id],
            )?;
            transaction.execute(
                "UPDATE tasks SET session_id = ?1, active_attempt_id = ?2,
                    updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                rusqlite::params![session_id, id, task_id],
            )?;
            transaction.execute(
                "UPDATE logical_sessions SET status = 'queued', updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?1 AND status != 'running'",
                [session_id],
            )?;
            transaction.commit()?;
            Ok::<_, Error>(())
        })?;
        self.append_event(
            session_id,
            NewEvent {
                attempt_id: Some(&id),
                task_id: Some(task_id),
                source_type,
                source_id: source_id.or(Some(task_id)),
                event_type: "attempt_queued",
                summary: "Work queued",
                payload: json!({ "runner": runner, "kind": kind, "queue_id": queue_id }),
            },
        )?;
        self.get_attempt(&id)
    }

    pub fn get_attempt(&self, attempt_id: &str) -> Result<WorkAttempt> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                        thread_id
                 FROM work_attempts WHERE id = ?1",
                [attempt_id],
                row_to_attempt,
            )
            .map_err(|e| Error::Task(format!("attempt {attempt_id} not found: {e}")))
        })
    }

    /// Acknowledge an existing task notice without changing execution state.
    pub fn dismiss_task_attempt_error(
        &self,
        task_id: &str,
        attempt_id: &str,
    ) -> Result<Option<WorkAttempt>> {
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            transaction.execute(
                "UPDATE work_attempts SET error_dismissed_at = CURRENT_TIMESTAMP
                 WHERE id = ?1 AND task_id = ?2 AND error_message IS NOT NULL
                   AND error_message != '' AND error_dismissed_at IS NULL",
                rusqlite::params![attempt_id, task_id],
            )?;
            let attempt = transaction
                .query_row(
                    "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                            native_session_id, container_id, result, error_message,
                            created_at, started_at, completed_at, context_used, context_size,
                            trigger_message_id, response_queued_at, response_started_at,
                            error_dismissed_at
                     FROM work_attempts WHERE id = ?1 AND task_id = ?2
                       AND error_message IS NOT NULL AND error_message != ''",
                    rusqlite::params![attempt_id, task_id],
                    row_to_attempt,
                )
                .optional()?;
            transaction.commit()?;
            Ok(attempt)
        })
    }

    /// Shared task-session selection for dispatch and picker inspection. Busy
    /// inspection may use the active attempt; it must not borrow an older
    /// catalog while a new attempt is still opening its session.
    pub fn task_control_attempt(
        &self,
        task_id: &str,
        agent_id: &str,
        runner: &str,
        include_active: bool,
    ) -> Result<Option<WorkAttempt>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                    native_session_id, container_id, result, error_message,
                    created_at, started_at, completed_at, context_used, context_size,
                    trigger_message_id, response_queued_at, response_started_at, error_dismissed_at
             FROM work_attempts WHERE task_id=?1 AND session_id=?2 AND runner=?3
               AND ((status IN ('completed','interrupted')
                    AND native_session_id IS NOT NULL AND TRIM(native_session_id) != '')
                 OR (?4 AND status IN ('preparing','running','waiting_for_input','review')))
             ORDER BY CASE WHEN status IN ('completed','interrupted') THEN 1 ELSE 0 END,
                      COALESCE(completed_at,created_at) DESC, rowid DESC LIMIT 1",
                rusqlite::params![task_id, agent_id, runner, include_active],
                row_to_attempt,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    /// Thread-scoped control attempt selection (ADR-050).
    pub fn thread_control_attempt(
        &self,
        thread_id: &str,
        agent_id: &str,
        runner: &str,
        include_active: bool,
    ) -> Result<Option<WorkAttempt>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                    native_session_id, container_id, result, error_message,
                    created_at, started_at, completed_at, context_used, context_size,
                    trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                    thread_id
             FROM work_attempts
             WHERE COALESCE(thread_id, task_id) = ?1 AND session_id = ?2 AND runner = ?3
               AND ((status IN ('completed','interrupted')
                    AND native_session_id IS NOT NULL AND TRIM(native_session_id) != '')
                 OR (?4 AND status IN ('preparing','running','waiting_for_input','review')))
             ORDER BY CASE WHEN status IN ('completed','interrupted') THEN 1 ELSE 0 END,
                      COALESCE(completed_at,created_at) DESC, rowid DESC LIMIT 1",
                rusqlite::params![thread_id, agent_id, runner, include_active],
                row_to_attempt,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    /// Resolve the latest saved local native ACP session ID for `thread_id` on
    /// `agent_id`/`runner` that a forked thread can branch from at dispatch time.
    pub fn thread_fork_source_session(
        &self,
        thread_id: &str,
        agent_id: &str,
        runner: &str,
    ) -> Result<Option<String>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT native_session_id FROM work_attempts
                 WHERE COALESCE(thread_id, task_id) = ?1 AND session_id = ?2 AND runner = ?3
                   AND NOT EXISTS(SELECT 1 FROM connect_commands c WHERE c.attempt_id = work_attempts.id)
                   AND native_session_id IS NOT NULL AND TRIM(native_session_id) != ''
                   AND status IN ('completed', 'interrupted')
                 ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
                rusqlite::params![thread_id, agent_id, runner],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
        })
    }

    /// Whether `thread_id` has a saved local native ACP session for `agent_id`
    /// (and optional `runner`) that can be forked into a new thread.
    pub fn has_forkable_thread_session(
        &self,
        thread_id: &str,
        agent_id: &str,
        runner: Option<&str>,
    ) -> Result<bool> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM work_attempts
                 WHERE COALESCE(thread_id, task_id) = ?1 AND session_id = ?2
                   AND (?3 IS NULL OR runner = ?3)
                   AND NOT EXISTS(SELECT 1 FROM connect_commands c WHERE c.attempt_id = work_attempts.id)
                   AND native_session_id IS NOT NULL AND TRIM(native_session_id) != ''
                   AND status IN ('completed', 'interrupted', 'running', 'waiting_for_input', 'review')
                 LIMIT 1",
                rusqlite::params![thread_id, agent_id, runner],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(Error::from)
        })
    }

    /// Thread-scoped durable ACP control event lookup (ADR-050).
    pub fn thread_control_event(
        &self,
        thread_id: &str,
        agent_id: &str,
        runner: &str,
        native_id: &str,
        event_type: &str,
    ) -> Result<Option<SessionEvent>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT e.id,e.session_id,e.attempt_id,e.task_id,e.source_type,e.source_id,
                    e.event_type,e.summary,e.payload,e.created_at,e.thread_id
             FROM session_events e JOIN work_attempts a ON a.id=e.attempt_id
             WHERE COALESCE(a.thread_id, a.task_id)=?1 AND e.session_id=?2 AND a.session_id=?2
               AND a.native_session_id=?4 AND e.event_type=?5
               AND ((e.source_type='acp' AND e.source_id=?3)
                 OR (e.source_type='user' AND a.runner=?3))
               AND (json_extract(e.payload,'$.native_session_id') IS NULL
                    OR json_extract(e.payload,'$.native_session_id')=?4)
             ORDER BY e.id DESC LIMIT 1",
                rusqlite::params![thread_id, agent_id, runner, native_id, event_type],
                row_to_event,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    /// Resolve the latest saved local native ACP session ID for `task_id` on
    /// `agent_id`/`runner` that a forked task can branch from at dispatch time.
    pub fn task_fork_source_session(
        &self,
        task_id: &str,
        agent_id: &str,
        runner: &str,
    ) -> Result<Option<String>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT native_session_id FROM work_attempts
                 WHERE task_id = ?1 AND session_id = ?2 AND runner = ?3
                   AND NOT EXISTS(SELECT 1 FROM connect_commands c WHERE c.attempt_id = work_attempts.id)
                   AND native_session_id IS NOT NULL AND TRIM(native_session_id) != ''
                   AND status IN ('completed', 'interrupted')
                 ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
                rusqlite::params![task_id, agent_id, runner],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
        })
    }

    /// Whether `task_id` has a saved local native ACP session for `agent_id`
    /// (and optional `runner`) that can be forked into a new task.
    /// Includes active attempts that already persisted a native session ID so a
    /// fork can be queued while the current turn is still running.
    pub fn has_forkable_session(
        &self,
        task_id: &str,
        agent_id: &str,
        runner: Option<&str>,
    ) -> Result<bool> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM work_attempts
                 WHERE task_id = ?1 AND session_id = ?2
                   AND (?3 IS NULL OR runner = ?3)
                   AND NOT EXISTS(SELECT 1 FROM connect_commands c WHERE c.attempt_id = work_attempts.id)
                   AND native_session_id IS NOT NULL AND TRIM(native_session_id) != ''
                   AND status IN ('completed', 'interrupted', 'running', 'waiting_for_input', 'review')
                 LIMIT 1",
                rusqlite::params![task_id, agent_id, runner],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(Error::from)
        })
    }

    /// Durable schemas are observations of one native conversation, never task
    /// preferences. A failed fork is excluded; a later update on the same
    /// reusable native session remains useful even if that turn failed.
    pub fn task_control_event(
        &self,
        task_id: &str,
        agent_id: &str,
        runner: &str,
        native_id: &str,
        event_type: &str,
    ) -> Result<Option<SessionEvent>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT e.id,e.session_id,e.attempt_id,e.task_id,e.source_type,e.source_id,
                    e.event_type,e.summary,e.payload,e.created_at
             FROM session_events e JOIN work_attempts a ON a.id=e.attempt_id
             WHERE e.task_id=?1 AND e.session_id=?2 AND a.task_id=?1 AND a.session_id=?2
               AND a.native_session_id=?4 AND e.event_type=?5
               AND ((e.source_type='acp' AND e.source_id=?3)
                 OR (e.source_type='user' AND a.runner=?3))
               AND (json_extract(e.payload,'$.native_session_id') IS NULL
                    OR json_extract(e.payload,'$.native_session_id')=?4)
             ORDER BY e.id DESC LIMIT 1",
                rusqlite::params![task_id, agent_id, runner, native_id, event_type],
                row_to_event,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    pub fn list_attempts(
        &self,
        session_id: &str,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<WorkAttempt>> {
        self.db.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                        thread_id
                 FROM work_attempts WHERE session_id = ?1",
            );
            let mut values: Vec<Box<dyn rusqlite::types::ToSql>> =
                vec![Box::new(session_id.to_string())];
            if let Some(value) = status {
                sql.push_str(" AND status = ?2");
                values.push(Box::new(value.to_string()));
            }
            sql.push_str(if status.is_some() {
                " ORDER BY created_at DESC LIMIT ?3"
            } else {
                " ORDER BY created_at DESC LIMIT ?2"
            });
            values.push(Box::new(limit));
            let refs: Vec<&dyn rusqlite::types::ToSql> =
                values.iter().map(|value| value.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let attempts = stmt
                .query_map(refs.as_slice(), row_to_attempt)?
                .filter_map(|row| row.ok())
                .collect();
            Ok(attempts)
        })
    }

    /// Whether a session has work that has not reached a terminal state.
    pub fn has_active_attempts(&self, session_id: &str) -> Result<bool> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM work_attempts
                    WHERE session_id = ?1
                      AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                )",
                [session_id],
                |row| row.get(0),
            )
            .map_err(Error::from)
        })
    }

    pub fn task_activity(
        &self,
        task_id: &str,
        after: Option<i64>,
        before: Option<i64>,
        event_limit: i64,
        attempt_limit: i64,
    ) -> Result<TaskActivity> {
        self.task_activity_inner(
            task_id,
            None,
            after,
            before,
            event_limit,
            attempt_limit,
            false,
        )
    }

    /// Slimmed task activity feed for the UI HTTP endpoint: avoids transferring
    /// unused attempt prompts, non-latest attempt results, omitted catalog event
    /// payloads, and multi-megabyte raw tool outputs while keeping transcript
    /// rows, diffs, usage, and elicitations intact.
    pub fn task_activity_feed(
        &self,
        task_id: &str,
        after: Option<i64>,
        before: Option<i64>,
        event_limit: i64,
        attempt_limit: i64,
    ) -> Result<TaskActivity> {
        self.task_activity_inner(
            task_id,
            None,
            after,
            before,
            event_limit,
            attempt_limit,
            true,
        )
    }

    /// Thread-scoped slimmed activity feed for the UI HTTP endpoint (ADR-050).
    pub fn thread_activity_feed(
        &self,
        task_id: &str,
        thread_id: &str,
        after: Option<i64>,
        before: Option<i64>,
        event_limit: i64,
        attempt_limit: i64,
    ) -> Result<TaskActivity> {
        self.task_activity_inner(
            task_id,
            Some(thread_id),
            after,
            before,
            event_limit,
            attempt_limit,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn task_activity_inner(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        after: Option<i64>,
        before: Option<i64>,
        event_limit: i64,
        attempt_limit: i64,
        slim_feed: bool,
    ) -> Result<TaskActivity> {
        if after.is_some() && before.is_some() {
            return Err(Error::Task(
                "task activity accepts either 'after' or 'before', not both".to_string(),
            ));
        }
        self.db.with_conn(|conn| {
            let thread_filter = thread_id.map(str::to_string);
            // Select matching rowids via the covering index first so SQLite
            // never reads prompt/result overflow pages for older attempts.
            let attempt_sql = if slim_feed {
                "WITH recent_attempts AS (
                     SELECT rowid, ROW_NUMBER() OVER (ORDER BY created_at DESC, rowid DESC) AS rn
                     FROM work_attempts
                     WHERE task_id = ?1
                       AND (?3 IS NULL OR COALESCE(thread_id, task_id) = ?3)
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?2
                 )
                 SELECT a.id, a.session_id, a.task_id, a.queue_id, a.kind, a.runner, a.status,
                        '' AS prompt, a.native_session_id, a.container_id,
                        CASE WHEN r.rn = 1 AND a.status = 'completed' THEN a.result ELSE NULL END AS result,
                        a.error_message, a.created_at, a.started_at, a.completed_at,
                        a.context_used, a.context_size, a.trigger_message_id,
                        a.response_queued_at, a.response_started_at, a.error_dismissed_at,
                        a.thread_id
                 FROM recent_attempts r
                 JOIN work_attempts a ON a.rowid = r.rowid
                 ORDER BY r.rn ASC"
            } else {
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                        thread_id
                 FROM work_attempts
                 WHERE rowid IN (
                     SELECT rowid FROM work_attempts
                     WHERE task_id = ?1
                       AND (?3 IS NULL OR COALESCE(thread_id, task_id) = ?3)
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?2
                 )
                 ORDER BY created_at DESC, rowid DESC"
            };
            let mut attempt_stmt = conn.prepare(attempt_sql)?;
            let attempts = attempt_stmt
                .query_map(
                    rusqlite::params![task_id, attempt_limit, thread_filter],
                    row_to_attempt,
                )?
                .filter_map(|row| row.ok())
                .collect();

            let payload_expr = if slim_feed {
                "CASE WHEN event_type IN (
                     'available_commands', 'session_config_options',
                     'task_message_received', 'session_info'
                 ) THEN '{}' ELSE payload END AS payload"
            } else {
                "payload"
            };
            let (where_and_order, pivot, descending) = if let Some(after_id) = after {
                (
                    "WHERE task_id = ?1 AND (?4 IS NULL OR COALESCE(thread_id, task_id) = ?4) AND id > ?2 ORDER BY id ASC LIMIT ?3",
                    after_id,
                    false,
                )
            } else if let Some(before_id) = before {
                (
                    "WHERE task_id = ?1 AND (?4 IS NULL OR COALESCE(thread_id, task_id) = ?4) AND id < ?2 ORDER BY id DESC LIMIT ?3",
                    before_id,
                    true,
                )
            } else {
                (
                    "WHERE task_id = ?1 AND (?4 IS NULL OR COALESCE(thread_id, task_id) = ?4) AND id > ?2 ORDER BY id DESC LIMIT ?3",
                    -1,
                    true,
                )
            };
            let event_sql = format!(
                "SELECT id, session_id, attempt_id, task_id, source_type, source_id,
                        event_type, summary, {payload_expr}, created_at, thread_id
                 FROM session_events {where_and_order}"
            );
            let mut event_stmt = conn.prepare(&event_sql)?;
            let fetch_limit = event_limit.saturating_add(1);
            let mut events: Vec<_> = event_stmt
                .query_map(
                    rusqlite::params![task_id, pivot, fetch_limit, thread_filter],
                    if slim_feed {
                        row_to_feed_event
                    } else {
                        row_to_event
                    },
                )?
                .filter_map(|row| row.ok())
                .collect();
            let has_more = events.len() > event_limit as usize;
            if has_more {
                events.truncate(event_limit as usize);
            }
            if descending {
                events.reverse();
            }

            Ok(TaskActivity {
                attempts,
                events,
                has_more_before: descending && has_more,
                has_more_after: !descending && has_more,
            })
        })
    }

    pub fn transition_attempt(
        &self,
        attempt_id: &str,
        status: &str,
        summary: &str,
        result: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<WorkAttempt> {
        const VALID: &[&str] = &[
            "queued",
            "preparing",
            "running",
            "waiting_for_input",
            "review",
            "completed",
            "failed",
            "cancelled",
            "interrupted",
        ];
        if !VALID.contains(&status) {
            return Err(Error::Task(format!("invalid attempt status: {status}")));
        }
        let attempt = self.get_attempt(attempt_id)?;
        let is_terminal = matches!(status, "completed" | "failed" | "cancelled" | "interrupted");
        let transitioned = self.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let conn = &tx;
            let updated = conn.execute(
                "UPDATE work_attempts SET status = ?1,
                    started_at = CASE WHEN ?1 IN ('preparing', 'running')
                        THEN COALESCE(started_at, CURRENT_TIMESTAMP) ELSE started_at END,
                    response_started_at = CASE
                        WHEN ?1 = 'running' AND status != 'running' THEN CURRENT_TIMESTAMP
                        WHEN ?1 = 'running' THEN COALESCE(response_started_at, CURRENT_TIMESTAMP)
                        ELSE response_started_at END,
                    completed_at = CASE WHEN ?2 = 1 THEN CURRENT_TIMESTAMP ELSE completed_at END,
                    result = COALESCE(?3, result), error_message = ?4
                 WHERE id = ?5
                   AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')",
                rusqlite::params![
                    status,
                    is_terminal as i32,
                    result,
                    error_message,
                    attempt_id
                ],
            )?;
            if updated == 0 {
                return Ok::<_, Error>(false);
            }
            if status == "cancelled" {
                conn.execute(
                    "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                         harness_response = 'cancelled by user'
                     WHERE attempt_id = ?1 AND status = 'queued'",
                    [attempt_id],
                )?;
            }
            if let Some(thread_id) = attempt.thread_id.as_deref().or(attempt.task_id.as_deref()) {
                crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
                    &tx,
                    thread_id,
                    status,
                    Some(attempt_id),
                )?;
            }
            let session_status = self.derive_status_with_conn(conn, &attempt.session_id)?;
            conn.execute(
                "UPDATE logical_sessions SET status = ?1, latest_summary = ?2,
                    updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                rusqlite::params![session_status, summary, attempt.session_id],
            )?;
            if is_terminal {
                conn.execute(
                    "UPDATE tasks SET active_attempt_id = NULL, updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?1 AND active_attempt_id = ?2",
                    rusqlite::params![attempt.task_id, attempt_id],
                )?;
            }
            tx.commit()?;
            Ok::<_, Error>(true)
        })?;
        if !transitioned {
            return self.get_attempt(attempt_id);
        }
        self.append_event(
            &attempt.session_id,
            NewEvent {
                attempt_id: Some(attempt_id),
                task_id: attempt.task_id.as_deref(),
                source_type: "runner",
                source_id: Some(&attempt.runner),
                event_type: &format!("attempt_{status}"),
                summary,
                payload: json!({ "status": status, "error": error_message }),
            },
        )?;
        self.get_attempt(attempt_id)
    }

    /// Associate a queued continuation with the latest user message it will
    /// answer. Updating an already-queued attempt is intentional: consecutive
    /// guidance is coalesced into one response cycle whose queue latency starts
    /// at the newest message included in that response.
    pub fn associate_response_trigger(
        &self,
        attempt_id: &str,
        message_id: i64,
        queued_at: &str,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts
                 SET trigger_message_id = ?1, response_queued_at = ?2
                 WHERE id = ?3
                   AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                   AND (trigger_message_id IS NULL OR trigger_message_id <= ?1)",
                rusqlite::params![message_id, queued_at, attempt_id],
            )?;
            Ok(())
        })
    }

    /// Cancel every live attempt for a task before any asynchronous container
    /// cleanup begins. Selecting the attempts and transitioning the attempts,
    /// queued dispatches, task, active-attempt pointer, logical sessions, and
    /// pull-request review gates happen together so work enqueued immediately
    /// before cancellation cannot survive it.
    ///
    /// `None` means the task already completed in another path, so the caller
    /// must preserve that terminal state. Otherwise the returned attempts are
    /// the ones whose containers and running dispatch leases need cleanup.
    pub fn cancel_task_attempts(
        &self,
        task_id: &str,
        summary: &str,
    ) -> Result<Option<Vec<WorkAttempt>>> {
        let attempts = self.db.with_conn(|conn| {
            let transaction = conn.unchecked_transaction()?;
            let attempts =
                self.cancel_task_attempts_in_transaction(&transaction, task_id, summary)?;
            transaction.commit()?;
            Ok::<_, Error>(attempts)
        })?;

        attempts
            .map(|attempts| self.record_task_attempt_cancellations(task_id, summary, attempts))
            .transpose()
    }

    /// Retire work under the writer lock. Only the returned attempts can need
    /// runtime cleanup. Keep their running queue rows until stop or worker exit.
    pub(crate) fn retire_task_attempts(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        reason: Option<&str>,
        queue_reason: &str,
    ) -> Result<Vec<WorkAttempt>> {
        let mut statement = transaction.prepare(
            "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                        thread_id
                 FROM work_attempts
                 WHERE task_id = ?1
                   AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                 ORDER BY created_at ASC",
        )?;
        let attempts = statement
            .query_map([task_id], row_to_attempt)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);

        transaction.execute(
            "UPDATE work_attempts SET status = 'cancelled',
                    completed_at = CURRENT_TIMESTAMP, error_message = ?2
                 WHERE task_id = ?1
                   AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')",
            rusqlite::params![task_id, reason],
        )?;
        for attempt in &attempts {
            let prompt_message_id = transaction
                .query_row(
                    "SELECT continuation_prompt_message_id
                     FROM workflow_step_executions
                     WHERE continuation_attempt_id = ?1 AND task_id = ?2
                       AND continuation_prompt_message_id IS NOT NULL
                     ORDER BY rowid DESC LIMIT 1",
                    rusqlite::params![&attempt.id, task_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten();
            self.retire_unconsumed_workflow_prompt_in_transaction(
                transaction,
                attempt,
                prompt_message_id,
            )?;
        }
        // Queued dispatches are safe to release immediately because their
        // attempts are now terminal. Running rows remain the retained
        // container lease until the caller finishes asynchronous cleanup.
        transaction.execute(
            "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                    harness_response = ?2
                 WHERE task_id = ?1 AND status = 'queued'",
            rusqlite::params![task_id, queue_reason],
        )?;
        Ok(attempts)
    }

    /// Apply the durable half of whole-task cancellation inside a caller-owned
    /// transaction.
    pub(crate) fn cancel_task_attempts_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        summary: &str,
    ) -> Result<Option<Vec<WorkAttempt>>> {
        let task_status: String =
            transaction.query_row("SELECT status FROM tasks WHERE id = ?1", [task_id], |row| {
                row.get(0)
            })?;
        if task_status == "completed" {
            return Ok(None);
        }

        let attempts =
            self.retire_task_attempts(transaction, task_id, None, "cancelled by user")?;
        transaction.execute(
            "UPDATE tasks SET status = 'cancelled', completed_at = NULL,
                    active_attempt_id = NULL,
                    updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?1 AND status != 'completed'",
            [task_id],
        )?;
        let now = chrono::Utc::now()
            .naive_utc()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        crate::tasks::threads::TaskThreadManager::close_open_threads_in_transaction(
            transaction,
            task_id,
            "cancelled",
            &now,
        )?;
        crate::tasks::board::TaskBoard::release_child_parent_reviews_in_transaction(
            transaction,
            task_id,
        )?;
        transaction.execute(
            "UPDATE task_pull_requests SET status = 'cancelled', next_poll_at = NULL,
                    last_checked_at = CURRENT_TIMESTAMP, last_error = NULL
                WHERE task_id = ?1 AND status IN ('waiting', 'attention')",
            [task_id],
        )?;
        let mut session_ids = attempts
            .iter()
            .map(|attempt| attempt.session_id.as_str())
            .collect::<Vec<_>>();
        session_ids.sort_unstable();
        session_ids.dedup();
        for session_id in session_ids {
            let session_status = self.derive_status_with_conn(transaction, session_id)?;
            transaction.execute(
                "UPDATE logical_sessions SET status = ?1, latest_summary = ?2,
                        updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                rusqlite::params![session_status, summary, session_id],
            )?;
        }
        Ok(Some(attempts))
    }

    /// Cancel one workflow-owned attempt without changing unrelated attempts
    /// or making the shared source task terminal. Same-task continuations use
    /// this narrower lifecycle when their workflow run is cancelled.
    pub(crate) fn cancel_workflow_attempt_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        attempt_id: &str,
        prompt_message_id: Option<i64>,
        restore_task_status: &str,
        summary: &str,
    ) -> Result<Option<WorkAttempt>> {
        let attempt = transaction
            .query_row(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at,
                        thread_id
                 FROM work_attempts WHERE id = ?1",
                [attempt_id],
                row_to_attempt,
            )
            .optional()?
            .ok_or_else(|| Error::Task(format!("attempt {attempt_id} not found")))?;
        let attempt_is_terminal = matches!(
            attempt.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        );
        // An elicited user answer may adopt the continuation execution so its
        // completion advances the workflow. It remains user-owned work: only
        // the attempt triggered by this execution's original fixed prompt is
        // cancelled with the workflow.
        let Some(prompt_message_id) = prompt_message_id else {
            return Ok(None);
        };
        if attempt.trigger_message_id != Some(prompt_message_id) {
            return Ok(None);
        }
        let task_id = attempt.task_id.as_deref().ok_or_else(|| {
            Error::Task(format!(
                "workflow continuation attempt {attempt_id} has no task"
            ))
        })?;

        if !attempt_is_terminal {
            transaction.execute(
                "UPDATE work_attempts
                 SET status = 'cancelled', completed_at = CURRENT_TIMESTAMP,
                     error_message = NULL
                 WHERE id = ?1",
                [attempt_id],
            )?;
            if let Some(queue_id) = attempt.queue_id {
                // A running dispatch retains the container lease until the server
                // has stopped it. A queued dispatch can be retired immediately.
                transaction.execute(
                    "UPDATE task_queue
                     SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                         harness_response = 'workflow cancelled by user'
                     WHERE id = ?1 AND status = 'queued'",
                    [queue_id],
                )?;
            }
            self.retire_unconsumed_workflow_prompt_in_transaction(
                transaction,
                &attempt,
                Some(prompt_message_id),
            )?;
        }

        let replacement_attempt_id = transaction
            .query_row(
                "SELECT id FROM work_attempts
                 WHERE task_id = ?1
                   AND status IN ('queued', 'preparing', 'running',
                                  'waiting_for_input', 'review')
                 ORDER BY rowid DESC LIMIT 1",
                [task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let (current_task_status, default_thread_id): (String, String) = transaction.query_row(
            "SELECT status, COALESCE(default_thread_id, id) FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let owning_thread_id = attempt
            .thread_id
            .as_deref()
            .unwrap_or(default_thread_id.as_str());
        let next_task_status = if matches!(current_task_status.as_str(), "completed" | "cancelled")
            || replacement_attempt_id.is_some()
        {
            current_task_status
        } else if crate::tasks::threads::TaskThreadManager::has_pending_input(
            transaction,
            task_id,
            Some(owning_thread_id),
        )? {
            // Cancelling the continuation may discard its own question but
            // cannot restore a terminal source status over a sibling's question.
            "waiting_for_input".to_string()
        } else {
            restore_task_status.to_string()
        };
        let main_replacement_attempt_id = if owning_thread_id == default_thread_id {
            transaction
                .query_row(
                    "SELECT id FROM work_attempts
                     WHERE task_id = ?1
                       AND COALESCE(thread_id, task_id) = ?2
                       AND status IN ('queued', 'preparing', 'running',
                                      'waiting_for_input', 'review')
                     ORDER BY rowid DESC LIMIT 1",
                    rusqlite::params![task_id, default_thread_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
        } else {
            transaction
                .query_row(
                    "SELECT active_attempt_id FROM tasks WHERE id = ?1",
                    [task_id],
                    |row| row.get::<_, Option<String>>(0),
                )?
                .filter(|active_id| active_id != attempt_id)
        };
        transaction.execute(
            "UPDATE tasks
             SET status = ?1, active_attempt_id = ?2,
                 completed_at = CASE
                     WHEN ?1 = 'completed' THEN COALESCE(completed_at, CURRENT_TIMESTAMP)
                     ELSE NULL END,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            rusqlite::params![next_task_status, main_replacement_attempt_id, task_id],
        )?;
        if matches!(next_task_status.as_str(), "completed" | "cancelled") {
            let now = chrono::Utc::now()
                .naive_utc()
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            crate::tasks::threads::TaskThreadManager::close_open_threads_in_transaction(
                transaction,
                task_id,
                &next_task_status,
                &now,
            )?;
        } else {
            let reconciled_attempt_status =
                if next_task_status == "blocked" && replacement_attempt_id.is_none() {
                    "failed"
                } else {
                    "interrupted"
                };
            crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
                transaction,
                owning_thread_id,
                reconciled_attempt_status,
                Some(attempt_id),
            )?;
        }

        let session_status = self.derive_status_with_conn(transaction, &attempt.session_id)?;
        transaction.execute(
            "UPDATE logical_sessions
             SET status = ?1, latest_summary = ?2, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            rusqlite::params![session_status, summary, &attempt.session_id],
        )?;
        Ok((!attempt_is_terminal).then_some(attempt))
    }

    /// Cancel a single active attempt owned by a `workflow_step` Thread inside
    /// an attached root task, without cancelling the parent task or sibling
    /// threads. Returns the pre-cancel attempt when it was non-terminal so the
    /// server boundary can stop any live container before releasing its lease.
    pub(crate) fn cancel_workflow_thread_attempt_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        attempt_id: &str,
        thread_id: &str,
        restore_task_status: &str,
        summary: &str,
    ) -> Result<Option<WorkAttempt>> {
        let Some(attempt) = transaction
            .query_row(
                "SELECT id, session_id, task_id, queue_id, kind, runner, status, prompt,
                        native_session_id, container_id, result, error_message,
                        created_at, started_at, completed_at, context_used, context_size,
                        trigger_message_id, response_queued_at, response_started_at, error_dismissed_at
                 FROM work_attempts
                 WHERE id = ?1 AND COALESCE(thread_id, task_id) = ?2",
                rusqlite::params![attempt_id, thread_id],
                row_to_attempt,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let attempt_is_terminal = matches!(
            attempt.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        );
        let task_id = attempt.task_id.as_deref().ok_or_else(|| {
            Error::Task(format!("workflow thread attempt {attempt_id} has no task"))
        })?;

        if !attempt_is_terminal {
            transaction.execute(
                "UPDATE work_attempts
                 SET status = 'cancelled', completed_at = CURRENT_TIMESTAMP,
                     error_message = NULL
                 WHERE id = ?1",
                [attempt_id],
            )?;
            if let Some(queue_id) = attempt.queue_id {
                // Retain running queue rows as the container cleanup lease until
                // the server stops the live runner; retire queued rows immediately.
                transaction.execute(
                    "UPDATE task_queue
                     SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                         harness_response = 'workflow cancelled by user'
                     WHERE id = ?1 AND status = 'queued'",
                    [queue_id],
                )?;
            }
        }

        let replacement_attempt_id = transaction
            .query_row(
                "SELECT id FROM work_attempts
                 WHERE task_id = ?1
                   AND status IN ('queued', 'preparing', 'running',
                                  'waiting_for_input', 'review')
                 ORDER BY rowid DESC LIMIT 1",
                [task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let current_task_status: String =
            transaction.query_row("SELECT status FROM tasks WHERE id = ?1", [task_id], |row| {
                row.get(0)
            })?;
        let next_task_status = if matches!(current_task_status.as_str(), "completed" | "cancelled")
            || replacement_attempt_id.is_some()
        {
            current_task_status
        } else {
            restore_task_status.to_string()
        };
        transaction.execute(
            "UPDATE tasks
             SET status = ?1, active_attempt_id = ?2,
                 completed_at = CASE
                     WHEN ?1 = 'completed' THEN COALESCE(completed_at, CURRENT_TIMESTAMP)
                     ELSE NULL END,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            rusqlite::params![next_task_status, replacement_attempt_id, task_id],
        )?;

        let session_status = self.derive_status_with_conn(transaction, &attempt.session_id)?;
        transaction.execute(
            "UPDATE logical_sessions
             SET status = ?1, latest_summary = ?2, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            rusqlite::params![session_status, summary, &attempt.session_id],
        )?;
        Ok((!attempt_is_terminal).then_some(attempt))
    }

    /// Remove a fixed prompt that belongs to a workflow continuation only
    /// when no response ever began consuming it. This is shared by
    /// workflow-only and whole-task cancellation so either path closes the
    /// same prompt-leak boundary.
    fn retire_unconsumed_workflow_prompt_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        attempt: &WorkAttempt,
        prompt_message_id: Option<i64>,
    ) -> Result<()> {
        let (Some(task_id), Some(prompt_message_id)) =
            (attempt.task_id.as_deref(), prompt_message_id)
        else {
            return Ok(());
        };
        if attempt.trigger_message_id != Some(prompt_message_id)
            || attempt.response_started_at.is_some()
        {
            return Ok(());
        }

        transaction.execute(
            "DELETE FROM task_messages
             WHERE id = ?1 AND task_id = ?2 AND role = 'user'
               AND EXISTS (
                   SELECT 1 FROM workflow_step_executions
                   WHERE continuation_attempt_id = ?3
                     AND continuation_prompt_message_id = ?1
                     AND task_id = ?2
               )
               AND NOT EXISTS (
                   SELECT 1 FROM work_attempts
                   WHERE trigger_message_id = ?1 AND id != ?3
                     AND (
                         response_started_at IS NOT NULL
                         OR status IN ('queued', 'preparing', 'running',
                                       'waiting_for_input', 'review')
                     )
               )",
            rusqlite::params![prompt_message_id, task_id, &attempt.id],
        )?;
        Ok(())
    }

    pub(crate) fn record_task_attempt_cancellations(
        &self,
        task_id: &str,
        summary: &str,
        attempts: Vec<WorkAttempt>,
    ) -> Result<Vec<WorkAttempt>> {
        let mut cancelled = Vec::with_capacity(attempts.len());
        for attempt in attempts {
            self.append_event(
                &attempt.session_id,
                NewEvent {
                    attempt_id: Some(&attempt.id),
                    task_id: Some(task_id),
                    source_type: "runner",
                    source_id: Some(&attempt.runner),
                    event_type: "attempt_cancelled",
                    summary,
                    payload: json!({ "status": "cancelled", "error": Value::Null }),
                },
            )?;
            cancelled.push(self.get_attempt(&attempt.id)?);
        }
        Ok(cancelled)
    }

    /// Clear only the cancelled attempt's own lease. A worker may have
    /// acquired its container after the cancellation snapshot was taken.
    pub fn release_cancelled_dispatch(&self, attempt: &WorkAttempt, reason: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let released = tx.execute(
                "UPDATE work_attempts SET container_id = NULL
                 WHERE id = ?1 AND session_id = ?2 AND status = 'cancelled'
                   AND container_id IS ?3",
                rusqlite::params![attempt.id, attempt.session_id, attempt.container_id],
            )?;
            if released == 1 {
                tx.execute(
                    "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                         harness_response = ?3
                     WHERE id = ?1 AND attempt_id = ?2 AND status IN ('queued','running')",
                    rusqlite::params![attempt.queue_id, attempt.id, reason],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn set_container(&self, attempt_id: &str, container_id: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET container_id = ?1 WHERE id = ?2",
                rusqlite::params![container_id, attempt_id],
            )?;
            Ok(())
        })
    }

    /// Release this attempt's lease on its Agent container after the
    /// process has stopped. The container itself remains available for a
    /// later attempt.
    pub fn clear_container(&self, attempt_id: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET container_id = NULL WHERE id = ?1",
                [attempt_id],
            )?;
            Ok(())
        })
    }

    pub fn set_native_session(&self, attempt_id: &str, native_session_id: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts SET native_session_id = ?1 WHERE id = ?2",
                rusqlite::params![native_session_id, attempt_id],
            )?;
            Ok(())
        })
    }

    /// Forget harness sessions after an explicit environment rebuild. Callers
    /// must hold the Agent runtime boundary until this commits. Logical task
    /// and conversation history remains available to seed fresh ACP sessions.
    pub fn invalidate_native_sessions(&self, agent_id: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            transaction.execute(
                "UPDATE work_attempts SET native_session_id = NULL
                 WHERE session_id IN (SELECT id FROM logical_sessions WHERE agent_id = ?1)
                   AND native_session_id IS NOT NULL",
                [agent_id],
            )?;
            transaction.execute(
                "UPDATE conversation_agent_sessions SET native_session_id = NULL,
                        updated_at = CURRENT_TIMESTAMP
                 WHERE agent_id = ?1 AND native_session_id IS NOT NULL",
                [agent_id],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Store the latest ACP context-window counters without adding a noisy
    /// timeline event. Task activity polling returns attempts on every request,
    /// so clients still receive live usage updates while a turn is running.
    pub fn set_context_usage(&self, attempt_id: &str, used: u64, size: u64) -> Result<()> {
        let used = i64::try_from(used)
            .map_err(|_| Error::Backend("ACP context usage exceeds SQLite range".to_string()))?;
        let size = i64::try_from(size)
            .map_err(|_| Error::Backend("ACP context size exceeds SQLite range".to_string()))?;
        self.db.with_conn(|conn| {
            let updated = conn.execute(
                "UPDATE work_attempts SET context_used = ?1, context_size = ?2 WHERE id = ?3",
                rusqlite::params![used, size, attempt_id],
            )?;
            if updated == 0 {
                return Err(Error::Task(format!("attempt {attempt_id} not found")));
            }
            Ok(())
        })
    }

    /// Recompute the project-facing status after task state changes that do
    /// not themselves transition a work attempt (notably waiting for input).
    pub fn refresh_status(&self, session_id: &str) -> Result<LogicalSession> {
        self.db.with_conn(|conn| {
            let status = self.derive_status_with_conn(conn, session_id)?;
            conn.execute(
                "UPDATE logical_sessions SET status = ?1, updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?2",
                rusqlite::params![status, session_id],
            )?;
            Ok::<_, Error>(())
        })?;
        self.get(session_id)
    }

    pub fn add_artifact(
        &self,
        attempt_id: &str,
        artifact_type: &str,
        title: &str,
        content: Option<&str>,
        uri: Option<&str>,
        metadata: Value,
    ) -> Result<AttemptArtifact> {
        let attempt = self.get_attempt(attempt_id)?;
        let id = Uuid::new_v4().to_string();
        let metadata_json = serde_json::to_string(&metadata)?;
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO attempt_artifacts
                 (id, attempt_id, session_id, artifact_type, title, content, uri, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    id,
                    attempt_id,
                    attempt.session_id,
                    artifact_type,
                    title,
                    content,
                    uri,
                    metadata_json,
                ],
            )?;
            Ok::<_, Error>(())
        })?;
        self.append_event(
            &attempt.session_id,
            NewEvent {
                attempt_id: Some(attempt_id),
                task_id: attempt.task_id.as_deref(),
                source_type: "runner",
                source_id: Some(&attempt.runner),
                event_type: "artifact_created",
                summary: title,
                payload: json!({ "artifact_id": id, "artifact_type": artifact_type, "uri": uri }),
            },
        )?;
        self.get_artifact(&id)
    }

    pub fn list_artifacts(&self, session_id: &str, limit: i64) -> Result<Vec<AttemptArtifact>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, attempt_id, session_id, artifact_type, title, content, uri,
                        metadata, created_at
                 FROM attempt_artifacts WHERE session_id = ?1
                 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let artifacts = stmt
                .query_map(rusqlite::params![session_id, limit], row_to_artifact)?
                .filter_map(|row| row.ok())
                .collect();
            Ok(artifacts)
        })
    }

    /// Remove a logical session and its attempt/event/artifact history.
    /// Task and queue records are retained, but their session pointers are
    /// cleared before the cascading delete.
    pub fn delete(&self, session_id: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE tasks SET session_id = NULL, active_attempt_id = NULL
                 WHERE session_id = ?1",
                [session_id],
            )?;
            tx.execute(
                "UPDATE task_queue SET attempt_id = NULL WHERE agent_id = ?1",
                [session_id],
            )?;
            tx.execute("DELETE FROM logical_sessions WHERE id = ?1", [session_id])?;
            tx.commit()?;
            Ok(())
        })
    }

    fn get_artifact(&self, id: &str) -> Result<AttemptArtifact> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, attempt_id, session_id, artifact_type, title, content, uri,
                        metadata, created_at FROM attempt_artifacts WHERE id = ?1",
                [id],
                row_to_artifact,
            )
            .map_err(|e| Error::Database(e.to_string()))
        })
    }

    fn derive_status_with_conn(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
    ) -> Result<String> {
        let running: i64 = conn.query_row(
            "SELECT COUNT(*) FROM work_attempts
             WHERE session_id = ?1 AND status IN ('preparing', 'running', 'review')",
            [session_id],
            |row| row.get(0),
        )?;
        if running > 0 {
            return Ok("running".to_string());
        }
        let waiting: i64 = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM task_threads th
                 JOIN tasks t ON t.id = th.task_id
                 WHERE COALESCE(th.agent_id, t.agent_id) = ?1
                   AND th.status = 'waiting_for_input'
                   AND t.hidden = 0 AND t.provenance != 'native_plan'
                   AND t.status NOT IN ('completed', 'cancelled')
             )
             OR EXISTS(
                 SELECT 1 FROM tasks t
                 WHERE t.agent_id = ?1 AND t.status = 'waiting_for_input'
                   AND t.hidden = 0 AND t.provenance != 'native_plan'
                   AND NOT EXISTS (SELECT 1 FROM task_threads th WHERE th.task_id = t.id AND th.status = 'waiting_for_input')
             )
             OR EXISTS(SELECT 1 FROM work_attempts WHERE session_id = ?1 AND status = 'waiting_for_input')",
            [session_id],
            |row| row.get(0),
        )?;
        if waiting > 0 {
            return Ok("waiting_for_input".to_string());
        }
        let blocked: i64 = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM task_threads th
                 JOIN tasks t ON t.id = th.task_id
                 WHERE COALESCE(th.agent_id, t.agent_id) = ?1
                   AND th.status = 'blocked'
                   AND t.hidden = 0 AND t.provenance != 'native_plan'
                   AND t.status NOT IN ('completed', 'cancelled')
             )
             OR EXISTS(
                 SELECT 1 FROM tasks t
                 WHERE t.agent_id = ?1 AND t.hidden = 0 AND t.provenance != 'native_plan'
                   AND (
                     (t.status = 'blocked'
                      AND NOT EXISTS (SELECT 1 FROM task_threads th WHERE th.task_id = t.id AND th.status = 'blocked'))
                     OR (
                       t.status IN ('pending', 'in_progress') AND t.backlog = 0
                       AND (t.start_after IS NULL OR julianday(t.start_after) <= julianday('now'))
                       AND NOT EXISTS (SELECT 1 FROM task_queue q WHERE q.task_id = t.id AND q.status = 'running')
                       AND NOT EXISTS (SELECT 1 FROM task_pull_requests pr WHERE pr.task_id = t.id AND pr.status IN ('waiting', 'attention'))
                       AND EXISTS (SELECT 1 FROM tasks child WHERE child.parent_task_id = t.id
                         AND child.blocks_parent = 1 AND child.status IN ('blocked', 'waiting_for_input', 'cancelled'))
                     )
                   )
             )",
            [session_id],
            |row| row.get(0),
        )?;
        if blocked > 0 {
            return Ok("blocked".into());
        }
        let queued: i64 = conn.query_row(
            "SELECT COUNT(*) FROM work_attempts
             WHERE session_id = ?1 AND status = 'queued'",
            [session_id],
            |row| row.get(0),
        )?;
        if queued > 0 {
            return Ok("queued".to_string());
        }
        Ok("idle".into())
    }
}

fn parse_json(value: String) -> Value {
    serde_json::from_str(&value).unwrap_or_else(|_| json!({ "raw": value }))
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<LogicalSession> {
    Ok(LogicalSession {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        title: row.get(2)?,
        status: row.get(3)?,
        latest_summary: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn row_to_attempt(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkAttempt> {
    Ok(WorkAttempt {
        id: row.get(0)?,
        session_id: row.get(1)?,
        task_id: row.get(2)?,
        thread_id: row.get("thread_id").ok().flatten(),
        queue_id: row.get(3)?,
        kind: row.get(4)?,
        runner: row.get(5)?,
        status: row.get(6)?,
        prompt: row.get(7)?,
        native_session_id: row.get(8)?,
        container_id: row.get(9)?,
        result: row.get(10)?,
        error_message: row.get(11)?,
        created_at: row.get(12)?,
        started_at: row.get(13)?,
        completed_at: row.get(14)?,
        context_used: row.get(15)?,
        context_size: row.get(16)?,
        trigger_message_id: row.get(17)?,
        response_queued_at: row.get(18)?,
        response_started_at: row.get(19)?,
        error_dismissed_at: row.get(20)?,
    })
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionEvent> {
    Ok(SessionEvent {
        id: row.get(0)?,
        session_id: row.get(1)?,
        attempt_id: row.get(2)?,
        task_id: row.get(3)?,
        thread_id: row.get("thread_id").ok().flatten(),
        source_type: row.get(4)?,
        source_id: row.get(5)?,
        event_type: row.get(6)?,
        summary: row.get(7)?,
        payload: parse_json(row.get(8)?),
        created_at: row.get(9)?,
    })
}

const ACTIVITY_PAYLOAD_COMPACT_THRESHOLD: usize = 16 * 1024;
const ACTIVITY_STRING_LIMIT_BYTES: usize = 16 * 1024;
const ACTIVITY_DIFF_LIMIT_BYTES: usize = 64 * 1024;
const ACTIVITY_META_DROP_BYTES: usize = 4 * 1024;

fn row_to_feed_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionEvent> {
    let event_type: String = row.get(6)?;
    let raw_payload: String = row.get(8)?;
    let payload = if raw_payload.len() > ACTIVITY_PAYLOAD_COMPACT_THRESHOLD
        && !matches!(
            event_type.as_str(),
            "elicitation_pending" | "elicitation_resolved"
        ) {
        let mut parsed = parse_json(raw_payload);
        compact_activity_payload(&event_type, &mut parsed);
        parsed
    } else {
        parse_json(raw_payload)
    };
    Ok(SessionEvent {
        id: row.get(0)?,
        session_id: row.get(1)?,
        attempt_id: row.get(2)?,
        task_id: row.get(3)?,
        thread_id: row.get("thread_id").ok().flatten(),
        source_type: row.get(4)?,
        source_id: row.get(5)?,
        event_type,
        summary: row.get(7)?,
        payload,
        created_at: row.get(9)?,
    })
}

fn compact_activity_payload(event_type: &str, value: &mut Value) {
    if matches!(event_type, "tool_call" | "tool_call_update") {
        if let Value::Object(map) = value {
            if let Some(meta) = map.get("_meta") {
                if serde_json::to_string(meta)
                    .map(|serialized| serialized.len() > ACTIVITY_META_DROP_BYTES)
                    .unwrap_or(false)
                {
                    map.remove("_meta");
                }
            }
        }
    }
    compact_json_value(None, value);
}

fn compact_json_value(key: Option<&str>, value: &mut Value) {
    const PRESERVED_KEYS: &[&str] = &[
        "toolCallId",
        "elicitationId",
        "item_type",
        "message_id",
        "sessionUpdate",
        "type",
        "kind",
        "status",
        "path",
        "title",
        "reason",
        "updatedAt",
    ];
    if key.is_some_and(|name| PRESERVED_KEYS.contains(&name)) {
        return;
    }
    match value {
        Value::String(text) => {
            let limit = if matches!(key, Some("oldText" | "newText")) {
                ACTIVITY_DIFF_LIMIT_BYTES
            } else {
                ACTIVITY_STRING_LIMIT_BYTES
            };
            if text.len() > limit {
                *text = truncate_utf8_with_notice(text, limit);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                compact_json_value(None, item);
            }
        }
        Value::Object(map) => {
            for (child_key, child_value) in map.iter_mut() {
                compact_json_value(Some(child_key.as_str()), child_value);
            }
        }
        _ => {}
    }
}

fn truncate_utf8_with_notice(value: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let total = value.len();
    format!("{}\n… [truncated, {total} bytes total]", &value[..end])
}

fn row_to_artifact(row: &rusqlite::Row<'_>) -> rusqlite::Result<AttemptArtifact> {
    Ok(AttemptArtifact {
        id: row.get(0)?,
        attempt_id: row.get(1)?,
        session_id: row.get(2)?,
        artifact_type: row.get(3)?,
        title: row.get(4)?,
        content: row.get(5)?,
        uri: row.get(6)?,
        metadata: parse_json(row.get(7)?),
        created_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_agent(db: &Arc<Database>, id: &str) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (id, name, backend, config)
                 VALUES (?1, ?1, 'native', '{}')",
                [id],
            )
        })
        .unwrap();
    }

    #[test]
    fn task_control_context_matches_dispatch_scope_and_resumability() {
        let db = Arc::new(Database::open_memory().unwrap());
        for agent in ["a", "b"] {
            insert_agent(&db, agent);
        }
        let sessions = SessionManager::new(db.clone());
        for agent in ["a", "b"] {
            sessions.ensure(agent, None).unwrap();
        }
        db.conn().execute_batch(
            "INSERT INTO tasks(id,title,status,agent_id) VALUES('task','Task','pending','a'),('sibling','Sibling','pending','a');
             INSERT INTO work_attempts(id,session_id,task_id,runner,status,native_session_id,created_at) VALUES
              ('first','a','task','pi','completed','pi-first','2026-01-01'),
              ('interrupted','a','task','pi','interrupted','pi-last','2026-01-01'),
              ('b','b','task','pi','completed','b-native','2026-01-02'),
              ('runner','a','task','codex','completed','codex-native','2026-01-02'),
              ('sibling','a','sibling','pi','completed','sibling-native','2026-01-03'),
              ('failed','a','task','pi','failed','failed-native','2026-01-04'),
              ('blank','a','task','pi','completed','  ','2026-01-05'),
              ('opening','a','task','pi','preparing',NULL,'2026-01-06');"
        ).unwrap();
        for (agent, runner, id) in [
            ("a", "pi", "interrupted"),
            ("b", "pi", "b"),
            ("a", "codex", "runner"),
        ] {
            assert_eq!(
                sessions
                    .task_control_attempt("task", agent, runner, false)
                    .unwrap()
                    .unwrap()
                    .id,
                id
            );
        }
        assert!(sessions
            .task_control_attempt("task", "a", "claude", false)
            .unwrap()
            .is_none());
        assert!(sessions
            .task_control_attempt("missing", "a", "pi", false)
            .unwrap()
            .is_none());
        let active = sessions
            .task_control_attempt("task", "a", "pi", true)
            .unwrap()
            .unwrap();
        assert_eq!(active.id, "opening");
        assert!(active.native_session_id.is_none());

        assert_eq!(
            sessions
                .task_fork_source_session("task", "a", "pi")
                .unwrap()
                .as_deref(),
            Some("pi-last")
        );
        assert!(sessions
            .has_forkable_session("task", "a", Some("pi"))
            .unwrap());
        assert!(!sessions
            .has_forkable_session("task", "a", Some("claude"))
            .unwrap());
        assert!(!sessions.has_forkable_session("missing", "a", None).unwrap());
    }

    #[test]
    fn session_reads_clear_stale_failure_flags_without_erasing_history() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "reviewer");
        let manager = SessionManager::new(db.clone());
        manager.ensure("reviewer", None).unwrap();
        db.conn().execute_batch("UPDATE logical_sessions SET status='blocked';
            INSERT INTO tasks(id,title,status,agent_id) VALUES('cancelled','Old work','cancelled','reviewer');
            INSERT INTO work_attempts(id,session_id,task_id,runner,status,error_message)
              VALUES('old','reviewer','cancelled','codex','failed','Historical failure');").unwrap();
        assert_eq!(manager.get("reviewer").unwrap().status, "idle");
        assert_eq!(
            manager.get_attempt("old").unwrap().error_message.as_deref(),
            Some("Historical failure")
        );
        db.conn().execute_batch("INSERT INTO tasks(id,title,status,agent_id) VALUES('review','Review','blocked','reviewer');").unwrap();
        assert_eq!(manager.get("reviewer").unwrap().status, "blocked");
        db.conn()
            .execute("UPDATE tasks SET status='completed' WHERE id='review'", [])
            .unwrap();
        assert_eq!(manager.overview("reviewer").unwrap().session.status, "idle");
        db.conn().execute_batch("INSERT INTO work_attempts(id,session_id,runner,status) VALUES('active','reviewer','codex','running');").unwrap();
        assert_eq!(manager.get("reviewer").unwrap().status, "running");
    }

    #[test]
    fn session_status_includes_required_child_blockers_ahead_of_saved_wakeups() {
        for child_status in ["blocked", "waiting_for_input", "cancelled"] {
            let db = Arc::new(Database::open_memory().unwrap());
            insert_agent(&db, "owner");
            let manager = SessionManager::new(db.clone());
            manager.ensure("owner", None).unwrap();
            db.conn().execute_batch("INSERT INTO tasks(id,title,status,agent_id) VALUES('parent','Parent','in_progress','owner');
                INSERT INTO tasks(id,title,status,parent_task_id) VALUES('child','Review','blocked','parent');").unwrap();
            db.conn()
                .execute(
                    "UPDATE tasks SET status=?1 WHERE id='child'",
                    [child_status],
                )
                .unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "blocked");
            db.conn().execute_batch("INSERT INTO work_attempts(id,session_id,task_id,runner,status) VALUES('saved','owner','parent','codex','queued');").unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "blocked");
            db.conn()
                .execute(
                    "UPDATE work_attempts SET status='running' WHERE id='saved'",
                    [],
                )
                .unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "running");
            db.conn()
                .execute(
                    "UPDATE work_attempts SET status='queued' WHERE id='saved'",
                    [],
                )
                .unwrap();
            db.conn()
                .execute("UPDATE tasks SET blocks_parent=0 WHERE id='child'", [])
                .unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "queued");
            db.conn()
                .execute(
                    "UPDATE tasks SET blocks_parent=1,status='completed' WHERE id='child'",
                    [],
                )
                .unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "queued");
            db.conn()
                .execute(
                    "UPDATE work_attempts SET status='completed' WHERE id='saved'",
                    [],
                )
                .unwrap();
            assert_eq!(manager.get("owner").unwrap().status, "idle");
        }
    }

    #[test]
    fn ensuring_a_session_serializes_with_project_deletion() {
        let db = Arc::new(Database::open_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO projects (id, name) VALUES ('project-one', 'Project One');
                 INSERT INTO agents (id, name, backend, config, project_id)
                 VALUES ('atlas', 'Atlas', 'native', '{}', 'project-one');",
            )
        })
        .unwrap();
        let manager = SessionManager::new(db.clone());
        manager.ensure("atlas", Some("Before deletion")).unwrap();

        let projects = crate::projects::ProjectManager::new(db.clone());
        projects.begin_cascade("project-one").unwrap();
        let deleting_error = manager
            .ensure("atlas", Some("After deletion started"))
            .unwrap_err();
        assert!(deleting_error.to_string().contains("being deleted"));
        assert_eq!(
            manager.get("atlas").unwrap().title.as_deref(),
            Some("Before deletion")
        );

        projects.finish_cascade("project-one").unwrap();
        assert!(matches!(
            manager.ensure("atlas", Some("Stale request")),
            Err(Error::AgentNotFound { .. })
        ));
        let session_count = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM logical_sessions", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap();
        assert_eq!(session_count, 0);
    }

    #[test]
    fn session_timeline_and_attempt_lifecycle() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("Builder")).unwrap();
        db.with_conn(|conn| {
            conn.execute("INSERT INTO tasks (id, title) VALUES ('task-1', 'Build it')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status) VALUES (1, 'task-1', 'builder', 'queued')",
                [],
            )
            .unwrap();
        });

        let attempt = manager
            .create_attempt(
                "builder",
                "task-1",
                1,
                "codex",
                "task",
                "task",
                Some("task-1"),
                "Build it",
            )
            .unwrap();
        assert_eq!(attempt.status, "queued");
        assert!(attempt.response_queued_at.is_some());
        assert!(attempt.response_started_at.is_none());
        assert!(manager.has_active_attempts("builder").unwrap());

        let running = manager
            .transition_attempt(&attempt.id, "running", "Codex is working", None, None)
            .unwrap();
        assert!(running.response_started_at.is_some());
        manager
            .add_artifact(
                &attempt.id,
                "summary",
                "Implementation summary",
                Some("Done"),
                None,
                json!({}),
            )
            .unwrap();
        manager
            .transition_attempt(
                &attempt.id,
                "completed",
                "Implementation completed",
                Some("Done"),
                None,
            )
            .unwrap();
        assert!(!manager.has_active_attempts("builder").unwrap());

        let overview = manager.overview("builder").unwrap();
        assert_eq!(overview.session.status, "idle");
        assert!(overview.active_attempts.is_empty());
        assert_eq!(overview.artifacts.len(), 1);
        assert!(overview
            .recent_events
            .iter()
            .any(|event| event.event_type == "attempt_completed"));
    }

    #[test]
    fn response_phase_resets_after_waiting_without_rewriting_attempt_start() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("Builder")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title) VALUES ('task-1', 'Build it')",
                [],
            )?;
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status)
                 VALUES (1, 'task-1', 'builder', 'queued')",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let attempt = manager
            .create_attempt(
                "builder", "task-1", 1, "codex", "task", "task", None, "Build it",
            )
            .unwrap();
        manager
            .transition_attempt(&attempt.id, "running", "Responding", None, None)
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE work_attempts
                 SET started_at = '2020-01-01 00:00:00',
                     response_started_at = '2020-01-01 00:00:05'
                 WHERE id = ?1",
                [&attempt.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();

        let waiting = manager
            .transition_attempt(
                &attempt.id,
                "waiting_for_input",
                "Waiting for input",
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            waiting.response_started_at.as_deref(),
            Some("2020-01-01 00:00:05")
        );
        let resumed = manager
            .transition_attempt(&attempt.id, "running", "Responding again", None, None)
            .unwrap();

        assert_eq!(resumed.started_at.as_deref(), Some("2020-01-01 00:00:00"));
        assert_ne!(
            resumed.response_started_at.as_deref(),
            Some("2020-01-01 00:00:05")
        );
    }

    #[test]
    fn event_provenance_is_preserved() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "seo");
        let manager = SessionManager::new(db);
        manager.ensure("seo", None).unwrap();
        let event = manager
            .append_event(
                "seo",
                NewEvent {
                    attempt_id: None,
                    task_id: None,
                    source_type: "schedule",
                    source_id: Some("weekly-seo"),
                    event_type: "message_received",
                    summary: "Run the weekly SEO review",
                    payload: json!({ "cron": "0 9 * * 1" }),
                },
            )
            .unwrap();

        assert_eq!(event.source_type, "schedule");
        assert_eq!(event.source_id.as_deref(), Some("weekly-seo"));
        assert_eq!(event.payload["cron"], "0 9 * * 1");
    }

    #[test]
    fn task_activity_is_scoped_and_incremental() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("website")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title) VALUES ('task-1', 'First'), ('task-2', 'Second')",
                [],
            )?;
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status) VALUES
                    (1, 'task-1', 'builder', 'queued'),
                    (2, 'task-2', 'builder', 'queued')",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let first = manager
            .create_attempt(
                "builder", "task-1", 1, "codex", "task", "task", None, "First",
            )
            .unwrap();
        manager
            .create_attempt(
                "builder", "task-2", 2, "codex", "task", "task", None, "Second",
            )
            .unwrap();
        manager
            .transition_attempt(&first.id, "running", "Inspecting files", None, None)
            .unwrap();

        let initial = manager
            .task_activity("task-1", None, None, 100, 20)
            .unwrap();
        assert_eq!(initial.attempts.len(), 1);
        assert!(initial
            .events
            .iter()
            .all(|event| event.task_id.as_deref() == Some("task-1")));
        let last_id = initial.events.last().unwrap().id;

        manager
            .append_event(
                "builder",
                NewEvent {
                    attempt_id: Some(&first.id),
                    task_id: Some("task-1"),
                    source_type: "runner",
                    source_id: Some("codex"),
                    event_type: "runner_progress",
                    summary: "Ran tests",
                    payload: json!({}),
                },
            )
            .unwrap();
        let incremental = manager
            .task_activity("task-1", Some(last_id), None, 100, 20)
            .unwrap();
        assert_eq!(incremental.events.len(), 1);
        assert_eq!(incremental.events[0].summary, "Ran tests");
    }

    #[test]
    fn task_activity_orders_same_second_attempts_newest_first() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        db.conn().execute_batch("INSERT INTO tasks(id,title) VALUES('task','Retry task');
            INSERT INTO task_queue(id,task_id,agent_id,status) VALUES(1,'task','builder','failed'),(2,'task','builder','queued');").unwrap();
        let manager = SessionManager::new(db.clone());
        let failed = manager
            .create_attempt(
                "builder", "task", 1, "codex", "task", "task", None, "Original",
            )
            .unwrap();
        manager
            .transition_attempt(
                &failed.id,
                "failed",
                "Sign in required",
                None,
                Some("Authentication required"),
            )
            .unwrap();
        let retried = manager
            .create_attempt("builder", "task", 2, "codex", "task", "task", None, "Retry")
            .unwrap();
        db.conn()
            .execute(
                "UPDATE work_attempts SET created_at='2026-11-21 00:00:00' WHERE task_id='task'",
                [],
            )
            .unwrap();
        for after in [None, Some(0)] {
            let activity = manager.task_activity("task", after, None, 100, 1).unwrap();
            assert_eq!(activity.attempts.len(), 1);
            assert_eq!(activity.attempts[0].id, retried.id);
        }
    }

    #[test]
    fn task_activity_pages_back_through_older_events() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("website")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title) VALUES ('task-1', 'First')",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();

        for index in 0..7 {
            manager
                .append_event(
                    "builder",
                    NewEvent {
                        attempt_id: None,
                        task_id: Some("task-1"),
                        source_type: "runner",
                        source_id: Some("codex"),
                        event_type: "runner_progress",
                        summary: &format!("Event {index}"),
                        payload: json!({}),
                    },
                )
                .unwrap();
        }

        let latest = manager.task_activity("task-1", None, None, 3, 20).unwrap();
        assert_eq!(latest.events.len(), 3);
        assert!(latest.has_more_before);
        assert_eq!(latest.events[0].summary, "Event 4");

        let earlier = manager
            .task_activity("task-1", None, Some(latest.events[0].id), 3, 20)
            .unwrap();
        assert_eq!(earlier.events.len(), 3);
        assert!(earlier.has_more_before);
        assert_eq!(earlier.events[0].summary, "Event 1");
        assert_eq!(earlier.events[2].summary, "Event 3");

        let oldest = manager
            .task_activity("task-1", None, Some(earlier.events[0].id), 3, 20)
            .unwrap();
        assert_eq!(oldest.events.len(), 1);
        assert!(!oldest.has_more_before);
        assert_eq!(oldest.events[0].summary, "Event 0");
    }

    #[test]
    fn deleting_a_session_clears_task_and_queue_pointers() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("Builder")).unwrap();
        db.with_conn(|conn| {
            conn.execute("INSERT INTO tasks (id, title) VALUES ('task-1', 'Build it')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status) VALUES (1, 'task-1', 'builder', 'queued')",
                [],
            )
            .unwrap();
        });
        manager
            .create_attempt(
                "builder",
                "task-1",
                1,
                "codex",
                "task",
                "task",
                Some("task-1"),
                "Build it",
            )
            .unwrap();

        manager.delete("builder").unwrap();
        assert!(manager.get("builder").is_err());
        db.with_conn(|conn| {
            let pointers: (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT session_id, active_attempt_id FROM tasks WHERE id = 'task-1'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(pointers, (None, None));
            let queue_attempt: Option<String> = conn
                .query_row(
                    "SELECT attempt_id FROM task_queue WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(queue_attempt, None);
        });
    }

    #[test]
    fn terminal_attempt_cannot_be_revived_by_a_late_worker_transition() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("Builder")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title) VALUES ('task-1', 'Build it')",
                [],
            )?;
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status)
                 VALUES (1, 'task-1', 'builder', 'running')",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let attempt = manager
            .create_attempt(
                "builder", "task-1", 1, "codex", "task", "task", None, "Build it",
            )
            .unwrap();

        manager
            .transition_attempt(&attempt.id, "interrupted", "Stopped", None, None)
            .unwrap();
        let late_transition = manager
            .transition_attempt(&attempt.id, "running", "Started late", None, None)
            .unwrap();

        assert_eq!(late_transition.status, "interrupted");
        let events = manager.list_events("builder", None, 50).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "attempt_running"));
    }

    #[test]
    fn ensuring_existing_session_with_unchanged_title_does_not_bump_ui_revisions() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        let before_create = db.ui_revisions();

        let created = manager.ensure("builder", Some("Builder")).unwrap();
        assert_eq!(created.title.as_deref(), Some("Builder"));
        let after_create = db.ui_revisions();
        assert_eq!(after_create.seq, before_create.seq + 1);
        assert_eq!(after_create.sessions, before_create.sessions + 1);

        // Repeated ensures with the same title or None must be pure reads so
        // GET /api/sessions/* and GET /api/agents* never retrigger SSE loops.
        manager.ensure("builder", Some("Builder")).unwrap();
        manager.ensure("builder", None).unwrap();
        assert_eq!(db.ui_revisions(), after_create);

        let renamed = manager.ensure("builder", Some("Builder v2")).unwrap();
        assert_eq!(renamed.title.as_deref(), Some("Builder v2"));
        let after_rename = db.ui_revisions();
        assert_eq!(after_rename.seq, after_create.seq + 1);
        assert_eq!(after_rename.sessions, after_create.sessions + 1);

        manager.ensure("builder", Some("Builder v2")).unwrap();
        assert_eq!(db.ui_revisions(), after_rename);
    }

    #[test]
    fn task_activity_feed_slims_attempts_and_compacts_oversized_payloads() {
        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "builder");
        let manager = SessionManager::new(db.clone());
        manager.ensure("builder", Some("Builder")).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (id, title) VALUES ('task-heavy', 'Long training')",
                [],
            )?;
            conn.execute(
                "INSERT INTO task_queue (id, task_id, agent_id, status) VALUES
                    (1, 'task-heavy', 'builder', 'completed'),
                    (2, 'task-heavy', 'builder', 'completed')",
                [],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();

        let big_prompt = "P".repeat(20_000);
        let first_result = "First result ".repeat(2_000);
        let second_result = "Latest result summary";
        let first = manager
            .create_attempt(
                "builder",
                "task-heavy",
                1,
                "codex",
                "task",
                "task",
                None,
                &big_prompt,
            )
            .unwrap();
        manager
            .transition_attempt(&first.id, "completed", "Done 1", Some(&first_result), None)
            .unwrap();
        let second = manager
            .create_attempt(
                "builder",
                "task-heavy",
                2,
                "codex",
                "task",
                "task",
                None,
                &big_prompt,
            )
            .unwrap();
        manager
            .transition_attempt(&second.id, "completed", "Done 2", Some(second_result), None)
            .unwrap();

        // Omitted heavy catalog payload should be dropped in SQL.
        manager
            .append_event(
                "builder",
                NewEvent {
                    attempt_id: Some(&second.id),
                    task_id: Some("task-heavy"),
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "available_commands",
                    summary: "Commands",
                    payload: json!({ "available_commands": vec!["cmd"; 500] }),
                },
            )
            .unwrap();
        // Oversized tool output with multibyte UTF-8 and large _meta should compact safely.
        let huge_output = "日本語ログ出力".repeat(4_000);
        manager
            .append_event(
                "builder",
                NewEvent {
                    attempt_id: Some(&second.id),
                    task_id: Some("task-heavy"),
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "tool_call_update",
                    summary: "Completed training step",
                    payload: json!({
                        "toolCallId": "call-42",
                        "status": "completed",
                        "rawOutput": { "output": huge_output },
                        "_meta": { "blob": "m".repeat(10_000) }
                    }),
                },
            )
            .unwrap();
        // Elicitation payload must never be truncated even when large.
        let large_elicitation_desc = "E".repeat(20_000);
        manager
            .append_event(
                "builder",
                NewEvent {
                    attempt_id: Some(&second.id),
                    task_id: Some("task-heavy"),
                    source_type: "acp",
                    source_id: Some("codex"),
                    event_type: "elicitation_pending",
                    summary: "Needs input",
                    payload: json!({
                        "elicitationId": "elicit-1",
                        "mode": "form",
                        "message": large_elicitation_desc,
                        "requestedSchema": { "type": "object", "properties": { "a": { "type": "string" } } }
                    }),
                },
            )
            .unwrap();

        let feed = manager
            .task_activity_feed("task-heavy", None, None, 50, 20)
            .unwrap();
        assert_eq!(feed.attempts.len(), 2);
        assert_eq!(feed.attempts[0].id, second.id);
        assert!(feed.attempts[0].prompt.is_empty());
        assert_eq!(feed.attempts[0].result.as_deref(), Some(second_result));
        assert_eq!(feed.attempts[1].id, first.id);
        assert!(feed.attempts[1].prompt.is_empty());
        assert!(feed.attempts[1].result.is_none());

        let commands_event = feed
            .events
            .iter()
            .find(|event| event.event_type == "available_commands")
            .unwrap();
        assert_eq!(commands_event.payload, json!({}));

        let tool_event = feed
            .events
            .iter()
            .find(|event| event.event_type == "tool_call_update")
            .unwrap();
        assert_eq!(tool_event.payload["toolCallId"], "call-42");
        assert!(tool_event.payload.get("_meta").is_none());
        let compacted_output = tool_event.payload["rawOutput"]["output"].as_str().unwrap();
        assert!(compacted_output.contains("[truncated,"));
        assert!(compacted_output.len() < 18_000);

        let elicitation_event = feed
            .events
            .iter()
            .find(|event| event.event_type == "elicitation_pending")
            .unwrap();
        assert_eq!(
            elicitation_event.payload["message"].as_str().unwrap().len(),
            20_000
        );
    }

    #[test]
    fn long_running_task_queries_stay_fast_on_large_history() {
        use crate::tasks::board::{CreateTask, TaskBoard};
        use crate::tasks::conversation::TaskConversation;
        use std::time::Instant;

        let db = Arc::new(Database::open_memory().unwrap());
        insert_agent(&db, "trainer");
        let manager = SessionManager::new(db.clone());
        manager.ensure("trainer", Some("Trainer")).unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "12h VE-llama.cpp training run".to_string(),
                agent_id: Some("trainer".to_string()),
                ..Default::default()
            })
            .unwrap();

        // Populate a realistic 12+ hour training run: 1,500 messages, 200 attempts with
        // large prompts/results, and 20,000 session_events including oversized tool logs.
        let large_prompt = "prompt ".repeat(3_000);
        let large_result = "result ".repeat(3_000);
        let huge_tool_payload = json!({
            "toolCallId": "call-train",
            "status": "completed",
            "rawOutput": "step=1000 loss=1.423\n".repeat(4_000),
            "_meta": { "trace": "t".repeat(8_000) }
        })
        .to_string();
        let small_payload = json!({
            "toolCallId": "call-small",
            "status": "completed",
            "rawOutput": "ok"
        })
        .to_string();

        db.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            {
                let mut msg_stmt = tx.prepare(
                    "INSERT INTO task_messages (task_id, role, content, agent_id)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                let mut att_stmt = tx.prepare(
                    "INSERT INTO task_message_attachments (id, message_id, name, mime_type, data, size)
                     VALUES (?1, ?2, ?3, 'image/png', ?4, 16)",
                )?;
                for i in 0..1_500 {
                    let role = if i % 2 == 0 { "user" } else { "assistant" };
                    let agent = if role == "assistant" {
                        Some("trainer")
                    } else {
                        None
                    };
                    msg_stmt.execute(rusqlite::params![
                        &task.id,
                        role,
                        format!("Training checkpoint {i}: loss={:.4}", 2.5 - (i as f64 * 0.001)),
                        agent
                    ])?;
                    if i % 10 == 0 {
                        let msg_id = tx.last_insert_rowid();
                        att_stmt.execute(rusqlite::params![
                            format!("att-{i}"),
                            msg_id,
                            format!("loss-{i}.png"),
                            b"0123456789abcdef".as_slice()
                        ])?;
                    }
                }
            }
            {
                let mut attempt_stmt = tx.prepare(
                    "INSERT INTO work_attempts
                     (id, session_id, task_id, kind, runner, status, prompt, result, created_at)
                     VALUES (?1, 'trainer', ?2, 'task', 'codex', 'completed', ?3, ?4, ?5)",
                )?;
                for i in 0..200 {
                    attempt_stmt.execute(rusqlite::params![
                        format!("attempt-{i:04}"),
                        &task.id,
                        &large_prompt,
                        &large_result,
                        format!("2026-12-08 {:02}:{:02}:00", i / 60, i % 60),
                    ])?;
                }
            }
            {
                let mut event_stmt = tx.prepare(
                    "INSERT INTO session_events
                     (session_id, attempt_id, task_id, source_type, source_id, event_type, summary, payload)
                     VALUES ('trainer', 'attempt-0199', ?1, 'acp', 'codex', ?2, ?3, ?4)",
                )?;
                for i in 0..20_000 {
                    let (event_type, payload) = if i % 50 == 0 {
                        ("tool_call_update", huge_tool_payload.as_str())
                    } else {
                        ("tool_call_update", small_payload.as_str())
                    };
                    event_stmt.execute(rusqlite::params![
                        &task.id,
                        event_type,
                        format!("Step event {i}"),
                        payload,
                    ])?;
                }
            }
            tx.commit()?;
            Ok::<_, Error>(())
        })
        .unwrap();

        let conversation = TaskConversation::new(db.clone());
        let msg_start = Instant::now();
        let page = conversation
            .get_messages_page(&task.id, None, None, 60)
            .unwrap();
        let msg_elapsed = msg_start.elapsed();
        assert_eq!(page.messages.len(), 60);
        assert_eq!(page.total, 1_500);
        assert!(page.has_more_before);
        assert!(
            msg_elapsed.as_millis() < 100,
            "paginated message load took {:?} (expected <100ms)",
            msg_elapsed
        );

        let act_start = Instant::now();
        let activity = manager
            .task_activity_feed(&task.id, None, None, 250, 20)
            .unwrap();
        let act_elapsed = act_start.elapsed();
        assert_eq!(activity.attempts.len(), 20);
        assert_eq!(activity.events.len(), 250);
        assert!(activity.has_more_before);
        let serialized_activity = serde_json::to_vec(&activity).unwrap();
        assert!(
            act_elapsed.as_millis() < 100,
            "task_activity_feed took {:?} (expected <100ms)",
            act_elapsed
        );
        assert!(
            serialized_activity.len() < 300_000,
            "serialized activity payload unexpectedly large: {} bytes",
            serialized_activity.len()
        );
    }
}
