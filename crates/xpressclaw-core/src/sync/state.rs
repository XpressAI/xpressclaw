use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use uuid::Uuid;
use zerocopy::IntoBytes;

use crate::config::{
    AgentConfig, AgentLlmConfig, BudgetConfig, Config, OnExceeded, RateLimitConfig, WakeOnConfig,
};
use crate::conversations::runtime::reconcile_message_deletion_turns;
use crate::db::{task_search_key, Database};
use crate::error::{Error, Result};
use crate::memory::vector::simple_embedding;
use crate::projects::ensure_project_accepts_work;
use crate::workflows::definition::WorkflowDefinition;

use super::manifest::ProjectSyncManifest;
use super::model::{
    validate_dependency_cycles, validate_parent_cycles, PortableAgent, PortableAgentSettings,
    PortableBudgetSettings, PortableConversation, PortableConversationMessage, PortableLlmSettings,
    PortableMemoryLink, PortableMemoryNote, PortableParticipant, PortableProject,
    PortableRateLimitSettings, PortableRunnerSettings, PortableSnapshot, PortableTask,
    PortableTaskDependency, PortableTaskMessage, PortableTaskThread, PortableWakeOnSettings,
    PortableWorkflow, StoreDescriptor, CONVERSATION_MESSAGE_DELETED_AT_KEY, STORE_VERSION,
};

#[cfg(test)]
#[path = "workflow_tests.rs"]
mod workflow_tests;

#[derive(Debug, Clone)]
pub(super) struct SyncState {
    pub(super) local_snapshot_hash: String,
    pub(super) remote_snapshot_hash: String,
}

pub(super) fn load_sync_state(
    db: &Database,
    manifest: &ProjectSyncManifest,
) -> Result<Option<SyncState>> {
    db.with_conn(|connection| {
        connection
            .query_row(
                "SELECT local_snapshot_hash, remote_snapshot_hash
                 FROM project_sync_state
                 WHERE project_id = ?1 AND remote = ?2 AND branch = ?3 AND store_path = ?4",
                params![
                    manifest.project_id,
                    manifest.store.remote,
                    manifest.store.branch,
                    manifest.store.path
                ],
                |row| {
                    Ok(SyncState {
                        local_snapshot_hash: row.get(0)?,
                        remote_snapshot_hash: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)
    })
}

pub(super) fn save_sync_state(
    db: &Database,
    manifest: &ProjectSyncManifest,
    commit: &str,
    local_digest: &str,
    remote_digest: &str,
) -> Result<()> {
    db.with_conn(|connection| {
        connection.execute(
            "INSERT INTO project_sync_state
                (project_id, remote, branch, store_path, last_commit,
                 local_snapshot_hash, remote_snapshot_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, CURRENT_TIMESTAMP)
             ON CONFLICT(project_id, remote, branch, store_path) DO UPDATE SET
                last_commit = excluded.last_commit,
                local_snapshot_hash = excluded.local_snapshot_hash,
                remote_snapshot_hash = excluded.remote_snapshot_hash,
                updated_at = CURRENT_TIMESTAMP",
            params![
                manifest.project_id,
                manifest.store.remote,
                manifest.store.branch,
                manifest.store.path,
                commit,
                local_digest,
                remote_digest
            ],
        )?;
        Ok(())
    })
}

pub(super) fn project_exists(db: &Database, project_id: &str) -> Result<bool> {
    db.with_conn(|connection| {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                [project_id],
                |row| row.get(0),
            )
            .map_err(Error::from)
    })
}

pub(super) fn project_has_portable_data(db: &Database, project_id: &str) -> Result<bool> {
    db.with_conn(|connection| {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)
                     OR EXISTS(SELECT 1 FROM agents WHERE project_id = ?1)
                     OR EXISTS(SELECT 1 FROM tasks WHERE project_id = ?1)
                     OR EXISTS(SELECT 1 FROM conversations WHERE project_id = ?1)
                     OR EXISTS(SELECT 1 FROM project_memory_notes WHERE project_id = ?1)",
                [project_id],
                |row| row.get(0),
            )
            .map_err(Error::from)
    })
}

pub(super) fn ensure_quiescent(db: &Database, project_id: &str) -> Result<()> {
    let active = db.with_conn(|connection| project_is_active(connection, project_id, true))?;
    if active {
        return Err(quiescent_error(true));
    }
    Ok(())
}

pub(super) fn ensure_fetch_ready(db: &Database, project_id: &str) -> Result<()> {
    let active = db.with_conn(|connection| project_is_active(connection, project_id, false))?;
    if active {
        return Err(quiescent_error(false));
    }
    Ok(())
}

fn project_is_active(
    connection: &Connection,
    project_id: &str,
    include_conversation_turns: bool,
) -> Result<bool> {
    connection
        .query_row(
            "SELECT
                EXISTS(
                    SELECT 1 FROM work_attempts attempt
                    JOIN tasks task ON task.id = attempt.task_id
                    WHERE task.project_id = ?1
                      AND attempt.status IN ('queued', 'preparing', 'running', 'waiting_for_input', 'review')
                )
                OR (?2 AND EXISTS(
                    SELECT 1 FROM conversation_turns turn
                    JOIN conversations conversation ON conversation.id = turn.conversation_id
                    WHERE conversation.project_id = ?1
                      AND turn.status IN ('queued', 'running')
                ))
                OR EXISTS(
                    SELECT 1 FROM workflow_instances instance
                    WHERE instance.project_id = ?1
                      AND instance.status IN ('running', 'waiting')
                )",
            params![project_id, include_conversation_turns],
            |row| row.get::<_, bool>(0),
        )
        .map_err(Error::from)
}

fn quiescent_error(include_conversation_turns: bool) -> Error {
    let active_work = if include_conversation_turns {
        "tasks, Conversations, and workflows"
    } else {
        "tasks and workflows"
    };
    Error::Sync(format!(
        "Project synchronization requires a quiescent Project; stop the server or wait for active {active_work}"
    ))
}

pub(super) fn export_snapshot(
    db: &Database,
    config: &Config,
    manifest: &ProjectSyncManifest,
) -> Result<PortableSnapshot> {
    export_snapshot_with_conversations(db, config, manifest, false)
}

pub(super) fn export_snapshot_for_fetch(
    db: &Database,
    config: &Config,
    manifest: &ProjectSyncManifest,
) -> Result<PortableSnapshot> {
    export_snapshot_with_conversations(db, config, manifest, true)
}

fn export_snapshot_with_conversations(
    db: &Database,
    config: &Config,
    manifest: &ProjectSyncManifest,
    allow_active_conversations: bool,
) -> Result<PortableSnapshot> {
    db.with_conn(|connection| {
        let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
        let snapshot =
            export_transaction(&transaction, config, manifest, allow_active_conversations)?;
        snapshot.validate_for_sync(&manifest.project_id)?;
        transaction.commit()?;
        Ok(snapshot)
    })
}

fn export_transaction(
    connection: &Connection,
    config: &Config,
    manifest: &ProjectSyncManifest,
    allow_active_conversations: bool,
) -> Result<PortableSnapshot> {
    let include_conversation_turns = !allow_active_conversations;
    if project_is_active(connection, &manifest.project_id, include_conversation_turns)? {
        return Err(quiescent_error(include_conversation_turns));
    }
    let project = connection
        .query_row(
            "SELECT id, name, description, icon, created_at, updated_at
             FROM projects WHERE id = ?1",
            [&manifest.project_id],
            |row| {
                Ok(PortableProject {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    icon: row.get(3)?,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| {
            Error::Sync(format!(
                "Project '{}' does not exist locally",
                manifest.project_id
            ))
        })?;

    let configured_agents = config
        .agents
        .iter()
        .map(|agent| (agent.name.as_str(), agent))
        .collect::<HashMap<_, _>>();
    let agents = query_records(
        connection,
        "SELECT id, name, backend, created_at FROM agents
         WHERE project_id = ?1 ORDER BY id",
        [&manifest.project_id],
        |row| {
            let id: String = row.get(0)?;
            let configured = configured_agents.get(id.as_str()).ok_or_else(|| {
                Error::Sync(format!(
                    "Agent '{id}' has no matching local xpressclaw.yaml configuration"
                ))
            })?;
            Ok(PortableAgent {
                settings: portable_agent_settings(configured),
                id,
                name: row.get(1)?,
                backend: row.get(2)?,
                created_at: row.get(3)?,
            })
        },
    )?;

    let mut tasks = query_records(
        connection,
        "SELECT id, title, description, status, priority, task_type, hidden,
                agent_id, parent_task_id, conversation_id, created_at, updated_at,
                completed_at, provenance, blocks_parent, start_after, backlog, position,
                default_thread_id, stage
         FROM tasks
         WHERE project_id = ?1 AND hidden = 0 AND UPPER(task_type) <> 'IDLE'
           AND provenance != 'native_plan'
         ORDER BY id",
        [&manifest.project_id],
        |row| {
            Ok(PortableTask {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                status: row.get(3)?,
                priority: row.get(4)?,
                task_type: row.get(5)?,
                hidden: row.get(6)?,
                agent_id: row.get(7)?,
                parent_task_id: row.get(8)?,
                conversation_id: row.get(9)?,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
                completed_at: row.get(12)?,
                provenance: row.get(13)?,
                blocks_parent: row.get::<_, i32>(14)? != 0,
                start_after: row.get(15)?,
                backlog: row.get(16)?,
                position: row.get(17)?,
                default_thread_id: row.get(18)?,
                stage: row.get(19)?,
                threads: Vec::new(),
            })
        },
    )?;
    let portable_agent_ids = agents
        .iter()
        .map(|agent| agent.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let raw_threads = query_records(
        connection,
        "SELECT th.task_id, th.id, th.title, th.kind, th.agent_id, th.status,
                th.fork_source_thread_id, th.session_config, th.context,
                th.sort_order, th.created_at, th.updated_at, th.completed_at
         FROM task_threads th
         JOIN tasks t ON t.id = th.task_id
         WHERE t.project_id = ?1 AND t.hidden = 0 AND UPPER(t.task_type) <> 'IDLE'
           AND t.provenance != 'native_plan'
         ORDER BY th.task_id, th.sort_order, th.created_at, th.id",
        [&manifest.project_id],
        |row| {
            let session_config_raw: Option<String> = row.get(7)?;
            let context_raw: Option<String> = row.get(8)?;
            let session_config = session_config_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
            let session_mode = context_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .and_then(|ctx| {
                    ctx.get("session_mode")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
            Ok((
                row.get::<_, String>(0)?,
                PortableTaskThread {
                    id: row.get(1)?,
                    title: row.get(2)?,
                    kind: row.get(3)?,
                    agent_id: row.get(4)?,
                    status: row.get(5)?,
                    fork_source_thread_id: row.get(6)?,
                    session_config,
                    session_mode,
                    sort_order: row.get(9)?,
                    created_at: row.get(10)?,
                    updated_at: row.get(11)?,
                    completed_at: row.get(12)?,
                },
            ))
        },
    )?;
    let mut threads_by_task: HashMap<String, Vec<PortableTaskThread>> = HashMap::new();
    for (task_id, mut thread) in raw_threads {
        if thread
            .agent_id
            .as_deref()
            .is_some_and(|agent_id| !portable_agent_ids.contains(agent_id))
        {
            thread.agent_id = None;
        }
        threads_by_task.entry(task_id).or_default().push(thread);
    }
    for task in &mut tasks {
        if task
            .agent_id
            .as_deref()
            .is_some_and(|agent_id| !portable_agent_ids.contains(agent_id))
        {
            task.agent_id = None;
        }
        if let Some(mut task_threads) = threads_by_task.remove(&task.id) {
            let valid_ids: std::collections::HashSet<String> =
                task_threads.iter().map(|t| t.id.clone()).collect();
            for thread in &mut task_threads {
                if thread
                    .fork_source_thread_id
                    .as_deref()
                    .is_some_and(|src| !valid_ids.contains(src))
                {
                    thread.fork_source_thread_id = None;
                }
            }
            if task
                .default_thread_id
                .as_deref()
                .is_some_and(|tid| !valid_ids.contains(tid))
            {
                task.default_thread_id = task_threads.first().map(|t| t.id.clone());
            }
            task.threads = task_threads;
        }
    }
    let portable_task_ids = tasks
        .iter()
        .map(|task| task.id.clone())
        .collect::<std::collections::HashSet<_>>();
    for task in &mut tasks {
        if task
            .parent_task_id
            .as_deref()
            .is_some_and(|parent_id| !portable_task_ids.contains(parent_id))
        {
            task.parent_task_id = None;
        }
    }
    let task_dependencies = query_records(
        connection,
        "SELECT dependency.task_id, dependency.depends_on_id
         FROM task_dependencies dependency
         JOIN tasks task ON task.id = dependency.task_id
         JOIN tasks prerequisite ON prerequisite.id = dependency.depends_on_id
         WHERE task.project_id = ?1 AND prerequisite.project_id = ?1
           AND task.hidden = 0 AND prerequisite.hidden = 0
           AND UPPER(task.task_type) <> 'IDLE'
           AND UPPER(prerequisite.task_type) <> 'IDLE'
           AND task.provenance != 'native_plan'
           AND prerequisite.provenance != 'native_plan'
         ORDER BY dependency.task_id, dependency.depends_on_id",
        [&manifest.project_id],
        |row| {
            Ok(PortableTaskDependency {
                task_id: row.get(0)?,
                depends_on_id: row.get(1)?,
            })
        },
    )?;

    let conversations = query_records(
        connection,
        "SELECT id, title, icon, created_at, updated_at, last_message_at
         FROM conversations WHERE project_id = ?1 ORDER BY id",
        [&manifest.project_id],
        |row| {
            Ok(PortableConversation {
                id: row.get(0)?,
                title: row.get(1)?,
                icon: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
                last_message_at: row.get(5)?,
            })
        },
    )?;
    let participants = query_records(
        connection,
        "SELECT participant.conversation_id, participant.participant_type,
                participant.participant_id, participant.joined_at
         FROM conversation_participants participant
         JOIN conversations conversation ON conversation.id = participant.conversation_id
         WHERE conversation.project_id = ?1
         ORDER BY participant.conversation_id, participant.participant_type, participant.participant_id",
        [&manifest.project_id],
        |row| {
            Ok(PortableParticipant {
                conversation_id: row.get(0)?,
                participant_type: row.get(1)?,
                participant_id: row.get(2)?,
                joined_at: row.get(3)?,
            })
        },
    )?;

    let mut task_messages = export_task_messages(connection, &manifest.project_id)?;
    for message in &mut task_messages {
        if message
            .agent_id
            .as_deref()
            .is_some_and(|id| !portable_agent_ids.contains(id))
        {
            message.agent_id = None;
        }
    }
    let mut conversation_messages = export_conversation_messages(connection, &manifest.project_id)?;
    for message in &mut conversation_messages {
        if message
            .linked_task_id
            .as_deref()
            .is_some_and(|task_id| !portable_task_ids.contains(task_id))
        {
            message.linked_task_id = None;
        }
    }
    let workflows = query_records(
        connection,
        "SELECT workflow.id, workflow.name, workflow.description, workflow.yaml_content,
                workflow.version, workflow.created_at, workflow.updated_at,
                workflow.project_id IS NOT NULL
         FROM workflows workflow
         WHERE workflow.project_id = ?1
            OR (workflow.project_id IS NULL AND EXISTS (
                SELECT 1 FROM project_workflows association
                WHERE association.workflow_id = workflow.id AND association.project_id = ?1
            ))
         ORDER BY workflow.id",
        [&manifest.project_id],
        |row| {
            Ok(PortableWorkflow {
                id: row.get(0)?,
                project_owned: row.get(7)?,
                name: row.get(1)?,
                description: row.get(2)?,
                yaml_content: row.get(3)?,
                version: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        },
    )?;
    let (mut memory_notes, memory_links) = if manifest.share.project_memory {
        export_memory(connection, &manifest.project_id)?
    } else {
        (Vec::new(), Vec::new())
    };
    for note in &mut memory_notes {
        if note
            .source_task_id
            .as_deref()
            .is_some_and(|task_id| !portable_task_ids.contains(task_id))
        {
            note.source_task_id = None;
        }
    }

    Ok(PortableSnapshot {
        descriptor: StoreDescriptor {
            version: STORE_VERSION,
            project_id: manifest.project_id.clone(),
        },
        project,
        agents,
        tasks,
        task_dependencies,
        task_messages,
        conversations,
        participants,
        conversation_messages,
        workflows,
        memory_notes,
        memory_links,
    })
}

fn query_records<T, P, F>(
    connection: &Connection,
    sql: &str,
    parameters: P,
    mut map: F,
) -> Result<Vec<T>>
where
    P: rusqlite::Params,
    F: FnMut(&rusqlite::Row<'_>) -> Result<T>,
{
    let mut statement = connection.prepare(sql)?;
    let mut rows = statement.query(parameters)?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(map(row)?);
    }
    Ok(records)
}

fn parse_json(value: String, label: &str) -> Result<Value> {
    serde_json::from_str(&value)
        .map_err(|error| Error::Sync(format!("local {label} is invalid JSON: {error}")))
}

fn portable_agent_settings(agent: &AgentConfig) -> PortableAgentSettings {
    PortableAgentSettings {
        llm: agent.llm.as_ref().and_then(|llm| {
            if llm.provider.is_none() && llm.model.is_none() {
                None
            } else {
                Some(PortableLlmSettings {
                    provider: llm.provider.clone(),
                    model: llm.model.clone(),
                })
            }
        }),
        runner: PortableRunnerSettings {
            kind: agent.runner.kind.clone(),
            image: agent.runner.image.clone(),
            project_name: agent.runner.project_name.clone(),
            model: agent.runner.model.clone(),
            session_config: agent
                .runner
                .session_config
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
            // MCP catalog entries and the decision to attach them are local.
            // Keep the wire field empty for compatibility with early v1 stores.
            mcp_servers: Vec::new(),
            startup_commands: agent.runner.startup_commands.clone(),
            command: agent.runner.command.clone(),
        },
        tools: agent.tools.clone(),
        skills: agent.skills.clone(),
        budget: agent.budget.as_ref().map(|budget| PortableBudgetSettings {
            daily: budget.daily.clone(),
            monthly: budget.monthly.clone(),
            per_task: budget.per_task.clone(),
            on_exceeded: match budget.on_exceeded {
                OnExceeded::Pause => "pause",
                OnExceeded::Alert => "alert",
                OnExceeded::Degrade => "degrade",
                OnExceeded::Stop => "stop",
            }
            .into(),
            fallback_model: budget.fallback_model.clone(),
            warn_at_percent: budget.warn_at_percent,
        }),
        rate_limit: agent
            .rate_limit
            .as_ref()
            .map(|rate| PortableRateLimitSettings {
                requests_per_minute: rate.requests_per_minute,
                tokens_per_minute: rate.tokens_per_minute,
                concurrent_requests: rate.concurrent_requests,
            }),
        wake_on: agent
            .wake_on
            .iter()
            .map(|wake| PortableWakeOnSettings {
                schedule: wake.schedule.clone(),
                event: wake.event.clone(),
                condition: wake.condition.clone(),
            })
            .collect(),
        idle_prompt: agent.idle_prompt.clone(),
    }
}

fn export_task_messages(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<PortableTaskMessage>> {
    struct LocalMessage {
        id: i64,
        task_id: String,
        thread_id: Option<String>,
        agent_id: Option<String>,
        role: String,
        content: String,
        created_at: String,
        record_id: Option<String>,
        parent_record_id: Option<String>,
    }

    let messages = query_records(
        connection,
        "SELECT message.id, message.task_id, message.role, message.content, message.timestamp,
                sync.record_id, sync.parent_record_id, message.agent_id, message.thread_id
         FROM task_messages message
         JOIN tasks task ON task.id = message.task_id
         LEFT JOIN task_message_sync sync ON sync.message_id = message.id
         WHERE task.project_id = ?1 AND task.hidden = 0 AND UPPER(task.task_type) <> 'IDLE'
           AND task.provenance != 'native_plan'
         ORDER BY message.task_id, message.timestamp, message.id",
        [project_id],
        |row| {
            Ok(LocalMessage {
                id: row.get(0)?,
                task_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                created_at: row.get(4)?,
                record_id: row.get(5)?,
                parent_record_id: row.get(6)?,
                agent_id: row.get(7)?,
                thread_id: row.get(8)?,
            })
        },
    )?;
    let mut result = Vec::with_capacity(messages.len());
    let mut previous_by_task = HashMap::<String, String>::new();
    for message in messages {
        let record_id = message
            .record_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let parent_record_id = message
            .parent_record_id
            .or_else(|| previous_by_task.get(&message.task_id).cloned());
        connection.execute(
            "INSERT OR IGNORE INTO task_message_sync (record_id, message_id, parent_record_id)
             VALUES (?1, ?2, ?3)",
            params![record_id, message.id, parent_record_id],
        )?;
        previous_by_task.insert(message.task_id.clone(), record_id.clone());
        result.push(PortableTaskMessage {
            record_id,
            parent_record_id,
            task_id: message.task_id,
            thread_id: message.thread_id,
            agent_id: message.agent_id,
            role: message.role,
            content: message.content,
            created_at: message.created_at,
        });
    }
    Ok(result)
}

fn export_conversation_messages(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<PortableConversationMessage>> {
    struct LocalMessage {
        id: i64,
        conversation_id: String,
        sender_type: String,
        sender_id: String,
        sender_name: Option<String>,
        content: String,
        message_type: String,
        linked_task_id: Option<String>,
        metadata: String,
        created_at: String,
        deleted_at: Option<String>,
        record_id: Option<String>,
        parent_record_id: Option<String>,
    }

    let messages = query_records(
        connection,
        "SELECT message.id, message.conversation_id, message.sender_type, message.sender_id,
                message.sender_name, message.content, message.message_type,
                message.linked_task_id, message.metadata, message.created_at,
                message.deleted_at,
                sync.record_id, sync.parent_record_id
         FROM conversation_messages message
         JOIN conversations conversation ON conversation.id = message.conversation_id
         LEFT JOIN conversation_message_sync sync ON sync.message_id = message.id
         WHERE conversation.project_id = ?1
         ORDER BY message.conversation_id, message.created_at, message.id",
        [project_id],
        |row| {
            Ok(LocalMessage {
                id: row.get(0)?,
                conversation_id: row.get(1)?,
                sender_type: row.get(2)?,
                sender_id: row.get(3)?,
                sender_name: row.get(4)?,
                content: row.get(5)?,
                message_type: row.get(6)?,
                linked_task_id: row.get(7)?,
                metadata: row.get(8)?,
                created_at: row.get(9)?,
                deleted_at: row.get(10)?,
                record_id: row.get(11)?,
                parent_record_id: row.get(12)?,
            })
        },
    )?;
    let mut result = Vec::with_capacity(messages.len());
    let mut previous_by_conversation = HashMap::<String, String>::new();
    for message in messages {
        let record_id = message
            .record_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let parent_record_id = message.parent_record_id.or_else(|| {
            previous_by_conversation
                .get(&message.conversation_id)
                .cloned()
        });
        connection.execute(
            "INSERT OR IGNORE INTO conversation_message_sync
                (record_id, message_id, parent_record_id)
             VALUES (?1, ?2, ?3)",
            params![record_id, message.id, parent_record_id],
        )?;
        previous_by_conversation.insert(message.conversation_id.clone(), record_id.clone());
        let mut metadata = parse_json(message.metadata, "Conversation message metadata")?;
        if let Some(deleted_at) = message.deleted_at {
            metadata
                .as_object_mut()
                .ok_or_else(|| {
                    Error::Sync("Conversation message metadata must be an object".into())
                })?
                .insert(
                    CONVERSATION_MESSAGE_DELETED_AT_KEY.into(),
                    Value::String(deleted_at),
                );
        }
        result.push(PortableConversationMessage {
            record_id,
            parent_record_id,
            conversation_id: message.conversation_id,
            sender_type: message.sender_type,
            sender_id: message.sender_id,
            sender_name: message.sender_name,
            content: message.content,
            message_type: message.message_type,
            linked_task_id: message.linked_task_id,
            metadata,
            created_at: message.created_at,
        });
    }
    Ok(result)
}

fn export_memory(
    connection: &Connection,
    project_id: &str,
) -> Result<(Vec<PortableMemoryNote>, Vec<PortableMemoryLink>)> {
    let mut notes = query_records(
        connection,
        "SELECT id, title, body, summary, note_type, state, source_task_id,
                created_by, pinned, created_at, updated_at
         FROM project_memory_notes WHERE project_id = ?1 ORDER BY id",
        [project_id],
        |row| {
            Ok(PortableMemoryNote {
                id: row.get(0)?,
                title: row.get(1)?,
                body: row.get(2)?,
                summary: row.get(3)?,
                note_type: row.get(4)?,
                state: row.get(5)?,
                source_task_id: row.get(6)?,
                created_by: row.get(7)?,
                pinned: row.get(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
                tags: Vec::new(),
            })
        },
    )?;
    let mut tag_statement = connection
        .prepare("SELECT tag FROM project_memory_tags WHERE note_id = ?1 ORDER BY tag_key, tag")?;
    for note in &mut notes {
        note.tags = tag_statement
            .query_map([&note.id], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
    }
    let links = query_records(
        connection,
        "SELECT link.from_note_id, link.to_note_id, link.link_type, link.strength, link.created_at
         FROM project_memory_links link
         JOIN project_memory_notes source ON source.id = link.from_note_id
         JOIN project_memory_notes target ON target.id = link.to_note_id
         WHERE source.project_id = ?1 AND target.project_id = ?1
         ORDER BY link.from_note_id, link.to_note_id, link.link_type",
        [project_id],
        |row| {
            Ok(PortableMemoryLink {
                from_note_id: row.get(0)?,
                to_note_id: row.get(1)?,
                link_type: row.get(2)?,
                strength: row.get(3)?,
                created_at: row.get(4)?,
            })
        },
    )?;
    Ok((notes, links))
}

pub(super) fn import_snapshot(
    db: &Database,
    config: &mut Config,
    config_path: &Path,
    project_dir: &Path,
    snapshot: &PortableSnapshot,
) -> Result<Vec<String>> {
    import_snapshot_with_conversations(db, config, config_path, project_dir, snapshot, false)
}

pub(super) fn import_snapshot_for_fetch(
    db: &Database,
    config: &mut Config,
    config_path: &Path,
    project_dir: &Path,
    snapshot: &PortableSnapshot,
) -> Result<Vec<String>> {
    import_snapshot_with_conversations(db, config, config_path, project_dir, snapshot, true)
}

fn import_snapshot_with_conversations(
    db: &Database,
    config: &mut Config,
    config_path: &Path,
    project_dir: &Path,
    snapshot: &PortableSnapshot,
    allow_active_conversations: bool,
) -> Result<Vec<String>> {
    // Reload the file-backed form so values supplied only through environment
    // overrides are never materialized into xpressclaw.yaml by a fetch.
    let mut updated_config = if config_path.exists() {
        Config::load(config_path)?
    } else {
        config.clone()
    };
    let original_config = fs::read(config_path).ok();
    merge_agent_config(&mut updated_config, snapshot, project_dir)?;

    let transaction_result = db.with_conn(|connection| -> Result<Vec<String>> {
        let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
        let interrupted_turn_ids =
            import_transaction(&transaction, snapshot, allow_active_conversations)?;
        if fs::read(config_path).ok().as_deref() != original_config.as_deref() {
            return Err(Error::Sync(
                "xpressclaw.yaml changed during fetch; no synchronized state was imported".into(),
            ));
        }
        updated_config.save(config_path)?;
        if let Err(error) = transaction.commit() {
            restore_config(config_path, original_config.as_deref());
            return Err(Error::from(error));
        }
        Ok(interrupted_turn_ids)
    });
    let interrupted_turn_ids = transaction_result?;
    *config = updated_config;
    Ok(interrupted_turn_ids)
}

fn restore_config(path: &Path, contents: Option<&[u8]>) {
    match contents {
        Some(contents) => {
            let temporary = path.with_extension("yaml.sync-restore");
            if fs::write(&temporary, contents).is_ok() {
                let _ = fs::rename(temporary, path);
            }
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

fn merge_agent_config(
    config: &mut Config,
    snapshot: &PortableSnapshot,
    project_dir: &Path,
) -> Result<()> {
    let workspace = project_dir
        .canonicalize()
        .unwrap_or_else(|_| project_dir.to_path_buf())
        .display()
        .to_string();
    for portable in &snapshot.agents {
        let existing = config
            .agents
            .iter_mut()
            .find(|agent| agent.name == portable.id);
        match existing {
            Some(agent) => apply_portable_agent(agent, portable, None)?,
            None => {
                let mut agent = AgentConfig {
                    name: portable.id.clone(),
                    backend: portable.backend.clone(),
                    ..AgentConfig::default()
                };
                // Subscription auth mounts host credential directories. A newly
                // synchronized agent has no local opt-in, so keep it disabled.
                agent.runner.subscription_auth = false;
                apply_portable_agent(&mut agent, portable, Some(&workspace))?;
                config.agents.push(agent);
            }
        }
    }
    Ok(())
}

fn apply_portable_agent(
    agent: &mut AgentConfig,
    portable: &PortableAgent,
    new_workspace: Option<&str>,
) -> Result<()> {
    agent.name = portable.id.clone();
    agent.backend = portable.backend.clone();
    agent.model = None;
    match &portable.settings.llm {
        Some(shared_llm) => {
            let llm = agent.llm.get_or_insert_with(AgentLlmConfig::default);
            llm.provider = shared_llm.provider.clone();
            llm.model = shared_llm.model.clone();
        }
        None => {
            if let Some(llm) = agent.llm.as_mut() {
                llm.provider = None;
                llm.model = None;
            }
        }
    }
    // api_key and base_url are deliberately preserved from local config.
    agent.runner.kind = portable.settings.runner.kind.clone();
    agent.runner.image = portable.settings.runner.image.clone();
    agent.runner.project_name = portable.settings.runner.project_name.clone();
    agent.runner.model = portable.settings.runner.model.clone();
    agent.runner.session_config = portable
        .settings
        .runner
        .session_config
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    agent.runner.startup_commands = portable.settings.runner.startup_commands.clone();
    agent.runner.command = portable.settings.runner.command.clone();
    if let Some(workspace) = new_workspace {
        agent.runner.workspace = Some(workspace.to_string());
    }
    // workspace, environment, subscription credentials, SSH forwarding,
    // container-engine access, volumes, hooks, and MCP selections/definitions
    // stay local.
    agent.tools = portable.settings.tools.clone();
    agent.skills = portable.settings.skills.clone();
    agent.budget = portable
        .settings
        .budget
        .as_ref()
        .map(portable_budget)
        .transpose()?;
    agent.rate_limit = portable
        .settings
        .rate_limit
        .as_ref()
        .map(|rate| RateLimitConfig {
            requests_per_minute: rate.requests_per_minute,
            tokens_per_minute: rate.tokens_per_minute,
            concurrent_requests: rate.concurrent_requests,
        });
    agent.wake_on = portable
        .settings
        .wake_on
        .iter()
        .map(|wake| WakeOnConfig {
            schedule: wake.schedule.clone(),
            event: wake.event.clone(),
            condition: wake.condition.clone(),
        })
        .collect();
    agent.idle_prompt = portable.settings.idle_prompt.clone();
    Ok(())
}

fn portable_budget(budget: &PortableBudgetSettings) -> Result<BudgetConfig> {
    let on_exceeded = match budget.on_exceeded.as_str() {
        "pause" => OnExceeded::Pause,
        "alert" => OnExceeded::Alert,
        "degrade" => OnExceeded::Degrade,
        "stop" => OnExceeded::Stop,
        value => {
            return Err(Error::Sync(format!(
                "Agent budget has invalid on_exceeded value '{value}'"
            )))
        }
    };
    Ok(BudgetConfig {
        daily: budget.daily.clone(),
        monthly: budget.monthly.clone(),
        per_task: budget.per_task.clone(),
        on_exceeded,
        fallback_model: budget.fallback_model.clone(),
        warn_at_percent: budget.warn_at_percent,
    })
}

fn import_transaction(
    connection: &Connection,
    snapshot: &PortableSnapshot,
    allow_active_conversations: bool,
) -> Result<Vec<String>> {
    let project_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        [&snapshot.project.id],
        |row| row.get(0),
    )?;
    if project_exists {
        ensure_project_accepts_work(connection, &snapshot.project.id)?;
    }
    let include_conversation_turns = !allow_active_conversations;
    if project_is_active(connection, &snapshot.project.id, include_conversation_turns)? {
        return Err(quiescent_error(include_conversation_turns));
    }
    validate_local_scopes(connection, snapshot)?;
    let project = &snapshot.project;
    connection.execute(
        "INSERT INTO projects (id, name, description, icon, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            description = excluded.description,
            icon = excluded.icon,
            updated_at = excluded.updated_at",
        params![
            project.id,
            project.name,
            project.description,
            project.icon,
            project.created_at,
            project.updated_at
        ],
    )?;
    import_agents(connection, snapshot)?;
    import_conversations(connection, snapshot)?;
    import_tasks(connection, snapshot)?;
    validate_merged_task_graph(connection, &snapshot.project.id)?;
    import_task_messages(connection, snapshot)?;
    import_workflows(connection, snapshot)?;
    import_memory(connection, snapshot)?;
    import_conversation_messages(connection, snapshot)
}

fn validate_local_scopes(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    struct LocalWorkflow {
        name: String,
        description: Option<String>,
        yaml_content: String,
        version: u32,
        project_id: Option<String>,
    }

    for agent in &snapshot.agents {
        reject_foreign_owner(
            connection,
            "agents",
            "project_id",
            &agent.id,
            &snapshot.project.id,
        )?;
        let session_agent: Option<String> = connection
            .query_row(
                "SELECT agent_id FROM logical_sessions WHERE id = ?1",
                [&agent.id],
                |row| row.get(0),
            )
            .optional()?;
        let session_id: Option<String> = connection
            .query_row(
                "SELECT id FROM logical_sessions WHERE agent_id = ?1",
                [&agent.id],
                |row| row.get(0),
            )
            .optional()?;
        if session_agent
            .as_deref()
            .is_some_and(|id| id != agent.id.as_str())
            || session_id
                .as_deref()
                .is_some_and(|id| id != agent.id.as_str())
        {
            return Err(Error::Sync(format!(
                "Agent '{}' conflicts with an existing local logical session",
                agent.id
            )));
        }
    }
    for task in &snapshot.tasks {
        reject_foreign_owner(
            connection,
            "tasks",
            "project_id",
            &task.id,
            &snapshot.project.id,
        )?;
        let default_tid = task.default_thread_id.as_deref().unwrap_or(&task.id);
        let thread_ids = std::iter::once(default_tid)
            .chain(task.threads.iter().map(|thread| thread.id.as_str()));
        for tid in thread_ids {
            let existing_task: Option<String> = connection
                .query_row(
                    "SELECT task_id FROM task_threads WHERE id = ?1",
                    [tid],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing_task_id) = existing_task {
                if existing_task_id != task.id {
                    return Err(Error::Sync(format!(
                        "task thread '{tid}' belongs to a different local task '{existing_task_id}'"
                    )));
                }
            }
        }
    }
    for conversation in &snapshot.conversations {
        reject_foreign_owner(
            connection,
            "conversations",
            "project_id",
            &conversation.id,
            &snapshot.project.id,
        )?;
    }
    for note in &snapshot.memory_notes {
        reject_foreign_owner(
            connection,
            "project_memory_notes",
            "project_id",
            &note.id,
            &snapshot.project.id,
        )?;
    }
    for workflow in &snapshot.workflows {
        let conflicting_name: Option<String> = connection
            .query_row(
                "SELECT id FROM workflows WHERE name = ?1 AND id <> ?2",
                params![workflow.name, workflow.id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = conflicting_name {
            return Err(Error::Sync(format!(
                "workflow name '{}' is already used locally by workflow '{id}'",
                workflow.name
            )));
        }
        let existing = connection
            .query_row(
                "SELECT name, description, yaml_content, version, project_id FROM workflows WHERE id = ?1",
                [&workflow.id],
                |row| Ok(LocalWorkflow {
                    name: row.get(0)?,
                    description: row.get(1)?,
                    yaml_content: row.get(2)?,
                    version: row.get(3)?,
                    project_id: row.get(4)?,
                }),
            )
            .optional()?;
        let expected_owner = workflow
            .project_owned
            .then_some(snapshot.project.id.as_str());
        if existing
            .as_ref()
            .is_some_and(|local| local.project_id.as_deref() != expected_owner)
        {
            return Err(Error::Sync(format!(
                "workflow '{}' has different local ownership; synchronization cannot change workflow ownership",
                workflow.id
            )));
        }
        let associated_with_project: bool = connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM project_workflows
                WHERE workflow_id = ?1 AND project_id = ?2
             )",
            params![workflow.id, snapshot.project.id],
            |row| row.get(0),
        )?;
        let shared_elsewhere: bool = connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM project_workflows
                WHERE workflow_id = ?1 AND project_id <> ?2
             )",
            params![workflow.id, snapshot.project.id],
            |row| row.get(0),
        )?;
        if !workflow.project_owned
            && (!associated_with_project || shared_elsewhere)
            && existing.is_some_and(|local| {
                local.name != workflow.name
                    || local.description != workflow.description
                    || local.yaml_content != workflow.yaml_content
                    || local.version != workflow.version
            })
        {
            return Err(Error::Sync(format!(
                "workflow '{}' already has a conflicting local definition outside this Project",
                workflow.id
            )));
        }
    }
    Ok(())
}

fn reject_foreign_owner(
    connection: &Connection,
    table: &str,
    owner_column: &str,
    id: &str,
    project_id: &str,
) -> Result<()> {
    let sql = format!("SELECT {owner_column} FROM {table} WHERE id = ?1");
    let owner: Option<Option<String>> = connection
        .query_row(&sql, [id], |row| row.get(0))
        .optional()?;
    if owner.is_some_and(|owner| owner.as_deref() != Some(project_id)) {
        return Err(Error::Sync(format!(
            "record '{id}' already belongs to another local Project"
        )));
    }
    Ok(())
}

fn import_agents(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    for agent in &snapshot.agents {
        connection.execute(
            "INSERT INTO agents
                (id, name, backend, config, status, desired_status, project_id, created_at)
             VALUES (?1, ?2, ?3, '{}', 'stopped', 'stopped', ?4, COALESCE(?5, CURRENT_TIMESTAMP))
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                backend = excluded.backend,
                project_id = excluded.project_id",
            params![
                agent.id,
                agent.name,
                agent.backend,
                snapshot.project.id,
                agent.created_at
            ],
        )?;
        connection.execute(
            "INSERT OR IGNORE INTO logical_sessions (id, agent_id, title)
             VALUES (?1, ?1, ?2)",
            params![agent.id, agent.name],
        )?;
    }
    Ok(())
}

fn import_conversations(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    for conversation in &snapshot.conversations {
        connection.execute(
            "INSERT INTO conversations
                (id, title, icon, created_at, updated_at, last_message_at, project_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                icon = excluded.icon,
                updated_at = excluded.updated_at,
                last_message_at = excluded.last_message_at,
                project_id = excluded.project_id",
            params![
                conversation.id,
                conversation.title,
                conversation.icon,
                conversation.created_at,
                conversation.updated_at,
                conversation.last_message_at,
                snapshot.project.id
            ],
        )?;
    }
    for participant in &snapshot.participants {
        connection.execute(
            "INSERT INTO conversation_participants
                (conversation_id, participant_type, participant_id, joined_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(conversation_id, participant_type, participant_id) DO NOTHING",
            params![
                participant.conversation_id,
                participant.participant_type,
                participant.participant_id,
                participant.joined_at
            ],
        )?;
    }
    Ok(())
}

fn import_tasks(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    for task in &snapshot.tasks {
        let default_thread_id = task
            .default_thread_id
            .as_deref()
            .unwrap_or(task.id.as_str());
        connection.execute(
            "INSERT INTO tasks
                (id, title, description, status, priority, agent_id, parent_task_id,
                 conversation_id, project_id, created_at, updated_at, completed_at,
                 task_type, hidden, provenance, blocks_parent, start_after, backlog, position,
                 default_thread_id, stage)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                description = excluded.description,
                status = excluded.status,
                priority = excluded.priority,
                agent_id = excluded.agent_id,
                conversation_id = excluded.conversation_id,
                project_id = excluded.project_id,
                updated_at = excluded.updated_at,
                completed_at = excluded.completed_at,
                task_type = excluded.task_type,
                hidden = excluded.hidden,
                provenance = excluded.provenance,
                blocks_parent = excluded.blocks_parent,
                start_after = excluded.start_after,
                backlog = excluded.backlog,
                position = excluded.position,
                default_thread_id = COALESCE(excluded.default_thread_id, tasks.default_thread_id),
                stage = excluded.stage",
            params![
                task.id,
                task.title,
                task.description,
                task.status,
                task.priority,
                task.agent_id,
                task.conversation_id,
                snapshot.project.id,
                task.created_at,
                task.updated_at,
                task.completed_at,
                task.task_type,
                task.hidden,
                task.provenance,
                task.blocks_parent,
                crate::tasks::planning::normalize_start_after(task.start_after.as_deref())?,
                task.backlog,
                task.position,
                default_thread_id,
                task.stage
            ],
        )?;
        // Ensure a default thread exists even when importing a legacy snapshot
        // that predates Task Threads, and refresh its assignment/status when
        // the legacy snapshot carries no explicit thread rows.
        let default_status = if task.status == "pending" {
            "idle"
        } else {
            task.status.as_str()
        };
        if task.threads.is_empty() {
            connection.execute(
                "INSERT INTO task_threads
                    (id, task_id, title, kind, agent_id, status, sort_order,
                     created_at, updated_at, completed_at)
                 VALUES (?1, ?2, 'Main', 'main', ?3, ?4, 0, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                    agent_id = excluded.agent_id,
                    status = excluded.status,
                    updated_at = excluded.updated_at,
                    completed_at = excluded.completed_at
                 WHERE task_threads.task_id = excluded.task_id",
                params![
                    default_thread_id,
                    task.id,
                    task.agent_id,
                    default_status,
                    task.created_at,
                    task.updated_at,
                    task.completed_at
                ],
            )?;
        } else {
            connection.execute(
                "INSERT OR IGNORE INTO task_threads
                    (id, task_id, title, kind, agent_id, status, sort_order,
                     created_at, updated_at, completed_at)
                 VALUES (?1, ?2, 'Main', 'main', ?3, ?4, 0, ?5, ?6, ?7)",
                params![
                    default_thread_id,
                    task.id,
                    task.agent_id,
                    default_status,
                    task.created_at,
                    task.updated_at,
                    task.completed_at
                ],
            )?;
        }
        for thread in &task.threads {
            let session_config_json = thread
                .session_config
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let context_json = thread
                .session_mode
                .as_deref()
                .map(|mode| serde_json::json!({ "session_mode": mode }).to_string());
            connection.execute(
                "INSERT INTO task_threads
                    (id, task_id, title, kind, agent_id, status, fork_source_thread_id,
                     session_config, context, sort_order, created_at, updated_at, completed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                    title = excluded.title,
                    kind = excluded.kind,
                    agent_id = excluded.agent_id,
                    status = excluded.status,
                    session_config = COALESCE(excluded.session_config, task_threads.session_config),
                    context = CASE
                        WHEN excluded.context IS NOT NULL THEN json_set(
                            CASE
                                WHEN json_valid(task_threads.context)
                                     AND json_type(task_threads.context) = 'object'
                                    THEN task_threads.context
                                ELSE '{}'
                            END,
                            '$.session_mode',
                            json_extract(excluded.context, '$.session_mode')
                        )
                        ELSE task_threads.context
                    END,
                    sort_order = excluded.sort_order,
                    updated_at = excluded.updated_at,
                    completed_at = excluded.completed_at
                 WHERE task_threads.task_id = excluded.task_id",
                params![
                    thread.id,
                    task.id,
                    thread.title,
                    thread.kind,
                    thread.agent_id,
                    thread.status,
                    session_config_json,
                    context_json,
                    thread.sort_order,
                    thread.created_at,
                    thread.updated_at,
                    thread.completed_at
                ],
            )?;
        }
        for thread in &task.threads {
            connection.execute(
                "UPDATE task_threads SET fork_source_thread_id = ?1 WHERE id = ?2 AND task_id = ?3",
                params![thread.fork_source_thread_id, thread.id, task.id],
            )?;
        }
    }
    for task in &snapshot.tasks {
        connection.execute(
            "UPDATE tasks SET parent_task_id = ?1 WHERE id = ?2",
            params![task.parent_task_id, task.id],
        )?;
    }
    for dependency in &snapshot.task_dependencies {
        connection.execute(
            "INSERT OR IGNORE INTO task_dependencies (task_id, depends_on_id)
             VALUES (?1, ?2)",
            params![dependency.task_id, dependency.depends_on_id],
        )?;
    }
    Ok(())
}

fn validate_merged_task_graph(connection: &Connection, project_id: &str) -> Result<()> {
    let tasks = query_records(
        connection,
        "SELECT id, parent_task_id FROM tasks WHERE project_id = ?1",
        [project_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    )?;
    let task_ids = tasks
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<std::collections::HashSet<_>>();
    if tasks
        .iter()
        .filter_map(|(_, parent)| parent.as_ref())
        .any(|parent| !task_ids.contains(parent))
    {
        return Err(Error::Sync(
            "merged task parent graph crosses the Project boundary".into(),
        ));
    }
    validate_parent_cycles(
        "merged task",
        tasks.iter().map(|(id, parent)| (id, parent.as_ref())),
    )?;

    let dependencies = query_records(
        connection,
        "SELECT dependency.task_id, dependency.depends_on_id
         FROM task_dependencies dependency
         JOIN tasks task ON task.id = dependency.task_id
         JOIN tasks prerequisite ON prerequisite.id = dependency.depends_on_id
         WHERE task.project_id = ?1 OR prerequisite.project_id = ?1",
        [project_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    if dependencies
        .iter()
        .any(|(task, dependency)| !task_ids.contains(task) || !task_ids.contains(dependency))
    {
        return Err(Error::Sync(
            "merged task dependency graph crosses the Project boundary".into(),
        ));
    }
    validate_dependency_cycles(
        &task_ids,
        dependencies
            .iter()
            .map(|(task, dependency)| (task, dependency)),
    )
}

fn import_task_messages(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    let mut imported = Vec::with_capacity(snapshot.task_messages.len());
    let order = message_import_order(snapshot.task_messages.iter().map(|message| {
        (
            message.record_id.as_str(),
            message.parent_record_id.as_deref(),
            message.created_at.as_str(),
        )
    }))?;
    for index in order {
        let message = &snapshot.task_messages[index];
        struct ExistingTaskMessage {
            id: i64,
            task_id: String,
            thread_id: Option<String>,
            role: String,
            content: String,
            created_at: String,
            agent_id: Option<String>,
        }
        let existing: Option<ExistingTaskMessage> = connection
            .query_row(
                "SELECT message.id, message.task_id, message.thread_id, message.role,
                        message.content, message.timestamp, message.agent_id
                 FROM task_message_sync sync
                 JOIN task_messages message ON message.id = sync.message_id
                 WHERE sync.record_id = ?1",
                [&message.record_id],
                |row| {
                    Ok(ExistingTaskMessage {
                        id: row.get(0)?,
                        task_id: row.get(1)?,
                        thread_id: row.get(2)?,
                        role: row.get(3)?,
                        content: row.get(4)?,
                        created_at: row.get(5)?,
                        agent_id: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let already_existed = existing.is_some();
        let message_id = if let Some(ExistingTaskMessage {
            id,
            task_id,
            thread_id,
            role,
            content,
            created_at,
            agent_id,
        }) = existing
        {
            if task_id != message.task_id
                || role != message.role
                || content != message.content
                || created_at != message.created_at
                || agent_id
                    .as_ref()
                    .zip(message.agent_id.as_ref())
                    .is_some_and(|(local, incoming)| local != incoming)
                || thread_id
                    .as_ref()
                    .zip(message.thread_id.as_ref())
                    .is_some_and(|(local, incoming)| local != incoming)
            {
                return Err(Error::Sync(format!(
                    "immutable task message record '{}' differs from the local copy",
                    message.record_id
                )));
            }
            // Older stores omitted authors and threads. Enrich unknown local
            // values, but never erase a known value when fetching a legacy record.
            if agent_id.is_none() && message.agent_id.is_some() {
                connection.execute(
                    "UPDATE task_messages SET agent_id = ?1 WHERE id = ?2",
                    params![message.agent_id, id],
                )?;
            }
            if thread_id.is_none() && message.thread_id.is_some() {
                connection.execute(
                    "UPDATE task_messages SET thread_id = ?1 WHERE id = ?2",
                    params![message.thread_id, id],
                )?;
            }
            id
        } else {
            connection.execute(
                "INSERT INTO task_messages (task_id, thread_id, role, content, timestamp, agent_id)
                 VALUES (?1, COALESCE(?2, (SELECT default_thread_id FROM tasks WHERE id = ?1), ?1), ?3, ?4, ?5, ?6)",
                params![
                    message.task_id,
                    message.thread_id,
                    message.role,
                    message.content,
                    message.created_at,
                    message.agent_id
                ],
            )?;
            connection.last_insert_rowid()
        };
        connection.execute(
            "INSERT OR IGNORE INTO task_message_sync (record_id, message_id, parent_record_id)
             VALUES (?1, ?2, NULL)",
            params![message.record_id, message_id],
        )?;
        imported.push((
            &message.record_id,
            &message.parent_record_id,
            already_existed,
        ));
    }
    for (record_id, parent_record_id, already_existed) in imported {
        let existing_parent: Option<String> = connection.query_row(
            "SELECT parent_record_id FROM task_message_sync WHERE record_id = ?1",
            [record_id],
            |row| row.get(0),
        )?;
        if already_existed && existing_parent.as_ref() != parent_record_id.as_ref() {
            return Err(Error::Sync(format!(
                "immutable task message record '{record_id}' has a different parent"
            )));
        }
        connection.execute(
            "UPDATE task_message_sync SET parent_record_id = ?1 WHERE record_id = ?2",
            params![parent_record_id, record_id],
        )?;
    }
    Ok(())
}

fn import_workflows(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    for workflow in &snapshot.workflows {
        let previous_yaml: Option<String> = connection
            .query_row(
                "SELECT yaml_content FROM workflows WHERE id = ?1",
                [&workflow.id],
                |row| row.get(0),
            )
            .optional()?;
        let schedule_changed = previous_yaml
            .as_deref()
            .map(|yaml| -> Result<bool> {
                Ok(WorkflowDefinition::parse(yaml)?.schedule
                    != WorkflowDefinition::parse(&workflow.yaml_content)?.schedule)
            })
            .transpose()?
            .unwrap_or(false);
        connection.execute(
            "INSERT INTO workflows
                (id, name, description, yaml_content, enabled, version, created_at, updated_at, project_id)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                yaml_content = excluded.yaml_content,
                version = excluded.version,
                updated_at = excluded.updated_at,
                revision = workflows.revision + 1,
                last_triggered_at = CASE WHEN ?9 THEN NULL ELSE workflows.last_triggered_at END,
                trigger_error = CASE WHEN ?9 THEN NULL ELSE workflows.trigger_error END
             WHERE workflows.name IS NOT excluded.name
                OR workflows.description IS NOT excluded.description
                OR workflows.yaml_content IS NOT excluded.yaml_content
                OR workflows.version IS NOT excluded.version
                OR workflows.updated_at IS NOT excluded.updated_at",
            params![
                workflow.id,
                workflow.name,
                workflow.description,
                workflow.yaml_content,
                workflow.version,
                workflow.created_at,
                workflow.updated_at,
                workflow.project_owned.then_some(snapshot.project.id.as_str()),
                schedule_changed
            ],
        )?;
        connection.execute(
            "INSERT OR IGNORE INTO project_workflows (project_id, workflow_id)
             VALUES (?1, ?2)",
            params![snapshot.project.id, workflow.id],
        )?;
    }
    Ok(())
}

fn import_memory(connection: &Connection, snapshot: &PortableSnapshot) -> Result<()> {
    for note in &snapshot.memory_notes {
        let search_key = task_search_key(&format!(
            "{}\n{}\n{}\n{}",
            note.title,
            note.summary,
            note.body,
            note.tags.join(" ")
        ));
        connection.execute(
            "INSERT INTO project_memory_notes
                (id, project_id, title, body, summary, note_type, state, source_task_id,
                 source_attempt_id, created_by, pinned, search_key, created_at, updated_at,
                 last_accessed_at, access_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, ?13, 0)
             ON CONFLICT(id) DO UPDATE SET
                project_id = excluded.project_id,
                title = excluded.title,
                body = excluded.body,
                summary = excluded.summary,
                note_type = excluded.note_type,
                state = excluded.state,
                source_task_id = excluded.source_task_id,
                created_by = excluded.created_by,
                pinned = excluded.pinned,
                search_key = excluded.search_key,
                updated_at = excluded.updated_at",
            params![
                note.id,
                snapshot.project.id,
                note.title,
                note.body,
                note.summary,
                note.note_type,
                note.state,
                note.source_task_id,
                note.created_by,
                note.pinned,
                search_key,
                note.created_at,
                note.updated_at
            ],
        )?;
        connection.execute(
            "DELETE FROM project_memory_tags WHERE note_id = ?1",
            [&note.id],
        )?;
        for tag in &note.tags {
            connection.execute(
                "INSERT INTO project_memory_tags (note_id, tag, tag_key) VALUES (?1, ?2, ?3)",
                params![note.id, tag, task_search_key(tag)],
            )?;
        }
        connection.execute(
            "DELETE FROM project_memory_embeddings WHERE note_id = ?1",
            [&note.id],
        )?;
        if note.state != "archived" {
            let embedding = simple_embedding(&search_key);
            connection.execute(
                "INSERT INTO project_memory_embeddings (note_id, embedding, project_id)
                 VALUES (?1, ?2, ?3)",
                params![note.id, embedding.as_bytes(), snapshot.project.id],
            )?;
        }
    }
    for link in &snapshot.memory_links {
        connection.execute(
            "INSERT INTO project_memory_links
                (from_note_id, to_note_id, link_type, strength, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(from_note_id, to_note_id, link_type) DO UPDATE SET
                strength = excluded.strength",
            params![
                link.from_note_id,
                link.to_note_id,
                link.link_type,
                link.strength,
                link.created_at
            ],
        )?;
    }
    Ok(())
}

fn import_conversation_messages(
    connection: &Connection,
    snapshot: &PortableSnapshot,
) -> Result<Vec<String>> {
    struct ExistingMessage {
        id: i64,
        conversation_id: String,
        sender_type: String,
        sender_id: String,
        sender_name: Option<String>,
        content: String,
        message_type: String,
        metadata: String,
        created_at: String,
        deleted_at: Option<String>,
    }

    let mut imported = Vec::with_capacity(snapshot.conversation_messages.len());
    let mut interrupted_turn_ids = BTreeSet::new();
    let order = message_import_order(snapshot.conversation_messages.iter().map(|message| {
        (
            message.record_id.as_str(),
            message.parent_record_id.as_deref(),
            message.created_at.as_str(),
        )
    }))?;
    for index in order {
        let message = &snapshot.conversation_messages[index];
        let (message_metadata, remote_deleted_at) =
            conversation_message_metadata(&message.metadata)?;
        let existing: Option<ExistingMessage> = connection
            .query_row(
                "SELECT message.id, message.conversation_id, message.sender_type,
                        message.sender_id, message.sender_name, message.content,
                        message.message_type, message.metadata, message.created_at,
                        message.deleted_at
                 FROM conversation_message_sync sync
                 JOIN conversation_messages message ON message.id = sync.message_id
                 WHERE sync.record_id = ?1",
                [&message.record_id],
                |row| {
                    Ok(ExistingMessage {
                        id: row.get(0)?,
                        conversation_id: row.get(1)?,
                        sender_type: row.get(2)?,
                        sender_id: row.get(3)?,
                        sender_name: row.get(4)?,
                        content: row.get(5)?,
                        message_type: row.get(6)?,
                        metadata: row.get(7)?,
                        created_at: row.get(8)?,
                        deleted_at: row.get(9)?,
                    })
                },
            )
            .optional()?;
        let already_existed = existing.is_some();
        let (message_id, deleted_at, became_deleted) = if let Some(existing) = existing {
            if existing.conversation_id != message.conversation_id
                || existing.sender_type != message.sender_type
                || existing.sender_id != message.sender_id
                || existing.sender_name != message.sender_name
                || existing.content != message.content
                || existing.message_type != message.message_type
                || parse_json(existing.metadata, "Conversation message metadata")?
                    != message_metadata
                || existing.created_at != message.created_at
            {
                return Err(Error::Sync(format!(
                    "immutable Conversation message record '{}' differs from the local copy",
                    message.record_id
                )));
            }
            // The message body and identity are immutable, but this relationship
            // is intentionally mutable: deleting a task clears it via the local
            // foreign key and that cleared association must synchronize.
            let was_deleted = existing.deleted_at.is_some();
            let deleted_at = match (existing.deleted_at, remote_deleted_at.clone()) {
                (Some(local), Some(remote)) => Some(local.max(remote)),
                (Some(local), None) => Some(local),
                (None, remote) => remote,
            };
            connection.execute(
                "UPDATE conversation_messages
                 SET linked_task_id = ?1, deleted_at = ?2,
                     processed = CASE WHEN ?2 IS NULL THEN processed ELSE 1 END
                 WHERE id = ?3",
                params![message.linked_task_id, deleted_at, existing.id],
            )?;
            let became_deleted = !was_deleted && deleted_at.is_some();
            (existing.id, deleted_at, became_deleted)
        } else {
            let metadata = serde_json::to_string(&message_metadata).map_err(|error| {
                Error::Sync(format!(
                    "failed to serialize Conversation message metadata: {error}"
                ))
            })?;
            connection.execute(
                "INSERT INTO conversation_messages
                    (conversation_id, sender_type, sender_id, sender_name, content,
                     message_type, linked_task_id, metadata, created_at, processed, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10)",
                params![
                    message.conversation_id,
                    message.sender_type,
                    message.sender_id,
                    message.sender_name,
                    message.content,
                    message.message_type,
                    message.linked_task_id,
                    metadata,
                    message.created_at,
                    remote_deleted_at
                ],
            )?;
            (connection.last_insert_rowid(), remote_deleted_at, false)
        };
        connection.execute(
            "INSERT OR IGNORE INTO conversation_message_sync
                (record_id, message_id, parent_record_id)
             VALUES (?1, ?2, NULL)",
            params![message.record_id, message_id],
        )?;
        if deleted_at.is_some() {
            // A tombstone imported before its message ever existed locally has
            // nothing to evict from dashboard history. Remove the ordinary
            // activity row created by the message insert trigger; existing
            // messages keep the durable deletion version emitted on update.
            if !already_existed {
                connection.execute(
                    "DELETE FROM dashboard_events WHERE event_id = 'conversation-message:' || ?1",
                    [message_id],
                )?;
            }
            if became_deleted {
                interrupted_turn_ids.extend(reconcile_message_deletion_turns(
                    connection,
                    &message.conversation_id,
                    message_id,
                )?);
            }
            connection.execute(
                "DELETE FROM conversation_message_attachments WHERE message_id = ?1",
                [message_id],
            )?;
            connection.execute(
                "DELETE FROM message_visualizations WHERE conversation_message_id = ?1",
                [message_id],
            )?;
        }
        imported.push((
            &message.record_id,
            &message.parent_record_id,
            already_existed,
        ));
    }
    for (record_id, parent_record_id, already_existed) in imported {
        let existing_parent: Option<String> = connection.query_row(
            "SELECT parent_record_id FROM conversation_message_sync WHERE record_id = ?1",
            [record_id],
            |row| row.get(0),
        )?;
        if already_existed && existing_parent.as_ref() != parent_record_id.as_ref() {
            return Err(Error::Sync(format!(
                "immutable Conversation message record '{record_id}' has a different parent"
            )));
        }
        connection.execute(
            "UPDATE conversation_message_sync SET parent_record_id = ?1 WHERE record_id = ?2",
            params![parent_record_id, record_id],
        )?;
    }
    for conversation in &snapshot.conversations {
        connection.execute(
            "UPDATE conversations
             SET last_message_at = (
                 SELECT created_at FROM conversation_messages
                 WHERE conversation_id = ?1 AND deleted_at IS NULL
                 ORDER BY julianday(created_at) DESC, id DESC
                 LIMIT 1
             )
             WHERE id = ?1",
            [&conversation.id],
        )?;
    }
    Ok(interrupted_turn_ids.into_iter().collect())
}

fn conversation_message_metadata(metadata: &Value) -> Result<(Value, Option<String>)> {
    let mut metadata = metadata.clone();
    let object = metadata
        .as_object_mut()
        .ok_or_else(|| Error::Sync("Conversation message metadata must be an object".into()))?;
    let deleted_at = object
        .remove(CONVERSATION_MESSAGE_DELETED_AT_KEY)
        .map(|value| {
            value.as_str().map(str::to_owned).ok_or_else(|| {
                Error::Sync("Conversation message deletion marker must be a timestamp".into())
            })
        })
        .transpose()?;
    Ok((metadata, deleted_at))
}

fn message_import_order<'a>(
    records: impl Iterator<Item = (&'a str, Option<&'a str>, &'a str)>,
) -> Result<Vec<usize>> {
    let records = records.collect::<Vec<_>>();
    let by_id = records
        .iter()
        .enumerate()
        .map(|(index, (id, _, _))| (*id, index))
        .collect::<HashMap<_, _>>();
    let mut children = HashMap::<&str, Vec<usize>>::new();
    let mut unmet = vec![0_u8; records.len()];
    for (index, (_, parent, _)) in records.iter().enumerate() {
        if let Some(parent) = parent {
            if !by_id.contains_key(parent) {
                return Err(Error::Sync(
                    "message record references an unknown parent".into(),
                ));
            }
            unmet[index] = 1;
            children.entry(parent).or_default().push(index);
        }
    }
    let mut ready = records
        .iter()
        .enumerate()
        .filter_map(|(index, (id, _, created_at))| {
            (unmet[index] == 0).then_some((*created_at, *id, index))
        })
        .collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(records.len());
    while let Some(entry) = ready.pop_first() {
        let (_, id, index) = entry;
        ordered.push(index);
        for child in children.get(id).into_iter().flatten() {
            unmet[*child] = 0;
            let (child_id, _, created_at) = records[*child];
            ready.insert((created_at, child_id, *child));
        }
    }
    if ordered.len() != records.len() {
        return Err(Error::Sync("message parent graph contains a cycle".into()));
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::NativeRunnerConfig;

    fn insert_project_data(db: &Database) {
        db.with_conn(|connection| {
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ('project-one', 'Project One')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO agents (id, name, backend, config, project_id)
                     VALUES ('atlas', 'Atlas', 'codex', '{}', 'project-one')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO conversations (id, title, project_id)
                     VALUES ('conversation-one', 'Design', 'project-one')",
                    [],
                )
                .unwrap();
            connection
                .execute_batch(
                    "INSERT INTO tasks (id, title, agent_id, project_id)
                     VALUES ('task-one', 'Build it', 'atlas', 'project-one');
                     INSERT INTO task_messages (task_id, role, content, timestamp)
                     VALUES ('task-one', 'user', 'start', '2026-01-01 00:00:00'),
                            ('task-one', 'assistant', 'done', '2026-01-01 00:00:01');
                     UPDATE task_messages SET agent_id = 'atlas' WHERE role = 'assistant';",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO conversation_messages
                        (conversation_id, sender_type, sender_id, content, created_at)
                     VALUES ('conversation-one', 'user', 'local-user', 'one', '2026-01-01 00:00:00'),
                            ('conversation-one', 'agent', 'atlas', 'two', '2026-01-01 00:00:01')",
                    [],
                )
                .unwrap();
        });
    }

    fn manifest() -> ProjectSyncManifest {
        ProjectSyncManifest::new(
            "project-one",
            "git@example.test:data.git",
            "main",
            "projects/project-one",
        )
        .unwrap()
    }

    #[test]
    fn task_planning_survives_portable_project_import() {
        let source = Database::open_memory().unwrap();
        insert_project_data(&source);
        source.with_conn(|conn| conn.execute("UPDATE tasks SET start_after='2100-01-01T00:00:00Z', backlog=1, position=17 WHERE id='task-one'", [])).unwrap();
        let mut config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let snapshot = export_snapshot(&source, &config, &manifest()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("xpressclaw.yaml");
        config.save(&path).unwrap();
        let target = std::sync::Arc::new(Database::open_memory().unwrap());
        import_snapshot(&target, &mut config, &path, directory.path(), &snapshot).unwrap();
        let task = crate::tasks::board::TaskBoard::new(target.clone())
            .get("task-one")
            .unwrap();
        assert_eq!(
            task.start_after.as_deref(),
            Some("2100-01-01T00:00:00.000Z")
        );
        assert!(task.backlog);
        assert_eq!(task.position, 17.0);
        let queue = crate::tasks::queue::TaskQueue::new(target);
        queue.enqueue(&task.id, "atlas").unwrap();
        assert!(queue.claim_next().unwrap().is_none());
        assert!(queue
            .claim_at(None, "2101-01-01T00:00:00Z".parse().unwrap())
            .unwrap()
            .is_none());
    }

    #[test]
    fn export_assigns_stable_parented_message_records() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                llm: Some(AgentLlmConfig {
                    provider: Some("openai".into()),
                    model: Some("gpt-test".into()),
                    api_key: Some("must-stay-local".into()),
                    base_url: Some("https://local.invalid".into()),
                }),
                runner: NativeRunnerConfig {
                    workspace: Some("/private/workspace".into()),
                    environment: HashMap::from([("SECRET".into(), "local".into())]),
                    ..NativeRunnerConfig::default()
                },
                ..AgentConfig::default()
            }],
            ..Config::default()
        };

        let first = export_snapshot(&db, &config, &manifest()).unwrap();
        let second = export_snapshot(&db, &config, &manifest()).unwrap();
        assert_eq!(first.digest().unwrap(), second.digest().unwrap());
        assert_eq!(first.conversation_messages.len(), 2);
        assert_eq!(
            first.conversation_messages[1].parent_record_id.as_ref(),
            Some(&first.conversation_messages[0].record_id)
        );
        assert_eq!(first.task_messages.len(), 2);
        assert_eq!(
            first.task_messages[1].parent_record_id.as_ref(),
            Some(&first.task_messages[0].record_id)
        );
        let serialized = serde_yaml::to_string(&first).unwrap();
        assert!(!serialized.contains("must-stay-local"));
        assert!(!serialized.contains("/private/workspace"));
        assert!(!serialized.contains("SECRET"));
    }

    #[test]
    fn task_message_authors_survive_sync_and_legacy_records() {
        let source = Database::open_memory().unwrap();
        insert_project_data(&source);
        let source_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut snapshot = export_snapshot(&source, &source_config, &manifest()).unwrap();
        assert_eq!(snapshot.task_messages[1].agent_id.as_deref(), Some("atlas"));
        let mut other = snapshot.agents[0].clone();
        other.id = "other".into();
        other.name = "Other".into();
        snapshot.agents.push(other);
        snapshot.tasks[0].agent_id = Some("other".into());
        let mut legacy_json = serde_json::to_value(&snapshot).unwrap();
        for message in legacy_json["task_messages"].as_array_mut().unwrap() {
            message.as_object_mut().unwrap().remove("agent_id");
        }
        let legacy: PortableSnapshot = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy.task_messages[1].agent_id.is_none());

        for legacy_first in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("xpressclaw.yaml");
            let target = std::sync::Arc::new(Database::open_memory().unwrap());
            let mut config = Config::default();
            let mut import = |snapshot: &PortableSnapshot| {
                import_snapshot(&target, &mut config, &path, directory.path(), snapshot)
            };
            import(if legacy_first { &legacy } else { &snapshot }).unwrap();
            import(&snapshot).unwrap();
            import(&legacy).unwrap();
            let messages = crate::tasks::conversation::TaskConversation::new(target.clone())
                .get_messages("task-one")
                .unwrap();
            assert!(messages[0].agent_id.is_none());
            assert_eq!(messages[1].agent_id.as_deref(), Some("atlas"));
            let mut changed_author = snapshot.clone();
            changed_author.task_messages[1].agent_id = Some("other".into());
            assert!(import(&changed_author)
                .unwrap_err()
                .to_string()
                .contains("immutable task message"));
        }
        let mut invalid = snapshot.clone();
        invalid.task_messages[1].agent_id = Some("outside-project".into());
        assert!(invalid.validate_for_sync("project-one").is_err());
        invalid = snapshot;
        invalid.task_messages[0].agent_id = Some("atlas".into());
        assert!(invalid.validate_for_sync("project-one").is_err());

        source
            .with_conn(|conn| {
                conn.execute("UPDATE agents SET project_id = NULL WHERE id = 'atlas'", [])
            })
            .unwrap();
        let exported = export_snapshot(&source, &source_config, &manifest()).unwrap();
        assert!(exported.task_messages[1].agent_id.is_none());
    }

    #[test]
    fn sync_omits_ephemeral_plan_rows_without_duplicate_recreation() {
        let source = std::sync::Arc::new(Database::open_memory().unwrap());
        insert_project_data(&source);
        let source_board = crate::tasks::board::TaskBoard::new(source.clone());
        let plan_rows = source_board
            .sync_reported_subtasks(
                "task-one",
                "attempt-one",
                &[
                    crate::tasks::board::ReportedSubtask {
                        title: "Inspect the current change".into(),
                        status: crate::tasks::board::TaskStatus::Completed,
                    },
                    crate::tasks::board::ReportedSubtask {
                        title: "Address future review feedback".into(),
                        status: crate::tasks::board::TaskStatus::InProgress,
                    },
                ],
            )
            .unwrap();
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };

        let snapshot = export_snapshot(&source, &config, &manifest()).unwrap();
        assert!(snapshot
            .tasks
            .iter()
            .all(|task| task.provenance != "native_plan"));
        assert_eq!(plan_rows.len(), 2);

        let target = std::sync::Arc::new(Database::open_memory().unwrap());
        target
            .with_conn(|connection| {
                let transaction = connection.unchecked_transaction()?;
                import_transaction(&transaction, &snapshot, false)?;
                transaction.commit()?;
                Ok::<_, Error>(())
            })
            .unwrap();
        let target_board = crate::tasks::board::TaskBoard::new(target);
        assert!(target_board.list_subtasks("task-one").unwrap().is_empty());

        let first = target_board
            .sync_reported_subtasks(
                "task-one",
                "attempt-two",
                &[crate::tasks::board::ReportedSubtask {
                    title: "Implement the current revision".into(),
                    status: crate::tasks::board::TaskStatus::InProgress,
                }],
            )
            .unwrap();
        let first_id = first
            .iter()
            .find(|task| task.provenance == "native_plan")
            .unwrap()
            .id
            .clone();
        let second = target_board
            .sync_reported_subtasks(
                "task-one",
                "attempt-two",
                &[crate::tasks::board::ReportedSubtask {
                    title: "Implement the current revision".into(),
                    status: crate::tasks::board::TaskStatus::Completed,
                }],
            )
            .unwrap();
        let plan_rows = second
            .iter()
            .filter(|task| task.provenance == "native_plan")
            .collect::<Vec<_>>();
        assert_eq!(plan_rows.len(), 1);
        assert_eq!(plan_rows[0].id, first_id);
        assert_eq!(
            plan_rows[0]
                .context
                .as_ref()
                .and_then(|context| context.get("attempt_id"))
                .and_then(Value::as_str),
            Some("attempt-two")
        );
    }

    #[test]
    fn fetch_merge_preserves_local_agent_secrets_and_paths() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let mut source_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                llm: Some(AgentLlmConfig {
                    provider: Some("openai".into()),
                    model: Some("shared-model".into()),
                    api_key: None,
                    base_url: None,
                }),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let snapshot = export_snapshot(&db, &source_config, &manifest()).unwrap();
        source_config.agents[0].llm.as_mut().unwrap().api_key = Some("local-key".into());
        source_config.agents[0].runner.workspace = Some("/local/path".into());
        source_config.save(&config_path).unwrap();

        import_snapshot(
            &db,
            &mut source_config,
            &config_path,
            directory.path(),
            &snapshot,
        )
        .unwrap();
        let merged = &source_config.agents[0];
        assert_eq!(
            merged.llm.as_ref().unwrap().api_key.as_deref(),
            Some("local-key")
        );
        assert_eq!(merged.runner.workspace.as_deref(), Some("/local/path"));
        assert_eq!(
            merged.llm.as_ref().unwrap().model.as_deref(),
            Some("shared-model")
        );
    }

    #[test]
    fn fetch_disables_subscription_auth_for_new_agents() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let source_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let snapshot = export_snapshot(&db, &source_config, &manifest()).unwrap();
        let mut target_config = Config {
            agents: Vec::new(),
            ..Config::default()
        };
        target_config.save(&config_path).unwrap();

        import_snapshot(
            &db,
            &mut target_config,
            &config_path,
            directory.path(),
            &snapshot,
        )
        .unwrap();

        assert_eq!(target_config.agents.len(), 1);
        assert!(!target_config.agents[0].runner.subscription_auth);
        let saved = Config::load(&config_path).unwrap();
        assert!(!saved.agents[0].runner.subscription_auth);
    }

    #[test]
    fn synchronized_agents_require_local_mcp_selection() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let source_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                runner: NativeRunnerConfig {
                    mcp_servers: vec!["source-private".into()],
                    ..NativeRunnerConfig::default()
                },
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let mut snapshot = export_snapshot(&db, &source_config, &manifest()).unwrap();
        assert!(snapshot.agents[0].settings.runner.mcp_servers.is_empty());
        snapshot.agents[0].settings.runner.mcp_servers = vec!["remote-selector".into()];

        let mut fresh_config = Config {
            agents: Vec::new(),
            ..Config::default()
        };
        merge_agent_config(&mut fresh_config, &snapshot, directory.path()).unwrap();
        assert!(fresh_config.agents[0].runner.mcp_servers.is_empty());

        let mut existing_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                runner: NativeRunnerConfig {
                    mcp_servers: vec!["locally-approved".into()],
                    ..NativeRunnerConfig::default()
                },
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        merge_agent_config(&mut existing_config, &snapshot, directory.path()).unwrap();
        assert_eq!(
            existing_config.agents[0].runner.mcp_servers,
            ["locally-approved"]
        );
    }

    #[test]
    fn fetch_does_not_persist_environment_only_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let file_config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                llm: Some(AgentLlmConfig {
                    provider: Some("openai".into()),
                    model: Some("shared-model".into()),
                    api_key: None,
                    base_url: None,
                }),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        file_config.save(&config_path).unwrap();
        let snapshot = export_snapshot(&db, &file_config, &manifest()).unwrap();
        let mut runtime_config = file_config;
        runtime_config.agents[0].llm.as_mut().unwrap().api_key =
            Some("environment-only-key".into());

        import_snapshot(
            &db,
            &mut runtime_config,
            &config_path,
            directory.path(),
            &snapshot,
        )
        .unwrap();

        let saved = Config::load(&config_path).unwrap();
        assert!(saved.agents[0].llm.as_ref().unwrap().api_key.is_none());
        assert!(runtime_config.agents[0]
            .llm
            .as_ref()
            .unwrap()
            .api_key
            .is_none());
    }

    #[test]
    fn import_rebuilds_local_project_memory_embeddings() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        db.with_conn(|connection| {
            connection
                .execute(
                    "INSERT INTO project_memory_notes
                        (id, project_id, title, body, summary, note_type, state,
                         created_by, pinned, search_key)
                     VALUES ('note-one', 'project-one', 'Decision', 'Use Git',
                             'Git store', 'decision', 'evergreen', 'user', 1, 'git')",
                    [],
                )
                .unwrap();
        });
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        config.save(&config_path).unwrap();
        let snapshot = export_snapshot(&db, &config, &manifest()).unwrap();

        let mut loaded = Config::load(&config_path).unwrap();
        import_snapshot(&db, &mut loaded, &config_path, directory.path(), &snapshot).unwrap();
        let embeddings: i64 = db
            .with_conn(|connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM project_memory_embeddings WHERE note_id = 'note-one'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(embeddings, 1);
    }

    #[test]
    fn import_rejects_a_conflicting_unassociated_workflow() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let mut snapshot = export_snapshot(&db, &config, &manifest()).unwrap();
        snapshot.workflows.push(PortableWorkflow {
            id: "workflow-one".into(),
            project_owned: false,
            name: "shared-name".into(),
            description: None,
            yaml_content: "remote definition".into(),
            version: 1,
            created_at: "2026-01-01 00:00:00".into(),
            updated_at: "2026-01-01 00:00:00".into(),
        });
        db.with_conn(|connection| {
            connection
                .execute(
                    "INSERT INTO workflows
                        (id, name, yaml_content, enabled, version)
                     VALUES ('workflow-one', 'shared-name', 'local definition', 0, 1)",
                    [],
                )
                .unwrap();
            let error = validate_local_scopes(connection, &snapshot).unwrap_err();
            assert!(error.to_string().contains("outside this Project"));
        });
    }

    #[test]
    fn imported_message_order_keeps_parents_before_children() {
        let records = [
            ("a-child", Some("z-parent"), "2026-01-01 00:00:00"),
            ("z-parent", None, "2026-01-01 00:00:01"),
        ];
        let order = message_import_order(records.into_iter()).unwrap();
        assert_eq!(order, vec![1, 0]);
    }

    #[test]
    fn imported_conversation_message_tombstones_cannot_be_revived() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        config.save(&config_path).unwrap();
        let stale = export_snapshot(&db, &config, &manifest()).unwrap();
        let mut deleted = stale.clone();
        deleted.conversation_messages[0]
            .metadata
            .as_object_mut()
            .unwrap()
            .insert(
                CONVERSATION_MESSAGE_DELETED_AT_KEY.into(),
                Value::String("2026-01-02 00:00:00".into()),
            );

        let mut loaded = Config::load(&config_path).unwrap();
        import_snapshot(&db, &mut loaded, &config_path, directory.path(), &deleted).unwrap();
        db.with_conn(|connection| {
            connection.execute(
                "INSERT INTO conversation_agent_sessions
                    (conversation_id, agent_id, native_session_id)
                 VALUES ('conversation-one', 'atlas', 'new-session')",
                [],
            )
        })
        .unwrap();
        import_snapshot(&db, &mut loaded, &config_path, directory.path(), &deleted).unwrap();
        import_snapshot(&db, &mut loaded, &config_path, directory.path(), &stale).unwrap();

        let native_session_id = db
            .with_conn(|connection| {
                connection.query_row(
                    "SELECT native_session_id FROM conversation_agent_sessions
                     WHERE conversation_id = 'conversation-one' AND agent_id = 'atlas'",
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .unwrap();
        assert_eq!(native_session_id.as_deref(), Some("new-session"));
        let visible = crate::conversations::ConversationManager::new(std::sync::Arc::new(db))
            .get_messages("conversation-one", 20, None)
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].content, "two");

        let fresh_directory = tempfile::tempdir().unwrap();
        let fresh_config_path = fresh_directory.path().join("xpressclaw.yaml");
        let fresh_db = Database::open_memory().unwrap();
        let mut fresh_config = Config::default();
        fresh_config.save(&fresh_config_path).unwrap();
        import_snapshot(
            &fresh_db,
            &mut fresh_config,
            &fresh_config_path,
            fresh_directory.path(),
            &deleted,
        )
        .unwrap();
        let deleted_dashboard_events = fresh_db
            .with_conn(|connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM dashboard_events event
                     JOIN conversation_messages message
                       ON event.event_id = 'conversation-message:' || message.id
                     WHERE message.content = 'one'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .unwrap();
        assert_eq!(deleted_dashboard_events, 0);
    }

    #[test]
    fn imported_tombstones_report_running_conversation_turns() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let mut deleted = export_snapshot(&db, &config, &manifest()).unwrap();
        deleted.conversation_messages[0]
            .metadata
            .as_object_mut()
            .unwrap()
            .insert(
                CONVERSATION_MESSAGE_DELETED_AT_KEY.into(),
                Value::String("2026-01-02 00:00:00".into()),
            );

        db.with_conn(|connection| {
            connection.execute_batch(
                "INSERT INTO conversation_agent_sessions
                    (conversation_id, agent_id, native_session_id, status)
                 VALUES ('conversation-one', 'atlas', 'active-session', 'running');
                 INSERT INTO conversation_turns
                    (id, conversation_id, agent_id, trigger_message_id, status)
                 SELECT 'running-turn', 'conversation-one', 'atlas', id, 'running'
                 FROM conversation_messages WHERE content = 'one';",
            )
        })
        .unwrap();

        assert!(ensure_fetch_ready(&db, "project-one").is_ok());
        assert!(ensure_quiescent(&db, "project-one").is_err());
        assert!(export_snapshot_for_fetch(&db, &config, &manifest()).is_ok());
        let interrupted = db
            .with_conn(|connection| {
                let transaction = connection.unchecked_transaction()?;
                let interrupted = import_transaction(&transaction, &deleted, true)?;
                transaction.commit()?;
                Ok::<_, Error>(interrupted)
            })
            .unwrap();

        assert_eq!(interrupted, ["running-turn"]);
        let status = db
            .with_conn(|connection| {
                connection.query_row(
                    "SELECT status FROM conversation_turns WHERE id = 'running-turn'",
                    [],
                    |row| row.get::<_, String>(0),
                )
            })
            .unwrap();
        assert_eq!(status, "cancelled");
    }

    #[test]
    fn import_allows_a_conversation_message_task_link_to_be_cleared() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("xpressclaw.yaml");
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        db.with_conn(|connection| {
            connection
                .execute(
                    "UPDATE conversation_messages
                     SET linked_task_id = 'task-one'
                     WHERE content = 'one'",
                    [],
                )
                .unwrap();
        });
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        config.save(&config_path).unwrap();
        let mut snapshot = export_snapshot(&db, &config, &manifest()).unwrap();
        let message = snapshot
            .conversation_messages
            .iter_mut()
            .find(|message| message.content == "one")
            .unwrap();
        assert_eq!(message.linked_task_id.as_deref(), Some("task-one"));
        message.linked_task_id = None;

        let mut loaded = Config::load(&config_path).unwrap();
        import_snapshot(&db, &mut loaded, &config_path, directory.path(), &snapshot).unwrap();

        let linked_task_id: Option<String> = db
            .with_conn(|connection| {
                connection.query_row(
                    "SELECT linked_task_id FROM conversation_messages WHERE content = 'one'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert!(linked_task_id.is_none());
    }

    #[test]
    fn import_rejects_a_cycle_created_by_retained_local_dependencies() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        db.with_conn(|connection| {
            connection
                .execute_batch(
                    "INSERT INTO tasks (id, title, project_id)
                     VALUES ('task-two', 'Second task', 'project-one');
                     INSERT INTO task_dependencies (task_id, depends_on_id)
                     VALUES ('task-two', 'task-one');",
                )
                .unwrap();
        });
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let mut snapshot = export_snapshot(&db, &config, &manifest()).unwrap();
        snapshot.task_dependencies = vec![PortableTaskDependency {
            task_id: "task-one".into(),
            depends_on_id: "task-two".into(),
        }];

        db.with_conn(|connection| {
            let transaction = connection.unchecked_transaction().unwrap();
            let error = import_transaction(&transaction, &snapshot, false).unwrap_err();
            assert!(error
                .to_string()
                .contains("dependency graph contains a cycle"));
        });
    }

    #[test]
    fn implicit_main_cannot_collide_with_another_tasks_thread() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut snapshot = export_snapshot(&db, &config, &manifest()).unwrap();
        let mut other = snapshot.tasks[0].clone();
        other.id = "task-two".into();
        let thread = |id: &str| PortableTaskThread {
            id: id.into(),
            title: "Secondary".into(),
            kind: "thread".into(),
            agent_id: Some("atlas".into()),
            status: "idle".into(),
            fork_source_thread_id: None,
            session_config: None,
            session_mode: None,
            sort_order: 1,
            created_at: other.created_at.clone(),
            updated_at: other.updated_at.clone(),
            completed_at: None,
        };
        snapshot.tasks[0].threads.push(thread("secondary"));
        other.threads.push(thread("task-one"));
        snapshot.tasks.push(other);
        assert!(snapshot.validate_for_sync("project-one").is_err());
        snapshot.tasks[1].threads[0].id = "second-branch".into();
        snapshot.validate_for_sync("project-one").unwrap();
        snapshot.tasks[1].threads[0].fork_source_thread_id = Some("second-branch".into());
        assert!(snapshot.validate_for_sync("project-one").is_err());
    }

    #[test]
    fn import_preserves_local_thread_preferences_when_merging_session_mode() {
        let db = Database::open_memory().unwrap();
        insert_project_data(&db);
        db.with_conn(|connection| {
            connection
                .execute(
                    "INSERT INTO task_threads
                        (id, task_id, title, kind, agent_id, status, context, sort_order)
                     VALUES ('thread-coder', 'task-one', 'Coder', 'thread', 'atlas', 'idle',
                             '{\"session_mode\":\"new\",\"acp_preferences\":{\"model\":\"opus\"}}', 1)",
                    [],
                )
                .unwrap();
        });
        let config = Config {
            agents: vec![AgentConfig {
                name: "atlas".into(),
                backend: "codex".into(),
                ..AgentConfig::default()
            }],
            ..Config::default()
        };
        let mut snapshot = export_snapshot(&db, &config, &manifest()).unwrap();
        let coder = snapshot
            .tasks
            .iter_mut()
            .find(|t| t.id == "task-one")
            .unwrap()
            .threads
            .iter_mut()
            .find(|th| th.id == "thread-coder")
            .unwrap();
        assert_eq!(coder.session_mode.as_deref(), Some("new"));
        coder.session_mode = Some("continue".into());

        db.with_conn(|connection| {
            let transaction = connection.unchecked_transaction().unwrap();
            import_transaction(&transaction, &snapshot, false).unwrap();
            transaction.commit().unwrap();
        });

        let stored_context: String = db.with_conn(|connection| {
            connection
                .query_row(
                    "SELECT context FROM task_threads WHERE id = 'thread-coder'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        });
        let parsed: serde_json::Value = serde_json::from_str(&stored_context).unwrap();
        assert_eq!(parsed["session_mode"], "continue");
        assert_eq!(parsed["acp_preferences"]["model"], "opus");
    }
}
