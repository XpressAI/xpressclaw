use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::db::Database;
use crate::error::{Error, Result};
use crate::message_artifacts::PublishedFileAttachment;
use crate::projects::ensure_project_accepts_work;
use crate::tasks::attachments::DecodedImageAttachment;
use crate::tasks::queue::{QueueItem, TaskQueue};
use crate::visualizations::{
    list_for_task_messages, store_task_message_visualizations, MessageVisualization,
    PreparedVisualization,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskMessageAttachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMessage {
    pub id: i64,
    pub task_id: String,
    /// Execution thread inside the Task that owns this message (ADR-050).
    #[serde(default)]
    pub thread_id: Option<String>,
    /// Agent that produced this reply; retained when the Task is reassigned.
    #[serde(default)]
    pub agent_id: Option<String>,
    pub role: String,
    pub content: String,
    pub timestamp: String,
    pub attachments: Vec<TaskMessageAttachment>,
    #[serde(default)]
    pub visualizations: Vec<MessageVisualization>,
}

/// Paginated slice of a task's durable chat messages in chronological (`id ASC`) order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMessagePage {
    pub messages: Vec<TaskMessage>,
    pub has_more_before: bool,
    pub has_more_after: bool,
    pub total: i64,
}

#[derive(Debug, Clone)]
pub struct PromptImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PromptTaskMessage {
    pub content: String,
    pub attachments: Vec<PromptImageAttachment>,
}

#[derive(Debug, Clone)]
pub struct TaskMessageAttachmentData {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// Manages conversation threads for tasks.
pub struct TaskConversation {
    db: Arc<Database>,
}

struct MessageExtras<'a> {
    thread_id: Option<&'a str>,
    image_attachments: &'a [DecodedImageAttachment],
    published_files: &'a [PublishedFileAttachment],
    attempt_id: Option<&'a str>,
    visualizations: &'a [PreparedVisualization],
}

pub(crate) struct FinalAssistantAttempt<'a> {
    pub(crate) task_id: &'a str,
    pub(crate) queue_id: i64,
    pub(crate) attempt_id: &'a str,
    pub(crate) completion_summary: &'a str,
    pub(crate) content: &'a str,
    pub(crate) visualizations: &'a [PreparedVisualization],
    pub(crate) published_files: &'a [PublishedFileAttachment],
}

impl TaskConversation {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Pin publication to the calling Agent's live turn before container I/O.
    /// Older harnesses omit the thread ID, but only one turn can own the lane.
    pub fn publication_attempt(
        &self,
        task_id: &str,
        agent_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<String>> {
        self.db
            .with_conn(|conn| Self::publication_attempt_on_conn(conn, task_id, agent_id, thread_id))
    }

    fn publication_attempt_on_conn(
        conn: &rusqlite::Connection,
        task_id: &str,
        agent_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(conn.query_row(
            "SELECT a.id FROM work_attempts a
             JOIN tasks t ON t.id=a.task_id
             JOIN task_threads th ON th.task_id=t.id AND th.id=COALESCE(a.thread_id,t.default_thread_id,t.id)
             JOIN agents owner ON owner.id=a.session_id
             WHERE t.id=?1 AND a.session_id=?2 AND a.status='running'
               AND (?3 IS NULL OR th.id=?3)
               AND COALESCE(th.agent_id,t.agent_id)=a.session_id
               AND owner.project_id IS t.project_id
               AND th.status NOT IN ('cancelled','completed')
               AND t.status NOT IN ('cancelled','completed')
               AND NOT EXISTS(SELECT 1 FROM connect_work WHERE kind='task_turn' AND local_id=t.id)",
            rusqlite::params![task_id, agent_id, thread_id],
            |row| row.get(0),
        ).optional()?)
    }

    pub fn publish_attempt_files(
        &self,
        task_id: &str,
        agent_id: &str,
        attempt_id: &str,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<Option<TaskMessage>> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        if Self::publication_attempt_on_conn(&tx, task_id, agent_id, None)?.as_deref()
            != Some(attempt_id)
        {
            return Ok(None);
        }
        let message = Self::insert_message_in_transaction(
            &tx,
            task_id,
            "assistant",
            content,
            MessageExtras {
                thread_id: None,
                image_attachments: attachments,
                published_files: &[],
                attempt_id: Some(attempt_id),
                visualizations: &[],
            },
        )?;
        tx.commit()?;
        Ok(Some(message))
    }

    pub fn add_message(&self, task_id: &str, role: &str, content: &str) -> Result<TaskMessage> {
        self.add_message_with_attachments(task_id, role, content, &[])
    }

    pub fn add_message_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        role: &str,
        content: &str,
    ) -> Result<TaskMessage> {
        self.add_message_for_thread_with_attempt(task_id, Some(thread_id), None, role, content)
    }

    pub fn add_message_for_thread_with_attempt(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        attempt_id: Option<&str>,
        role: &str,
        content: &str,
    ) -> Result<TaskMessage> {
        self.add_message_with_attachments_and_visualizations(
            task_id,
            role,
            content,
            MessageExtras {
                thread_id,
                image_attachments: &[],
                published_files: &[],
                attempt_id,
                visualizations: &[],
            },
        )
    }

    pub fn add_message_with_attachments(
        &self,
        task_id: &str,
        role: &str,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<TaskMessage> {
        self.add_message_for_thread_with_attachments(task_id, None, role, content, attachments)
    }

    pub fn add_message_for_thread_with_attachments(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        role: &str,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<TaskMessage> {
        self.add_message_with_attachments_and_visualizations(
            task_id,
            role,
            content,
            MessageExtras {
                thread_id,
                image_attachments: attachments,
                published_files: &[],
                attempt_id: None,
                visualizations: &[],
            },
        )
    }

    /// Commit a user-authored task message and its response attempt in one
    /// immediate transaction. A workflow continuation can therefore observe
    /// either both records or neither; it cannot claim an unqueued user
    /// message as part of its fixed-prompt response.
    pub fn add_user_message_with_attachments_and_enqueue(
        &self,
        task_id: &str,
        agent_id: Option<&str>,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<(TaskMessage, Option<QueueItem>)> {
        self.add_user_message_for_thread_with_attachments_and_enqueue(
            task_id,
            None,
            agent_id,
            content,
            attachments,
        )
    }

    pub fn add_user_message_for_thread_with_attachments_and_enqueue(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        agent_id: Option<&str>,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<(TaskMessage, Option<QueueItem>)> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let result = Self::add_user_message_for_thread_with_attachments_and_enqueue_in_transaction(
            &tx,
            task_id,
            thread_id,
            agent_id,
            content,
            attachments,
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn add_user_message_for_thread_with_attachments_and_enqueue_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: Option<&str>,
        agent_id: Option<&str>,
        content: &str,
        attachments: &[DecodedImageAttachment],
    ) -> Result<(TaskMessage, Option<QueueItem>)> {
        TaskQueue::ensure_locally_scheduled(tx, task_id)?;
        let resolved_thread_id =
            crate::tasks::threads::TaskThreadManager::resolve_thread_id_in_transaction(
                tx, task_id, thread_id,
            )?;
        let message = Self::insert_message_in_transaction(
            tx,
            task_id,
            "user",
            content,
            MessageExtras {
                thread_id: Some(&resolved_thread_id),
                image_attachments: attachments,
                published_files: &[],
                attempt_id: None,
                visualizations: &[],
            },
        )?;
        let continuation = agent_id
            .map(|agent_id| {
                TaskQueue::enqueue_continuation_for_thread_message_in_transaction(
                    tx,
                    task_id,
                    &resolved_thread_id,
                    agent_id,
                    message.id,
                    &message.timestamp,
                )
            })
            .transpose()?
            .flatten();
        Ok((message, continuation))
    }

    /// Persist a final assistant response and its copied visualizations/files
    /// in one transaction. A process crash can therefore expose neither a
    /// dangling content reference nor an ownerless artifact.
    pub fn add_final_assistant_message(
        &self,
        task_id: &str,
        content: &str,
        attempt_id: &str,
        visualizations: &[PreparedVisualization],
        published_files: &[PublishedFileAttachment],
    ) -> Result<TaskMessage> {
        self.add_message_with_attachments_and_visualizations(
            task_id,
            "assistant",
            content,
            MessageExtras {
                thread_id: None,
                image_attachments: &[],
                published_files,
                attempt_id: Some(attempt_id),
                visualizations,
            },
        )
    }

    fn add_message_with_attachments_and_visualizations(
        &self,
        task_id: &str,
        role: &str,
        content: &str,
        extras: MessageExtras<'_>,
    ) -> Result<TaskMessage> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let message = Self::insert_message_in_transaction(&tx, task_id, role, content, extras)?;
        tx.commit()?;
        Ok(message)
    }

    fn insert_message_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        role: &str,
        content: &str,
        extras: MessageExtras<'_>,
    ) -> Result<TaskMessage> {
        let project_id = tx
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
            ensure_project_accepts_work(tx, project_id)?;
        }
        let explicit_or_attempt_thread: Option<String> = match extras.thread_id {
            Some(tid) => Some(tid.to_string()),
            None => match extras.attempt_id {
                Some(attempt_id) => tx
                    .query_row(
                        "SELECT thread_id FROM work_attempts WHERE id = ?1 AND task_id = ?2",
                        rusqlite::params![attempt_id, task_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten(),
                None => None,
            },
        };
        let resolved_thread_id =
            crate::tasks::threads::TaskThreadManager::resolve_thread_id_in_transaction(
                tx,
                task_id,
                explicit_or_attempt_thread.as_deref(),
            )?;
        let agent_id: Option<String> = if role != "assistant" {
            None
        } else if let Some(attempt_id) = extras.attempt_id {
            tx.query_row(
                "SELECT session.agent_id FROM work_attempts attempt
                 JOIN logical_sessions session ON session.id = attempt.session_id
                 WHERE attempt.id = ?1 AND attempt.task_id = ?2",
                rusqlite::params![attempt_id, task_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            tx.query_row(
                "SELECT COALESCE(
                     (SELECT agent_id FROM task_threads WHERE id = ?1),
                     (SELECT agent_id FROM tasks WHERE id = ?2)
                 )",
                rusqlite::params![&resolved_thread_id, task_id],
                |row| row.get(0),
            )?
        };
        tx.execute(
            "INSERT INTO task_messages (task_id, thread_id, role, content, agent_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![task_id, &resolved_thread_id, role, content, agent_id],
        )?;

        let id = tx.last_insert_rowid();
        let mut stored_attachments =
            Vec::with_capacity(extras.image_attachments.len() + extras.published_files.len());
        for attachment in extras.image_attachments {
            let attachment_id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO task_message_attachments
                    (id, message_id, name, mime_type, data, size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    attachment_id,
                    id,
                    attachment.name,
                    attachment.mime_type,
                    attachment.data,
                    attachment.data.len() as i64,
                ],
            )?;
            stored_attachments.push(TaskMessageAttachment {
                id: attachment_id,
                name: attachment.name.clone(),
                mime_type: attachment.mime_type.clone(),
                size: attachment.data.len(),
            });
        }
        for attachment in extras.published_files {
            let attachment_id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO task_message_attachments
                    (id, message_id, name, mime_type, data, size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    attachment_id,
                    id,
                    attachment.name,
                    attachment.mime_type,
                    attachment.data,
                    attachment.data.len() as i64,
                ],
            )?;
            stored_attachments.push(TaskMessageAttachment {
                id: attachment_id,
                name: attachment.name.clone(),
                mime_type: attachment.mime_type.clone(),
                size: attachment.data.len(),
            });
        }
        let (task_id, thread_id, role, content, timestamp) = tx.query_row(
            "SELECT task_id, thread_id, role, content, timestamp FROM task_messages WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let stored_visualizations =
            store_task_message_visualizations(tx, id, extras.attempt_id, extras.visualizations)?;

        Ok(TaskMessage {
            id,
            task_id,
            thread_id,
            agent_id,
            role,
            content,
            timestamp,
            attachments: stored_attachments,
            visualizations: stored_visualizations,
        })
    }

    /// Insert a plain task-chat message inside a caller-owned transaction.
    /// Workflow continuation steps use this to commit the fixed prompt, its
    /// step execution, and the queued response cycle atomically.
    pub(crate) fn insert_text_message_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        role: &str,
        content: &str,
    ) -> Result<TaskMessage> {
        Self::insert_message_in_transaction(
            transaction,
            task_id,
            role,
            content,
            MessageExtras {
                thread_id: None,
                image_attachments: &[],
                published_files: &[],
                attempt_id: None,
                visualizations: &[],
            },
        )
    }

    pub(crate) fn insert_text_message_for_thread_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        task_id: &str,
        thread_id: &str,
        role: &str,
        content: &str,
    ) -> Result<TaskMessage> {
        Self::insert_message_in_transaction(
            transaction,
            task_id,
            role,
            content,
            MessageExtras {
                thread_id: Some(thread_id),
                image_attachments: &[],
                published_files: &[],
                attempt_id: None,
                visualizations: &[],
            },
        )
    }

    /// Commit the final Task reply and terminal attempt/queue state together.
    /// Cancellation and completion therefore have one SQLite serialization
    /// point, and a failed attachment/message write leaves the running work
    /// retryable instead of exposing a completed attempt without its reply.
    pub(crate) fn complete_final_assistant_attempt(
        &self,
        completion: FinalAssistantAttempt<'_>,
    ) -> Result<Option<TaskMessage>> {
        let waiting = crate::workers::native::needs_user_input(completion.content);
        self.complete_final_attempt(completion, waiting)
    }

    /// A command result is data even if its output contains a question.
    pub(crate) fn complete_final_command_attempt(
        &self,
        completion: FinalAssistantAttempt<'_>,
    ) -> Result<Option<TaskMessage>> {
        self.complete_final_attempt(completion, false)
    }

    fn complete_final_attempt(
        &self,
        completion: FinalAssistantAttempt<'_>,
        waiting: bool,
    ) -> Result<Option<TaskMessage>> {
        let conn = self.db.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let attempt = tx
            .query_row(
                "SELECT attempt.session_id, attempt.runner, attempt.thread_id
                 FROM work_attempts attempt
                 JOIN task_queue queue
                   ON queue.id = ?1 AND queue.attempt_id = attempt.id
                 WHERE attempt.id = ?2 AND attempt.task_id = ?3
                   AND attempt.queue_id = ?1
                   AND attempt.status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                   AND queue.status = 'running'",
                rusqlite::params![
                    completion.queue_id,
                    completion.attempt_id,
                    completion.task_id
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((session_id, runner, attempt_thread_id)) = attempt else {
            tx.commit()?;
            return Ok(None);
        };
        let resolved_thread_id =
            crate::tasks::threads::TaskThreadManager::resolve_thread_id_in_transaction(
                &tx,
                completion.task_id,
                attempt_thread_id.as_deref(),
            )?;

        let message = Self::insert_message_in_transaction(
            &tx,
            completion.task_id,
            "assistant",
            completion.content,
            MessageExtras {
                thread_id: Some(&resolved_thread_id),
                image_attachments: &[],
                published_files: completion.published_files,
                attempt_id: Some(completion.attempt_id),
                visualizations: completion.visualizations,
            },
        )?;
        let attempt_updated = tx.execute(
            "UPDATE work_attempts
             SET status = 'completed', completed_at = CURRENT_TIMESTAMP,
                 result = ?1, error_message = NULL
             WHERE id = ?2
               AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')",
            rusqlite::params![completion.content, completion.attempt_id],
        )?;
        let queue_updated = tx.execute(
            "UPDATE task_queue
             SET status = 'completed', completed_at = CURRENT_TIMESTAMP,
                 harness_response = ?1
             WHERE id = ?2 AND attempt_id = ?3 AND status = 'running'",
            rusqlite::params![
                completion.content,
                completion.queue_id,
                completion.attempt_id
            ],
        )?;
        if attempt_updated != 1 || queue_updated != 1 {
            return Err(Error::Task(
                "native completion lost its running attempt or queue lease".into(),
            ));
        }
        tx.execute(
            "UPDATE tasks SET active_attempt_id = NULL, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1 AND active_attempt_id = ?2",
            rusqlite::params![completion.task_id, completion.attempt_id],
        )?;
        crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
            &tx,
            &resolved_thread_id,
            "completed",
            Some(completion.attempt_id),
        )?;
        // Publish the question and its input requirement in one commit. A
        // queued successor already owns the thread and must keep its status.
        if waiting {
            tx.execute(
                "UPDATE task_threads SET status='waiting_for_input', updated_at=CURRENT_TIMESTAMP
                 WHERE id=?1 AND task_id=?2 AND status='idle' AND active_attempt_id IS NULL",
                rusqlite::params![resolved_thread_id, completion.task_id],
            )?;
            super::board::TaskBoard::refresh_execution_status_on_conn(
                &tx,
                completion.task_id,
                super::board::TaskStatus::InProgress,
            )?;
        }
        tx.execute(
            "UPDATE logical_sessions
             SET status = CASE
                    WHEN EXISTS(
                        SELECT 1 FROM work_attempts
                        WHERE session_id = ?1
                          AND status IN ('preparing', 'running', 'review')
                    ) THEN 'running'
                    WHEN EXISTS(
                        SELECT 1 FROM work_attempts
                        WHERE session_id = ?1 AND status = 'queued'
                    ) THEN 'queued'
                    WHEN EXISTS(
                        SELECT 1 FROM task_threads th
                        JOIN tasks t ON t.id = th.task_id
                        WHERE COALESCE(th.agent_id, t.agent_id) = ?1
                          AND th.status = 'waiting_for_input'
                          AND t.status NOT IN ('completed', 'cancelled')
                    ) OR EXISTS(
                        SELECT 1 FROM tasks t
                        WHERE t.agent_id = ?1 AND t.status = 'waiting_for_input'
                          AND NOT EXISTS (SELECT 1 FROM task_threads th WHERE th.task_id = t.id AND th.status = 'waiting_for_input')
                    ) THEN 'waiting_for_input'
                    WHEN EXISTS(
                        SELECT 1 FROM task_threads th
                        JOIN tasks t ON t.id = th.task_id
                        WHERE COALESCE(th.agent_id, t.agent_id) = ?1
                          AND th.status = 'blocked'
                          AND t.status NOT IN ('completed', 'cancelled')
                    ) OR EXISTS(
                        SELECT 1 FROM tasks t
                        WHERE t.agent_id = ?1 AND t.status = 'blocked'
                          AND NOT EXISTS (SELECT 1 FROM task_threads th WHERE th.task_id = t.id AND th.status = 'blocked')
                    ) THEN 'blocked'
                    ELSE 'idle'
                 END,
                 latest_summary = ?2, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1",
            rusqlite::params![session_id, completion.completion_summary],
        )?;
        tx.execute(
            "INSERT INTO session_events
             (session_id, attempt_id, task_id, thread_id, source_type, source_id,
              event_type, summary, payload)
             VALUES (?1, ?2, ?3, ?4, 'runner', ?5, 'attempt_completed', ?6, ?7)",
            rusqlite::params![
                session_id,
                completion.attempt_id,
                completion.task_id,
                &resolved_thread_id,
                runner,
                completion.completion_summary,
                json!({ "status": "completed", "error": null }).to_string(),
            ],
        )?;
        tx.commit()?;
        Ok(Some(message))
    }

    pub fn update_message_content(&self, message_id: i64, content: &str) -> Result<()> {
        let conn = self.db.conn();
        conn.execute(
            "UPDATE task_messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![content, message_id],
        )?;
        Ok(())
    }

    pub fn get_messages(&self, task_id: &str) -> Result<Vec<TaskMessage>> {
        self.get_messages_after(task_id, None)
    }

    pub fn get_messages_after(
        &self,
        task_id: &str,
        after_id: Option<i64>,
    ) -> Result<Vec<TaskMessage>> {
        self.get_messages_after_for_thread(task_id, None, after_id)
    }

    pub fn get_messages_after_for_thread(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        after_id: Option<i64>,
    ) -> Result<Vec<TaskMessage>> {
        let pivot = after_id.unwrap_or(0);
        let conn = self.db.conn();
        let resolved_thread = match crate::tasks::threads::TaskThreadManager::resolve_thread_id_read(
            &conn, task_id, thread_id,
        ) {
            Ok(id) => id,
            Err(Error::TaskNotFound { .. }) if thread_id.is_none() => task_id.to_string(),
            Err(error) => return Err(error),
        };
        let mut stmt = conn.prepare(
            "SELECT id, task_id, thread_id, agent_id, role, content, timestamp
             FROM task_messages
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND id > ?3
             ORDER BY id ASC",
        )?;

        let mut messages: Vec<TaskMessage> = stmt
            .query_map(
                rusqlite::params![task_id, resolved_thread, pivot],
                row_to_task_message,
            )?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);

        Self::hydrate_messages_in_conn(&conn, &mut messages)?;
        Ok(messages)
    }

    /// Return one bounded page of task messages in chronological (`id ASC`) order.
    ///
    /// - Neither `after_id` nor `before_id`: newest `limit` messages (`has_more_before` when older exist).
    /// - `before_id`: newest `limit` messages strictly older than `before_id`.
    /// - `after_id`: oldest `limit` messages strictly newer than `after_id`.
    pub fn get_messages_page(
        &self,
        task_id: &str,
        after_id: Option<i64>,
        before_id: Option<i64>,
        limit: i64,
    ) -> Result<TaskMessagePage> {
        self.get_messages_page_for_thread(task_id, None, after_id, before_id, limit)
    }

    pub fn get_messages_page_for_thread(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        after_id: Option<i64>,
        before_id: Option<i64>,
        limit: i64,
    ) -> Result<TaskMessagePage> {
        if after_id.is_some() && before_id.is_some() {
            return Err(Error::Task(
                "task messages accept either 'after_id' or 'before_id', not both".to_string(),
            ));
        }
        let limit = limit.max(1);
        let fetch_limit = limit.saturating_add(1);
        let conn = self.db.conn();
        let resolved_thread = match crate::tasks::threads::TaskThreadManager::resolve_thread_id_read(
            &conn, task_id, thread_id,
        ) {
            Ok(id) => id,
            Err(Error::TaskNotFound { .. }) if thread_id.is_none() => task_id.to_string(),
            Err(error) => return Err(error),
        };
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM task_messages
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2",
            rusqlite::params![task_id, &resolved_thread],
            |row| row.get(0),
        )?;

        let (sql, pivot, descending) = if let Some(after) = after_id {
            (
                "SELECT id, task_id, thread_id, agent_id, role, content, timestamp
                 FROM task_messages
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND id > ?3
                 ORDER BY id ASC LIMIT ?4",
                after,
                false,
            )
        } else if let Some(before) = before_id {
            (
                "SELECT id, task_id, thread_id, agent_id, role, content, timestamp
                 FROM task_messages
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND id < ?3
                 ORDER BY id DESC LIMIT ?4",
                before,
                true,
            )
        } else {
            (
                "SELECT id, task_id, thread_id, agent_id, role, content, timestamp
                 FROM task_messages
                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND id > ?3
                 ORDER BY id DESC LIMIT ?4",
                -1,
                true,
            )
        };

        let mut stmt = conn.prepare(sql)?;
        let mut messages: Vec<TaskMessage> = stmt
            .query_map(
                rusqlite::params![task_id, &resolved_thread, pivot, fetch_limit],
                row_to_task_message,
            )?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);

        let has_more = messages.len() > limit as usize;
        if has_more {
            messages.truncate(limit as usize);
        }
        if descending {
            messages.reverse();
        }

        Self::hydrate_messages_in_conn(&conn, &mut messages)?;

        Ok(TaskMessagePage {
            messages,
            has_more_before: descending && has_more,
            has_more_after: !descending && has_more,
            total,
        })
    }

    pub fn latest_assistant_content(&self, task_id: &str) -> Result<Option<String>> {
        self.latest_assistant_content_for_thread(task_id, None)
    }

    pub fn latest_assistant_content_for_thread(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.db.conn();
        let resolved_thread = match crate::tasks::threads::TaskThreadManager::resolve_thread_id_read(
            &conn, task_id, thread_id,
        ) {
            Ok(id) => id,
            Err(Error::TaskNotFound { .. }) if thread_id.is_none() => task_id.to_string(),
            Err(error) => return Err(error),
        };
        conn.query_row(
            "SELECT content FROM task_messages
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2 AND role = 'assistant'
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![task_id, resolved_thread],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
    }

    fn hydrate_messages_in_conn(
        conn: &rusqlite::Connection,
        messages: &mut [TaskMessage],
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let message_ids: Vec<i64> = messages.iter().map(|message| message.id).collect();
        let mut attachments_by_message: HashMap<i64, Vec<TaskMessageAttachment>> = HashMap::new();
        for chunk in message_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT message_id, id, name, mime_type, size
                 FROM task_message_attachments
                 WHERE message_id IN ({placeholders})
                 ORDER BY message_id, created_at, id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                let message_id: i64 = row.get(0)?;
                let attachment = TaskMessageAttachment {
                    id: row.get(1)?,
                    name: row.get(2)?,
                    mime_type: row.get(3)?,
                    size: row.get::<_, i64>(4)? as usize,
                };
                Ok((message_id, attachment))
            })?;
            for row in rows {
                let (message_id, attachment) = row?;
                attachments_by_message
                    .entry(message_id)
                    .or_default()
                    .push(attachment);
            }
        }
        let mut visualizations_by_message = list_for_task_messages(conn, &message_ids)?;
        for message in messages.iter_mut() {
            if let Some(attachments) = attachments_by_message.remove(&message.id) {
                message.attachments = attachments;
            }
            if let Some(visualizations) = visualizations_by_message.remove(&message.id) {
                message.visualizations = visualizations;
            }
        }
        Ok(())
    }

    /// Load user text and binary images that arrived after the previous turn began.
    pub fn get_user_messages_since(
        &self,
        task_id: &str,
        since: Option<&str>,
    ) -> Result<Vec<PromptTaskMessage>> {
        self.get_user_messages_for_response(task_id, None, since, None)
    }

    /// Load the user messages owned by one response attempt. Message IDs are
    /// the durable ordering boundary; `since` is retained only as a fallback
    /// for legacy attempts that predate explicit trigger-message ownership.
    pub fn get_user_messages_for_response(
        &self,
        task_id: &str,
        after_message_id: Option<i64>,
        since: Option<&str>,
        through_message_id: Option<i64>,
    ) -> Result<Vec<PromptTaskMessage>> {
        self.get_user_messages_for_attempt(
            task_id,
            after_message_id,
            since,
            through_message_id,
            None,
        )
    }

    pub(crate) fn get_user_messages_for_attempt(
        &self,
        task_id: &str,
        after_message_id: Option<i64>,
        since: Option<&str>,
        through_message_id: Option<i64>,
        attempt_id: Option<&str>,
    ) -> Result<Vec<PromptTaskMessage>> {
        self.get_user_messages_for_attempt_in_thread(
            task_id,
            None,
            after_message_id,
            since,
            through_message_id,
            attempt_id,
        )
    }

    pub(crate) fn get_user_messages_for_attempt_in_thread(
        &self,
        task_id: &str,
        thread_id: Option<&str>,
        after_message_id: Option<i64>,
        since: Option<&str>,
        through_message_id: Option<i64>,
        attempt_id: Option<&str>,
    ) -> Result<Vec<PromptTaskMessage>> {
        let conn = self.db.conn();
        let resolved_thread = match crate::tasks::threads::TaskThreadManager::resolve_thread_id_read(
            &conn, task_id, thread_id,
        ) {
            Ok(id) => id,
            Err(Error::TaskNotFound { .. }) if thread_id.is_none() => task_id.to_string(),
            Err(error) => return Err(error),
        };
        let mut stmt = conn.prepare(
            "SELECT id, content FROM task_messages
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?6 AND role = 'user'
               AND (
                   (?2 IS NOT NULL AND id > ?2)
                   OR (?2 IS NULL AND (?3 IS NULL OR timestamp >= ?3))
               )
               AND (?4 IS NULL OR id <= ?4)
               AND (?5 IS NULL OR NOT EXISTS (SELECT 1 FROM workflow_step_executions e
                   WHERE e.continuation_prompt_message_id=task_messages.id
                     AND e.continuation_attempt_id IS NOT ?5))
             ORDER BY id ASC",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(
                rusqlite::params![
                    task_id,
                    after_message_id,
                    since,
                    through_message_id,
                    attempt_id,
                    resolved_thread
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);

        let mut attachment_stmt = conn.prepare(
            "SELECT name, mime_type, data
             FROM task_message_attachments WHERE message_id = ?1 ORDER BY created_at, id",
        )?;
        rows.into_iter()
            .map(|(message_id, content)| {
                let attachments = attachment_stmt
                    .query_map([message_id], |row| {
                        Ok(PromptImageAttachment {
                            name: row.get(0)?,
                            mime_type: row.get(1)?,
                            data: row.get(2)?,
                        })
                    })?
                    .collect::<std::result::Result<_, _>>()?;
                Ok(PromptTaskMessage {
                    content,
                    attachments,
                })
            })
            .collect()
    }

    pub fn get_attachment(
        &self,
        task_id: &str,
        message_id: i64,
        attachment_id: &str,
    ) -> Result<Option<TaskMessageAttachmentData>> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(
            "SELECT a.name, a.mime_type, a.data
             FROM task_message_attachments a
             JOIN task_messages m ON m.id = a.message_id
             WHERE m.task_id = ?1 AND m.id = ?2 AND a.id = ?3",
        )?;
        let mut rows = stmt.query(rusqlite::params![task_id, message_id, attachment_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(TaskMessageAttachmentData {
            name: row.get(0)?,
            mime_type: row.get(1)?,
            data: row.get(2)?,
        }))
    }
}

fn row_to_task_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskMessage> {
    Ok(TaskMessage {
        id: row.get(0)?,
        task_id: row.get(1)?,
        thread_id: row.get(2)?,
        agent_id: row.get(3)?,
        role: row.get(4)?,
        content: row.get(5)?,
        timestamp: row.get(6)?,
        attachments: Vec::new(),
        visualizations: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::registry::AgentRegistry;
    use crate::sessions::SessionManager;
    use crate::tasks::board::{CreateTask, TaskBoard};
    use crate::tasks::queue::TaskQueue;

    #[test]
    fn stores_attachment_metadata_and_loads_prompt_bytes() {
        let db = Arc::new(Database::open_memory().unwrap());
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Inspect screenshot".to_string(),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db);
        let image = DecodedImageAttachment {
            name: "screen.png".to_string(),
            mime_type: "image/png".to_string(),
            data: b"\x89PNG\r\n\x1a\nbytes".to_vec(),
        };

        let created = conversation
            .add_message_with_attachments(&task.id, "user", "What is wrong?", &[image])
            .unwrap();
        assert_eq!(created.attachments.len(), 1);
        let messages = conversation.get_messages(&task.id).unwrap();
        assert_eq!(messages[0].attachments[0].name, "screen.png");
        assert_eq!(messages[0].attachments[0].size, 13);

        let prompt = conversation
            .get_user_messages_since(&task.id, None)
            .unwrap();
        assert_eq!(prompt[0].content, "What is wrong?");
        assert_eq!(prompt[0].attachments[0].data, b"\x89PNG\r\n\x1a\nbytes");

        let downloaded = conversation
            .get_attachment(&task.id, created.id, &created.attachments[0].id)
            .unwrap()
            .unwrap();
        assert_eq!(downloaded.mime_type, "image/png");
        assert_eq!(downloaded.data, b"\x89PNG\r\n\x1a\nbytes");
    }

    #[test]
    fn stores_final_presentation_with_its_assistant_message() {
        let db = Arc::new(Database::open_memory().unwrap());
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Build a deck".to_string(),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db);
        let file = PublishedFileAttachment {
            name: "Review.pptx".into(),
            mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                .into(),
            data: b"pptx bytes".to_vec(),
        };

        let message = conversation
            .add_final_assistant_message(
                &task.id,
                "The checked deck is attached.",
                "attempt-1",
                &[],
                &[file],
            )
            .unwrap();
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].name, "Review.pptx");
        let downloaded = conversation
            .get_attachment(&task.id, message.id, &message.attachments[0].id)
            .unwrap()
            .unwrap();
        assert_eq!(downloaded.data, b"pptx bytes");
    }

    fn running_attempt(db: &Arc<Database>) -> (String, i64, String) {
        AgentRegistry::new(db.clone())
            .ensure("atlas", "generic")
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Build a deck".to_string(),
                agent_id: Some("atlas".to_string()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
        let item = queue.claim("atlas").unwrap().unwrap();
        let attempt_id = item.attempt_id.clone().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(&attempt_id, "running", "Working", None, None)
            .unwrap();
        (task.id, item.id, attempt_id)
    }

    #[test]
    fn reply_keeps_its_producing_agent_after_task_reassignment() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (task_id, _, attempt_id) = running_attempt(&db);
        let conversation = TaskConversation::new(db.clone());
        let streaming = conversation.add_message(&task_id, "assistant", "").unwrap();
        AgentRegistry::new(db.clone())
            .ensure("other", "generic")
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE tasks SET agent_id = 'other' WHERE id = ?1",
                [&task_id],
            )
        })
        .unwrap();
        let reply = conversation
            .add_final_assistant_message(
                &task_id,
                "[Download](/tmp/report.pdf)",
                &attempt_id,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(reply.agent_id.as_deref(), Some("atlas"));
        conversation
            .update_message_content(streaming.id, "Finished streaming")
            .unwrap();
        let user = conversation
            .add_message(&task_id, "user", "Thanks")
            .unwrap();
        assert!(user.agent_id.is_none());
        let messages = conversation.get_messages(&task_id).unwrap();
        assert_eq!(messages[0].agent_id.as_deref(), Some("atlas"));
        assert_eq!(messages[1].agent_id.as_deref(), Some("atlas"));
        assert!(messages[2].agent_id.is_none());
    }

    #[test]
    fn command_output_cannot_answer_a_sibling_or_ask_a_question() {
        use crate::tasks::threads::{TaskThreadManager, UpdateTaskThread};
        let db = Arc::new(Database::open_memory().unwrap());
        let (task_id, queue_id, attempt_id) = running_attempt(&db);
        let threads = TaskThreadManager::new(db.clone());
        let side = threads.create(&task_id, &Default::default()).unwrap();
        threads
            .update(
                &task_id,
                &side.id,
                &UpdateTaskThread {
                    status: Some("waiting_for_input".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        TaskConversation::new(db.clone())
            .complete_final_command_attempt(FinalAssistantAttempt {
                task_id: &task_id,
                queue_id,
                attempt_id: &attempt_id,
                completion_summary: "Command succeeded",
                content: "NEEDS_USER_INPUT: test fixture",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        let board = TaskBoard::new(db);
        assert!(!board.complete_command_if_ready(&task_id).unwrap());
        assert_eq!(threads.get(&task_id).unwrap().status, "idle");
        assert_eq!(threads.get(&side.id).unwrap().status, "waiting_for_input");
    }

    #[test]
    fn final_reply_and_terminal_attempt_state_commit_atomically() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (task_id, queue_id, attempt_id) = running_attempt(&db);
        let file = PublishedFileAttachment {
            name: "Review.pptx".into(),
            mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                .into(),
            data: b"pptx bytes".to_vec(),
        };

        let message = TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task_id,
                queue_id,
                attempt_id: &attempt_id,
                completion_summary: "Deck complete",
                content: "The deck is attached.",
                visualizations: &[],
                published_files: &[file],
            })
            .unwrap()
            .unwrap();

        assert_eq!(message.attachments.len(), 1);
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(&attempt_id)
                .unwrap()
                .status,
            "completed"
        );
        assert_eq!(
            TaskQueue::new(db.clone()).get(queue_id).unwrap().status,
            "completed"
        );
        let active_attempt = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT active_attempt_id FROM tasks WHERE id = ?1",
                    [&task_id],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .unwrap();
        assert!(active_attempt.is_none());
        let completed_events = SessionManager::new(db)
            .list_events("atlas", None, 100)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "attempt_completed")
            .count();
        assert_eq!(completed_events, 1);
    }

    #[test]
    fn failed_final_reply_write_leaves_attempt_and_queue_running() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (task_id, queue_id, attempt_id) = running_attempt(&db);
        let invalid_visualization = PreparedVisualization {
            reference_index: 0,
            title: "Invalid".into(),
            mode: "normal".into(),
            status: "ready".into(),
            error_code: None,
            content: None,
            content_sha256: None,
            size: None,
        };

        let result = TaskConversation::new(db.clone()).complete_final_assistant_attempt(
            FinalAssistantAttempt {
                task_id: &task_id,
                queue_id,
                attempt_id: &attempt_id,
                completion_summary: "Deck complete",
                content: "The deck is attached.",
                visualizations: &[invalid_visualization],
                published_files: &[],
            },
        );

        assert!(result.is_err());
        assert!(TaskConversation::new(db.clone())
            .get_messages(&task_id)
            .unwrap()
            .is_empty());
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(&attempt_id)
                .unwrap()
                .status,
            "running"
        );
        assert_eq!(TaskQueue::new(db).get(queue_id).unwrap().status, "running");
    }

    #[test]
    fn cancelled_attempt_cannot_publish_a_late_final_reply() {
        let db = Arc::new(Database::open_memory().unwrap());
        let (task_id, queue_id, attempt_id) = running_attempt(&db);
        SessionManager::new(db.clone())
            .transition_attempt(&attempt_id, "cancelled", "Cancelled", None, None)
            .unwrap();

        let message = TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(FinalAssistantAttempt {
                task_id: &task_id,
                queue_id,
                attempt_id: &attempt_id,
                completion_summary: "Too late",
                content: "This must not appear.",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap();

        assert!(message.is_none());
        assert!(TaskConversation::new(db)
            .get_messages(&task_id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn paginates_messages_with_cursors_and_scoped_attachments_and_visualizations() {
        let db = Arc::new(Database::open_memory().unwrap());
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Long training run".to_string(),
                ..Default::default()
            })
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let mut created_ids = Vec::new();
        for index in 0..7 {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            let attachments = if index == 1 || index == 5 {
                vec![DecodedImageAttachment {
                    name: format!("chart-{index}.png"),
                    mime_type: "image/png".to_string(),
                    data: format!("png-bytes-{index}").into_bytes(),
                }]
            } else {
                Vec::new()
            };
            let msg = conversation
                .add_message_with_attachments(
                    &task.id,
                    role,
                    &format!("Message {index}"),
                    &attachments,
                )
                .unwrap();
            if index == 2 || index == 6 {
                let html = format!("<div>viz-{index}</div>");
                let digest = "0".repeat(64);
                db.with_conn(|conn| {
                    conn.execute(
                        "INSERT INTO message_visualizations
                         (id, task_message_id, reference_index, title, display_mode,
                          status, content, content_sha256, size, retrieval_token)
                         VALUES (?1, ?2, 0, ?3, 'normal', 'ready', ?4, ?5, ?6, ?7)",
                        rusqlite::params![
                            format!("viz-{index}"),
                            msg.id,
                            format!("Chart {index}"),
                            html,
                            digest,
                            html.len() as i64,
                            format!("token-{index}"),
                        ],
                    )
                })
                .unwrap();
            }
            created_ids.push(msg.id);
        }

        // Latest page (newest 3 messages in chronological ASC order).
        let latest = conversation
            .get_messages_page(&task.id, None, None, 3)
            .unwrap();
        assert_eq!(latest.total, 7);
        assert!(latest.has_more_before);
        assert!(!latest.has_more_after);
        assert_eq!(
            latest.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            created_ids[4..7]
        );
        assert!(latest.messages[0].attachments.is_empty());
        assert_eq!(latest.messages[1].attachments.len(), 1);
        assert_eq!(latest.messages[1].attachments[0].name, "chart-5.png");
        assert!(latest.messages[1].visualizations.is_empty());
        assert_eq!(latest.messages[2].visualizations.len(), 1);
        assert_eq!(latest.messages[2].visualizations[0].title, "Chart 6");

        // Page backwards before the oldest item of the latest page.
        let middle = conversation
            .get_messages_page(&task.id, None, Some(latest.messages[0].id), 3)
            .unwrap();
        assert_eq!(middle.total, 7);
        assert!(middle.has_more_before);
        assert!(!middle.has_more_after);
        assert_eq!(
            middle.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            created_ids[1..4]
        );
        assert_eq!(middle.messages[0].attachments.len(), 1);
        assert_eq!(middle.messages[0].attachments[0].name, "chart-1.png");
        assert_eq!(middle.messages[1].visualizations.len(), 1);
        assert_eq!(middle.messages[1].visualizations[0].title, "Chart 2");

        // Final oldest page.
        let oldest = conversation
            .get_messages_page(&task.id, None, Some(middle.messages[0].id), 3)
            .unwrap();
        assert_eq!(oldest.total, 7);
        assert!(!oldest.has_more_before);
        assert!(!oldest.has_more_after);
        assert_eq!(
            oldest.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            created_ids[0..1]
        );

        // Forward pagination with after_id.
        let forward = conversation
            .get_messages_page(&task.id, Some(created_ids[2]), None, 2)
            .unwrap();
        assert_eq!(forward.total, 7);
        assert!(!forward.has_more_before);
        assert!(forward.has_more_after);
        assert_eq!(
            forward.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            created_ids[3..5]
        );

        // Reject combining after_id and before_id.
        assert!(conversation
            .get_messages_page(&task.id, Some(created_ids[1]), Some(created_ids[5]), 3)
            .is_err());

        // Latest assistant content helper returns the newest assistant message only.
        assert_eq!(
            conversation
                .latest_assistant_content(&task.id)
                .unwrap()
                .as_deref(),
            Some("Message 5")
        );
    }
}
