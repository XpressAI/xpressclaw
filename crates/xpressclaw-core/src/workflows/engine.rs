#[path = "parallel.rs"]
mod parallel;

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{NaiveDateTime, TimeZone, Utc};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, info, warn};

use crate::agents::registry::AgentRegistry;
use crate::conversations::{ConversationManager, ConversationMessage, SendMessage};
use crate::db::Database;
use crate::error::{Error, Result};
use crate::sessions::{SessionManager, WorkAttempt};
use crate::tasks::board::{CreateTask, Task, TaskBoard, TaskStatus};
use crate::tasks::conversation::TaskConversation;
use crate::tasks::queue::TaskQueue;
use crate::tasks::threads::{
    CreateTaskThread, TaskThreadManager, UpdateTaskThread, THREAD_KIND_WORKFLOW_STEP,
};

use super::condition;
use super::context;
use super::definition::{
    parse_wait_duration, Step, WorkflowDefinition, WorkflowInputType, WorkflowTaskMode,
    WorkflowTrigger,
};
use super::instance::{
    task_has_active_response, InstanceManager, StepExecution, WorkflowInstance,
    WorkflowInstanceScope, CONTINUATION_WAITING_STATUS, SOURCE_TASK_STEP_ID,
};
use super::manager::{WorkflowManager, WorkflowRecord};
use super::waits::{activity_cursor_from_parts, validate_resource, WaitState};

/// Maximum number of times a single step can be re-executed within one
/// workflow instance. Prevents infinite cycles.
const MAX_CYCLES: i32 = 10;

/// Internal variable_store key recording the shared root Task ID when a
/// workflow is attached to an existing Task (ADR-050).
const ROOT_TASK_ID_VAR: &str = "_xpressclaw_root_task_id";
/// Internal variable_store marker distinguishing an attached pre-existing Task
/// (which should not be auto-completed/cancelled wholesale by workflow teardown)
/// from a workflow-created root Task.
const ATTACHED_TASK_VAR: &str = "_xpressclaw_attached_task";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoopState {
    parent_execution_id: String,
    step_id: String,
    flow_name: String,
    step_index: usize,
    items: Vec<Value>,
    item_index: usize,
    body_index: usize,
    as_var: String,
    /// The body execution currently owned by this cursor. Older persisted
    /// loop states omit it and are recovered from the running execution.
    #[serde(default)]
    active_execution_id: Option<String>,
}

struct PreparedTaskStep {
    task_id: String,
    agent_id: String,
    session_config: HashMap<String, Value>,
    session_mode: &'static str,
    project_id: Option<String>,
    conversation_id: Option<String>,
}

/// The workflow runtime engine.
///
/// Manages the lifecycle of workflow instances: starting them from triggers,
/// advancing steps when tasks complete, evaluating conditions, and
/// recovering after crashes.
pub struct WorkflowEngine {
    db: Arc<Database>,
    manager: WorkflowManager,
    instances: InstanceManager,
}

#[derive(Debug, Clone, Default)]
pub struct WorkflowContext {
    pub project_id: Option<String>,
    pub conversation_id: Option<String>,
}

/// Work owned by a cancelled workflow continuation that still needs
/// asynchronous container cleanup at the server boundary.
pub struct WorkflowCancellation {
    pub continuation_task_id: Option<String>,
    pub cancelled_attempts: Vec<WorkAttempt>,
    pub owned_tasks: Vec<(String, Vec<WorkAttempt>)>,
}

impl WorkflowEngine {
    pub fn new(db: Arc<Database>) -> Self {
        let manager = WorkflowManager::new(db.clone());
        let instances = InstanceManager::new(db.clone());
        Self {
            db,
            manager,
            instances,
        }
    }

    /// Start a new workflow instance from a trigger event.
    ///
    /// Returns the instance ID.
    pub fn start_instance(&self, workflow_id: &str, trigger_data: Value) -> Result<String> {
        self.start_instance_in_context(workflow_id, trigger_data, WorkflowContext::default())
    }

    /// Claim the occurrence in the same transaction as its durable instance.
    /// A restart can resume the instance without losing or duplicating the run.
    pub(crate) fn start_scheduled_instance(
        &self,
        record: &WorkflowRecord,
        triggered_at: &str,
    ) -> Result<String> {
        let definition = WorkflowDefinition::parse(&record.yaml_content)?;
        let schedule = definition
            .schedule
            .as_ref()
            .ok_or_else(|| Error::Workflow("Workflow has no schedule".into()))?;
        let once = schedule.run_at.is_some();
        let (id, ()) = self.start_instance_in_context_inner_with(
            &record.id,
            serde_json::json!(schedule.inputs),
            WorkflowContext {
                project_id: record.project_id.clone(),
                conversation_id: None,
            },
            None,
            None,
            None,
            |tx, _| {
                let changed = tx.execute(
                    "UPDATE workflows SET last_triggered_at=?1,trigger_count=trigger_count+1,
                     trigger_error=NULL,quota_deferred_until=NULL,quota_deferred_reason=NULL,
                     revision=revision+1,enabled=CASE WHEN ?2 THEN 0 ELSE enabled END
                     WHERE id=?3 AND enabled=1 AND revision=?4
                     AND last_triggered_at IS ?5",
                    rusqlite::params![
                        triggered_at,
                        once,
                        record.id,
                        record.revision,
                        record.last_triggered_at
                    ],
                )?;
                if changed != 1 {
                    return Err(Error::WorkflowScheduleChanged);
                }
                Ok(())
            },
        )?;
        Ok(id)
    }

    pub fn start_instance_in_context(
        &self,
        workflow_id: &str,
        trigger_data: Value,
        workflow_context: WorkflowContext,
    ) -> Result<String> {
        self.start_instance_in_context_inner(
            workflow_id,
            trigger_data,
            workflow_context,
            None,
            None,
        )
    }

    /// Attach and immediately start a workflow on an existing Task so each
    /// workflow stage runs as a `workflow_step` Thread inside that Task and
    /// updates `tasks.stage` (ADR-050). Returns `(instance_id, first_thread_id)`.
    pub fn start_instance_for_task(
        &self,
        workflow_id: &str,
        task_id: &str,
        handoff_thread_id: Option<&str>,
        trigger_data: Value,
    ) -> Result<(String, Option<String>)> {
        let board = TaskBoard::new(self.db.clone());
        let task = board.get(task_id)?;
        board.ensure_locally_managed(task_id)?;
        if task.hidden {
            return Err(Error::Workflow(
                "cannot run a workflow on a hidden task".into(),
            ));
        }
        let handoff_summary = if let Some(source_thread_id) =
            handoff_thread_id.map(str::trim).filter(|v| !v.is_empty())
        {
            TaskConversation::new(self.db.clone())
                .latest_assistant_content_for_thread(task_id, Some(source_thread_id))?
                .unwrap_or_default()
        } else {
            String::new()
        };

        let wf_record = self.manager.get(workflow_id)?;
        let wf_def = WorkflowDefinition::parse(&wf_record.yaml_content)?;
        let mut enriched_trigger = match trigger_data {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        let allow_key = |key: &str| wf_def.inputs.is_empty() || wf_def.inputs.contains_key(key);
        if allow_key("task_id") {
            enriched_trigger
                .entry("task_id".to_string())
                .or_insert_with(|| Value::String(task.id.clone()));
        }
        if allow_key("task_title") {
            enriched_trigger
                .entry("task_title".to_string())
                .or_insert_with(|| Value::String(task.title.clone()));
        }
        if allow_key("task_description") {
            enriched_trigger
                .entry("task_description".to_string())
                .or_insert_with(|| Value::String(task.description.clone().unwrap_or_default()));
        }
        if allow_key("handoff_summary") {
            enriched_trigger
                .entry("handoff_summary".to_string())
                .or_insert_with(|| Value::String(handoff_summary.clone()));
        }
        if allow_key("summary") {
            enriched_trigger
                .entry("summary".to_string())
                .or_insert_with(|| {
                    if !handoff_summary.is_empty() {
                        Value::String(handoff_summary.clone())
                    } else {
                        Value::String(task.title.clone())
                    }
                });
        }

        let mut extra_vars = HashMap::new();
        extra_vars.insert(ROOT_TASK_ID_VAR.to_string(), Value::String(task.id.clone()));
        extra_vars.insert(ATTACHED_TASK_VAR.to_string(), Value::Bool(true));
        extra_vars.insert(
            "task".to_string(),
            serde_json::json!({
                "id": task.id,
                "title": task.title,
                "description": task.description.clone().unwrap_or_default(),
                "handoff_summary": handoff_summary,
            }),
        );

        let effective_project_id =
            match (wf_record.project_id.as_deref(), task.project_id.as_deref()) {
                (Some(wf_proj), Some(task_proj)) if wf_proj != task_proj => {
                    return Err(Error::Workflow(
                        "Workflow belongs to a different Project".into(),
                    ));
                }
                (Some(wf_proj), _) => Some(wf_proj.to_string()),
                (None, _) => None,
            };

        let (instance_id, ()) = self.start_instance_in_context_inner_with(
            workflow_id,
            Value::Object(enriched_trigger),
            WorkflowContext {
                project_id: effective_project_id,
                conversation_id: task.conversation_id.clone(),
            },
            None,
            None,
            Some(&extra_vars),
            |_, _| Ok(()),
        )?;
        if matches!(
            task.status,
            TaskStatus::Pending | TaskStatus::Completed | TaskStatus::Blocked
        ) {
            let _ = board.update_status(&task.id, "in_progress", None);
        }
        let first_thread_id = self
            .instances
            .list_step_executions(&instance_id)?
            .into_iter()
            .find_map(|exec| exec.thread_id);
        Ok((instance_id, first_thread_id))
    }

    /// Cancel a workflow run and atomically retire only the exact attempt
    /// owned by a continuation that is reusing its source task. Both
    /// continuation creation and this method reserve the SQLite writer before
    /// checking ownership, so cancellation cannot miss a prompt queued
    /// concurrently with the request or consume an unrelated user turn.
    pub fn cancel_instance(
        &self,
        instance_id: &str,
        summary: &str,
    ) -> Result<WorkflowCancellation> {
        let sessions = SessionManager::new(self.db.clone());
        let (continuation_task_id, cancelled_attempt, owned_tasks) = self.db.with_conn(|conn| {
            let transaction = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let continuation = InstanceManager::find_running_source_continuation_in_transaction(
                &transaction,
                instance_id,
            )?;
            let (continuation_task_id, continuation_attempt_id, prompt_message_id) = continuation
                .map(|execution| {
                    (
                        execution.task_id,
                        execution.continuation_attempt_id,
                        execution.continuation_prompt_message_id,
                    )
                })
                .unwrap_or_default();
            let restore_task_status = if continuation_attempt_id.is_some() {
                let source_status = transaction
                    .query_row(
                        "SELECT status FROM workflow_step_executions
                         WHERE instance_id = ?1 AND step_id = ?2
                         ORDER BY rowid ASC LIMIT 1",
                        rusqlite::params![instance_id, SOURCE_TASK_STEP_ID],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        Error::Workflow(format!(
                            "workflow continuation in instance '{instance_id}' has no source gate"
                        ))
                    })?;
                Some(match source_status.as_str() {
                    "completed" => "completed",
                    "failed" => "blocked",
                    "cancelled" => "cancelled",
                    status => {
                        return Err(Error::Workflow(format!(
                            "workflow continuation in instance '{instance_id}' has non-terminal source gate '{status}'"
                        )));
                    }
                })
            } else {
                None
            };
            let cancelled_attempt = continuation_attempt_id
                .as_deref()
                .map(|attempt_id| {
                    sessions.cancel_workflow_attempt_in_transaction(
                        &transaction,
                        attempt_id,
                        prompt_message_id,
                        restore_task_status.unwrap_or("completed"),
                        summary,
                    )
                })
                .transpose()?
                .flatten();
            let var_store_raw: Option<String> = transaction
                .query_row(
                    "SELECT variable_store FROM workflow_instances WHERE id = ?1",
                    [instance_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let var_map: Option<HashMap<String, Value>> = var_store_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok());
            let attached_task_id: Option<String> = var_map
                .as_ref()
                .filter(|m| m.get(ATTACHED_TASK_VAR).and_then(Value::as_bool) == Some(true))
                .and_then(|m| m.get(ROOT_TASK_ID_VAR).and_then(Value::as_str))
                .map(str::to_string);

            let mut owned_tasks = Vec::new();
            if let Some(ref attached_id) = attached_task_id {
                let current_task_status: String = transaction
                    .query_row(
                        "SELECT status FROM tasks WHERE id = ?1",
                        [attached_id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or_else(|| "in_progress".to_string());
                let linked_rows: Vec<(Option<String>, Option<String>)> = {
                    let mut stmt = transaction.prepare(
                        "SELECT thread_id, continuation_attempt_id
                         FROM workflow_step_executions
                         WHERE instance_id = ?1 AND task_id = ?2
                           AND status IN ('running', 'resuming')",
                    )?;
                    let rows = stmt
                        .query_map(rusqlite::params![instance_id, attached_id], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };
                let mut attached_attempts = Vec::new();
                for (thread_id, attempt_id) in linked_rows {
                    if let Some(tid) = thread_id.as_deref() {
                        let active_attempt_ids: Vec<String> = {
                            let mut stmt = transaction.prepare(
                                "SELECT id FROM work_attempts
                                 WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
                                   AND status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')",
                            )?;
                            let rows = stmt
                                .query_map(rusqlite::params![attached_id, tid], |row| row.get(0))?
                                .collect::<std::result::Result<Vec<_>, _>>()?;
                            rows
                        };
                        for aid in active_attempt_ids {
                            if let Some(cancelled) = sessions
                                .cancel_workflow_thread_attempt_in_transaction(
                                    &transaction,
                                    &aid,
                                    tid,
                                    &current_task_status,
                                    summary,
                                )?
                            {
                                attached_attempts.push(cancelled);
                            }
                        }
                        if let Some(aid) = attempt_id.as_deref() {
                            if !attached_attempts.iter().any(|a| a.id == aid) {
                                if let Some(cancelled) = sessions
                                    .cancel_workflow_thread_attempt_in_transaction(
                                        &transaction,
                                        aid,
                                        tid,
                                        &current_task_status,
                                        summary,
                                    )?
                                {
                                    attached_attempts.push(cancelled);
                                }
                            }
                        }
                        transaction.execute(
                            "UPDATE task_threads
                             SET status = 'cancelled', active_attempt_id = NULL,
                                 updated_at = CURRENT_TIMESTAMP
                             WHERE id = ?1 AND status NOT IN ('completed', 'cancelled')",
                            [tid],
                        )?;
                        transaction.execute(
                            "UPDATE task_queue
                             SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                                 harness_response = 'workflow cancelled'
                             WHERE thread_id = ?1 AND status = 'queued'",
                            [tid],
                        )?;
                    }
                }
                transaction.execute(
                    "UPDATE tasks SET stage = NULL, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [attached_id.as_str()],
                )?;
                if !attached_attempts.is_empty() {
                    owned_tasks.push((attached_id.clone(), attached_attempts));
                }
            }

            let task_ids = {
                let mut statement = transaction.prepare(
                    "SELECT DISTINCT e.task_id FROM workflow_step_executions e
                     JOIN workflow_instances i ON i.id = e.instance_id
                     WHERE e.instance_id = ?1 AND e.task_id IS NOT NULL
                       AND e.task_id IS NOT i.source_task_id AND e.status = 'running'"
                )?;
                let ids = statement.query_map([instance_id], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                ids
            };
            for task_id in task_ids {
                if attached_task_id.as_deref() == Some(task_id.as_str()) {
                    continue;
                }
                if let Some(attempts) = sessions.cancel_task_attempts_in_transaction(&transaction, &task_id, summary)? {
                    owned_tasks.push((task_id, attempts));
                }
            }
            transaction.execute(
                "UPDATE workflow_step_executions SET status = 'cancelled', completed_at = CURRENT_TIMESTAMP
                 WHERE instance_id = ?1 AND status IN ('running', 'resuming')
                   AND (task_id IS NULL OR task_id IS NOT (SELECT source_task_id FROM workflow_instances WHERE id = ?1))",
                [instance_id],
            )?;
            InstanceManager::cancel_instance_in_transaction(&transaction, instance_id)?;
            transaction.commit()?;
            Ok::<_, Error>((continuation_task_id, cancelled_attempt, owned_tasks))
        })?;

        let cancelled_attempts = match (continuation_task_id.as_deref(), cancelled_attempt) {
            (Some(task_id), Some(attempt)) => {
                sessions.record_task_attempt_cancellations(task_id, summary, vec![attempt])?
            }
            _ => Vec::new(),
        };
        let owned_tasks = owned_tasks
            .into_iter()
            .map(|(task_id, attempts)| {
                let attempts =
                    sessions.record_task_attempt_cancellations(&task_id, summary, attempts)?;
                Ok((task_id, attempts))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(WorkflowCancellation {
            owned_tasks,
            continuation_task_id,
            cancelled_attempts,
        })
    }

    pub fn start_instance_in_context_for_conversation_agent(
        &self,
        workflow_id: &str,
        trigger_data: Value,
        workflow_context: WorkflowContext,
        creator_agent_id: &str,
    ) -> Result<String> {
        self.start_instance_in_context_inner(
            workflow_id,
            trigger_data,
            workflow_context,
            Some(creator_agent_id),
            None,
        )
    }

    /// Attach every enabled default workflow to an ordinary Agent task. The
    /// `(workflow_id, source_task_id)` uniqueness constraint makes this safe
    /// to call before every continuation dispatch as well as during recovery.
    pub fn attach_default_workflows_to_task(&self, task_id: &str) -> Result<Vec<String>> {
        let task = TaskBoard::new(self.db.clone()).get(task_id)?;
        let origin = task
            .context
            .as_ref()
            .and_then(|context| context.get("origin"))
            .and_then(Value::as_str);
        if task.hidden
            || task.task_type != "normal"
            || task.is_native_plan_item()
            || matches!(origin, Some("workflow" | "xpress_ai_connect"))
            || task.agent_id.is_none()
        {
            return Ok(Vec::new());
        }

        let defaults = self.manager.list_default_for_tasks()?;
        let mut attached = Vec::new();
        let mut errors = Vec::new();
        for workflow in defaults {
            if workflow
                .project_id
                .as_deref()
                .is_some_and(|project| task.project_id.as_deref() != Some(project))
            {
                continue;
            }
            match self.attach_default_workflow_to_task(&workflow.id, &task) {
                Ok(instance_id) => attached.push(instance_id),
                Err(error) => {
                    warn!(
                        workflow_id = workflow.id,
                        source_task_id = task.id,
                        error = %error,
                        "failed to attach default workflow to task"
                    );
                    errors.push(format!("{}: {error}", workflow.name));
                }
            }
        }
        if errors.is_empty() {
            Ok(attached)
        } else {
            Err(Error::Workflow(format!(
                "one or more default workflows could not attach: {}",
                errors.join("; ")
            )))
        }
    }

    fn attach_default_workflow_to_task(&self, workflow_id: &str, task: &Task) -> Result<String> {
        if let Some(instance) = self.instances.find_source_instance(workflow_id, &task.id)? {
            return Ok(instance.id);
        }
        self.start_instance_in_context_inner(
            workflow_id,
            Value::Object(serde_json::Map::new()),
            WorkflowContext {
                project_id: task.project_id.clone(),
                conversation_id: task.conversation_id.clone(),
            },
            None,
            Some(task),
        )
    }

    /// Start a Conversation-scoped workflow and publish its durable lifecycle
    /// message in the same write transaction as the workflow instance. The
    /// first workflow step is not dispatched until both records are durable.
    pub fn start_instance_in_context_with_conversation_message(
        &self,
        workflow_id: &str,
        trigger_data: Value,
        workflow_context: WorkflowContext,
        creator_agent_id: Option<&str>,
        message: &SendMessage,
    ) -> Result<(String, ConversationMessage)> {
        let conversation_id = workflow_context.conversation_id.clone().ok_or_else(|| {
            Error::Conversation("workflow message requires a conversation".into())
        })?;
        self.start_instance_in_context_inner_with(
            workflow_id,
            trigger_data,
            workflow_context,
            creator_agent_id,
            None,
            None,
            |transaction, instance_id| {
                let metadata = serde_json::json!({
                    "workflow_id": workflow_id,
                    "instance_id": instance_id,
                });
                ConversationManager::insert_structured_message(
                    transaction,
                    &conversation_id,
                    message,
                    None,
                    Some(&metadata),
                    &[],
                )
                .map(|(message, _)| message)
            },
        )
    }

    fn start_instance_in_context_inner(
        &self,
        workflow_id: &str,
        trigger_data: Value,
        workflow_context: WorkflowContext,
        creator_agent_id: Option<&str>,
        source_task: Option<&Task>,
    ) -> Result<String> {
        self.start_instance_in_context_inner_with(
            workflow_id,
            trigger_data,
            workflow_context,
            creator_agent_id,
            source_task,
            None,
            |_, _| Ok(()),
        )
        .map(|(instance_id, ())| instance_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_instance_in_context_inner_with<T, F>(
        &self,
        workflow_id: &str,
        trigger_data: Value,
        mut workflow_context: WorkflowContext,
        creator_agent_id: Option<&str>,
        source_task: Option<&Task>,
        extra_initial_variables: Option<&HashMap<String, Value>>,
        after_instance_insert: F,
    ) -> Result<(String, T)>
    where
        F: FnOnce(&rusqlite::Transaction<'_>, &str) -> Result<T>,
    {
        let record = self.manager.get(workflow_id)?;
        if let Some(project) = record.project_id.as_deref() {
            if workflow_context
                .project_id
                .as_deref()
                .is_some_and(|requested| requested != project)
            {
                return Err(Error::Workflow(
                    "Workflow belongs to a different Project".into(),
                ));
            }
            workflow_context.project_id = Some(project.to_string());
        }
        let mut definition = WorkflowDefinition::parse(&record.yaml_content)?;
        if source_task.is_none() && definition.continues_source_task() {
            return Err(Error::Workflow(
                "workflows with continue steps can only run when attached to a source task".into(),
            ));
        }
        let trigger_data = if let Some(task) = source_task {
            definition.resolve_default_task_inputs(task.agent_id.as_deref())?
        } else {
            definition.resolve_inputs(&trigger_data)?
        };
        if let Some(conversation_id) = workflow_context.conversation_id.as_deref() {
            let conversation_project = self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT project_id FROM conversations WHERE id = ?1",
                    [conversation_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .map_err(|_| Error::Workflow(format!("conversation '{conversation_id}' not found")))
            })?;
            if let (Some(requested), Some(actual)) = (
                workflow_context.project_id.as_deref(),
                conversation_project.as_deref(),
            ) {
                if requested != actual {
                    return Err(Error::Workflow(format!(
                        "conversation '{conversation_id}' belongs to project '{actual}', not '{requested}'"
                    )));
                }
            }
            if workflow_context.project_id.is_none() {
                workflow_context.project_id = conversation_project;
            }
        }
        if let Some(project_id) = workflow_context.project_id.as_deref() {
            let exists = self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                    [project_id],
                    |row| row.get::<_, bool>(0),
                )
            })?;
            if !exists {
                return Err(Error::Workflow(format!("project '{project_id}' not found")));
            }
        }
        let registry = AgentRegistry::new(self.db.clone());
        let initial_context =
            context::build_context(&trigger_data, &definition.variables, &HashMap::new());
        let (mut workflow_agent_bindings, agent_selectors_frozen) = definition
            .resolve_agent_bindings(&initial_context, workflow_context.project_id.is_none())?;
        for (name, input) in &definition.inputs {
            if input.input_type != WorkflowInputType::Agent {
                continue;
            }
            if let Some(agent_id) = trigger_data.get(name).and_then(Value::as_str) {
                workflow_agent_bindings.push((format!("input '{name}'"), agent_id.to_string()));
            }
        }
        workflow_agent_bindings.sort();
        workflow_agent_bindings.dedup();
        for (source, agent_id) in &workflow_agent_bindings {
            let agent = registry.get(agent_id).map_err(|_| {
                Error::Workflow(format!(
                    "workflow {source} references unknown agent '{agent_id}'"
                ))
            })?;
            if let Some(project_id) = workflow_context.project_id.as_deref() {
                if agent.project_id.as_deref() != Some(project_id) {
                    return Err(Error::Workflow(format!(
                        "workflow {source} references Agent '{agent_id}' outside project '{project_id}'"
                    )));
                }
            }
        }

        let trigger_json = serde_json::to_string(&trigger_data)
            .map_err(|e| Error::Workflow(format!("failed to serialize trigger data: {e}")))?;
        let definition_snapshot = if agent_selectors_frozen {
            definition.to_yaml()?
        } else {
            record.yaml_content.clone()
        };

        // Serialize global variables for the variable store. A default run
        // exposes stable source-task metadata without changing the workflow's
        // portable input schema.
        let mut initial_variables = definition.variables.clone();
        if let Some(extra) = extra_initial_variables {
            for (k, v) in extra {
                initial_variables.insert(k.clone(), v.clone());
            }
        }
        if let Some(task) = source_task {
            initial_variables.insert(
                "source_task".into(),
                serde_json::json!({
                    "id": task.id,
                    "title": task.title,
                    "description": task.description,
                    "agent_id": task.agent_id,
                    "project_id": task.project_id,
                    "conversation_id": task.conversation_id,
                    "status": "running",
                    "output": null,
                }),
            );
        }
        let vars_json = if initial_variables.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&initial_variables)
                    .map_err(|e| Error::Workflow(format!("failed to serialize variables: {e}")))?,
            )
        };

        let start_flow = if definition.flows.contains_key("main") {
            "main".to_string()
        } else {
            definition
                .flow_names()
                .first()
                .map(|name| name.to_string())
                .ok_or_else(|| Error::Workflow("workflow has no flows".into()))?
        };

        let (instance, after_instance_insert) = self
            .instances
            .create_instance_with_definition_in_context_and_then(
                workflow_id,
                Some(&trigger_json),
                vars_json.as_deref(),
                Some(&definition_snapshot),
                WorkflowInstanceScope {
                    project_id: workflow_context.project_id.as_deref(),
                    conversation_id: workflow_context.conversation_id.as_deref(),
                    creator_agent_id,
                    workflow_agent_bindings: &workflow_agent_bindings,
                    source_task_id: source_task.map(|task| task.id.as_str()),
                },
                |transaction, instance_id| {
                    if let Some(task) = source_task {
                        let input_context = serde_json::json!({
                            "source_task_id": task.id,
                            "kind": "default_task",
                        })
                        .to_string();
                        InstanceManager::create_task_execution_in_transaction(
                            transaction,
                            instance_id,
                            &start_flow,
                            SOURCE_TASK_STEP_ID,
                            Some(&input_context),
                            &task.id,
                        )?;
                    }
                    after_instance_insert(transaction, instance_id)
                },
            )?;

        info!(
            workflow_id,
            instance_id = instance.id.as_str(),
            "started workflow instance"
        );

        if source_task.is_none() {
            let var_store = self.load_variable_store(&instance.id)?;
            self.execute_step(
                &instance.id,
                &start_flow,
                0,
                &definition,
                &trigger_data,
                &var_store,
            )?;
        }

        Ok((instance.id, after_instance_insert))
    }

    /// Execute a step at the given position.
    fn execute_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step_index: usize,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
    ) -> Result<()> {
        let result = self.execute_step_inner(
            instance_id,
            flow_name,
            step_index,
            definition,
            trigger_data,
            variable_store,
        );
        if let Err(error) = &result {
            if self
                .instances
                .get_instance(instance_id)
                .is_ok_and(|instance| matches!(instance.status.as_str(), "running" | "waiting"))
            {
                let _ =
                    self.instances
                        .update_status(instance_id, "failed", Some(&error.to_string()));
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_step_inner(
        &self,
        instance_id: &str,
        flow_name: &str,
        step_index: usize,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
    ) -> Result<()> {
        let flow = definition
            .flows
            .get(flow_name)
            .ok_or_else(|| Error::Workflow(format!("flow '{flow_name}' not found in workflow")))?;

        if step_index >= flow.steps.len() {
            // Past the end of this flow — workflow is done
            info!(instance_id, flow_name, "flow completed, finishing instance");
            self.instances.complete_instance(instance_id)?;
            self.finalize_workflow_task_stage(instance_id, true);
            return Ok(());
        }

        let step = &flow.steps[step_index];

        // Cycle guard
        let attempts = self
            .instances
            .get_step_attempt_count(instance_id, &step.id)?;
        if attempts >= MAX_CYCLES {
            let msg = format!("step '{}' exceeded max cycles ({})", step.id, MAX_CYCLES);
            error!(instance_id, step_id = step.id.as_str(), "{}", msg);
            self.instances
                .update_status(instance_id, "failed", Some(&msg))?;
            return Err(Error::Workflow(msg));
        }

        // Update current position
        self.instances
            .set_current_position(instance_id, flow_name, step_index as i32)?;

        // Build context
        let ctx = context::build_context(trigger_data, &definition.variables, variable_store);
        let ctx_json = serde_json::to_string(&ctx).unwrap_or_else(|_| "{}".to_string());

        match step.step_type.as_str() {
            "step" | "command" => self
                .execute_task_step(instance_id, flow_name, step, &ctx, &ctx_json)
                .map(|_| ()),
            "parallel" => self.execute_parallel_step(instance_id, flow_name, step, &ctx, &ctx_json),
            "continue" => self.execute_continue_step(instance_id, flow_name, step, &ctx, &ctx_json),
            "wait" => self.execute_wait_step(instance_id, flow_name, step, &ctx),
            "sink" => self.execute_sink_step(
                instance_id,
                flow_name,
                step_index,
                step,
                &ctx,
                &ctx_json,
                definition,
                trigger_data,
                variable_store,
            ),
            "when" => self.execute_when_step(
                instance_id,
                flow_name,
                step_index,
                step,
                definition,
                trigger_data,
                variable_store,
                &ctx,
            ),
            "loop" => self.execute_loop_step(
                instance_id,
                flow_name,
                step_index,
                step,
                definition,
                trigger_data,
                variable_store,
                &ctx,
            ),
            "jump" => self.execute_jump_step(
                instance_id,
                step,
                definition,
                trigger_data,
                variable_store,
                &ctx_json,
                flow_name,
            ),
            other => {
                warn!(
                    instance_id,
                    step_id = step.id.as_str(),
                    step_type = other,
                    "unknown step type, treating as task"
                );
                self.execute_task_step(instance_id, flow_name, step, &ctx, &ctx_json)
                    .map(|_| ())
            }
        }
    }

    /// Execute a task step: render prompt, create either a `workflow_step`
    /// Thread inside the workflow's shared Task (default ADR-050 mode) or a
    /// standalone Task (`separate_task: true`, `task_mode: separate_tasks`,
    /// `command`, or default-workflow runs), enqueue, and wait for completion.
    fn execute_task_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
        ctx_json: &str,
    ) -> Result<StepExecution> {
        let instance = self.instances.get_instance(instance_id)?;
        let definition = self.definition_for_instance(&instance)?;
        let use_threads = definition.task_mode == WorkflowTaskMode::Threads
            && step.step_type == "step"
            && !step.separate_task
            && instance.source_task_id.is_none();

        if use_threads {
            let var_store = self.load_variable_store(instance_id)?;
            let existing_root_task = var_store
                .get(ROOT_TASK_ID_VAR)
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(self.instances.find_root_task_id(instance_id)?);

            if let Some(root_task_id) = existing_root_task {
                return self.execute_thread_step_on_task(
                    &instance,
                    flow_name,
                    step,
                    ctx,
                    ctx_json,
                    &root_task_id,
                );
            }
        }

        let prepared =
            self.prepare_task_step_with_mode(instance_id, flow_name, step, ctx, use_threads)?;
        let execution = self.instances.create_task_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(ctx_json),
            &prepared.task_id,
        )?;
        if use_threads {
            let label = step.label.as_deref().unwrap_or(&step.id);
            let _ = TaskBoard::new(self.db.clone()).set_stage(&prepared.task_id, Some(label));
            let thread_session_config = (!prepared.session_config.is_empty())
                .then(|| serde_json::json!(&prepared.session_config).to_string());
            let thread_context = serde_json::json!({
                "origin": "workflow",
                "kind": "workflow",
                "source_id": instance_id,
                "flow": flow_name,
                "step": step.id,
                "session_mode": prepared.session_mode,
                "session_config": &prepared.session_config,
                "project_id": &prepared.project_id,
                "conversation_id": &prepared.conversation_id,
            })
            .to_string();
            let _ = self.db.with_conn(|conn| {
                conn.execute(
                    "UPDATE task_threads
                     SET title = ?1, kind = ?2, agent_id = ?3,
                         session_config = ?4, context = ?5,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?6",
                    rusqlite::params![
                        label,
                        THREAD_KIND_WORKFLOW_STEP,
                        &prepared.agent_id,
                        thread_session_config,
                        thread_context,
                        &prepared.task_id
                    ],
                )
            });
            let _ = self.instances.link_execution_thread_and_attempt(
                &execution.id,
                &prepared.task_id,
                None,
            );
        }
        self.dispatch_task_step(step, &prepared, &execution)?;
        if use_threads {
            let active_attempt: Option<String> = self
                .db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT attempt_id FROM task_queue
                         WHERE task_id = ?1 AND status IN ('queued', 'running')
                         ORDER BY id DESC LIMIT 1",
                        [&prepared.task_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                })
                .ok()
                .flatten()
                .flatten();
            let _ = self.instances.link_execution_thread_and_attempt(
                &execution.id,
                &prepared.task_id,
                active_attempt.as_deref(),
            );
            return self.instances.get_step_execution(&execution.id);
        }
        Ok(execution)
    }

    fn execute_thread_step_on_task(
        &self,
        instance: &WorkflowInstance,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
        ctx_json: &str,
        root_task_id: &str,
    ) -> Result<StepExecution> {
        let (agent_id, label, full_prompt, rendered_session_config) =
            self.render_task_step_fields(instance, step, ctx)?;
        let create_thread = CreateTaskThread {
            title: Some(label.clone()),
            kind: Some(THREAD_KIND_WORKFLOW_STEP.to_string()),
            agent_id: Some(agent_id.clone()),
            fork_source_thread_id: None,
            workflow_step_execution_id: None,
            session_config: (!rendered_session_config.is_empty())
                .then(|| serde_json::json!(rendered_session_config)),
            context: Some(serde_json::json!({
                "origin": "workflow",
                "kind": "workflow",
                "source_id": instance.id,
                "flow": flow_name,
                "step": step.id,
                "session_mode": if step.new_session { "new" } else { "continue" },
                "session_config": rendered_session_config,
                "project_id": instance.project_id,
                "conversation_id": instance.conversation_id,
            })),
        };
        let (thread, execution) = self.instances.create_and_dispatch_thread_execution(
            &instance.id,
            flow_name,
            &step.id,
            Some(ctx_json),
            root_task_id,
            &label,
            &agent_id,
            &full_prompt,
            &create_thread,
        )?;
        info!(
            instance_id = instance.id.as_str(),
            flow_name,
            step_id = step.id.as_str(),
            task_id = root_task_id,
            thread_id = thread.id.as_str(),
            "executing workflow stage thread"
        );
        Ok(execution)
    }

    fn render_task_step_fields(
        &self,
        workflow_context: &WorkflowInstance,
        step: &Step,
        ctx: &Value,
    ) -> Result<(String, String, String, HashMap<String, Value>)> {
        let agent_id = self.resolve_step_agent(step, ctx)?;
        if let Some(project_id) = workflow_context.project_id.as_deref() {
            let belongs = self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1 AND project_id = ?2)",
                    rusqlite::params![agent_id, project_id],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
            });
            if !belongs {
                return Err(Error::Workflow(format!(
                    "workflow step '{}' uses Agent '{}' outside project '{}'",
                    step.id, agent_id, project_id
                )));
            }
        }
        let rendered_prompt = match &step.prompt {
            Some(tmpl) => context::render_template(tmpl, ctx),
            None => format!("Execute workflow step: {}", step.id),
        };
        let rendered_session_config: HashMap<String, Value> = step
            .session_config
            .iter()
            .map(|(key, value)| {
                let value = value
                    .as_str()
                    .map(|value| Value::String(context::render_template(value, ctx)))
                    .unwrap_or_else(|| value.clone());
                (key.clone(), value)
            })
            .collect();
        let rendered_prompt = if let Some(tool) = step
            .mcp_tool
            .as_deref()
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
        {
            let server = step
                .mcp_server
                .as_deref()
                .map(str::trim)
                .filter(|server| !server.is_empty())
                .map(|server| format!(" from the attached '{server}' server"))
                .unwrap_or_default();
            let arguments = step
                .mcp_arguments
                .as_ref()
                .map(|value| render_json_templates(value, ctx))
                .unwrap_or_else(|| serde_json::json!({}));
            let arguments =
                serde_json::to_string_pretty(&arguments).unwrap_or_else(|_| "{}".to_string());
            format!(
                "Call the MCP tool '{tool}'{server} with these arguments before completing this step:\n{arguments}\n\n{rendered_prompt}"
            )
        } else {
            rendered_prompt
        };
        let rendered_prompt = if step.step_type == "command" {
            format!(
                "Run verification command:\n{}",
                context::render_template(step.command.as_deref().unwrap_or_default(), ctx)
            )
        } else if let Some(command) = step
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            let command = context::render_template(command, ctx);
            let command = if command.starts_with('/') {
                command
            } else {
                format!("/{command}")
            };
            if !rendered_prompt.trim().is_empty() {
                format!("{command} {}", rendered_prompt.trim())
            } else {
                command
            }
        } else {
            rendered_prompt
        };
        let full_prompt = if let Some(ref outputs) = step.outputs {
            let mut schema_lines = vec![
                String::new(),
                "Respond with a JSON object containing these fields:".to_string(),
            ];
            for (name, schema) in outputs {
                let type_str = schema.output_type.as_deref().unwrap_or("string");
                let desc = schema.description.as_deref().unwrap_or("");
                schema_lines.push(format!("- \"{name}\" ({type_str}): {desc}"));
            }
            format!("{rendered_prompt}\n{}", schema_lines.join("\n"))
        } else {
            rendered_prompt
        };
        let label = step.label.as_deref().unwrap_or(&step.id).to_string();
        Ok((agent_id, label, full_prompt, rendered_session_config))
    }

    fn finalize_workflow_task_stage(&self, instance_id: &str, completed: bool) {
        let Ok(var_store) = self.load_variable_store(instance_id) else {
            return;
        };
        let attached = var_store
            .get(ATTACHED_TASK_VAR)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let root_task_id = var_store
            .get(ROOT_TASK_ID_VAR)
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.instances.find_root_task_id(instance_id).ok().flatten());
        let Some(root_task_id) = root_task_id else {
            return;
        };
        let board = TaskBoard::new(self.db.clone());
        let _ = board.set_stage(&root_task_id, None);
        if completed && !attached {
            if let Ok(task) = board.get(&root_task_id) {
                let is_workflow_owned = task
                    .context
                    .as_ref()
                    .and_then(|c| c.get("origin"))
                    .and_then(Value::as_str)
                    == Some("workflow");
                if is_workflow_owned
                    && !matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled)
                {
                    // Atomically enforce PR review gates, blocking subtasks, and
                    // active sibling attempts before marking the root completed.
                    let _ = board.complete_and_roll_up(&root_task_id, None);
                }
            }
        }
    }

    /// Append a fixed prompt to the task that triggered this default workflow
    /// and queue one continuation turn in the same native conversation.
    fn execute_continue_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
        ctx_json: &str,
    ) -> Result<()> {
        let instance = self.instances.get_instance(instance_id)?;
        let task_id = instance.source_task_id.as_deref().ok_or_else(|| {
            Error::Workflow(format!(
                "continue step '{}' requires a default workflow attached to a task",
                step.id
            ))
        })?;
        let prompt = context::render_template(step.prompt.as_deref().unwrap_or_default(), ctx);
        if prompt.trim().is_empty() {
            let message = format!("continue step '{}' rendered an empty prompt", step.id);
            self.instances
                .update_status(instance_id, "failed", Some(&message))?;
            return Err(Error::Workflow(message));
        }
        let execution = self.instances.create_continuation_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(ctx_json),
            task_id,
            &prompt,
        )?;
        if execution.status == CONTINUATION_WAITING_STATUS {
            info!(
                instance_id,
                step_id = step.id,
                task_id,
                execution_id = execution.id,
                "workflow prompt is waiting for the source task to become idle"
            );
        } else {
            info!(
                instance_id,
                step_id = step.id,
                task_id,
                execution_id = execution.id,
                "queued workflow prompt in source task"
            );
        }
        Ok(())
    }

    /// Render and persist a task without making it visible to the dispatcher.
    /// The workflow execution (and loop cursor, where applicable) must own the
    /// task before `dispatch_task_step` is called.
    fn prepare_task_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
    ) -> Result<PreparedTaskStep> {
        self.prepare_task_step_with_mode(instance_id, flow_name, step, ctx, false)
    }

    fn prepare_task_step_with_mode(
        &self,
        instance_id: &str,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
        for_threads: bool,
    ) -> Result<PreparedTaskStep> {
        let agent_id = self.resolve_step_agent(step, ctx)?;
        let workflow_context = self.instances.get_instance(instance_id)?;
        if let Some(project_id) = workflow_context.project_id.as_deref() {
            let belongs = self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1 AND project_id = ?2)",
                    rusqlite::params![agent_id, project_id],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
            });
            if !belongs {
                return Err(Error::Workflow(format!(
                    "workflow step '{}' uses Agent '{}' outside project '{}'",
                    step.id, agent_id, project_id
                )));
            }
        }
        let rendered_prompt = match &step.prompt {
            Some(tmpl) => context::render_template(tmpl, ctx),
            None => format!("Execute workflow step: {}", step.id),
        };

        let rendered_session_config: HashMap<String, Value> = step
            .session_config
            .iter()
            .map(|(key, value)| {
                let value = value
                    .as_str()
                    .map(|value| Value::String(context::render_template(value, ctx)))
                    .unwrap_or_else(|| value.clone());
                (key.clone(), value)
            })
            .collect();

        let rendered_prompt = if let Some(tool) = step
            .mcp_tool
            .as_deref()
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
        {
            let server = step
                .mcp_server
                .as_deref()
                .map(str::trim)
                .filter(|server| !server.is_empty())
                .map(|server| format!(" from the attached '{server}' server"))
                .unwrap_or_default();
            let arguments = step
                .mcp_arguments
                .as_ref()
                .map(|value| render_json_templates(value, ctx))
                .unwrap_or_else(|| serde_json::json!({}));
            let arguments =
                serde_json::to_string_pretty(&arguments).unwrap_or_else(|_| "{}".to_string());
            format!(
                "Call the MCP tool '{tool}'{server} with these arguments before completing this step:\n{arguments}\n\n{rendered_prompt}"
            )
        } else {
            rendered_prompt
        };

        let rendered_prompt = if step.step_type == "command" {
            format!(
                "Run verification command:\n{}",
                context::render_template(step.command.as_deref().unwrap_or_default(), ctx)
            )
        } else if let Some(command) = step
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            let command = context::render_template(command, ctx);
            let command = if command.starts_with('/') {
                command
            } else {
                format!("/{command}")
            };
            if !rendered_prompt.trim().is_empty() {
                format!("{command} {}", rendered_prompt.trim())
            } else {
                command
            }
        } else {
            rendered_prompt
        };

        // If step has declared outputs, append output schema to prompt
        let full_prompt = if let Some(ref outputs) = step.outputs {
            let mut schema_lines = vec![
                String::new(),
                "Respond with a JSON object containing these fields:".to_string(),
            ];
            for (name, schema) in outputs {
                let type_str = schema.output_type.as_deref().unwrap_or("string");
                let desc = schema.description.as_deref().unwrap_or("");
                schema_lines.push(format!("- \"{name}\" ({type_str}): {desc}"));
            }
            format!("{rendered_prompt}\n{}", schema_lines.join("\n"))
        } else {
            rendered_prompt
        };

        let label = step.label.as_deref().unwrap_or(&step.id).to_string();

        let session_mode = if step.new_session { "new" } else { "continue" };
        // In thread mode, stage-specific `session_config` and `session_mode`
        // live on the adopted stage thread so subsequent stages on the same
        // root task never inherit stage 1's model or runner overrides.
        let task_context = if for_threads {
            serde_json::json!({
                "origin": "workflow",
                "kind": "workflow",
                "source_id": instance_id,
                "flow": flow_name,
                "step": step.id,
                "project_id": workflow_context.project_id,
                "conversation_id": workflow_context.conversation_id,
            })
        } else {
            serde_json::json!({
                "origin": "workflow",
                "kind": "workflow",
                "source_id": instance_id,
                "flow": flow_name,
                "step": step.id,
                "session_mode": session_mode,
                "session_config": rendered_session_config,
                "project_id": workflow_context.project_id,
                "conversation_id": workflow_context.conversation_id,
            })
        };

        let board = TaskBoard::new(self.db.clone());
        let task = board.create(&CreateTask {
            backlog: false,
            start_after: None,
            title: label,
            description: Some(full_prompt),
            agent_id: Some(agent_id.clone()),
            parent_task_id: None,
            sop_id: step.procedure.clone(),
            conversation_id: workflow_context.conversation_id.clone(),
            priority: None,
            context: Some(task_context),
        })?;

        Ok(PreparedTaskStep {
            task_id: task.id,
            agent_id,
            session_config: rendered_session_config,
            session_mode,
            project_id: workflow_context.project_id,
            conversation_id: workflow_context.conversation_id,
        })
    }

    fn dispatch_task_step(
        &self,
        step: &Step,
        prepared: &PreparedTaskStep,
        execution: &StepExecution,
    ) -> Result<()> {
        let queue = TaskQueue::new(self.db.clone());
        if let Err(error) = queue.ensure_enqueued(&prepared.task_id, &prepared.agent_id) {
            let _ =
                TaskBoard::new(self.db.clone()).update_status(&prepared.task_id, "blocked", None);
            let _ = self.instances.update_step_status(
                &execution.id,
                "failed",
                Some(&error.to_string()),
            );
            return Err(Error::Workflow(format!(
                "failed to enqueue workflow step '{}' for agent '{}': {error}",
                step.id, prepared.agent_id
            )));
        }

        info!(
            instance_id = execution.instance_id.as_str(),
            flow_name = execution.flow_name.as_str(),
            step_id = step.id.as_str(),
            task_id = prepared.task_id.as_str(),
            "executing task step"
        );
        Ok(())
    }

    fn resolve_step_agent(&self, step: &Step, ctx: &Value) -> Result<String> {
        let configured = step
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|agent| !agent.is_empty())
            .ok_or_else(|| Error::Workflow(format!("step '{}' has no agent", step.id)))?;
        let rendered = context::render_template(configured, ctx);
        if rendered.starts_with('@') || rendered.contains("{{") || rendered.trim().is_empty() {
            return Err(Error::Workflow(format!(
                "step '{}' could not resolve agent binding '{configured}'",
                step.id
            )));
        }
        Ok(rendered)
    }

    /// Persist an event wait without holding an agent container or task open.
    fn execute_wait_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step: &Step,
        ctx: &Value,
    ) -> Result<()> {
        let agent_id = self.resolve_step_agent(step, ctx)?;
        let event = step.event.as_deref().unwrap_or_default().trim().to_string();
        let resource =
            context::render_template(step.resource.as_deref().unwrap_or_default().trim(), ctx);
        if resource.starts_with('@') || resource.contains("{{") || resource.trim().is_empty() {
            return Err(Error::Workflow(format!(
                "wait step '{}' could not resolve resource '{}'",
                step.id,
                step.resource.as_deref().unwrap_or_default()
            )));
        }
        validate_resource(&event, &resource)?;
        let previous_event = ctx.get(&step.id).and_then(Value::as_object);
        let previous_timestamp = previous_event
            .and_then(|event| event.get("created_at"))
            .and_then(Value::as_str)
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
            .map(|timestamp| timestamp.with_timezone(&Utc));
        let after_cursor = previous_event
            .and_then(|event| event.get("cursor"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                let event = previous_event?;
                let kind = event.get("kind")?.as_str()?;
                let id = event.get("id")?;
                Some(activity_cursor_from_parts(kind, id))
            });
        // Begin the first wait at the preceding agent task's start, not when
        // its final response happened to reach the engine. A human can react
        // immediately after the agent marks a PR ready, while the agent is
        // still composing its response. Repeated waits use the prior event
        // cursor instead and do not replay that activity.
        let started_at = previous_timestamp
            .or_else(|| self.initial_wait_boundary(instance_id))
            .unwrap_or_else(|| Utc::now() - chrono::Duration::minutes(5));
        let now = Utc::now();
        let timeout_at = step
            .timeout
            .as_deref()
            .map(parse_wait_duration)
            .transpose()
            .map_err(Error::Workflow)?
            .map(|duration| {
                now.checked_add_signed(duration)
                    .ok_or_else(|| Error::Workflow("wait timeout exceeds timestamp range".into()))
                    .map(|timestamp| timestamp.to_rfc3339())
            })
            .transpose()?;
        let state = WaitState {
            event,
            resource,
            agent_id,
            started_at: started_at.to_rfc3339(),
            after_cursor,
            timeout_at,
            next_poll_at: None,
            poll_interval_seconds: 15,
            last_checked_at: None,
            last_error: None,
        };
        let state_json = serde_json::to_string(&state)
            .map_err(|error| Error::Workflow(format!("failed to persist wait state: {error}")))?;
        let execution = self.instances.create_agent_wait_execution(
            instance_id,
            flow_name,
            &step.id,
            &state.agent_id,
            &state_json,
        )?;
        info!(
            instance_id,
            flow_name,
            step_id = step.id.as_str(),
            execution_id = execution.id.as_str(),
            event = state.event.as_str(),
            resource = state.resource.as_str(),
            "workflow is waiting for an event"
        );
        Ok(())
    }

    fn initial_wait_boundary(&self, instance_id: &str) -> Option<chrono::DateTime<Utc>> {
        let executions = self.instances.list_step_executions(instance_id).ok()?;
        executions
            .iter()
            .rev()
            .find(|execution| execution.task_id.is_some() && execution.status == "completed")
            .and_then(|execution| execution.started_at.as_deref())
            .and_then(parse_database_timestamp)
            .or_else(|| {
                self.instances
                    .get_instance(instance_id)
                    .ok()
                    .and_then(|instance| parse_database_timestamp(&instance.started_at))
            })
    }

    /// Execute a sink step: deliver messages, then advance.
    #[allow(clippy::too_many_arguments)]
    fn execute_sink_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step_index: usize,
        step: &Step,
        ctx: &Value,
        ctx_json: &str,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
    ) -> Result<()> {
        let exec = self.instances.create_step_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(ctx_json),
        )?;

        if let Some(ref sinks) = step.sinks {
            for sink in sinks {
                let rendered = match &sink.template {
                    Some(tmpl) => context::render_template(tmpl, ctx),
                    None => format!("Workflow step '{}' completed", step.id),
                };
                crate::connectors::deliver::deliver(
                    &self.db,
                    &sink.connector,
                    &sink.channel,
                    &rendered,
                );
            }
        }

        self.instances
            .update_step_status(&exec.id, "completed", Some("sink delivered"))?;

        info!(
            instance_id,
            flow_name,
            step_id = step.id.as_str(),
            "sink step delivered"
        );

        // Advance to next step
        self.advance_to_next(
            instance_id,
            flow_name,
            step_index,
            definition,
            trigger_data,
            variable_store,
        )
    }

    /// Execute a when (conditional) step: resolve switch var, match arms, branch.
    #[allow(clippy::too_many_arguments)]
    fn execute_when_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step_index: usize,
        step: &Step,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
        ctx: &Value,
    ) -> Result<()> {
        let switch_expr = step.switch_var.as_deref().unwrap_or("");
        let resolved_value = condition::switch_value(switch_expr, ctx)?
            .map(|v| match v {
                Value::String(s) => s,
                other => serde_json::to_string(&other).unwrap_or_default(),
            })
            .unwrap_or_default();

        info!(
            instance_id,
            step_id = step.id.as_str(),
            switch_expr,
            resolved = resolved_value.as_str(),
            "evaluating when step"
        );

        // Create execution record for the when step
        let ctx_json = serde_json::to_string(ctx).unwrap_or_else(|_| "{}".to_string());
        let exec = self.instances.create_step_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(&ctx_json),
        )?;
        self.instances
            .update_step_status(&exec.id, "completed", Some(&resolved_value))?;

        let arms = match &step.arms {
            Some(a) => a,
            None => {
                // No arms — just continue to next step
                return self.advance_to_next(
                    instance_id,
                    flow_name,
                    step_index,
                    definition,
                    trigger_data,
                    variable_store,
                );
            }
        };

        // Find matching arm (check non-default first, then default)
        let mut default_arm = None;
        let mut matched_arm = None;

        for arm in arms {
            let match_val = arm.match_value.as_deref().unwrap_or("");
            if match_val == "default" {
                default_arm = Some(arm);
                continue;
            }
            if condition::evaluate_match(match_val, &resolved_value) {
                matched_arm = Some(arm);
                break;
            }
        }

        let arm = matched_arm.or(default_arm);

        match arm {
            Some(a) => {
                if a.continue_flow.unwrap_or(false) {
                    // Continue to next step in current flow
                    self.advance_to_next(
                        instance_id,
                        flow_name,
                        step_index,
                        definition,
                        trigger_data,
                        variable_store,
                    )
                } else if let Some(ref goto) = a.goto {
                    self.resolve_goto(
                        instance_id,
                        goto,
                        flow_name,
                        definition,
                        trigger_data,
                        variable_store,
                    )
                } else {
                    // No action — continue to next step
                    self.advance_to_next(
                        instance_id,
                        flow_name,
                        step_index,
                        definition,
                        trigger_data,
                        variable_store,
                    )
                }
            }
            None => {
                // No matching arm — continue to next step
                info!(
                    instance_id,
                    step_id = step.id.as_str(),
                    "no matching arm in when, continuing"
                );
                self.advance_to_next(
                    instance_id,
                    flow_name,
                    step_index,
                    definition,
                    trigger_data,
                    variable_store,
                )
            }
        }
    }

    /// Execute a loop step serially. The complete cursor and item collection
    /// are persisted before each asynchronous task, allowing task completion
    /// and process recovery to resume at the exact body position.
    #[allow(clippy::too_many_arguments)]
    fn execute_loop_step(
        &self,
        instance_id: &str,
        flow_name: &str,
        step_index: usize,
        step: &Step,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
        ctx: &Value,
    ) -> Result<()> {
        let items_value = context::resolve_variable(step.over.as_deref().unwrap_or(""), ctx)
            .unwrap_or(Value::Array(vec![]));
        let items = match items_value {
            Value::Array(items) => items,
            item => vec![item],
        };
        let ctx_json = serde_json::to_string(ctx).unwrap_or_else(|_| "{}".to_string());
        let execution = self.instances.create_step_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(&ctx_json),
        )?;
        self.instances.mark_step_running(&execution.id)?;
        let state = LoopState {
            parent_execution_id: execution.id,
            step_id: step.id.clone(),
            flow_name: flow_name.to_string(),
            step_index,
            items,
            item_index: 0,
            body_index: 0,
            as_var: step.as_var.clone().unwrap_or_else(|| "item".into()),
            active_execution_id: None,
        };
        info!(
            instance_id,
            step_id = step.id,
            item_count = state.items.len(),
            "executing durable loop step"
        );
        self.continue_loop(
            instance_id,
            state,
            definition,
            trigger_data,
            variable_store.clone(),
        )
    }

    fn continue_loop(
        &self,
        instance_id: &str,
        mut state: LoopState,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        mut variables: HashMap<String, Value>,
    ) -> Result<()> {
        let loop_step = definition
            .find_step(&state.flow_name, &state.step_id)
            .ok_or_else(|| Error::Workflow(format!("loop step '{}' not found", state.step_id)))?;
        let body = loop_step.body.as_deref().unwrap_or_default();

        if state.items.is_empty() || body.is_empty() {
            return self.complete_loop(instance_id, &state, definition, trigger_data, &variables);
        }
        if state.body_index >= body.len() {
            state.item_index += 1;
            state.body_index = 0;
        }
        if state.item_index >= state.items.len() {
            variables.remove(&state.as_var);
            return self.complete_loop(instance_id, &state, definition, trigger_data, &variables);
        }

        variables.insert(state.as_var.clone(), state.items[state.item_index].clone());
        self.save_variable_store(instance_id, &variables)?;
        self.instances.update_loop_state(
            instance_id,
            Some(
                &serde_json::to_string(&state)
                    .map_err(|error| Error::Workflow(format!("failed to persist loop: {error}")))?,
            ),
        )?;

        let body_step = &body[state.body_index];
        let body_context = context::build_context(trigger_data, &definition.variables, &variables);
        let body_context_json =
            serde_json::to_string(&body_context).unwrap_or_else(|_| "{}".to_string());
        let prepared =
            self.prepare_task_step(instance_id, &state.flow_name, body_step, &body_context)?;
        let flow_name = state.flow_name.clone();
        let execution = self.instances.create_loop_task_execution(
            instance_id,
            &flow_name,
            &body_step.id,
            Some(&body_context_json),
            &prepared.task_id,
            |execution_id| {
                state.active_execution_id = Some(execution_id.to_string());
                serde_json::to_string(&state)
                    .map_err(|error| Error::Workflow(format!("failed to persist loop: {error}")))
            },
        )?;
        self.dispatch_task_step(body_step, &prepared, &execution)?;
        Ok(())
    }

    fn complete_loop(
        &self,
        instance_id: &str,
        state: &LoopState,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variables: &HashMap<String, Value>,
    ) -> Result<()> {
        self.save_variable_store(instance_id, variables)?;
        self.instances.update_loop_state(instance_id, None)?;
        self.instances.update_step_status(
            &state.parent_execution_id,
            "completed",
            Some(&serde_json::json!({ "iterations": state.items.len() }).to_string()),
        )?;
        self.advance_to_next(
            instance_id,
            &state.flow_name,
            state.step_index,
            definition,
            trigger_data,
            variables,
        )
    }

    /// Execute a jump step: parse target and switch flow/step.
    #[allow(clippy::too_many_arguments)]
    fn execute_jump_step(
        &self,
        instance_id: &str,
        step: &Step,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
        ctx_json: &str,
        flow_name: &str,
    ) -> Result<()> {
        let target = step.target.as_deref().unwrap_or("");

        let exec = self.instances.create_step_execution(
            instance_id,
            flow_name,
            &step.id,
            Some(ctx_json),
        )?;
        self.instances
            .update_step_status(&exec.id, "completed", Some(target))?;

        info!(
            instance_id,
            step_id = step.id.as_str(),
            target,
            "executing jump step"
        );

        self.resolve_goto(
            instance_id,
            target,
            flow_name,
            definition,
            trigger_data,
            variable_store,
        )
    }

    /// Resolve a goto/jump target and execute accordingly.
    ///
    /// Formats:
    /// - `"step <id>"` — find step index in current flow
    /// - `"flow <name>"` — switch to that flow at step 0
    /// - `"flow <name> step <id>"` — switch to that flow at that step
    /// - `"workflow <id>"` — start a new workflow instance
    fn resolve_goto(
        &self,
        instance_id: &str,
        target: &str,
        current_flow: &str,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
    ) -> Result<()> {
        let parts: Vec<&str> = target.split_whitespace().collect();
        match parts.as_slice() {
            ["step", step_id] => {
                let idx = definition
                    .step_index(current_flow, step_id)
                    .ok_or_else(|| {
                        Error::Workflow(format!(
                            "goto target step '{step_id}' not found in flow '{current_flow}'"
                        ))
                    })?;
                self.execute_step(
                    instance_id,
                    current_flow,
                    idx,
                    definition,
                    trigger_data,
                    variable_store,
                )
            }
            ["flow", flow_name] => {
                // Empty terminal flows complete before `execute_step_inner`
                // reaches a concrete step, so persist the transition here as
                // well as in the normal non-empty path.
                self.instances
                    .set_current_position(instance_id, flow_name, 0)?;
                self.execute_step(
                    instance_id,
                    flow_name,
                    0,
                    definition,
                    trigger_data,
                    variable_store,
                )
            }
            ["flow", flow_name, "step", step_id] => {
                let idx = definition.step_index(flow_name, step_id).ok_or_else(|| {
                    Error::Workflow(format!(
                        "goto target step '{step_id}' not found in flow '{flow_name}'"
                    ))
                })?;
                self.execute_step(
                    instance_id,
                    flow_name,
                    idx,
                    definition,
                    trigger_data,
                    variable_store,
                )
            }
            ["workflow", workflow_name] => {
                // Start a new workflow instance — trigger data is carried over
                info!(
                    instance_id,
                    target_workflow = *workflow_name,
                    "jumping to new workflow"
                );
                // Find workflow by name
                let workflows = self.manager.list()?;
                let target_wf = workflows.iter().find(|w| w.name == *workflow_name);
                match target_wf {
                    Some(wf) => {
                        self.start_instance(&wf.id, trigger_data.clone())?;
                    }
                    None => {
                        warn!(
                            workflow_name = *workflow_name,
                            "jump target workflow not found"
                        );
                    }
                }
                // Complete the current instance
                self.instances.complete_instance(instance_id)?;
                Ok(())
            }
            _ => Err(Error::Workflow(format!("invalid goto target: '{target}'"))),
        }
    }

    /// Advance to the next step in the current flow.
    #[allow(clippy::too_many_arguments)]
    fn advance_to_next(
        &self,
        instance_id: &str,
        flow_name: &str,
        current_step_index: usize,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variable_store: &HashMap<String, Value>,
    ) -> Result<()> {
        let next_index = current_step_index + 1;
        self.execute_step(
            instance_id,
            flow_name,
            next_index,
            definition,
            trigger_data,
            variable_store,
        )
    }

    /// Called by the task dispatcher after a task completes.
    pub fn on_task_completed(
        &self,
        task_id: &str,
        task_status: &str,
        task_output: &str,
    ) -> Result<()> {
        // A workflow cancellation can emit an idle callback for a shared task.
        // It must not finish another workflow while a thread awaits input.
        if task_status == "completed"
            && self.db.with_conn(|conn| {
                crate::tasks::threads::TaskThreadManager::has_pending_input(conn, task_id, None)
            })?
        {
            return Ok(());
        }
        let executions = self.instances.find_running_executions_by_task(task_id)?;
        let mut errors = Vec::new();
        for execution in executions {
            if let Err(error) = self.on_execution_task_completed(
                &execution,
                task_id,
                task_status,
                task_output,
                None,
            ) {
                errors.push(format!("{}: {error}", execution.instance_id));
            }
        }
        if task_status == "cancelled" {
            let root_var_path = format!("$.{ROOT_TASK_ID_VAR}");
            let active_instances: Vec<String> = self.db.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id FROM workflow_instances
                     WHERE status IN ('running', 'waiting')
                       AND (
                           json_extract(variable_store, ?2) = ?1
                           OR EXISTS (
                               SELECT 1 FROM workflow_step_executions e
                               WHERE e.instance_id = workflow_instances.id
                                 AND e.task_id = ?1
                                 AND e.thread_id IS NOT NULL
                           )
                       )",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![task_id, root_var_path], |row| {
                        row.get::<_, String>(0)
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok::<_, Error>(rows)
            })?;
            for instance_id in active_instances {
                if let Err(error) = self.cancel_instance(&instance_id, "Root task was cancelled") {
                    errors.push(format!("{instance_id}: {error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::Workflow(format!(
                "workflow completion failed: {}",
                errors.join("; ")
            )))
        }
    }

    /// Deliver a continuation's own response immediately. A failure may also
    /// release a source gate or an unanswered continuation on the same thread
    /// once that thread has no remaining responses.
    pub fn on_attempt_completed(
        &self,
        task_id: &str,
        attempt_id: &str,
        attempt_status: &str,
        attempt_output: &str,
    ) -> Result<()> {
        let task_status = match attempt_status {
            "completed" => "completed",
            "cancelled" => "cancelled",
            _ => "failed",
        };
        let executions = self.instances.find_running_executions_by_task(task_id)?;
        let mut errors = Vec::new();
        for execution in executions {
            let owned = execution.continuation_attempt_id.as_deref() == Some(attempt_id);
            if owned {
                // When user guidance interrupts a running thread-backed stage, a
                // replacement attempt is already queued on that same thread.
                // Transfer ownership to the replacement turn instead of failing
                // the pipeline.
                if attempt_status == "interrupted" {
                    if let Some(thread_id) = execution.thread_id.as_deref() {
                        let replacement: Option<String> = self.db.with_conn(|conn| {
                            let tx = rusqlite::Transaction::new_unchecked(
                                conn,
                                rusqlite::TransactionBehavior::Immediate,
                            )?;
                            let next_attempt: Option<String> = tx
                                .query_row(
                                    "SELECT id FROM work_attempts
                                     WHERE task_id = ?1
                                       AND COALESCE(thread_id, task_id) = ?2
                                       AND id != ?3
                                       AND status IN ('queued', 'preparing', 'running', 'waiting_for_input')
                                     ORDER BY rowid DESC LIMIT 1",
                                    rusqlite::params![task_id, thread_id, attempt_id],
                                    |row| row.get(0),
                                )
                                .optional()?;
                            if let Some(ref next_id) = next_attempt {
                                tx.execute(
                                    "UPDATE workflow_step_executions
                                     SET continuation_attempt_id = ?1
                                     WHERE id = ?2 AND continuation_attempt_id = ?3 AND status = 'running'",
                                    rusqlite::params![next_id, &execution.id, attempt_id],
                                )?;
                            }
                            tx.commit()?;
                            Ok::<_, Error>(next_attempt)
                        })?;
                        if replacement.is_some() {
                            continue;
                        }
                    }
                }
            } else {
                if attempt_status != "failed" {
                    continue;
                }
                // An answer can be queued before the question commits. In that
                // case the workflow still points to the question's attempt.
                let Some((latest, status)) =
                    self.latest_attempt_on_idle_thread(&execution.id, task_id)?
                else {
                    continue;
                };
                if latest != attempt_id || status != "failed" {
                    continue;
                }
            }
            if let Err(error) = self.on_execution_task_completed(
                &execution,
                task_id,
                task_status,
                attempt_output,
                owned.then_some(attempt_id),
            ) {
                errors.push(format!("{}: {error}", execution.instance_id));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::Workflow(format!(
                "workflow attempt completion failed: {}",
                errors.join("; ")
            )))
        }
    }

    fn on_execution_task_completed(
        &self,
        exec: &StepExecution,
        task_id: &str,
        task_status: &str,
        task_output: &str,
        completion_attempt_id: Option<&str>,
    ) -> Result<()> {
        let instance = self.instances.get_instance(&exec.instance_id)?;
        if instance.status != "running" {
            return Ok(());
        }

        let definition = self.definition_for_instance(&instance)?;

        let trigger_data: Value = instance
            .trigger_data
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);

        let mut var_store = self.load_variable_store(&exec.instance_id)?;

        // A command completion must be backed by the runner's saved result.
        // Editing task text/status cannot substitute a claimed test success.
        let command_completion = if task_status == "completed" {
            definition
                .find_step(&exec.flow_name, &exec.step_id)
                .filter(|step| step.step_type == "command")
                .map(|step| -> Result<(String, String)> {
                    let saved: Option<String> = self.db.with_conn(|conn| {
                        conn.query_row(
                            "SELECT command_result FROM workflow_step_executions WHERE id = ?1",
                            [&exec.id],
                            |row| row.get(0),
                        )
                    })?;
                    match saved {
                        Some(output) => {
                            let result: crate::workflows::commands::CommandResult =
                                serde_json::from_str(&output)
                                    .map_err(|error| Error::Workflow(error.to_string()))?;
                            Ok((
                                if result.succeeds(step.allow_failure) {
                                    "completed"
                                } else {
                                    "failed"
                                }
                                .into(),
                                result.json_output()?,
                            ))
                        }
                        None => Ok((
                            "failed".into(),
                            "Command has no recorded execution result".into(),
                        )),
                    }
                })
                .transpose()?
        } else {
            None
        };
        let (task_status, task_output) = command_completion
            .as_ref()
            .map(|(status, output)| (status.as_str(), output.as_str()))
            .unwrap_or((task_status, task_output));

        // Map task status to step status
        let step_status = match task_status {
            "completed" => "completed",
            "cancelled" => "failed",
            _ => "failed",
        };
        let workflow_root_cancelled = task_status == "cancelled"
            && (var_store.get(ROOT_TASK_ID_VAR).and_then(Value::as_str) == Some(task_id)
                || (exec.thread_id.is_some()
                    && self
                        .instances
                        .find_root_task_id(&exec.instance_id)?
                        .as_deref()
                        == Some(task_id)));
        let source_task_cancelled = (task_status == "cancelled"
            && instance.source_task_id.as_deref() == Some(task_id))
            || workflow_root_cancelled;
        let persisted_step_status = if source_task_cancelled {
            "cancelled"
        } else {
            step_status
        };

        if exec.parent_execution_id.is_some() {
            return self.complete_parallel_branch(exec, step_status, task_output);
        }

        if exec.step_id == SOURCE_TASK_STEP_ID {
            // A user message sent during the original turn may already have a
            // response queued. Let that response finish before the default
            // workflow adds its one fixed prompt.
            if step_status == "completed" && self.task_has_active_response(task_id)? {
                return Ok(());
            }
            let mut source = var_store
                .remove("source_task")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            source.insert("status".into(), Value::String(task_status.to_string()));
            source.insert("output".into(), parse_task_output(task_output));
            var_store.insert("source_task".into(), Value::Object(source));
            self.save_variable_store(&exec.instance_id, &var_store)?;
            self.instances.update_step_status(
                &exec.id,
                persisted_step_status,
                Some(task_output),
            )?;

            if source_task_cancelled {
                return self.cancel_source_task_instance(&instance, task_output);
            }

            if step_status == "failed" {
                if definition.flows.contains_key("on_error") {
                    return self.execute_step(
                        &exec.instance_id,
                        "on_error",
                        0,
                        &definition,
                        &trigger_data,
                        &var_store,
                    );
                }
                self.instances.update_status(
                    &exec.instance_id,
                    "failed",
                    Some(&format!("source task failed: {task_output}")),
                )?;
                return Ok(());
            }

            return self.execute_step(
                &exec.instance_id,
                &exec.flow_name,
                0,
                &definition,
                &trigger_data,
                &var_store,
            );
        }

        if exec.status == CONTINUATION_WAITING_STATUS {
            if source_task_cancelled {
                self.instances.update_step_status(
                    &exec.id,
                    persisted_step_status,
                    Some(task_output),
                )?;
                return self.cancel_source_task_instance(&instance, task_output);
            }
            if step_status == "failed" {
                self.instances
                    .update_step_status(&exec.id, "failed", Some(task_output))?;
                if definition.flows.contains_key("on_error") {
                    return self.execute_step(
                        &exec.instance_id,
                        "on_error",
                        0,
                        &definition,
                        &trigger_data,
                        &var_store,
                    );
                }
                self.instances.update_status(
                    &exec.instance_id,
                    "failed",
                    Some(&format!(
                        "source task failed while continue step '{}' waited for idle: {task_output}",
                        exec.step_id
                    )),
                )?;
                return Ok(());
            }

            let step = definition
                .find_step(&exec.flow_name, &exec.step_id)
                .filter(|step| step.step_type == "continue")
                .ok_or_else(|| {
                    Error::Workflow(format!(
                        "idle continuation execution '{}' no longer resolves to a continue step",
                        exec.id
                    ))
                })?;
            let ctx = context::build_context(&trigger_data, &definition.variables, &var_store);
            let prompt = context::render_template(step.prompt.as_deref().unwrap_or_default(), &ctx);
            if prompt.trim().is_empty() {
                let message = format!("continue step '{}' rendered an empty prompt", exec.step_id);
                self.instances
                    .update_step_status(&exec.id, "failed", Some(&message))?;
                self.instances
                    .update_status(&exec.instance_id, "failed", Some(&message))?;
                return Err(Error::Workflow(message));
            }
            let execution = self
                .instances
                .dispatch_waiting_continuation(&exec.id, task_id, &prompt)?;
            if execution.status == "running" {
                info!(
                    instance_id = exec.instance_id.as_str(),
                    step_id = exec.step_id.as_str(),
                    task_id,
                    execution_id = exec.id.as_str(),
                    "queued workflow prompt after the source task became idle"
                );
            }
            return Ok(());
        }

        if !source_task_cancelled
            && definition
                .find_step(&exec.flow_name, &exec.step_id)
                .is_some_and(|step| step.step_type == "continue")
        {
            let Some(owned_attempt_id) = exec.continuation_attempt_id.as_deref() else {
                return Err(Error::Workflow(format!(
                    "running continue step '{}' has no owned response attempt",
                    exec.step_id
                )));
            };
            if completion_attempt_id == Some(owned_attempt_id) {
                if step_status == "completed"
                    && crate::workers::native::needs_user_input(task_output)
                {
                    // The fixed prompt's response is durable, but the Agent
                    // explicitly needs an answer before this workflow step is
                    // complete. The next user-triggered attempt adopts this
                    // execution and supplies the eventual step output.
                    return Ok(());
                }
            } else {
                if completion_attempt_id.is_some() {
                    return Ok(());
                }
                // A task-wide callback may belong to a later user response.
                // Resolve the fixed prompt's own durable attempt and use only
                // its terminal status and output; an active owned attempt
                // leaves the continuation running.
                let Some((status, output)) = self.terminal_attempt_completion(owned_attempt_id)?
                else {
                    return Ok(());
                };
                if status != "completed" || !crate::workers::native::needs_user_input(&output) {
                    return self.on_execution_task_completed(
                        exec,
                        task_id,
                        &status,
                        &output,
                        Some(owned_attempt_id),
                    );
                }
                // A task-wide terminal callback after an elicited answer is
                // the fallback for the narrow race where that answer queued
                // before the task was durably parked and could not adopt the
                // execution's ownership marker. Use this later callback's
                // status/output, never the earlier question.
            }
        }

        if !source_task_cancelled
            && exec.thread_id.is_some()
            && definition
                .find_step(&exec.flow_name, &exec.step_id)
                .is_none_or(|step| step.step_type != "continue")
        {
            if let Some(owned_attempt_id) = exec.continuation_attempt_id.as_deref() {
                if completion_attempt_id == Some(owned_attempt_id) {
                    if step_status == "completed"
                        && crate::workers::native::needs_user_input(task_output)
                    {
                        return Ok(());
                    }
                } else if completion_attempt_id.is_some() {
                    return Ok(());
                } else if task_status != "completed" && task_status != "cancelled" {
                    // Task-wide failure callbacks (e.g. from an unrelated
                    // sibling thread) must not fail a thread-backed stage
                    // whose own attempt is parked awaiting user input, or still
                    // active on a multi-thread task where another thread failed.
                    let exec_thread_id = exec.thread_id.as_deref().unwrap_or(task_id);
                    if let Some((status, output)) =
                        self.terminal_attempt_completion(owned_attempt_id)?
                    {
                        if status == "completed"
                            && crate::workers::native::needs_user_input(&output)
                        {
                            return Ok(());
                        }
                        return self.on_execution_task_completed(
                            exec,
                            task_id,
                            &status,
                            &output,
                            Some(owned_attempt_id),
                        );
                    }
                    let sibling_thread_exists: bool = self.db.with_conn(|conn| {
                        conn.query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM task_threads
                                WHERE task_id = ?1 AND id != ?2
                             )",
                            rusqlite::params![task_id, exec_thread_id],
                            |row| row.get(0),
                        )
                    })?;
                    if sibling_thread_exists {
                        return Ok(());
                    }
                }
            }
        }

        self.instances
            .update_step_status(&exec.id, persisted_step_status, Some(task_output))?;
        if let Some(thread_id) = exec.thread_id.as_deref() {
            let thread_status = match persisted_step_status {
                "completed" => "completed",
                "cancelled" => "cancelled",
                _ => "blocked",
            };
            let _ = TaskThreadManager::new(self.db.clone()).update(
                task_id,
                thread_id,
                &UpdateTaskThread {
                    title: None,
                    agent_id: None,
                    status: Some(thread_status.to_string()),
                    session_config: None,
                    context: None,
                },
            );
        }

        if source_task_cancelled {
            if workflow_root_cancelled {
                let _ = TaskBoard::new(self.db.clone()).set_stage(task_id, None);
            }
            return self.cancel_source_task_instance(&instance, task_output);
        }

        // Try to parse output as JSON and store under step_id
        let output_value = parse_task_output(task_output);

        // If step has declared outputs, extract those fields
        if let Some(step) = definition.find_step(&exec.flow_name, &exec.step_id) {
            if let Some(ref outputs) = step.outputs {
                if let Value::Object(ref map) = output_value {
                    let mut extracted = serde_json::Map::new();
                    for key in outputs.keys() {
                        if let Some(v) = map.get(key) {
                            extracted.insert(key.clone(), v.clone());
                        }
                    }
                    var_store.insert(exec.step_id.clone(), Value::Object(extracted));
                } else {
                    // Not a JSON object — store raw output
                    var_store.insert(
                        exec.step_id.clone(),
                        serde_json::json!({ "output": output_value }),
                    );
                }
            } else {
                // No declared outputs — keep JSON object fields addressable
                // (`{{step.field}}`) while also preserving `{{step.output}}`
                // so pipeline handoffs never drop structured responses.
                match &output_value {
                    Value::Object(map) => {
                        let mut stored = map.clone();
                        stored
                            .entry("output".to_string())
                            .or_insert_with(|| Value::String(task_output.to_string()));
                        var_store.insert(exec.step_id.clone(), Value::Object(stored));
                    }
                    _ => {
                        var_store.insert(
                            exec.step_id.clone(),
                            serde_json::json!({ "output": output_value }),
                        );
                    }
                }
            }
        } else {
            match &output_value {
                Value::Object(map) => {
                    let mut stored = map.clone();
                    stored
                        .entry("output".to_string())
                        .or_insert_with(|| Value::String(task_output.to_string()));
                    var_store.insert(exec.step_id.clone(), Value::Object(stored));
                }
                _ => {
                    var_store.insert(
                        exec.step_id.clone(),
                        serde_json::json!({ "output": output_value }),
                    );
                }
            }
        }

        self.save_variable_store(&exec.instance_id, &var_store)?;

        if step_status == "failed" {
            if let Some(loop_state) = instance
                .loop_state
                .as_deref()
                .and_then(|state| serde_json::from_str::<LoopState>(state).ok())
            {
                self.instances.update_step_status(
                    &loop_state.parent_execution_id,
                    "failed",
                    Some(task_output),
                )?;
                self.instances.update_loop_state(&exec.instance_id, None)?;
            }
            // Check if there's an on_error flow
            if definition.flows.contains_key("on_error") {
                info!(
                    instance_id = exec.instance_id.as_str(),
                    step_id = exec.step_id.as_str(),
                    "step failed, jumping to on_error flow"
                );
                return self.execute_step(
                    &exec.instance_id,
                    "on_error",
                    0,
                    &definition,
                    &trigger_data,
                    &var_store,
                );
            }

            // No error handler — fail the instance
            self.instances.update_status(
                &exec.instance_id,
                "failed",
                Some(&format!("step '{}' failed: {}", exec.step_id, task_output)),
            )?;
            return Ok(());
        }

        if let Some(loop_state) = instance
            .loop_state
            .as_deref()
            .and_then(|state| serde_json::from_str::<LoopState>(state).ok())
        {
            let loop_step = definition
                .find_step(&loop_state.flow_name, &loop_state.step_id)
                .and_then(|step| step.body.as_deref());
            if loop_step
                .and_then(|body| body.get(loop_state.body_index))
                .is_some_and(|body_step| body_step.id == exec.step_id)
                && loop_state
                    .active_execution_id
                    .as_deref()
                    .is_none_or(|active| active == exec.id.as_str())
            {
                let mut next_state = loop_state;
                next_state.body_index += 1;
                next_state.active_execution_id = None;
                self.instances.update_loop_state(
                    &exec.instance_id,
                    Some(&serde_json::to_string(&next_state).map_err(|error| {
                        Error::Workflow(format!("failed to persist loop: {error}"))
                    })?),
                )?;
                return self.continue_loop(
                    &exec.instance_id,
                    next_state,
                    &definition,
                    &trigger_data,
                    var_store,
                );
            }
        }

        // Find current step index and advance
        let step_index = definition
            .step_index(&exec.flow_name, &exec.step_id)
            .unwrap_or(0);

        self.advance_to_next(
            &exec.instance_id,
            &exec.flow_name,
            step_index,
            &definition,
            &trigger_data,
            &var_store,
        )
    }

    fn task_has_active_response(&self, task_id: &str) -> Result<bool> {
        self.db
            .with_conn(|conn| task_has_active_response(conn, task_id))
    }

    /// A user's cancellation of the source task is terminal for every
    /// workflow attached to that task. In particular, an `on_error` flow must
    /// not enqueue a same-task continuation and revive cancelled work.
    fn cancel_source_task_instance(
        &self,
        instance: &WorkflowInstance,
        task_output: &str,
    ) -> Result<()> {
        if let Some(loop_state) = instance
            .loop_state
            .as_deref()
            .and_then(|state| serde_json::from_str::<LoopState>(state).ok())
        {
            self.instances.update_step_status(
                &loop_state.parent_execution_id,
                "failed",
                Some(task_output),
            )?;
            self.instances.update_loop_state(&instance.id, None)?;
        }
        self.instances.update_status(
            &instance.id,
            "cancelled",
            Some(&format!("source task cancelled: {task_output}")),
        )
    }

    /// Resume one durable wait with a matched event payload. The event is
    /// claimed atomically before workflow state advances, so overlapping poll
    /// passes cannot create duplicate downstream tasks.
    pub fn resume_wait_execution(&self, execution_id: &str, payload: Value) -> Result<()> {
        let output = serde_json::to_string(&payload)
            .map_err(|error| Error::Workflow(format!("failed to serialize wait event: {error}")))?;
        if !self.instances.claim_wait(execution_id, &output)? {
            return Ok(());
        }
        self.finish_wait_execution(execution_id)
    }

    /// Take the configured timeout branch for a durable wait, or fail the
    /// instance when the workflow did not define one.
    pub fn timeout_wait_execution(&self, execution_id: &str) -> Result<()> {
        let output = serde_json::json!({ "kind": "timeout" }).to_string();
        if !self.instances.claim_wait(execution_id, &output)? {
            return Ok(());
        }
        self.finish_wait_execution(execution_id)
    }

    fn finish_wait_execution(&self, execution_id: &str) -> Result<()> {
        let execution = self.instances.get_step_execution(execution_id)?;
        if execution.status != "resuming" {
            return Ok(());
        }
        let instance = self.instances.get_instance(&execution.instance_id)?;
        if !matches!(instance.status.as_str(), "running" | "waiting") {
            return Ok(());
        }
        self.instances
            .set_active_status(&execution.instance_id, "running")?;
        let definition = self.definition_for_instance(&instance)?;
        let step = definition
            .find_step(&execution.flow_name, &execution.step_id)
            .ok_or_else(|| {
                Error::Workflow(format!(
                    "wait step '{}' no longer exists in workflow",
                    execution.step_id
                ))
            })?;
        if step.step_type != "wait" {
            return Err(Error::Workflow(format!(
                "execution '{}' is not a wait step",
                execution.id
            )));
        }
        let payload = execution
            .output
            .as_deref()
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .unwrap_or(Value::Null);
        let trigger_data: Value = instance
            .trigger_data
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or(Value::Null);
        let mut variables = self.load_variable_store(&execution.instance_id)?;
        variables.insert(execution.step_id.clone(), payload.clone());
        self.save_variable_store(&execution.instance_id, &variables)?;

        if payload.get("kind").and_then(Value::as_str) == Some("timeout") {
            self.instances.update_step_status(
                execution_id,
                if step.on_timeout.is_some() {
                    "completed"
                } else {
                    "failed"
                },
                execution.output.as_deref(),
            )?;
            if step.on_timeout.is_some() {
                return self.advance_completed_wait(
                    &execution,
                    step,
                    &definition,
                    &trigger_data,
                    &variables,
                );
            }
            self.instances.update_status(
                &execution.instance_id,
                "failed",
                Some(&format!("wait step '{}' timed out", execution.step_id)),
            )?;
            return Ok(());
        }

        self.instances.update_step_status(
            execution_id,
            "completed",
            execution.output.as_deref(),
        )?;
        self.advance_completed_wait(&execution, step, &definition, &trigger_data, &variables)
    }

    /// Advance a wait that is already durably completed. Recovery calls this
    /// when a process stopped after recording the event but before creating
    /// the next task or following the timeout branch.
    fn advance_completed_wait(
        &self,
        execution: &StepExecution,
        step: &Step,
        definition: &WorkflowDefinition,
        trigger_data: &Value,
        variables: &HashMap<String, Value>,
    ) -> Result<()> {
        let payload = execution
            .output
            .as_deref()
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .unwrap_or(Value::Null);
        if payload.get("kind").and_then(Value::as_str) == Some("timeout") {
            let target = step.on_timeout.as_deref().ok_or_else(|| {
                Error::Workflow(format!(
                    "wait step '{}' timed out without a timeout target",
                    execution.step_id
                ))
            })?;
            return self.resolve_goto(
                &execution.instance_id,
                target,
                &execution.flow_name,
                definition,
                trigger_data,
                variables,
            );
        }
        let step_index = definition
            .step_index(&execution.flow_name, &execution.step_id)
            .ok_or_else(|| {
                Error::Workflow(format!(
                    "wait step '{}' must be a top-level flow step",
                    execution.step_id
                ))
            })?;
        self.advance_to_next(
            &execution.instance_id,
            &execution.flow_name,
            step_index,
            definition,
            trigger_data,
            variables,
        )
    }

    /// Find a step execution by task ID.
    pub fn find_execution_by_task(&self, task_id: &str) -> Result<Option<StepExecution>> {
        self.instances.find_execution_by_task(task_id)
    }

    fn definition_for_instance(&self, instance: &WorkflowInstance) -> Result<WorkflowDefinition> {
        match instance.definition_yaml.as_deref() {
            Some(snapshot) => WorkflowDefinition::parse(snapshot),
            None => {
                let record = self.manager.get(&instance.workflow_id)?;
                WorkflowDefinition::parse(&record.yaml_content)
            }
        }
    }

    fn completed_task_output(&self, task_id: &str) -> String {
        TaskConversation::new(self.db.clone())
            .get_messages(task_id)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .find(|message| message.role == "assistant")
            .map(|message| message.content)
            .unwrap_or_default()
    }

    fn terminal_attempt_completion(&self, attempt_id: &str) -> Result<Option<(String, String)>> {
        let attempt = SessionManager::new(self.db.clone()).get_attempt(attempt_id)?;
        let status = match attempt.status.as_str() {
            "completed" => "completed",
            "failed" | "interrupted" => "failed",
            "cancelled" => "cancelled",
            _ => return Ok(None),
        };
        let output = attempt
            .result
            .or(attempt.error_message)
            .filter(|output| !output.trim().is_empty())
            .unwrap_or_else(|| format!("work attempt {}", attempt.status));
        Ok(Some((status.to_string(), output)))
    }

    /// Scope both the latest attempt and the check for surviving work to
    /// this execution. A running queue row can still hold a container lease
    /// after its attempt has terminated.
    fn latest_attempt_on_idle_thread(
        &self,
        execution_id: &str,
        task_id: &str,
    ) -> Result<Option<(String, String)>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "WITH owner AS (
                     SELECT t.id AS task_id, COALESCE(t.default_thread_id, t.id) AS default_thread_id,
                            COALESCE(e.thread_id, owned.thread_id, t.default_thread_id, t.id) AS thread_id
                     FROM workflow_step_executions e
                     JOIN tasks t ON t.id = e.task_id
                     LEFT JOIN work_attempts owned ON owned.id = e.continuation_attempt_id
                         AND owned.task_id = t.id
                     WHERE e.id = ?1 AND t.id = ?2
                 )
                 SELECT a.id, a.status FROM owner o JOIN work_attempts a ON a.task_id = o.task_id
                 WHERE COALESCE(a.thread_id, o.default_thread_id) = o.thread_id
                   AND NOT EXISTS (
                       SELECT 1 FROM task_queue q WHERE q.task_id = o.task_id
                         AND COALESCE(q.thread_id, o.default_thread_id) = o.thread_id
                         AND q.status IN ('queued','running')
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM work_attempts active WHERE active.task_id = o.task_id
                         AND COALESCE(active.thread_id, o.default_thread_id) = o.thread_id
                         AND active.status IN ('queued','preparing','running','waiting_for_input','review')
                   )
                 ORDER BY a.rowid DESC LIMIT 1",
                rusqlite::params![execution_id, task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(Error::from)
        })
    }

    /// Recover the completion status delivered to a workflow. Explicit task
    /// terminal states take precedence over older execution/attempt history;
    /// failed dispatches use `blocked`, leaving `cancelled` unambiguous.
    fn recoverable_task_completion(
        &self,
        task_id: &str,
        task_status: &str,
        execution: &StepExecution,
    ) -> Result<Option<(String, String)>> {
        let terminal = |status: &str| {
            Some((
                status.to_string(),
                execution
                    .output
                    .clone()
                    .unwrap_or_else(|| self.completed_task_output(task_id)),
            ))
        };
        if matches!(task_status, "completed" | "cancelled") {
            return Ok(terminal(task_status));
        }
        if matches!(execution.status.as_str(), "failed" | "cancelled") {
            return Ok(terminal(&execution.status));
        }
        if !matches!(task_status, "blocked" | "in_progress") {
            return Ok(None);
        }
        let Some((id, status)) = self.latest_attempt_on_idle_thread(&execution.id, task_id)? else {
            return Ok(None);
        };
        if task_status == "blocked" && matches!(status.as_str(), "failed" | "interrupted") {
            return self.terminal_attempt_completion(&id);
        }
        if task_status == "in_progress"
            && status == "completed"
            && !self.task_has_active_response(task_id)?
        {
            let output = self.completed_task_output(task_id);
            if crate::workers::native::needs_user_input(&output) {
                TaskBoard::new(self.db.clone()).update_status(
                    task_id,
                    "waiting_for_input",
                    None,
                )?;
                return Ok(None);
            }
            let board = TaskBoard::new(self.db.clone());
            let completed = board.complete_and_roll_up_with(task_id, None, |completed| {
                let output = self.completed_task_output(&completed.id);
                if let Err(error) = self.on_task_completed(&completed.id, "completed", &output) {
                    warn!(
                        task_id = completed.id,
                        error = %error,
                        "failed to advance recovered workflow before task roll-up"
                    );
                }
                Ok(())
            })?;
            if completed.iter().any(|task| task.id == task_id)
                && board.get(task_id)?.status == crate::tasks::board::TaskStatus::Completed
            {
                return Ok(terminal("completed"));
            }
        }
        Ok(None)
    }

    /// Replay a command completion committed before its successor was dispatched.
    fn recover_command_execution(&self, instance: &WorkflowInstance) -> Result<bool> {
        let definition = self.definition_for_instance(instance)?;
        let is_command = definition
            .flows
            .get(&instance.current_flow)
            .and_then(|flow| flow.steps.get(instance.current_step_index as usize))
            .is_some_and(|step| step.step_type == "command");
        if !is_command {
            return Ok(false);
        }
        let Some(execution_id) = instance.current_execution_id.as_deref() else {
            let trigger = instance
                .trigger_data
                .as_deref()
                .and_then(|value| serde_json::from_str(value).ok())
                .unwrap_or(Value::Null);
            self.execute_step(
                &instance.id,
                &instance.current_flow,
                instance.current_step_index as usize,
                &definition,
                &trigger,
                &self.load_variable_store(&instance.id)?,
            )?;
            return Ok(true);
        };
        let execution = self.instances.get_step_execution(execution_id)?;
        if !matches!(execution.status.as_str(), "completed" | "failed") {
            return Ok(false);
        }
        if let Some(task_id) = execution.task_id.as_deref() {
            self.on_execution_task_completed(
                &execution,
                task_id,
                &execution.status,
                execution.output.as_deref().unwrap_or_default(),
                None,
            )?;
        }
        Ok(true)
    }

    /// Recover running workflow instances after a restart.
    pub fn recover(&self) -> Result<()> {
        let running = self.instances.list_running_instances()?;
        if running.is_empty() {
            return Ok(());
        }

        info!(count = running.len(), "recovering workflow instances");

        let board = TaskBoard::new(self.db.clone());

        for instance in &running {
            let execs = self.instances.list_step_executions(&instance.id)?;
            let graph_started = instance.source_task_id.is_none()
                || execs
                    .iter()
                    .any(|execution| execution.step_id != SOURCE_TASK_STEP_ID);
            if graph_started
                && (self.recover_parallel(instance)? || self.recover_command_execution(instance)?)
            {
                continue;
            }
            if let Some(execution) = execs
                .iter()
                .rfind(|execution| execution.status == "resuming")
            {
                if let Err(error) = self.finish_wait_execution(&execution.id) {
                    error!(instance_id = instance.id, execution_id = execution.id, error = %error, "failed to recover workflow wait");
                }
                continue;
            }
            let current_exec = execs.iter().rfind(|execution| {
                matches!(
                    execution.status.as_str(),
                    "running" | CONTINUATION_WAITING_STATUS
                )
            });

            if let Some(exec) = current_exec {
                if let Some(ref task_id) = exec.task_id {
                    if let Some(attempt_id) = exec.continuation_attempt_id.as_deref() {
                        let explicit_task_status = board
                            .get(task_id)
                            .ok()
                            .map(|task| task.status.as_str().to_string())
                            .filter(|status| matches!(status.as_str(), "completed" | "cancelled"));
                        if let Some(status) = explicit_task_status {
                            let output = if status == "cancelled" {
                                "source task was cancelled".to_string()
                            } else {
                                self.completed_task_output(task_id)
                            };
                            if let Err(error) = self
                                .on_execution_task_completed(exec, task_id, &status, &output, None)
                            {
                                error!(
                                    instance_id = instance.id.as_str(),
                                    execution_id = exec.id.as_str(),
                                    attempt_id,
                                    error = %error,
                                    "failed to recover explicitly terminal continuation task"
                                );
                            }
                            continue;
                        }
                        match self.terminal_attempt_completion(attempt_id) {
                            Ok(Some((status, output)))
                                if status == "completed"
                                    && crate::workers::native::needs_user_input(&output) =>
                            {
                                // Fall through to task recovery. The task may
                                // still need to be parked, or a later elicited
                                // answer may have committed across the narrow
                                // ownership-transfer race.
                            }
                            Ok(Some((status, output))) => {
                                if let Err(error) = self.on_execution_task_completed(
                                    exec,
                                    task_id,
                                    &status,
                                    &output,
                                    Some(attempt_id),
                                ) {
                                    error!(
                                        instance_id = instance.id.as_str(),
                                        execution_id = exec.id.as_str(),
                                        attempt_id,
                                        error = %error,
                                        "failed to recover workflow-owned response attempt"
                                    );
                                }
                                continue;
                            }
                            Ok(None) => continue,
                            Err(error) => {
                                warn!(
                                    instance_id = instance.id.as_str(),
                                    execution_id = exec.id.as_str(),
                                    attempt_id,
                                    error = %error,
                                    "workflow continuation attempt is missing during recovery"
                                );
                                continue;
                            }
                        }
                    }
                    match board.get(task_id) {
                        Ok(task) => {
                            let status = task.status.as_str();
                            if let Some((status, output)) =
                                self.recoverable_task_completion(task_id, status, exec)?
                            {
                                info!(
                                    instance_id = instance.id.as_str(),
                                    task_id = task_id.as_str(),
                                    task_status = status.as_str(),
                                    "recovering terminal task for workflow"
                                );
                                // A failure belongs to this execution's thread. Explicit
                                // completion and cancellation still apply to the task.
                                let result = if status == "failed" {
                                    self.on_execution_task_completed(
                                        exec, task_id, &status, &output, None,
                                    )
                                } else {
                                    self.on_task_completed(task_id, &status, &output)
                                };
                                if let Err(e) = result {
                                    error!(
                                        instance_id = instance.id.as_str(),
                                        task_id = task_id.as_str(),
                                        error = %e,
                                        "failed to recover workflow task"
                                    );
                                }
                            } else if status == "pending" {
                                match task.agent_id.as_deref() {
                                    Some(agent_id) => {
                                        match TaskQueue::new(self.db.clone())
                                            .ensure_enqueued(task_id, agent_id)
                                        {
                                            Ok(Some(_)) => info!(
                                                instance_id = instance.id.as_str(),
                                                execution_id = exec.id.as_str(),
                                                task_id = task_id.as_str(),
                                                "recovered workflow task dispatch"
                                            ),
                                            Ok(None) => {}
                                            Err(error) => error!(
                                                instance_id = instance.id.as_str(),
                                                execution_id = exec.id.as_str(),
                                                task_id = task_id.as_str(),
                                                error = %error,
                                                "failed to recover workflow task dispatch"
                                            ),
                                        }
                                    }
                                    None => error!(
                                        instance_id = instance.id.as_str(),
                                        execution_id = exec.id.as_str(),
                                        task_id = task_id.as_str(),
                                        "cannot recover workflow task without an agent"
                                    ),
                                }
                            }
                        }
                        Err(_) => {
                            warn!(
                                instance_id = instance.id.as_str(),
                                task_id = task_id.as_str(),
                                "workflow task not found during recovery"
                            );
                        }
                    }
                    continue;
                }

                if let Some(loop_state) = instance
                    .loop_state
                    .as_deref()
                    .and_then(|state| serde_json::from_str::<LoopState>(state).ok())
                    .filter(|state| state.parent_execution_id == exec.id)
                {
                    if let Some(active_execution_id) = loop_state.active_execution_id.as_deref() {
                        match self.instances.get_step_execution(active_execution_id) {
                            Ok(body_execution)
                                if matches!(
                                    body_execution.status.as_str(),
                                    "completed" | "failed"
                                ) =>
                            {
                                if let Some(task_id) = body_execution.task_id.as_deref() {
                                    let output = body_execution
                                        .output
                                        .clone()
                                        .unwrap_or_else(|| self.completed_task_output(task_id));
                                    let task_status = if body_execution.status == "completed" {
                                        "completed"
                                    } else {
                                        "failed"
                                    };
                                    if let Err(error) = self.on_execution_task_completed(
                                        &body_execution,
                                        task_id,
                                        task_status,
                                        &output,
                                        None,
                                    ) {
                                        error!(
                                            instance_id = instance.id.as_str(),
                                            execution_id = body_execution.id.as_str(),
                                            error = %error,
                                            "failed to recover completed workflow loop task"
                                        );
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(error) => warn!(
                                instance_id = instance.id.as_str(),
                                execution_id = active_execution_id,
                                error = %error,
                                "workflow loop body execution is missing during recovery"
                            ),
                        }
                        continue;
                    }

                    let definition = match self.definition_for_instance(instance) {
                        Ok(definition) => definition,
                        Err(error) => {
                            error!(instance_id = instance.id.as_str(), error = %error, "failed to load workflow definition during loop recovery");
                            continue;
                        }
                    };
                    let trigger_data: Value = instance
                        .trigger_data
                        .as_deref()
                        .and_then(|value| serde_json::from_str(value).ok())
                        .unwrap_or(Value::Null);
                    let variables = self.load_variable_store(&instance.id)?;
                    if let Err(error) = self.continue_loop(
                        &instance.id,
                        loop_state,
                        &definition,
                        &trigger_data,
                        variables,
                    ) {
                        error!(instance_id = instance.id.as_str(), error = %error, "failed to resume workflow loop cursor");
                    }
                }
                continue;
            }

            // A wait can be durably completed one statement before its next
            // step is created. If the process stopped in that narrow window,
            // the persisted current position still identifies the wait and
            // advancing it is safe and idempotent.
            let definition = match self.definition_for_instance(instance) {
                Ok(definition) => definition,
                Err(error) => {
                    error!(instance_id = instance.id.as_str(), error = %error, "failed to load workflow definition during recovery");
                    continue;
                }
            };

            // Source gates and continue steps can commit their terminal
            // execution immediately before advancing or dispatching an error
            // flow. If the process exits in that window, replay the latest
            // callback. It is safe because there is no newer execution, and
            // continuation creation is atomic and idempotent.
            if let Some(execution) = execs.last().filter(|execution| {
                matches!(
                    execution.status.as_str(),
                    "completed" | "failed" | "cancelled"
                ) && (execution.step_id == SOURCE_TASK_STEP_ID
                    || definition
                        .find_step(&execution.flow_name, &execution.step_id)
                        .is_some_and(|step| step.step_type == "continue"))
            }) {
                if let Some(task_id) = execution.task_id.as_deref() {
                    if let Ok(task) = board.get(task_id) {
                        if let Some((status, output)) = self.recoverable_task_completion(
                            task_id,
                            task.status.as_str(),
                            execution,
                        )? {
                            if let Err(error) = self.on_execution_task_completed(
                                execution,
                                task_id,
                                &status,
                                &output,
                                execution.continuation_attempt_id.as_deref(),
                            ) {
                                error!(
                                    instance_id = instance.id.as_str(),
                                    execution_id = execution.id.as_str(),
                                    error = %error,
                                    "failed to advance terminal default workflow execution during recovery"
                                );
                            }
                            continue;
                        }
                    }
                }
            }

            let current_step =
                usize::try_from(instance.current_step_index)
                    .ok()
                    .and_then(|index| {
                        definition
                            .flows
                            .get(&instance.current_flow)?
                            .steps
                            .get(index)
                    });
            let Some(step) = current_step.filter(|step| step.step_type == "wait") else {
                continue;
            };
            let Some(execution) = execs.iter().rfind(|execution| {
                execution.flow_name == instance.current_flow
                    && execution.step_id == step.id
                    && execution.status == "completed"
            }) else {
                continue;
            };
            let trigger_data: Value = instance
                .trigger_data
                .as_deref()
                .and_then(|value| serde_json::from_str(value).ok())
                .unwrap_or(Value::Null);
            let variables = self.load_variable_store(&instance.id)?;
            if let Err(error) =
                self.advance_completed_wait(execution, step, &definition, &trigger_data, &variables)
            {
                error!(
                    instance_id = instance.id.as_str(),
                    execution_id = execution.id.as_str(),
                    error = %error,
                    "failed to advance completed workflow wait during recovery"
                );
            }
        }

        Ok(())
    }

    /// Process unprocessed connector events, starting workflow instances
    /// for matching triggers.
    ///
    /// Returns the number of events processed.
    pub fn process_events(&self) -> Result<u32> {
        let events: Vec<(i64, String, String, String, String)> = self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, connector_id, channel_id, event_type, payload
                     FROM connector_events
                     WHERE processed = 0
                     ORDER BY created_at ASC
                     LIMIT 100",
                )
                .map_err(|e| Error::Database(e.to_string()))?;

            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| Error::Database(e.to_string()))?
                .filter_map(|r| r.ok())
                .collect();

            Ok::<_, Error>(rows)
        })?;

        if events.is_empty() {
            return Ok(0);
        }

        let workflows = self.manager.list()?;
        let enabled_workflows: Vec<_> = workflows.iter().filter(|w| w.enabled).collect();

        let mut count = 0u32;

        for (event_id, connector_id, channel_id, event_type, payload_str) in &events {
            let payload: Value = serde_json::from_str(payload_str).unwrap_or(Value::Null);

            for wf in &enabled_workflows {
                let def = match WorkflowDefinition::parse(&wf.yaml_content) {
                    Ok(d) => d,
                    Err(_) => continue,
                };

                if let Some(ref trigger) = def.trigger {
                    if matches_trigger(trigger, connector_id, channel_id, event_type, &payload) {
                        info!(
                            workflow_id = wf.id.as_str(),
                            event_id,
                            connector = connector_id.as_str(),
                            event_type = event_type.as_str(),
                            "trigger matched, starting workflow instance"
                        );

                        match self.start_instance(&wf.id, payload.clone()) {
                            Ok(instance_id) => {
                                info!(
                                    workflow_id = wf.id.as_str(),
                                    instance_id = instance_id.as_str(),
                                    "workflow instance started from event"
                                );
                            }
                            Err(e) => {
                                error!(
                                    workflow_id = wf.id.as_str(),
                                    error = %e,
                                    "failed to start workflow instance from event"
                                );
                            }
                        }
                    }
                }
            }

            self.db.with_conn(|conn| {
                conn.execute(
                    "UPDATE connector_events SET processed = 1 WHERE id = ?1",
                    [event_id],
                )
                .map_err(|e| Error::Database(e.to_string()))
            })?;

            count += 1;
        }

        Ok(count)
    }

    // -- Helper methods --

    fn load_variable_store(&self, instance_id: &str) -> Result<HashMap<String, Value>> {
        let json_str = self.instances.get_variable_store(instance_id)?;
        serde_json::from_str(&json_str)
            .map_err(|e| Error::Workflow(format!("failed to parse variable store: {e}")))
    }

    fn save_variable_store(&self, instance_id: &str, store: &HashMap<String, Value>) -> Result<()> {
        let json_str = serde_json::to_string(store)
            .map_err(|e| Error::Workflow(format!("failed to serialize variable store: {e}")))?;
        self.instances.update_variable_store(instance_id, &json_str)
    }
}

fn render_json_templates(value: &Value, ctx: &Value) -> Value {
    match value {
        Value::String(value) => Value::String(context::render_template(value, ctx)),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| render_json_templates(value, ctx))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), render_json_templates(value, ctx)))
                .collect(),
        ),
        value => value.clone(),
    }
}

fn parse_database_timestamp(value: &str) -> Option<chrono::DateTime<Utc>> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|timestamp| Utc.from_utc_datetime(&timestamp))
}

/// Native harnesses commonly wrap requested JSON in a Markdown fence or a
/// one-line explanation. Accept those conventional responses before falling
/// back to plain text so condition steps can reliably consume declared
/// outputs.
fn parse_task_output(output: &str) -> Value {
    let trimmed = output.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return value;
    }

    for block in trimmed.split("```").skip(1).step_by(2) {
        let candidate = block
            .strip_prefix("json")
            .or_else(|| block.strip_prefix("JSON"))
            .unwrap_or(block)
            .trim();
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            return value;
        }
    }

    for (open, close) in [('{', '}'), ('[', ']')] {
        let (Some(start), Some(end)) = (trimmed.find(open), trimmed.rfind(close)) else {
            continue;
        };
        if start >= end {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
            return value;
        }
    }

    Value::String(output.to_string())
}

/// Check if a workflow trigger matches an incoming connector event.
pub fn matches_trigger(
    trigger: &WorkflowTrigger,
    event_connector: &str,
    event_channel: &str,
    event_type: &str,
    event_payload: &Value,
) -> bool {
    if trigger.connector != event_connector {
        return false;
    }
    if trigger.channel != event_channel {
        return false;
    }
    if trigger.event != event_type {
        return false;
    }
    for (key, expected) in &trigger.filter {
        let actual = event_payload.get(key);
        match actual {
            Some(val) => {
                if val != expected {
                    return false;
                }
            }
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_conventional_structured_agent_outputs() {
        assert_eq!(
            parse_task_output("```json\n{\"verdict\":\"approved\"}\n```"),
            json!({"verdict": "approved"})
        );
        assert_eq!(
            parse_task_output("Done. {\"status\":\"complete\"}"),
            json!({"status": "complete"})
        );
        assert_eq!(
            parse_task_output("ordinary prose"),
            Value::String("ordinary prose".into())
        );
    }

    fn setup() -> (Arc<Database>, WorkflowEngine) {
        let db = Arc::new(Database::open_memory().unwrap());
        let registry = AgentRegistry::new(db.clone());
        for agent_id in ["atlas", "dev", "reviewer"] {
            registry.ensure(agent_id, "codex").unwrap();
        }
        let engine = WorkflowEngine::new(db.clone());
        (db, engine)
    }

    const SIMPLE_WORKFLOW: &str = r#"
name: simple-pipeline
version: 1
flows:
  main:
    steps:
      - id: step1
        label: "First Step"
        agent: atlas
        prompt: "Do step 1: {{trigger.payload.summary}}"
      - id: step2
        label: "Second Step"
        agent: atlas
        prompt: "Do step 2 based on: @step1.output"
"#;

    fn create_workflow(db: &Arc<Database>, yaml: &str) -> String {
        let mgr = WorkflowManager::new(db.clone());
        let def = WorkflowDefinition::parse(yaml).unwrap();
        let record = mgr
            .create(&super::super::manager::CreateWorkflow {
                name: def.name.clone(),
                description: def.description.clone(),
                yaml_content: yaml.to_string(),
            })
            .unwrap();
        record.id
    }

    #[test]
    fn test_start_instance() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "Test"}))
            .unwrap();

        // Instance should be running
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_flow, "main");
        assert_eq!(instance.current_step_index, 0);
        assert_eq!(instance.definition_yaml.as_deref(), Some(SIMPLE_WORKFLOW));

        // Step execution should exist with a task
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 1);
        assert_eq!(execs[0].step_id, "step1");
        assert_eq!(execs[0].flow_name, "main");
        assert_eq!(execs[0].status, "running");
        assert!(execs[0].task_id.is_some());
    }

    #[test]
    fn default_workflow_continues_the_source_task_once_after_its_timer_is_idle() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: final-ui-check
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Ensure that there are no messages in the UI that are unnecessary to the end user.
"#,
        );
        let manual_error = engine.start_instance(&workflow_id, json!({})).unwrap_err();
        assert!(manual_error
            .to_string()
            .contains("can only run when attached to a source task"));
        assert!(engine
            .instances
            .list_instances(&workflow_id, 10)
            .unwrap()
            .is_empty());
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();

        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                backlog: false,
                start_after: None,
                title: "Remove internal UI notices".into(),
                description: Some("Keep the interface focused on user actions.".into()),
                agent_id: Some("atlas".into()),
                parent_task_id: None,
                sop_id: None,
                conversation_id: None,
                priority: None,
                context: Some(json!({ "origin": "session_message" })),
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();

        let first = engine.attach_default_workflows_to_task(&task.id).unwrap();
        let second = engine.attach_default_workflows_to_task(&task.id).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        let instance_id = &first[0];
        assert_eq!(
            engine
                .instances
                .list_step_executions(instance_id)
                .unwrap()
                .len(),
            1
        );

        // The source completion gate stays armed while its original response
        // timer is queued or active.
        engine
            .on_task_completed(&task.id, "completed", "initial result")
            .unwrap();
        assert!(TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap()
            .is_empty());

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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "initial result")
            .unwrap();

        let messages = TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(
            messages[0].content,
            "Ensure that there are no messages in the UI that are unnecessary to the end user."
        );
        let executions = engine.instances.list_step_executions(instance_id).unwrap();
        assert_eq!(executions.len(), 2);
        assert_eq!(executions[0].step_id, SOURCE_TASK_STEP_ID);
        assert_eq!(executions[0].status, "completed");
        assert_eq!(executions[1].step_id, "review_ui");
        assert_eq!(executions[1].task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(executions[1].status, "running");

        // Replaying the source completion while the continuation is queued
        // neither sends the fixed prompt again nor completes its execution.
        engine
            .on_task_completed(&task.id, "completed", "duplicate source callback")
            .unwrap();
        assert_eq!(
            engine
                .instances
                .get_step_execution(&executions[1].id)
                .unwrap()
                .status,
            "running"
        );
        assert_eq!(
            TaskConversation::new(db.clone())
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            1
        );

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status = 'queued'",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status = 'queued'",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "UI review complete")
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "duplicate callback")
            .unwrap();

        assert_eq!(
            engine.instances.get_instance(instance_id).unwrap().status,
            "completed"
        );
        assert_eq!(
            TaskConversation::new(db)
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            1
        );
    }

    #[test]
    fn continuation_waits_when_a_user_response_wins_the_enqueue_race() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: serialized-ui-check
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI after answering the user.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Serialize responses".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        let source_execution =
            engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();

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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();

        // Model the exact race boundary: the source callback passed its first
        // idle read and committed the predecessor, then a user message queued
        // before continuation creation acquired the SQLite writer.
        engine
            .instances
            .update_step_status(&source_execution.id, "completed", Some("initial output"))
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let (user_message, user_queue) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Please answer this first.",
                &[],
            )
            .unwrap();
        assert!(user_queue.is_some());

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        let definition = engine.definition_for_instance(&instance).unwrap();
        let trigger_data: Value = instance
            .trigger_data
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or(Value::Null);
        let variables = engine.load_variable_store(&instance_id).unwrap();
        engine
            .execute_step(
                &instance_id,
                "main",
                0,
                &definition,
                &trigger_data,
                &variables,
            )
            .unwrap();

        let continuation = engine.instances.list_step_executions(&instance_id).unwrap()[1].clone();
        assert_eq!(continuation.status, CONTINUATION_WAITING_STATUS);
        assert_eq!(conversation.get_messages(&task.id).unwrap().len(), 1);

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status = 'queued'",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status = 'queued'",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "answered user message")
            .unwrap();

        let messages = conversation.get_messages(&task.id).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, user_message.id);
        assert_eq!(
            messages[1].content,
            "Check the UI after answering the user."
        );
        assert_eq!(
            engine
                .instances
                .get_step_execution(&continuation.id)
                .unwrap()
                .status,
            "running"
        );
        let trigger_ids = db
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT trigger_message_id FROM work_attempts
                     WHERE task_id = ?1 ORDER BY rowid",
                )?;
                let values = statement
                    .query_map([&task.id], |row| row.get::<_, Option<i64>>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok::<_, Error>(values)
            })
            .unwrap();
        assert_eq!(
            trigger_ids,
            vec![None, Some(user_message.id), Some(messages[1].id)]
        );

        engine
            .on_task_completed(&task.id, "completed", "duplicate callback")
            .unwrap();
        assert_eq!(conversation.get_messages(&task.id).unwrap().len(), 2);
    }

    #[test]
    fn continuation_completes_from_its_owned_attempt_while_user_work_waits() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: attempt-owned-continuation
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI before the user's follow-up.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Keep workflow output isolated".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let owned_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        let queue = TaskQueue::new(db.clone());
        let owned_queue = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(
            owned_queue.attempt_id.as_deref(),
            Some(owned_attempt_id.as_str())
        );
        SessionManager::new(db.clone())
            .transition_attempt(
                &owned_attempt_id,
                "running",
                "Answering workflow prompt",
                None,
                None,
            )
            .unwrap();

        let conversation = TaskConversation::new(db.clone());
        let later_message = conversation
            .add_message(&task.id, "user", "Handle this separate follow-up next.")
            .unwrap();
        let user_queue = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                later_message.id,
                &later_message.timestamp,
            )
            .unwrap()
            .unwrap();
        assert_ne!(
            user_queue.attempt_id.as_deref(),
            Some(owned_attempt_id.as_str())
        );

        conversation
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: owned_queue.id,
                attempt_id: &owned_attempt_id,
                completion_summary: "Workflow-owned answer",
                content: "Workflow-owned answer",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        engine
            .on_attempt_completed(
                &task.id,
                &owned_attempt_id,
                "completed",
                "Workflow-owned answer",
            )
            .unwrap();

        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "completed"
        );
        let variables: Value =
            serde_json::from_str(&engine.instances.get_variable_store(&instance_id).unwrap())
                .unwrap();
        assert_eq!(variables["review_ui"]["output"], "Workflow-owned answer");
        assert_eq!(queue.get(user_queue.id).unwrap().status, "queued");

        // A later task-wide callback cannot replace the continuation output
        // with the response to the user's separate message.
        engine
            .on_task_completed(&task.id, "completed", "User follow-up answer")
            .unwrap();
        let variables: Value =
            serde_json::from_str(&engine.instances.get_variable_store(&instance_id).unwrap())
                .unwrap();
        assert_eq!(variables["review_ui"]["output"], "Workflow-owned answer");
    }

    #[test]
    fn recovery_completes_inactive_in_progress_source_after_reply_commit() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-durable-reply
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the recovered result once.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let parent = board
            .create(&CreateTask {
                title: "Unassigned recovered parent".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let task = board
            .create(&CreateTask {
                title: "Recover reply boundary".into(),
                agent_id: Some("atlas".into()),
                parent_task_id: Some(parent.id.clone()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE tasks SET agent_id = NULL WHERE id = ?1",
                [&parent.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        let claimed = queue.claim("atlas").unwrap().unwrap();
        let attempt_id = claimed.attempt_id.as_deref().unwrap().to_string();
        SessionManager::new(db.clone())
            .transition_attempt(&attempt_id, "running", "Working", None, None)
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        TaskConversation::new(db.clone())
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: claimed.id,
                attempt_id: &attempt_id,
                completion_summary: "Initial result",
                content: "Initial result",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::InProgress
        );
        engine.recover().unwrap();
        engine.recover().unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(executions.len(), 2);
        assert_eq!(executions[0].step_id, SOURCE_TASK_STEP_ID);
        assert_eq!(executions[0].status, "completed");
        assert_eq!(executions[1].step_id, "review_ui");
        assert_eq!(executions[1].status, "running");
        let messages = TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == "user"
                    && message.content == "Check the recovered result once.")
                .count(),
            1
        );
        assert_ne!(
            board.get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::InProgress
        );
        assert_eq!(
            board.get(&parent.id).unwrap().status,
            crate::tasks::board::TaskStatus::Pending
        );
        assert!(!board.subtasks_complete(&parent.id).unwrap());
    }

    #[test]
    fn continuation_waits_for_elicited_answer_and_adopts_its_attempt() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: elicited-continuation
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Review the UI.
      - id: confirm_review
        type: continue
        prompt: Confirm the review is finished.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Wait for the review answer".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let question_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        let question_queue = queue.claim("atlas").unwrap().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                &question_attempt_id,
                "running",
                "Reviewing the UI",
                None,
                None,
            )
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let question = "NEEDS_USER_INPUT: Which screen should I review?";
        conversation
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: question_queue.id,
                attempt_id: &question_attempt_id,
                completion_summary: question,
                content: question,
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "waiting_for_input", Some("atlas"))
            .unwrap();
        engine
            .on_attempt_completed(&task.id, &question_attempt_id, "completed", question)
            .unwrap();
        engine.recover().unwrap();

        let continuation = engine
            .instances
            .get_step_execution(&continuation.id)
            .unwrap();
        assert_eq!(continuation.status, "running");
        assert_eq!(
            continuation.continuation_attempt_id.as_deref(),
            Some(question_attempt_id.as_str())
        );
        assert!(engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .iter()
            .all(|execution| execution.step_id != "confirm_review"));

        let answer_message = conversation
            .add_message(&task.id, "user", "Review the Agent Work screen.")
            .unwrap();
        let answer_queue = queue
            .enqueue_continuation_for_message(
                &task.id,
                "atlas",
                answer_message.id,
                &answer_message.timestamp,
            )
            .unwrap()
            .unwrap();
        let answer_attempt_id = answer_queue.attempt_id.clone().unwrap();
        assert_eq!(
            engine
                .instances
                .get_step_execution(&continuation.id)
                .unwrap()
                .continuation_attempt_id
                .as_deref(),
            Some(answer_attempt_id.as_str())
        );

        let claimed_answer = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(claimed_answer.id, answer_queue.id);
        SessionManager::new(db.clone())
            .transition_attempt(
                &answer_attempt_id,
                "running",
                "Answering the review question",
                None,
                None,
            )
            .unwrap();
        conversation
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: claimed_answer.id,
                attempt_id: &answer_attempt_id,
                completion_summary: "The Agent Work screen has no unnecessary banners.",
                content: "The Agent Work screen has no unnecessary banners.",
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        engine
            .on_attempt_completed(
                &task.id,
                &answer_attempt_id,
                "completed",
                "The Agent Work screen has no unnecessary banners.",
            )
            .unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .find(|execution| execution.step_id == "review_ui")
                .unwrap()
                .status,
            "completed"
        );
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "confirm_review")
                .count(),
            1
        );
        assert_eq!(
            conversation
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user"
                    && message.content == "Confirm the review is finished.")
                .count(),
            1
        );
    }

    #[test]
    fn cancelling_a_parked_continuation_restores_the_source_task() {
        check_parked_continuation_cancellation(false);
    }

    #[test]
    fn cancelling_a_parked_continuation_preserves_unanswered_thread_on_the_source() {
        check_parked_continuation_cancellation(true);
    }

    fn check_parked_continuation_cancellation(with_sibling: bool) {
        use crate::tasks::threads::{TaskThreadManager, UpdateTaskThread};
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: cancel-parked-continuation
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Review the UI before finishing.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Restore the completed source".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let question_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        let question_queue = queue.claim("atlas").unwrap().unwrap();
        let sessions = SessionManager::new(db.clone());
        sessions
            .transition_attempt(
                &question_attempt_id,
                "running",
                "Reviewing the UI",
                None,
                None,
            )
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let question = "NEEDS_USER_INPUT: Which screen should I review?";
        conversation
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: question_queue.id,
                attempt_id: &question_attempt_id,
                completion_summary: question,
                content: question,
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "waiting_for_input", Some("atlas"))
            .unwrap();
        engine
            .on_attempt_completed(&task.id, &question_attempt_id, "completed", question)
            .unwrap();

        assert_eq!(
            sessions.get_attempt(&question_attempt_id).unwrap().status,
            "completed"
        );
        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::WaitingForInput
        );
        let threads = TaskThreadManager::new(db.clone());
        let sibling = with_sibling.then(|| {
            let branch = threads.create(&task.id, &Default::default()).unwrap();
            threads
                .update(
                    &task.id,
                    &branch.id,
                    &UpdateTaskThread {
                        status: Some("waiting_for_input".into()),
                        ..Default::default()
                    },
                )
                .unwrap()
        });
        let cancellation = engine
            .cancel_instance(&instance_id, "Workflow cancelled by user")
            .unwrap();

        assert!(cancellation.cancelled_attempts.is_empty());
        let restored_thread = threads
            .get_for_task(&task.id, task.default_thread_id.as_deref().unwrap())
            .unwrap();
        let source = TaskBoard::new(db.clone()).get(&task.id).unwrap();
        if let Some(sibling) = sibling {
            assert_eq!(
                source.status,
                crate::tasks::board::TaskStatus::WaitingForInput
            );
            assert_eq!(
                threads.get(&sibling.id).unwrap().status,
                "waiting_for_input"
            );
            assert_eq!(restored_thread.status, "idle");
        } else {
            assert_eq!(source.status, crate::tasks::board::TaskStatus::Completed);
            assert_eq!(restored_thread.status, "completed");
        }
        assert!(restored_thread.active_attempt_id.is_none());
        assert_eq!(
            sessions.get_attempt(&question_attempt_id).unwrap().status,
            "completed"
        );
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        assert!(engine
            .instances
            .get_step_execution(&continuation.id)
            .unwrap()
            .continuation_attempt_id
            .is_none());
        assert_eq!(
            conversation
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user"
                    && message.content == "Review the UI before finishing.")
                .count(),
            1
        );
    }

    #[test]
    fn task_cancellation_retires_an_unconsumed_continuation_prompt() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: cancel-source-with-queued-continuation
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Review the UI before finishing.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Cancel the whole source task".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let continuation_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        let claimed = queue.claim("atlas").unwrap().unwrap();
        assert_eq!(
            claimed.attempt_id.as_deref(),
            Some(continuation_attempt_id.as_str())
        );
        let sessions = SessionManager::new(db.clone());
        assert!(sessions
            .get_attempt(&continuation_attempt_id)
            .unwrap()
            .response_started_at
            .is_none());

        let cancelled = sessions
            .cancel_task_attempts(&task.id, "Work cancelled by user")
            .unwrap()
            .unwrap();
        engine
            .on_task_completed(&task.id, "cancelled", "Work cancelled by user")
            .unwrap();

        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, continuation_attempt_id);
        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Cancelled
        );
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        let conversation = TaskConversation::new(db.clone());
        assert!(conversation.get_messages(&task.id).unwrap().is_empty());

        let (later_message, later_queue) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Start a separate follow-up.",
                &[],
            )
            .unwrap();
        assert!(later_queue.is_some());
        assert_eq!(
            conversation
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| (message.id, message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![(later_message.id, "Start a separate follow-up.")]
        );
    }

    #[test]
    fn cancelling_a_continuation_preserves_its_adopted_user_answer() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: preserve-adopted-answer
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Review the UI before finishing.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Preserve the user's answer".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let prompt_message_id = continuation.continuation_prompt_message_id.unwrap();
        let question_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        let question_queue = queue.claim("atlas").unwrap().unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                &question_attempt_id,
                "running",
                "Reviewing the UI",
                None,
                None,
            )
            .unwrap();
        let conversation = TaskConversation::new(db.clone());
        let question = "NEEDS_USER_INPUT: Which screen should I review?";
        conversation
            .complete_final_assistant_attempt(crate::tasks::conversation::FinalAssistantAttempt {
                task_id: &task.id,
                queue_id: question_queue.id,
                attempt_id: &question_attempt_id,
                completion_summary: question,
                content: question,
                visualizations: &[],
                published_files: &[],
            })
            .unwrap()
            .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "waiting_for_input", Some("atlas"))
            .unwrap();
        engine
            .on_attempt_completed(&task.id, &question_attempt_id, "completed", question)
            .unwrap();

        let (answer_message, answer_queue) = conversation
            .add_user_message_with_attachments_and_enqueue(
                &task.id,
                Some("atlas"),
                "Review the Agent Work screen.",
                &[],
            )
            .unwrap();
        let answer_queue = answer_queue.unwrap();
        let answer_attempt_id = answer_queue.attempt_id.clone().unwrap();
        let adopted = engine
            .instances
            .get_step_execution(&continuation.id)
            .unwrap();
        assert_eq!(
            adopted.continuation_attempt_id.as_deref(),
            Some(answer_attempt_id.as_str())
        );
        assert_eq!(
            adopted.continuation_prompt_message_id,
            Some(prompt_message_id)
        );
        assert_ne!(answer_message.id, prompt_message_id);

        let cancellation = engine
            .cancel_instance(&instance_id, "Workflow cancelled by user")
            .unwrap();
        assert!(cancellation.cancelled_attempts.is_empty());
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        assert!(engine
            .instances
            .get_step_execution(&continuation.id)
            .unwrap()
            .continuation_attempt_id
            .is_none());
        assert_eq!(queue.get(answer_queue.id).unwrap().status, "queued");
        let answer_attempt = SessionManager::new(db.clone())
            .get_attempt(&answer_attempt_id)
            .unwrap();
        assert_eq!(answer_attempt.status, "queued");
        assert_eq!(answer_attempt.trigger_message_id, Some(answer_message.id));
        assert_eq!(
            conversation
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Review the UI before finishing.",
                "Review the Agent Work screen."
            ]
        );
        assert_eq!(queue.claim("atlas").unwrap().unwrap().id, answer_queue.id);
    }

    #[test]
    fn cancelling_an_error_continuation_restores_the_blocked_source() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: restore-failed-source
flows:
  main:
    steps:
      - id: unreachable
        type: continue
        prompt: This must not run.
  on_error:
    steps:
      - id: diagnose_failure
        type: continue
        prompt: Diagnose the failed source task.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Keep failure terminal".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        queue.enqueue(&task.id, "atlas").unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     harness_response = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     error_message = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "blocked", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "failed", "agent failed")
            .unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(executions[0].step_id, SOURCE_TASK_STEP_ID);
        assert_eq!(executions[0].status, "failed");
        let continuation = executions
            .iter()
            .find(|execution| execution.step_id == "diagnose_failure")
            .unwrap();
        let continuation_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Pending
        );

        let cancellation = engine
            .cancel_instance(&instance_id, "Workflow cancelled by user")
            .unwrap();
        assert_eq!(cancellation.cancelled_attempts.len(), 1);
        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Blocked
        );
        let restored_thread = crate::tasks::threads::TaskThreadManager::new(db.clone())
            .get_for_task(&task.id, task.default_thread_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(restored_thread.status, "blocked");
        assert!(restored_thread.active_attempt_id.is_none());
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(&continuation_attempt_id)
                .unwrap()
                .status,
            "cancelled"
        );
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        assert!(TaskConversation::new(db)
            .get_messages(&task.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recovery_advances_an_inactive_blocked_source_as_failed() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-blocked-source
inputs:
  worker:
    type: agent
    primary: true
    required: true
flows:
  main:
    steps:
      - id: unreachable
        type: continue
        prompt: This must not run.
  on_error:
    steps:
      - id: record_failure
        agent: "@worker"
        prompt: Record the durable failure.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Recover blocked source".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     harness_response = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     error_message = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "blocked", Some("atlas"))
            .unwrap();

        engine.recover().unwrap();
        engine.recover().unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_flow, "on_error");
        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(executions[0].step_id, SOURCE_TASK_STEP_ID);
        assert_eq!(executions[0].status, "failed");
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "record_failure")
                .count(),
            1
        );
    }

    #[test]
    fn recovery_preserves_user_cancellation_after_a_historical_failure() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-explicit-cancellation
flows:
  main:
    steps:
      - id: unreachable
        type: continue
        prompt: This must not run.
  on_error:
    steps:
      - id: revive_task
        type: continue
        prompt: This must not revive a user-cancelled task.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Preserve explicit cancellation".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     harness_response = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     error_message = 'agent failed' WHERE task_id = ?1",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "blocked", Some("atlas"))
            .unwrap();
        assert!(SessionManager::new(db.clone())
            .cancel_task_attempts(&task.id, "Work cancelled by user")
            .unwrap()
            .is_some());

        engine.recover().unwrap();
        engine.recover().unwrap();

        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Cancelled
        );
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].step_id, SOURCE_TASK_STEP_ID);
        assert_eq!(executions[0].status, "cancelled");
        assert!(TaskConversation::new(db)
            .get_messages(&task.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recovery_gives_source_cancellation_precedence_over_a_completed_continuation() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: cancellation-beats-continuation-result
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Review the UI.
      - id: must_not_run
        type: continue
        prompt: This must not run after source cancellation.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Cancel after a durable continuation reply".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "Initial response")
            .unwrap();

        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();
        let continuation_attempt_id = continuation.continuation_attempt_id.clone().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', started_at = CURRENT_TIMESTAMP,
                     completed_at = CURRENT_TIMESTAMP, harness_response = 'Review complete'
                 WHERE attempt_id = ?1",
                [&continuation_attempt_id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'completed', started_at = CURRENT_TIMESTAMP,
                     response_started_at = CURRENT_TIMESTAMP, completed_at = CURRENT_TIMESTAMP,
                     result = 'Review complete' WHERE id = ?1",
                [&continuation_attempt_id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "in_progress", Some("atlas"))
            .unwrap();
        let cancelled = SessionManager::new(db.clone())
            .cancel_task_attempts(&task.id, "Work cancelled by user")
            .unwrap()
            .unwrap();
        assert!(cancelled.is_empty());

        // Simulate a restart before the task route delivered its workflow
        // callback. The explicit task state must outrank the older completed
        // attempt instead of dispatching the next workflow prompt.
        engine.recover().unwrap();
        engine.recover().unwrap();

        assert_eq!(
            TaskBoard::new(db.clone()).get(&task.id).unwrap().status,
            crate::tasks::board::TaskStatus::Cancelled
        );
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled"
        );
        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .find(|execution| execution.step_id == "review_ui")
                .unwrap()
                .status,
            "cancelled"
        );
        assert!(executions
            .iter()
            .all(|execution| execution.step_id != "must_not_run"));
        assert_eq!(
            TaskConversation::new(db)
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["Review the UI."]
        );
    }

    #[test]
    fn empty_continuation_prompt_fails_the_instance() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: empty-ui-check
variables:
  instruction: ""
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: "@instruction"
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Reject empty prompt".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();

        let error = engine
            .on_task_completed(&task.id, "completed", "initial output")
            .unwrap_err();
        assert!(error.to_string().contains("rendered an empty prompt"));
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "failed");
        assert!(instance
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("rendered an empty prompt")));
        assert!(TaskConversation::new(db)
            .get_messages(&task.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recovery_advances_a_completed_default_source_gate() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-source-gate
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI for unnecessary messages.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Recover source completion".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        let source_execution =
            engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();
        assert_eq!(
            engine
                .instances
                .get_instance(&instance_id)
                .unwrap()
                .current_step_index,
            -1
        );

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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        // Model a crash after the source execution commits but before the
        // first workflow step is created.
        engine
            .instances
            .update_step_status(&source_execution.id, "completed", Some("initial output"))
            .unwrap();

        engine.recover().unwrap();
        engine.recover().unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(executions.len(), 2);
        assert_eq!(executions[1].step_id, "review_ui");
        assert_eq!(executions[1].status, "running");
        let messages = TaskConversation::new(db.clone())
            .get_messages(&task.id)
            .unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            1
        );
        let variables: Value =
            serde_json::from_str(&engine.instances.get_variable_store(&instance_id).unwrap())
                .unwrap();
        assert_eq!(variables["source_task"]["status"], "completed");
        assert_eq!(variables["source_task"]["output"], "initial output");
    }

    #[test]
    fn recovery_dispatches_error_flow_after_a_failed_source_gate() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-failed-source-gate
inputs:
  worker:
    type: agent
    primary: true
    required: true
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: This prompt must not be sent after failure.
  on_error:
    steps:
      - id: record_failure
        agent: "@worker"
        prompt: Record the source task failure.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Recover failed source".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
        let instance_id = engine.attach_default_workflows_to_task(&task.id).unwrap()[0].clone();
        let source_execution =
            engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue
                 SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     harness_response = 'agent failed'
                 WHERE task_id = ?1",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts
                 SET status = 'failed', completed_at = CURRENT_TIMESTAMP,
                     error_message = 'agent failed'
                 WHERE task_id = ?1",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        // Failed dispatches use the task's blocked terminal state, preserving
        // `cancelled` as an explicit user lifecycle decision.
        TaskBoard::new(db.clone())
            .update_status(&task.id, "blocked", Some("atlas"))
            .unwrap();
        engine
            .instances
            .update_step_status(&source_execution.id, "failed", Some("agent failed"))
            .unwrap();

        engine.recover().unwrap();
        engine.recover().unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_flow, "on_error");
        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "record_failure")
                .count(),
            1
        );
        assert!(TaskConversation::new(db)
            .get_messages(&task.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recovery_advances_a_completed_continue_step_once() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-continuation
inputs:
  worker:
    type: agent
    primary: true
    required: true
flows:
  main:
    steps:
      - id: review_ui
        type: continue
        prompt: Check the UI for unnecessary messages.
      - id: record_result
        agent: "@worker"
        prompt: Record that the UI review completed.
"#,
        );
        WorkflowManager::new(db.clone())
            .set_default_for_tasks(&workflow_id, true)
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .create(&CreateTask {
                title: "Recover continuation completion".into(),
                agent_id: Some("atlas".into()),
                context: Some(json!({ "origin": "session_message" })),
                ..Default::default()
            })
            .unwrap();
        TaskQueue::new(db.clone())
            .enqueue(&task.id, "atlas")
            .unwrap();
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
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", "initial output")
            .unwrap();
        let continuation = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "review_ui")
            .unwrap();

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE task_queue SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status IN ('queued', 'running')",
                [&task.id],
            )?;
            conn.execute(
                "UPDATE work_attempts SET status = 'completed', completed_at = CURRENT_TIMESTAMP
                 WHERE task_id = ?1 AND status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')",
                [&task.id],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
        TaskBoard::new(db.clone())
            .update_status(&task.id, "completed", Some("atlas"))
            .unwrap();
        // Model a crash after the continuation execution commits but before
        // the next workflow step is created.
        engine
            .instances
            .update_step_status(&continuation.id, "completed", Some("review complete"))
            .unwrap();

        engine.recover().unwrap();
        engine.recover().unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "record_result")
                .count(),
            1
        );
        assert_eq!(
            executions
                .iter()
                .find(|execution| execution.step_id == "record_result")
                .unwrap()
                .status,
            "running"
        );
        assert_eq!(
            TaskConversation::new(db)
                .get_messages(&task.id)
                .unwrap()
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            1
        );
    }

    #[test]
    fn running_instance_keeps_its_definition_snapshot() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(&db, SIMPLE_WORKFLOW);
        let instance_id = engine
            .start_instance(&workflow_id, json!({"summary": "Test"}))
            .unwrap();
        let first_task = engine.instances.list_step_executions(&instance_id).unwrap()[0]
            .task_id
            .clone()
            .unwrap();

        WorkflowManager::new(db.clone())
            .update(
                &workflow_id,
                &SIMPLE_WORKFLOW.replace(
                    "Do step 2 based on: @step1.output",
                    "This edited definition must not affect an active run",
                ),
            )
            .unwrap();
        engine
            .on_task_completed(&first_task, "completed", "original output")
            .unwrap();

        let second = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "step2")
            .unwrap();
        let messages = TaskConversation::new(db)
            .get_messages_after_for_thread(
                second.task_id.as_deref().unwrap(),
                second.thread_id.as_deref(),
                Some(0),
            )
            .unwrap();
        assert_eq!(
            messages.first().map(|m| m.content.as_str()),
            Some("Do step 2 based on: original output")
        );
    }

    #[test]
    fn reusable_agent_input_selects_task_context_at_run_time() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: reusable
inputs:
  goal:
    type: string
    required: true
  worker:
    type: agent
    required: true
    primary: true
flows:
  main:
    steps:
      - id: work
        agent: "@worker"
        prompt: "Handle @goal"
"#,
        );

        let instance_id = engine
            .start_instance(
                &workflow_id,
                json!({"goal": "ship it", "worker": "project-a"}),
            )
            .unwrap();
        let execution = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .pop()
            .unwrap();
        let task = TaskBoard::new(db.clone())
            .get(execution.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(task.agent_id.as_deref(), Some("project-a"));
        assert_eq!(task.description.as_deref(), Some("Handle ship it"));

        let error = engine
            .start_instance(
                &workflow_id,
                json!({"goal": "ship it", "worker": "missing"}),
            )
            .unwrap_err();
        assert!(error.to_string().contains("unknown agent 'missing'"));
    }

    #[test]
    fn literal_agent_binding_is_recorded_before_a_projectless_run_is_inserted() {
        let (db, engine) = setup();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO projects (id, name) VALUES ('project-one', 'Project One')",
                [],
            )
        })
        .unwrap();
        AgentRegistry::new(db.clone())
            .create_in_project("project-agent", "codex", "project-one")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: future-static-agent
flows:
  main:
    steps: []
  future:
    steps:
      - id: future-work
        agent: project-agent
        prompt: Do future work
"#,
        );

        let instance_id = engine.start_instance(&workflow_id, json!({})).unwrap();
        let binding: (String, String) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT agent_id, project_id
                     FROM workflow_instance_agent_bindings WHERE instance_id = ?1",
                    [&instance_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!(binding, ("project-agent".into(), "project-one".into()));

        crate::projects::ProjectManager::new(db.clone())
            .begin_cascade("project-one")
            .unwrap();
        let instance_count = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap();
        let error = engine.start_instance(&workflow_id, json!({})).unwrap_err();
        assert!(error.to_string().contains("being deleted"));
        assert_eq!(
            db.with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap(),
            instance_count,
            "a rejected static-Agent run must not leave a detached instance"
        );
    }

    #[test]
    fn rendered_agent_binding_is_frozen_before_a_projectless_run_is_inserted() {
        let (db, engine) = setup();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO projects (id, name) VALUES ('project-one', 'Project One')",
                [],
            )
        })
        .unwrap();
        AgentRegistry::new(db.clone())
            .create_in_project("project-agent", "codex", "project-one")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: rendered-future-agent
flows:
  main:
    steps:
      - id: wait_elsewhere
        type: wait
        agent: atlas
        event: github.pull_request.activity
        resource: https://github.com/example/repository/pull/1
  future:
    steps:
      - id: future-work
        agent: "{{trigger.worker}}"
        prompt: Do future work
"#,
        );
        let trigger = json!({"trigger": {"worker": "project-agent"}});

        let instance_id = engine
            .start_instance(&workflow_id, trigger.clone())
            .unwrap();
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "waiting");
        let snapshot =
            WorkflowDefinition::parse(instance.definition_yaml.as_deref().unwrap()).unwrap();
        assert_eq!(
            snapshot.flows["future"].steps[0].agent.as_deref(),
            Some("project-agent"),
            "the rendered selector must remain stable when the run resumes"
        );
        let binding: (String, String) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT agent_id, project_id
                     FROM workflow_instance_agent_bindings
                     WHERE instance_id = ?1 AND agent_id = 'project-agent'",
                    [&instance_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!(binding, ("project-agent".into(), "project-one".into()));

        crate::projects::ProjectManager::new(db.clone())
            .begin_cascade("project-one")
            .unwrap();
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "cancelled",
            "the future rendered Agent binding must make the waiting run discoverable"
        );
        let instance_count = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap();
        let error = engine.start_instance(&workflow_id, trigger).unwrap_err();
        assert!(error.to_string().contains("being deleted"));
        assert_eq!(
            db.with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap(),
            instance_count
        );
    }

    #[test]
    fn projectless_agent_selector_cannot_depend_on_future_output() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: unresolved-future-agent
flows:
  main:
    steps: []
  future:
    steps:
      - id: future-work
        agent: "{{choose.agent_id}}"
        prompt: Do future work
"#,
        );

        let error = engine.start_instance(&workflow_id, json!({})).unwrap_err();
        assert!(error
            .to_string()
            .contains("must resolve when the run starts"));
        let instance_count = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .unwrap();
        assert_eq!(instance_count, 0);
    }

    #[test]
    fn conversation_workflows_adopt_and_enforce_the_project_boundary() {
        let (db, engine) = setup();
        let registry = AgentRegistry::new(db.clone());
        registry.ensure("project-a", "codex").unwrap();
        registry.ensure("project-b", "codex").unwrap();
        let conversation = crate::conversations::ConversationManager::new(db.clone())
            .create_in_project(
                Some("project-a"),
                &crate::conversations::CreateConversation {
                    title: Some("Launch".into()),
                    icon: None,
                    participant_ids: vec!["project-a".into()],
                },
            )
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: project-bound
inputs:
  worker: { type: agent, required: true, primary: true }
flows:
  main:
    steps:
      - id: work
        agent: "@worker"
        prompt: "Handle the conversation work"
"#,
        );

        let instance_id = engine
            .start_instance_in_context(
                &workflow_id,
                json!({"worker": "project-a"}),
                WorkflowContext {
                    project_id: None,
                    conversation_id: Some(conversation.id.clone()),
                },
            )
            .unwrap();
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.project_id.as_deref(), Some("project-a"));
        assert_eq!(
            instance.conversation_id.as_deref(),
            Some(conversation.id.as_str())
        );
        let execution = engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();
        let task = TaskBoard::new(db.clone())
            .get(execution.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(task.project_id.as_deref(), Some("project-a"));
        assert_eq!(
            task.conversation_id.as_deref(),
            Some(conversation.id.as_str())
        );

        let error = engine
            .start_instance_in_context(
                &workflow_id,
                json!({"worker": "project-b"}),
                WorkflowContext {
                    project_id: Some("project-a".into()),
                    conversation_id: Some(conversation.id),
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("outside project 'project-a'"));
        assert_eq!(
            engine
                .instances
                .list_instances(&workflow_id, 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn agent_started_conversation_workflows_require_current_membership() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let conversations = crate::conversations::ConversationManager::new(db.clone());
        let conversation = conversations
            .create_in_project(
                Some("project-a"),
                &crate::conversations::CreateConversation {
                    title: Some("Launch".into()),
                    icon: None,
                    participant_ids: vec!["project-a".into()],
                },
            )
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: agent-started
inputs:
  worker: { type: agent, required: true, primary: true }
flows:
  main:
    steps:
      - id: work
        agent: "@worker"
        prompt: "Handle the conversation work"
"#,
        );
        let context = || WorkflowContext {
            project_id: Some("project-a".into()),
            conversation_id: Some(conversation.id.clone()),
        };

        engine
            .start_instance_in_context_for_conversation_agent(
                &workflow_id,
                json!({"worker": "project-a"}),
                context(),
                "project-a",
            )
            .unwrap();
        conversations
            .remove_participant(&conversation.id, "agent", "project-a")
            .unwrap();
        let before = engine
            .instances
            .list_instances(&workflow_id, 10)
            .unwrap()
            .len();

        let rejected = engine.start_instance_in_context_for_conversation_agent(
            &workflow_id,
            json!({"worker": "project-a"}),
            context(),
            "project-a",
        );
        assert!(matches!(rejected, Err(Error::Conversation(_))));
        assert_eq!(
            engine
                .instances
                .list_instances(&workflow_id, 10)
                .unwrap()
                .len(),
            before
        );
    }

    #[test]
    fn conversation_workflow_creation_rolls_back_if_publication_fails() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let conversation = crate::conversations::ConversationManager::new(db.clone())
            .create_in_project(
                Some("project-a"),
                &crate::conversations::CreateConversation {
                    title: Some("Atomic workflow".into()),
                    icon: None,
                    participant_ids: vec!["project-a".into()],
                },
            )
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: atomic-conversation-workflow
inputs:
  worker: { type: agent, required: true, primary: true }
flows:
  main:
    steps:
      - id: work
        agent: "@worker"
        prompt: "Handle the conversation work"
"#,
        );
        let context = || WorkflowContext {
            project_id: Some("project-a".into()),
            conversation_id: Some(conversation.id.clone()),
        };
        let message = SendMessage {
            sender_type: "user".into(),
            sender_id: "local".into(),
            sender_name: Some("You".into()),
            content: "Started workflow: Atomic workflow".into(),
            message_type: Some("workflow".into()),
        };
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_workflow_publication
                 BEFORE INSERT ON conversation_messages
                 WHEN NEW.message_type = 'workflow'
                 BEGIN
                     SELECT RAISE(ABORT, 'forced workflow publication failure');
                 END;",
            )
        })
        .unwrap();

        let failed = engine.start_instance_in_context_with_conversation_message(
            &workflow_id,
            json!({"worker": "project-a"}),
            context(),
            None,
            &message,
        );
        assert!(failed.is_err());
        let rolled_back = db
            .with_conn(|conn| {
                Ok::<_, Error>((
                    conn.query_row("SELECT COUNT(*) FROM workflow_instances", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    conn.query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get::<_, i64>(0))?,
                    conn.query_row("SELECT COUNT(*) FROM task_queue", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    conn.query_row("SELECT COUNT(*) FROM conversation_messages", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                ))
            })
            .unwrap();
        assert_eq!(rolled_back, (0, 0, 0, 0));

        db.with_conn(|conn| conn.execute_batch("DROP TRIGGER fail_workflow_publication"))
            .unwrap();
        let (instance_id, published) = engine
            .start_instance_in_context_with_conversation_message(
                &workflow_id,
                json!({"worker": "project-a"}),
                context(),
                None,
                &message,
            )
            .unwrap();
        assert_eq!(published.metadata["workflow_id"], workflow_id);
        assert_eq!(published.metadata["instance_id"], instance_id);
        assert_eq!(
            engine
                .instances
                .list_step_executions(&instance_id)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn workflow_steps_render_native_commands_and_session_controls() {
        let (db, engine) = setup();
        let workflow = r#"
name: native-controls
version: 1
flows:
  main:
    steps:
      - id: optimize
        agent: atlas
        command: /loop
        prompt: "Improve {{trigger.payload.page}}"
        new_session: true
        session_config:
          mode: build
          thought_level: "{{trigger.payload.effort}}"
          use_fast_tools: true
        mcp_server: seo
        mcp_tool: audit_page
        mcp_arguments:
          page: "{{trigger.payload.page}}"
          depth: 2
"#;
        let workflow_id = create_workflow(&db, workflow);
        let instance_id = engine
            .start_instance(
                &workflow_id,
                json!({ "page": "the pricing page", "effort": "high" }),
            )
            .unwrap();
        let execution = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let task_id = execution.task_id.as_deref().unwrap();
        let task = TaskBoard::new(db.clone()).get(task_id).unwrap();
        let thread = TaskThreadManager::new(db)
            .get_for_task(task_id, execution.thread_id.as_deref().unwrap_or(task_id))
            .unwrap();

        let description = task.description.as_deref().unwrap();
        assert!(description
            .starts_with("/loop Call the MCP tool 'audit_page' from the attached 'seo' server"));
        assert!(description.contains("\"page\": \"the pricing page\""));
        assert!(description.ends_with("Improve the pricing page"));
        // In thread mode, stage-specific session_mode & session_config live on the
        // stage thread so later stages on the same root task do not inherit them.
        assert!(task
            .context
            .as_ref()
            .and_then(|c| c.get("session_config"))
            .is_none());
        assert_eq!(thread.context.as_ref().unwrap()["session_mode"], "new");
        assert_eq!(
            thread.session_config.as_ref().unwrap(),
            &json!({
                "mode": "build",
                "thought_level": "high",
                "use_fast_tools": true
            })
        );
    }

    #[test]
    fn test_on_task_completed_advances() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "Test"}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        engine
            .on_task_completed(&task_id, "completed", "Step 1 output")
            .unwrap();

        // Should have advanced to step2
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.current_flow, "main");
        assert_eq!(instance.current_step_index, 1);

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 2);
        assert_eq!(execs[1].step_id, "step2");
    }

    #[test]
    fn test_terminal_step_completes_workflow() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "Test"}))
            .unwrap();

        // Complete step1
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task1_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task1_id, "completed", "output1")
            .unwrap();

        // Complete step2 (last step)
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task2_id = execs[1].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task2_id, "completed", "output2")
            .unwrap();

        // Workflow should be completed
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "completed");
    }

    #[test]
    fn test_on_task_completed_not_in_workflow() {
        let (_db, engine) = setup();
        engine
            .on_task_completed("nonexistent-task", "completed", "output")
            .unwrap();
    }

    #[test]
    fn test_sink_step() {
        let yaml = r#"
name: sink-test
version: 1
flows:
  main:
    steps:
      - id: work
        label: "Do Work"
        agent: atlas
        prompt: "Work"
      - id: notify
        type: sink
        sinks:
          - connector: telegram
            channel: dev-chat
            template: "Done: @work.output"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Complete the work step
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task_id, "completed", "work output")
            .unwrap();

        // Sink step should be completed and workflow should be done
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "completed");

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 2);
        assert_eq!(execs[1].step_id, "notify");
        assert_eq!(execs[1].status, "completed");
    }

    #[test]
    fn test_when_step_branching() {
        let yaml = r#"
name: when-test
version: 1
flows:
  main:
    steps:
      - id: classify
        agent: atlas
        prompt: "Classify"
        outputs:
          intent:
            type: string
      - id: route
        type: when
        switch: "@classify.intent"
        arms:
          - match: bug
            goto: "flow bug_flow"
          - match: default
            continue: true
      - id: default_reply
        type: sink
        sinks:
          - connector: telegram
            channel: test
            template: "Default reply"
  bug_flow:
    steps:
      - id: investigate
        agent: atlas
        prompt: "Investigate bug"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        // Test: classify returns "bug" -> should go to bug_flow
        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        engine
            .on_task_completed(&task_id, "completed", r#"{"intent": "bug"}"#)
            .unwrap();

        // Should have jumped to bug_flow
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.current_flow, "bug_flow");
        assert_eq!(instance.current_step_index, 0);
    }

    #[test]
    fn test_when_step_default_continue() {
        let yaml = r#"
name: when-default
version: 1
flows:
  main:
    steps:
      - id: classify
        agent: atlas
        prompt: "Classify"
        outputs:
          intent:
            type: string
      - id: route
        type: when
        switch: "@classify.intent"
        arms:
          - match: bug
            goto: "flow bug_flow"
          - match: default
            continue: true
      - id: default_reply
        type: sink
        sinks:
          - connector: telegram
            channel: test
            template: "Default"
  bug_flow:
    steps:
      - id: investigate
        agent: atlas
        prompt: "Investigate"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        // Return "question" — should hit default and continue to next step
        engine
            .on_task_completed(&task_id, "completed", r#"{"intent": "question"}"#)
            .unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        // Should have completed (default_reply is a sink, which auto-completes)
        assert_eq!(instance.status, "completed");
    }

    #[test]
    fn test_jump_step() {
        let yaml = r#"
name: jump-test
version: 1
flows:
  main:
    steps:
      - id: start
        agent: atlas
        prompt: "Start"
      - id: go
        type: jump
        target: "flow other"
  other:
    steps:
      - id: finish
        agent: atlas
        prompt: "Finish"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Complete start step
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task_id, "completed", "started")
            .unwrap();

        // Should have jumped to other flow
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.current_flow, "other");
        assert_eq!(instance.current_step_index, 0);
    }

    #[test]
    fn test_variable_store_populated() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "Test"}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        engine
            .on_task_completed(&task_id, "completed", r#"{"result": "done"}"#)
            .unwrap();

        // Variable store should have step1's output
        let store = engine.load_variable_store(&instance_id).unwrap();
        assert!(store.contains_key("step1"));
    }

    #[test]
    fn test_failed_step_with_error_flow() {
        let yaml = r#"
name: error-handling
version: 1
flows:
  main:
    steps:
      - id: risky
        agent: atlas
        prompt: "Do risky thing"
  on_error:
    steps:
      - id: handle_error
        agent: atlas
        prompt: "Handle the error"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        engine
            .on_task_completed(&task_id, "failed", "something broke")
            .unwrap();

        // Should have jumped to on_error flow
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.current_flow, "on_error");
        assert_eq!(instance.status, "running");
    }

    #[test]
    fn test_failed_step_without_error_flow() {
        let yaml = r#"
name: no-error-handler
version: 1
flows:
  main:
    steps:
      - id: risky
        agent: atlas
        prompt: "Do risky thing"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        engine
            .on_task_completed(&task_id, "failed", "something broke")
            .unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "failed");
    }

    #[test]
    fn test_matches_trigger_basic() {
        let trigger = WorkflowTrigger {
            connector: "jira".into(),
            channel: "my-project".into(),
            event: "issue_created".into(),
            filter: std::collections::HashMap::new(),
        };

        assert!(matches_trigger(
            &trigger,
            "jira",
            "my-project",
            "issue_created",
            &serde_json::json!({})
        ));

        assert!(!matches_trigger(
            &trigger,
            "github",
            "my-project",
            "issue_created",
            &serde_json::json!({})
        ));

        assert!(!matches_trigger(
            &trigger,
            "jira",
            "other-project",
            "issue_created",
            &serde_json::json!({})
        ));

        assert!(!matches_trigger(
            &trigger,
            "jira",
            "my-project",
            "issue_updated",
            &serde_json::json!({})
        ));
    }

    #[test]
    fn test_matches_trigger_with_filter() {
        let mut filter = std::collections::HashMap::new();
        filter.insert("type".to_string(), serde_json::json!("Story"));

        let trigger = WorkflowTrigger {
            connector: "jira".into(),
            channel: "my-project".into(),
            event: "issue_created".into(),
            filter,
        };

        assert!(matches_trigger(
            &trigger,
            "jira",
            "my-project",
            "issue_created",
            &serde_json::json!({"type": "Story", "priority": "High"})
        ));

        assert!(!matches_trigger(
            &trigger,
            "jira",
            "my-project",
            "issue_created",
            &serde_json::json!({"type": "Bug"})
        ));
    }

    #[test]
    fn test_process_events() {
        let (db, engine) = setup();

        let yaml = r#"
name: event-workflow
version: 1
trigger:
  connector: webhook
  channel: incoming
  event: message
flows:
  main:
    steps:
      - id: handle
        agent: atlas
        prompt: "Handle: {{trigger.payload.text}}"
"#;
        let _wf_id = create_workflow(&db, yaml);

        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO connector_events (connector_id, channel_id, event_type, payload, processed)
                 VALUES ('webhook', 'incoming', 'message', '{\"text\": \"hello\"}', 0)",
                [],
            )
            .unwrap();
        });

        let count = engine.process_events().unwrap();
        assert_eq!(count, 1);

        let processed: i32 = db.with_conn(|conn| {
            conn.query_row(
                "SELECT processed FROM connector_events LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(processed, 1);
    }

    #[test]
    fn test_recover_no_running() {
        let (_db, engine) = setup();
        engine.recover().unwrap();
    }

    #[test]
    fn test_find_execution_by_task() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap();

        let found = engine.find_execution_by_task(task_id).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().step_id, "step1");

        let not_found = engine.find_execution_by_task("no-such-task").unwrap();
        assert!(not_found.is_none());
    }

    #[test]
    fn test_output_schema_in_prompt() {
        let yaml = r#"
name: output-schema-test
version: 1
flows:
  main:
    steps:
      - id: classify
        agent: atlas
        prompt: "Classify this"
        outputs:
          intent:
            type: string
            description: "The intent category"
          confidence:
            type: number
            description: "Confidence score 0-1"
"#;
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, yaml);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Verify the task was created (the prompt would contain schema info)
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 1);
        assert!(execs[0].task_id.is_some());
    }

    #[test]
    fn test_recover_running_instance_with_completed_task() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        // Start a workflow — creates task for step1
        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "test"}))
            .unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_flow, "main");
        assert_eq!(instance.current_step_index, 0);

        // Get the task that was created
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();

        // Simulate: task completed during downtime (update task status directly)
        let board = TaskBoard::new(db.clone());
        board.update_status(&task_id, "completed", None).unwrap();

        // Simulate server restart — create a new engine instance and call recover
        let engine2 = WorkflowEngine::new(db.clone());
        engine2.recover().unwrap();

        // The instance should have advanced past step1
        let instance = engine2.instances.get_instance(&instance_id).unwrap();
        // It should now be at step2 (index 1), or still running with a new task
        assert_eq!(instance.status, "running");
        // Step execution for step1 should be completed
        let execs = engine2
            .instances
            .list_step_executions(&instance_id)
            .unwrap();
        let step1_exec = execs.iter().find(|e| e.step_id == "step1").unwrap();
        assert_eq!(step1_exec.status, "completed");
        // Step2 should have been started
        assert!(execs.iter().any(|e| e.step_id == "step2"));
    }

    #[test]
    fn test_recover_running_instance_task_still_pending() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Task is still pending (not completed) — recovery should leave it alone
        let engine2 = WorkflowEngine::new(db.clone());
        engine2.recover().unwrap();

        let instance = engine2.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_step_index, 0);
        // Only one step execution — step1 still running
        let execs = engine2
            .instances
            .list_step_executions(&instance_id)
            .unwrap();
        assert_eq!(execs.len(), 1);
        assert_eq!(execs[0].step_id, "step1");
        assert_eq!(execs[0].status, "running");
    }

    #[test]
    fn test_full_pipeline_two_steps() {
        let (db, engine) = setup();
        let wf_id = create_workflow(&db, SIMPLE_WORKFLOW);

        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({"summary": "build feature"}))
            .unwrap();

        // Step1 task created
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 1);
        let task1_id = execs[0].task_id.as_ref().unwrap().clone();

        // Complete step1 with output
        engine
            .on_task_completed(&task1_id, "completed", r#"{"output": "step1 done"}"#)
            .unwrap();

        // Step2 should now be running
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(execs.len(), 2);
        let step2_exec = execs.iter().find(|e| e.step_id == "step2").unwrap();
        assert_eq!(step2_exec.status, "running");
        let task2_id = step2_exec.task_id.as_ref().unwrap().clone();

        // Complete step2 — workflow should finish
        engine
            .on_task_completed(&task2_id, "completed", "all done")
            .unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "completed");
    }

    #[test]
    fn test_when_cycle_back_to_earlier_step() {
        let (db, engine) = setup();

        let yaml = r#"
name: cycle-test
version: 1
flows:
  main:
    steps:
      - id: do_work
        type: step
        label: "Do Work"
        agent: dev
        prompt: "Do work"
      - id: review
        type: step
        label: "Review"
        agent: reviewer
        prompt: "Review work"
      - id: check
        type: when
        label: "Check verdict"
        switch: "@review.verdict"
        arms:
          - match: "approved"
            continue: true
          - match: "rejected"
            goto: step do_work
      - id: done
        type: sink
        label: "Notify"
        sinks:
          - connector: webhook
            channel: alerts
            template: "Done"
"#;
        let wf_id = create_workflow(&db, yaml);
        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Complete do_work
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task1_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task1_id, "completed", r#"{"output": "first attempt"}"#)
            .unwrap();

        // Complete review with rejected verdict
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let review_exec = execs
            .iter()
            .find(|e| e.step_id == "review" && e.status == "running")
            .unwrap();
        let task2_id = review_exec.task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task2_id, "completed", r#"{"verdict": "rejected"}"#)
            .unwrap();

        // Should cycle back to do_work (step 0)
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "running");
        assert_eq!(instance.current_step_index, 0);

        // do_work should have a second execution
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let do_work_execs: Vec<_> = execs.iter().filter(|e| e.step_id == "do_work").collect();
        assert!(do_work_execs.len() >= 2, "do_work should run a second time");
    }

    #[test]
    fn durable_wait_resumes_with_event_payload_and_survives_recovery() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: pr-review
inputs:
  worker:
    type: agent
    required: true
flows:
  main:
    steps:
      - id: publish
        agent: "@worker"
        prompt: publish
        outputs:
          pull_request_url: { type: string }
      - id: wait_for_review
        type: wait
        agent: "@worker"
        event: github.pull_request.activity
        resource: "@publish.pull_request_url"
        timeout: 14d
      - id: respond
        agent: "@worker"
        prompt: "Respond to @wait_for_review.body from @wait_for_review.author"
"#,
        );
        let instance_id = engine
            .start_instance(&workflow_id, json!({"worker": "project-a"}))
            .unwrap();
        let publish_task = engine.instances.list_step_executions(&instance_id).unwrap()[0]
            .task_id
            .clone()
            .unwrap();
        engine
            .on_task_completed(
                &publish_task,
                "completed",
                r#"{"pull_request_url":"https://github.com/XpressAI/xpressclaw/pull/143"}"#,
            )
            .unwrap();
        let wait = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "wait_for_review")
            .unwrap();
        assert_eq!(wait.status, "waiting");
        let state: WaitState =
            serde_json::from_str(wait.input_context.as_deref().unwrap()).unwrap();
        assert_eq!(state.agent_id, "project-a");
        assert_eq!(
            state.resource,
            "https://github.com/XpressAI/xpressclaw/pull/143"
        );

        assert!(engine
            .instances
            .claim_wait(
                &wait.id,
                &json!({"kind":"review_comment", "body":"Add a regression test", "author":"reviewer"}).to_string(),
            )
            .unwrap());
        WorkflowEngine::new(db.clone()).recover().unwrap();

        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .find(|execution| execution.id == wait.id)
                .unwrap()
                .status,
            "completed"
        );
        let response = executions
            .iter()
            .find(|execution| execution.step_id == "respond")
            .unwrap();
        let response_messages = TaskConversation::new(db)
            .get_messages_after_for_thread(
                response.task_id.as_deref().unwrap(),
                response.thread_id.as_deref(),
                Some(0),
            )
            .unwrap();
        assert!(response_messages
            .iter()
            .any(|m| m.content.contains("Add a regression test from reviewer")));
    }

    #[test]
    fn reusable_code_review_runs_the_full_review_lifecycle() {
        let (db, engine) = setup();
        let registry = AgentRegistry::new(db.clone());
        registry.ensure("implementation-context", "codex").unwrap();
        registry.ensure("review-context", "opencode").unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: reusable-code-review
inputs:
  goal: { type: string, required: true }
  implementer: { type: agent, required: true, primary: true }
  reviewer: { type: agent, required: true }
  wait_for_human_review: { type: boolean, default: true }
flows:
  main:
    steps:
      - id: implement
        agent: "@implementer"
        prompt: "Implement @goal on a draft PR"
        outputs:
          pull_request_url: { type: string }
      - id: review
        agent: "@reviewer"
        new_session: true
        prompt: "Review @implement.pull_request_url"
        outputs:
          verdict: { type: string }
          feedback: { type: string }
      - id: review_result
        type: when
        switch: "@review.verdict"
        arms:
          - { match: approved, goto: "step mark_ready" }
          - { match: changes_requested, continue: true }
          - { match: default, goto: "step review" }
      - id: revise
        agent: "@implementer"
        prompt: "Address @review.feedback"
      - id: repeat_review
        type: jump
        target: step review
      - id: mark_ready
        agent: "@implementer"
        prompt: "Mark @implement.pull_request_url ready"
        outputs:
          pull_request_url: { type: string }
      - id: human_review_gate
        type: when
        switch: "@wait_for_human_review"
        arms:
          - { match: "true", continue: true }
          - { match: "false", goto: "flow done" }
      - id: wait_for_review
        type: wait
        agent: "@implementer"
        event: github.pull_request.activity
        resource: "@mark_ready.pull_request_url"
        timeout: 14d
        on_timeout: flow timed_out
      - id: handle_review
        agent: "@implementer"
        prompt: "Handle @wait_for_review.body"
        outputs:
          outcome: { type: string }
      - id: human_review_result
        type: when
        switch: "@handle_review.outcome"
        arms:
          - { match: approved, goto: "flow done" }
          - { match: changes_addressed, goto: "step review" }
          - { match: keep_waiting, goto: "step wait_for_review" }
          - { match: default, goto: "step wait_for_review" }
  done: { steps: [] }
  timed_out: { steps: [] }
"#,
        );
        let instance_id = engine
            .start_instance(
                &workflow_id,
                json!({
                    "goal": "Ship the feature",
                    "implementer": "implementation-context",
                    "reviewer": "review-context"
                }),
            )
            .unwrap();

        let running_task = |step_id: &str| {
            engine
                .instances
                .list_step_executions(&instance_id)
                .unwrap()
                .into_iter()
                .rev()
                .find(|execution| execution.step_id == step_id && execution.status == "running")
                .and_then(|execution| execution.task_id)
                .unwrap()
        };

        engine
            .on_task_completed(
                &running_task("implement"),
                "completed",
                r#"{"pull_request_url":"https://github.com/XpressAI/xpressclaw/pull/200"}"#,
            )
            .unwrap();
        let first_review = running_task("review");
        let first_review_exec = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|execution| execution.step_id == "review" && execution.status == "running")
            .unwrap();
        let first_review_thread = TaskThreadManager::new(db.clone())
            .get_for_task(
                &first_review,
                first_review_exec.thread_id.as_deref().unwrap(),
            )
            .unwrap();
        assert_eq!(
            first_review_thread.agent_id.as_deref(),
            Some("review-context")
        );
        assert_eq!(
            first_review_thread.context.as_ref().unwrap()["session_mode"],
            "new"
        );
        let review_msgs = TaskConversation::new(db.clone())
            .get_messages_after_for_thread(
                &first_review,
                first_review_exec.thread_id.as_deref(),
                Some(0),
            )
            .unwrap();
        assert!(review_msgs.iter().any(|m| m
            .content
            .contains("https://github.com/XpressAI/xpressclaw/pull/200")));

        engine
            .on_task_completed(
                &first_review,
                "completed",
                "Review complete. ```json\n{\"verdict\":\"changes_requested\",\"feedback\":\"Add coverage\"}\n```",
            )
            .unwrap();
        let revise = running_task("revise");
        let revise_exec = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|execution| execution.step_id == "revise" && execution.status == "running")
            .unwrap();
        let revise_thread = TaskThreadManager::new(db.clone())
            .get_for_task(&revise, revise_exec.thread_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            revise_thread.agent_id.as_deref(),
            Some("implementation-context")
        );
        let revise_msgs = TaskConversation::new(db.clone())
            .get_messages_after_for_thread(&revise, revise_exec.thread_id.as_deref(), Some(0))
            .unwrap();
        assert!(revise_msgs
            .iter()
            .any(|m| m.content.contains("Add coverage")));
        let board = TaskBoard::new(db.clone());
        board
            .sync_reported_subtasks(
                &revise,
                "revise-attempt",
                &[
                    crate::tasks::board::ReportedSubtask {
                        title: "Address independent review feedback".to_string(),
                        status: crate::tasks::board::TaskStatus::Completed,
                    },
                    crate::tasks::board::ReportedSubtask {
                        title: "Address any further review feedback through approval or merge"
                            .to_string(),
                        status: crate::tasks::board::TaskStatus::InProgress,
                    },
                ],
            )
            .unwrap();
        board
            .defer_reported_subtasks(&revise, "successful_attempt_completed")
            .unwrap();
        assert!(board.subtasks_complete(&revise).unwrap());
        engine
            .on_task_completed(&revise, "completed", "Coverage added")
            .unwrap();

        let repeated_review = running_task("review");
        let review_threads: Vec<_> = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .filter(|execution| execution.step_id == "review")
            .filter_map(|execution| execution.thread_id)
            .collect();
        assert_eq!(review_threads.len(), 2);
        assert_ne!(review_threads[0], review_threads[1]);
        assert_eq!(repeated_review, first_review);
        let future_plan = board
            .list_subtasks(&revise)
            .unwrap()
            .into_iter()
            .find(|task| task.title.contains("approval or merge"))
            .unwrap();
        assert_eq!(
            future_plan.status,
            crate::tasks::board::TaskStatus::Cancelled
        );
        assert!(!future_plan.blocks_parent);

        engine
            .on_task_completed(
                &repeated_review,
                "completed",
                r#"{"verdict":"approved","feedback":"Looks good"}"#,
            )
            .unwrap();
        let mark_ready = running_task("mark_ready");
        engine
            .on_task_completed(
                &mark_ready,
                "completed",
                r#"{"pull_request_url":"https://github.com/XpressAI/xpressclaw/pull/200"}"#,
            )
            .unwrap();

        let first_wait = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|execution| {
                execution.step_id == "wait_for_review" && execution.status == "waiting"
            })
            .unwrap();
        let first_wait_state: WaitState =
            serde_json::from_str(first_wait.input_context.as_deref().unwrap()).unwrap();
        let mark_ready_started_at = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "mark_ready")
            .and_then(|execution| execution.started_at)
            .and_then(|timestamp| parse_database_timestamp(&timestamp))
            .unwrap();
        assert_eq!(
            first_wait_state.started_at,
            mark_ready_started_at.to_rfc3339()
        );
        let event = json!({
            "kind": "review_comment",
            "id": 42,
            "body": "Please rename this",
            "author": "human-reviewer",
            "created_at": "2026-08-02T12:00:01Z",
            "cursor": "review_comment:00000000000000000042"
        });
        engine.resume_wait_execution(&first_wait.id, event).unwrap();
        engine
            .on_task_completed(
                &running_task("handle_review"),
                "completed",
                r#"{"outcome":"keep_waiting"}"#,
            )
            .unwrap();

        let second_wait = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|execution| {
                execution.step_id == "wait_for_review" && execution.status == "waiting"
            })
            .unwrap();
        let state: WaitState =
            serde_json::from_str(second_wait.input_context.as_deref().unwrap()).unwrap();
        assert_eq!(state.started_at, "2026-08-02T12:00:01+00:00");
        assert_eq!(
            state.after_cursor.as_deref(),
            Some("review_comment:00000000000000000042")
        );
    }

    #[test]
    fn recovery_advances_an_event_committed_before_the_next_step() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-completed-wait
flows:
  main:
    steps:
      - id: wait_for_review
        type: wait
        agent: project-a
        event: github.pull_request.comment
        resource: https://github.com/XpressAI/xpressclaw/pull/143
      - id: respond
        agent: project-a
        prompt: "Respond to @wait_for_review.body"
"#,
        );
        let instance_id = engine.start_instance(&workflow_id, json!({})).unwrap();
        let wait = engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();
        let payload = json!({"kind":"review_comment", "body":"Please add coverage"});
        let payload_json = payload.to_string();
        assert!(engine
            .instances
            .claim_wait(&wait.id, &payload_json)
            .unwrap());

        // Simulate a process stop after the event and completed execution were
        // committed but immediately before the downstream task was created.
        let mut variables = engine.load_variable_store(&instance_id).unwrap();
        variables.insert(wait.step_id.clone(), payload);
        engine
            .save_variable_store(&instance_id, &variables)
            .unwrap();
        engine
            .instances
            .update_step_status(&wait.id, "completed", Some(&payload_json))
            .unwrap();
        engine
            .instances
            .set_active_status(&instance_id, "running")
            .unwrap();

        WorkflowEngine::new(db.clone()).recover().unwrap();
        let response = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "respond")
            .unwrap();
        let task = TaskBoard::new(db)
            .get(response.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            task.description.as_deref(),
            Some("Respond to Please add coverage")
        );
    }

    #[test]
    fn wait_timeout_takes_configured_flow() {
        let (db, engine) = setup();
        AgentRegistry::new(db.clone())
            .ensure("project-a", "codex")
            .unwrap();
        let workflow_id = create_workflow(
            &db,
            r#"
name: pr-review-timeout
flows:
  main:
    steps:
      - id: wait_for_review
        type: wait
        agent: project-a
        event: github.pull_request.review
        resource: https://github.com/XpressAI/xpressclaw/pull/143
        timeout: 1s
        on_timeout: flow expired
  expired:
    steps: []
"#,
        );
        let instance_id = engine.start_instance(&workflow_id, json!({})).unwrap();
        let wait = engine.instances.list_step_executions(&instance_id).unwrap()[0].clone();
        engine.timeout_wait_execution(&wait.id).unwrap();
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "completed");
        assert_eq!(instance.current_flow, "expired");
    }

    #[test]
    fn test_loop_step_iterates() {
        let (db, engine) = setup();

        let yaml = r#"
name: loop-test
version: 1
flows:
  main:
    steps:
      - id: prep
        type: step
        label: "Prepare"
        agent: atlas
        prompt: "Prepare items"
        outputs:
          items: { type: array }
      - id: process
        type: loop
        label: "Process Items"
        over: "@prep.items"
        as: item
        steps:
          - id: handle
            type: step
            label: "Handle"
            agent: atlas
            prompt: "Handle: @item"
      - id: finish
        type: sink
        label: "Done"
        sinks: []
"#;
        let wf_id = create_workflow(&db, yaml);
        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Complete prep with an array of 2 items
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task_id, "completed", r#"{"items": ["a", "b"]}"#)
            .unwrap();

        let first_handle = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "handle" && execution.status == "running")
            .unwrap();
        let first_task = TaskBoard::new(db.clone())
            .get(first_handle.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(first_task.description.as_deref(), Some("Handle: a"));
        engine
            .on_task_completed(
                first_handle.task_id.as_deref().unwrap(),
                "completed",
                "a done",
            )
            .unwrap();

        let second_handle = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|execution| execution.step_id == "handle" && execution.status == "running")
            .unwrap();
        let second_task = TaskBoard::new(db.clone())
            .get(second_handle.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(second_task.description.as_deref(), Some("Handle: b"));
        engine
            .on_task_completed(
                second_handle.task_id.as_deref().unwrap(),
                "completed",
                "b done",
            )
            .unwrap();

        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.status, "completed");
        assert!(instance.loop_state.is_none());
        let executions = engine.instances.list_step_executions(&instance_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.step_id == "handle")
                .count(),
            2
        );
    }

    #[test]
    fn loop_recovery_advances_a_completed_body_cursor_once() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-loop
flows:
  main:
    steps:
      - id: prep
        agent: atlas
        prompt: Prepare
        outputs:
          items: { type: array }
      - id: process
        type: loop
        over: "@prep.items"
        as: item
        steps:
          - id: handle
            agent: atlas
            prompt: "Handle: @item"
"#,
        );
        let instance_id = engine.start_instance(&workflow_id, json!({})).unwrap();
        let prep = engine.instances.list_step_executions(&instance_id).unwrap()[0]
            .task_id
            .clone()
            .unwrap();
        engine
            .on_task_completed(&prep, "completed", r#"{"items":["a","b"]}"#)
            .unwrap();
        let first = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "handle")
            .unwrap();

        // Persist the body completion without moving the loop cursor, which
        // is the exact crash boundary recovery must replay.
        engine
            .instances
            .update_step_status(&first.id, "completed", Some("a done"))
            .unwrap();
        WorkflowEngine::new(db.clone()).recover().unwrap();

        let handles: Vec<_> = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .filter(|execution| execution.step_id == "handle")
            .collect();
        assert_eq!(handles.len(), 2);
        let second = handles.last().unwrap();
        let task = TaskBoard::new(db)
            .get(second.task_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(task.description.as_deref(), Some("Handle: b"));
    }

    #[test]
    fn loop_recovery_dispatches_a_persisted_body_owner_once() {
        let (db, engine) = setup();
        let workflow_id = create_workflow(
            &db,
            r#"
name: recover-loop-dispatch
flows:
  main:
    steps:
      - id: prep
        agent: atlas
        prompt: Prepare
        outputs:
          items: { type: array }
      - id: process
        type: loop
        over: "@prep.items"
        as: item
        steps:
          - id: handle
            agent: atlas
            prompt: "Handle: @item"
"#,
        );
        let instance_id = engine.start_instance(&workflow_id, json!({})).unwrap();
        let prep = engine.instances.list_step_executions(&instance_id).unwrap()[0]
            .task_id
            .clone()
            .unwrap();
        engine
            .on_task_completed(&prep, "completed", r#"{"items":["a"]}"#)
            .unwrap();
        let handle = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.step_id == "handle")
            .unwrap();
        let task_id = handle.task_id.clone().unwrap();
        let loop_state: LoopState = serde_json::from_str(
            engine
                .instances
                .get_instance(&instance_id)
                .unwrap()
                .loop_state
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            loop_state.active_execution_id.as_deref(),
            Some(handle.id.as_str())
        );

        // Recreate the crash boundary after task ownership commits but before
        // dispatch. Recovery must enqueue that exact task without creating a
        // second body execution, even when recovery itself runs twice.
        db.with_conn(|conn| conn.execute("DELETE FROM task_queue WHERE task_id = ?1", [&task_id]))
            .unwrap();
        WorkflowEngine::new(db.clone()).recover().unwrap();
        WorkflowEngine::new(db.clone()).recover().unwrap();

        let handles = engine
            .instances
            .list_step_executions(&instance_id)
            .unwrap()
            .into_iter()
            .filter(|execution| execution.step_id == "handle")
            .collect::<Vec<_>>();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id, handle.id);
        let active_dispatches: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM task_queue
                     WHERE task_id = ?1 AND status IN ('queued', 'running')",
                    [&task_id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(active_dispatches, 1);
    }

    #[test]
    fn test_cross_flow_jump() {
        let (db, engine) = setup();

        let yaml = r##"
name: cross-flow-test
version: 1
flows:
  main:
    steps:
      - id: start
        type: step
        label: "Start"
        agent: atlas
        prompt: "Start"
      - id: go
        type: jump
        label: "Jump to other"
        target: flow other
  other:
    color: "#f97316"
    steps:
      - id: other_step
        type: step
        label: "Other Step"
        agent: atlas
        prompt: "In other flow"
"##;
        let wf_id = create_workflow(&db, yaml);
        let instance_id = engine
            .start_instance(&wf_id, serde_json::json!({}))
            .unwrap();

        // Complete the start step
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        let task_id = execs[0].task_id.as_ref().unwrap().clone();
        engine
            .on_task_completed(&task_id, "completed", "started")
            .unwrap();

        // Should have jumped to the other flow
        let instance = engine.instances.get_instance(&instance_id).unwrap();
        assert_eq!(instance.current_flow, "other");
        assert_eq!(instance.current_step_index, 0);

        // other_step should be running
        let execs = engine.instances.list_step_executions(&instance_id).unwrap();
        assert!(execs
            .iter()
            .any(|e| e.step_id == "other_step" && e.status == "running"));
    }

    #[test]
    fn workflow_runs_stages_as_threads_on_existing_task_and_honors_separate_task() {
        let (db, engine) = setup();
        let board = TaskBoard::new(db.clone());
        let conv = TaskConversation::new(db.clone());
        let task = board
            .create(&CreateTask {
                title: "Design and ship caching".into(),
                description: Some("Brainstormed notes".into()),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        conv.add_message(&task.id, "assistant", "Agreed spec: two-tier LRU with SWR.")
            .unwrap();

        let def = WorkflowDefinition::from_pipeline_stages(
            "Plan -> Implement -> Review",
            None,
            &[
                crate::workflows::definition::PipelineStageSpec {
                    label: "Planner".into(),
                    agent_id: "atlas".into(),
                    prompt: "Write implementation plan.".into(),
                    new_session: true,
                },
                crate::workflows::definition::PipelineStageSpec {
                    label: "Implementer".into(),
                    agent_id: "dev".into(),
                    prompt: "Implement the plan.".into(),
                    new_session: true,
                },
            ],
        )
        .unwrap();
        let wf_id = create_workflow(&db, &def.to_yaml().unwrap());

        let (instance_id, first_thread_id) = engine
            .start_instance_for_task(&wf_id, &task.id, Some(&task.id), Value::Null)
            .unwrap();
        let first_tid = first_thread_id.expect("stage 1 creates a workflow_step thread");
        assert_ne!(first_tid, task.id);
        assert_eq!(
            board.get(&task.id).unwrap().stage.as_deref(),
            Some("Planner")
        );
        let planner_msgs = conv
            .get_messages_after_for_thread(&task.id, Some(&first_tid), Some(0))
            .unwrap();
        assert!(planner_msgs
            .iter()
            .any(|m| m.content.contains("Brainstormed notes")
                && m.content.contains("Agreed spec: two-tier LRU with SWR.")));

        // JSON object responses from a stage must still resolve in the next stage's handoff.
        db.conn()
            .execute(
                "UPDATE task_queue SET status = 'completed' WHERE thread_id = ?1",
                [&first_tid],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE work_attempts SET status = 'completed' WHERE thread_id = ?1",
                [&first_tid],
            )
            .unwrap();
        engine
            .on_task_completed(&task.id, "completed", r#"{"plan":"3 steps"}"#)
            .unwrap();
        assert_eq!(
            board.get(&task.id).unwrap().stage.as_deref(),
            Some("Implementer")
        );
        let threads = TaskThreadManager::new(db.clone()).list(&task.id).unwrap();
        assert_eq!(threads.len(), 3); // Main + Planner + Implementer
        assert_eq!(threads[1].title, "Planner");
        assert_eq!(threads[1].status, "completed");
        assert_eq!(threads[2].title, "Implementer");
        assert_eq!(threads[2].agent_id.as_deref(), Some("dev"));
        let impl_msgs = conv
            .get_messages_after_for_thread(&task.id, Some(&threads[2].id), Some(0))
            .unwrap();
        assert!(impl_msgs
            .iter()
            .any(|m| m.content.contains(r#"{"plan":"3 steps"}"#)
                && !m.content.contains("{{planner.output}}")));

        engine
            .on_task_completed(&task.id, "completed", "Implemented cleanly")
            .unwrap();
        assert_eq!(
            engine.instances.get_instance(&instance_id).unwrap().status,
            "completed"
        );
        assert_eq!(board.get(&task.id).unwrap().stage, None);

        // Omitting handoff_thread_id suppresses conversation handoff, and cancelling an
        // attached pipeline cancels only its own stage thread/attempt without cancelling
        // the task or unrelated threads.
        let (cancelled_inst_id, no_handoff_tid) = engine
            .start_instance_for_task(&wf_id, &task.id, None, Value::Null)
            .unwrap();
        let no_handoff_tid = no_handoff_tid.unwrap();
        let no_handoff_msgs = conv
            .get_messages_after_for_thread(&task.id, Some(&no_handoff_tid), Some(0))
            .unwrap();
        assert!(!no_handoff_msgs
            .iter()
            .any(|m| m.content.contains("Agreed spec: two-tier LRU with SWR.")));
        // Simulate a running attempt on the attached stage thread and verify
        // cancel_instance cancels it and returns it for container cleanup.
        db.conn()
            .execute(
                "UPDATE work_attempts SET status = 'running' WHERE thread_id = ?1",
                [&no_handoff_tid],
            )
            .unwrap();
        let cancellation = engine
            .cancel_instance(&cancelled_inst_id, "User cancelled pipeline")
            .unwrap();
        assert_eq!(cancellation.owned_tasks.len(), 1);
        assert_eq!(cancellation.owned_tasks[0].0, task.id);
        assert_eq!(cancellation.owned_tasks[0].1.len(), 1);
        assert_eq!(cancellation.owned_tasks[0].1[0].status, "cancelled");
        let cancelled_attempt_status: String = db
            .conn()
            .query_row(
                "SELECT status FROM work_attempts WHERE id = ?1",
                [&cancellation.owned_tasks[0].1[0].id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cancelled_attempt_status, "cancelled");
        let after_cancel_task = board.get(&task.id).unwrap();
        assert_ne!(after_cancel_task.status, TaskStatus::Cancelled);
        assert_eq!(after_cancel_task.stage, None);
        assert_eq!(
            TaskThreadManager::new(db.clone())
                .get_for_task(&task.id, &no_handoff_tid)
                .unwrap()
                .status,
            "cancelled"
        );
        assert_ne!(
            TaskThreadManager::new(db.clone())
                .get_for_task(&task.id, &task.id)
                .unwrap()
                .status,
            "cancelled"
        );

        // Cancelling an attached root task must treat cancellation as terminal
        // and never launch an `on_error` flow that reopens the task.
        let on_error_wf = create_workflow(
            &db,
            r#"
name: attached-on-error-guard
version: 1
flows:
  main:
    steps:
      - id: work
        label: "Worker"
        agent: atlas
        prompt: "Do work"
  on_error:
    steps:
      - id: recover
        label: "Recover"
        agent: dev
        prompt: "Recover from failure"
"#,
        );
        let cancel_target = board
            .create(&CreateTask {
                title: "Task to cancel".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let (err_inst_id, _) = engine
            .start_instance_for_task(&on_error_wf, &cancel_target.id, None, Value::Null)
            .unwrap();
        board
            .update_status(&cancel_target.id, "cancelled", None)
            .unwrap();
        engine
            .on_task_completed(&cancel_target.id, "cancelled", "Cancelled by user")
            .unwrap();
        assert_eq!(
            engine.instances.get_instance(&err_inst_id).unwrap().status,
            "cancelled"
        );
        let err_execs = engine.instances.list_step_executions(&err_inst_id).unwrap();
        assert_eq!(err_execs.len(), 1);
        assert_eq!(err_execs[0].status, "cancelled");
        assert_eq!(board.get(&cancel_target.id).unwrap().stage, None);

        // Failing workflow validation on a completed task must not reopen it.
        let completed_task = board
            .create(&CreateTask {
                title: "Already completed".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        board
            .update_status(&completed_task.id, "completed", None)
            .unwrap();
        let continue_wf = create_workflow(
            &db,
            r#"
name: continue-only-wf
version: 1
flows:
  main:
    steps:
      - id: followup
        type: continue
        prompt: "Continue source task"
"#,
        );
        assert!(engine
            .start_instance_for_task(&continue_wf, &completed_task.id, None, Value::Null)
            .is_err());
        assert_eq!(
            board.get(&completed_task.id).unwrap().status,
            TaskStatus::Completed
        );

        // Guidance interrupting a running stage transfers ownership to the
        // queued replacement attempt instead of failing the pipeline, and a
        // sibling thread reply cannot adopt a waiting stage's ownership.
        let guidance_task = board
            .create(&CreateTask {
                title: "Guidance test".into(),
                agent_id: Some("atlas".into()),
                ..Default::default()
            })
            .unwrap();
        let (guidance_inst_id, stage_tid) = engine
            .start_instance_for_task(&on_error_wf, &guidance_task.id, None, Value::Null)
            .unwrap();
        let stage_tid = stage_tid.unwrap();
        let orig_exec = engine
            .instances
            .list_step_executions(&guidance_inst_id)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let orig_attempt = orig_exec.continuation_attempt_id.clone().unwrap();
        db.conn()
            .execute(
                "UPDATE task_queue SET status = 'running' WHERE attempt_id = ?1",
                [&orig_attempt],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE work_attempts SET status = 'running' WHERE id = ?1",
                [&orig_attempt],
            )
            .unwrap();
        let (_, replacement_q) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &guidance_task.id,
                Some(&stage_tid),
                Some("atlas"),
                "Actually also check edge case X",
                &[],
            )
            .unwrap();
        let replacement_attempt = replacement_q.unwrap().attempt_id.unwrap();
        engine
            .on_attempt_completed(
                &guidance_task.id,
                &orig_attempt,
                "interrupted",
                "Interrupted for user guidance",
            )
            .unwrap();
        assert_eq!(
            engine
                .instances
                .get_instance(&guidance_inst_id)
                .unwrap()
                .status,
            "running"
        );
        let transferred_exec = engine.instances.get_step_execution(&orig_exec.id).unwrap();
        assert_eq!(
            transferred_exec.continuation_attempt_id.as_deref(),
            Some(replacement_attempt.as_str())
        );

        // If the stage asks for input, a message on Main (sibling thread) must
        // NOT hijack the stage execution's continuation_attempt_id.
        db.conn()
            .execute(
                "UPDATE work_attempts SET status = 'completed', result = 'Which port should I use?' WHERE id = ?1",
                [&replacement_attempt],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE task_queue SET status = 'completed' WHERE attempt_id = ?1",
                [&replacement_attempt],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE tasks SET status = 'waiting_for_input' WHERE id = ?1",
                [&guidance_task.id],
            )
            .unwrap();
        let (_, sibling_q) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &guidance_task.id,
                Some(&guidance_task.id),
                Some("atlas"),
                "Unrelated note on Main",
                &[],
            )
            .unwrap();
        let sibling_attempt = sibling_q.unwrap().attempt_id.unwrap();
        let after_sibling = engine.instances.get_step_execution(&orig_exec.id).unwrap();
        assert_ne!(
            after_sibling.continuation_attempt_id.as_deref(),
            Some(sibling_attempt.as_str())
        );
        assert_eq!(
            after_sibling.continuation_attempt_id.as_deref(),
            Some(replacement_attempt.as_str())
        );

        // An unrelated sibling thread failure must NOT fail the parked stage,
        // and answering on the stage's own thread still adopts ownership even
        // though the sibling message moved the parent task off waiting_for_input.
        engine
            .on_task_completed(&guidance_task.id, "failed", "Sibling thread failed")
            .unwrap();
        assert_eq!(
            engine
                .instances
                .get_instance(&guidance_inst_id)
                .unwrap()
                .status,
            "running"
        );
        let (_, answer_q) = conv
            .add_user_message_for_thread_with_attachments_and_enqueue(
                &guidance_task.id,
                Some(&stage_tid),
                Some("atlas"),
                "Use port 8080",
                &[],
            )
            .unwrap();
        let answer_attempt = answer_q.unwrap().attempt_id.unwrap();
        assert_eq!(
            engine
                .instances
                .get_step_execution(&orig_exec.id)
                .unwrap()
                .continuation_attempt_id
                .as_deref(),
            Some(answer_attempt.as_str())
        );

        // separate_task: true opts a step out to its own standalone Task
        let separate_wf = create_workflow(
            &db,
            r#"
name: separate-opt-out
version: 1
flows:
  main:
    steps:
      - id: s1
        label: "Stage 1"
        agent: atlas
        prompt: "First"
      - id: s2
        label: "Standalone"
        agent: dev
        separate_task: true
        prompt: "Second standalone"
"#,
        );
        let sep_inst = engine
            .start_instance(&separate_wf, serde_json::json!({}))
            .unwrap();
        let e1 = engine.instances.list_step_executions(&sep_inst).unwrap();
        let root_id = e1[0].task_id.clone().unwrap();
        engine
            .on_task_completed(&root_id, "completed", "done 1")
            .unwrap();
        let e2 = engine.instances.list_step_executions(&sep_inst).unwrap();
        let standalone_id = e2[1].task_id.clone().unwrap();
        assert_ne!(standalone_id, root_id);

        // Stage 1 session_config lives on its adopted thread, not on tasks.context,
        // so stage 2 does not inherit stage 1's model/mode settings.
        let config_wf = create_workflow(
            &db,
            r#"
name: isolated-stage-config
version: 1
flows:
  main:
    steps:
      - id: s1
        label: "Planner"
        agent: atlas
        prompt: "Plan"
        new_session: true
        session_config:
          model: gpt-5-planner
      - id: s2
        label: "Implementer"
        agent: dev
        prompt: "Build"
"#,
        );
        let cfg_inst = engine
            .start_instance(&config_wf, serde_json::json!({}))
            .unwrap();
        let cfg_execs = engine.instances.list_step_executions(&cfg_inst).unwrap();
        let cfg_root_id = cfg_execs[0].task_id.clone().unwrap();
        let cfg_root_task = board.get(&cfg_root_id).unwrap();
        assert!(cfg_root_task
            .context
            .as_ref()
            .and_then(|c| c.get("session_config"))
            .is_none());
        let stage1_thread = TaskThreadManager::new(db.clone())
            .get_for_task(&cfg_root_id, &cfg_root_id)
            .unwrap();
        assert_eq!(
            stage1_thread
                .session_config
                .as_ref()
                .and_then(|c| c.get("model"))
                .and_then(|v| v.as_str()),
            Some("gpt-5-planner")
        );
        engine
            .on_task_completed(&cfg_root_id, "completed", "plan done")
            .unwrap();
        let cfg_threads = TaskThreadManager::new(db.clone())
            .list(&cfg_root_id)
            .unwrap();
        assert_eq!(cfg_threads.len(), 2);
        assert!(cfg_threads[1].session_config.is_none());

        // Atomic dispatch rejects creating a stage thread/attempt on a cancelled instance.
        engine.cancel_instance(&cfg_inst, "Stop").unwrap();
        let queue_before: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM task_queue WHERE task_id = ?1",
                [&cfg_root_id],
                |r| r.get(0),
            )
            .unwrap();
        let err = engine.instances.create_and_dispatch_thread_execution(
            &cfg_inst,
            "main",
            "s3",
            None,
            &cfg_root_id,
            "Late stage",
            "dev",
            "Should not queue",
            &CreateTaskThread {
                title: Some("Late stage".into()),
                kind: Some(THREAD_KIND_WORKFLOW_STEP.into()),
                agent_id: Some("dev".into()),
                fork_source_thread_id: None,
                workflow_step_execution_id: None,
                session_config: None,
                context: None,
            },
        );
        assert!(err.is_err());
        let queue_after: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM task_queue WHERE task_id = ?1",
                [&cfg_root_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queue_before, queue_after);
    }
}
