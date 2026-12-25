//! Durable delegated results wake their parent once, without opening completion gates.

use rusqlite::{params, OptionalExtension, Transaction};

use super::{conversation::TaskConversation, queue::TaskQueue};
use crate::{
    db::Database,
    error::{Error, Result},
};

// This is also used at claim time: an old notification must not grant a recovery
// turn after the child has retried, completed, or moved to another parent.
const OUTCOMES: &str = "
 SELECT reported.* FROM (
 SELECT child.id AS child_id, child.parent_task_id AS parent_id, child.title,
        COALESCE(a.session_id, child.agent_id) AS agent_id, COALESCE(a.id, '') AS attempt_id,
        json_extract(child.context, '$.parent_thread_id') AS parent_thread_id,
        child.status AS task_status, a.status AS response_status,
        CASE WHEN child.status='completed' THEN CASE WHEN a.status='completed' THEN 'completed' END
             WHEN child.status='cancelled' OR a.status='cancelled' THEN 'cancelled'
             WHEN child.status='blocked' OR a.status IN ('failed','interrupted') THEN 'blocked'
             WHEN child.status='waiting_for_input' OR a.status='waiting_for_input'
                  OR EXISTS(SELECT 1 FROM task_threads input WHERE input.task_id=child.id AND input.status='waiting_for_input')
             THEN 'waiting_for_input'
             WHEN a.status='completed' OR child.status='completed' THEN 'completed' END AS outcome,
        CASE WHEN a.status IN ('failed','interrupted') THEN substr(a.error_message,1,1500) ELSE substr(a.result,1,1500) END AS error_message
 FROM tasks child
 LEFT JOIN work_attempts a ON a.id=(SELECT id FROM work_attempts
     WHERE task_id=child.id ORDER BY created_at DESC, rowid DESC LIMIT 1)
 WHERE child.parent_task_id IS NOT NULL AND child.hidden=0
   AND child.provenance!='native_plan'
   AND NOT EXISTS (SELECT 1 FROM work_attempts active WHERE active.task_id=child.id
       AND active.status IN ('queued','preparing','running','review'))
 ) reported
 WHERE NOT EXISTS (SELECT 1 FROM task_delegation_notifications reviewed
       JOIN tasks parent ON parent.id=reported.parent_id
       LEFT JOIN task_threads pth
         ON pth.id = reported.parent_thread_id
        AND pth.task_id = parent.id
        AND pth.status != 'cancelled'
       WHERE reviewed.child_task_id=reported.child_id AND reviewed.parent_task_id=reported.parent_id
         AND reviewed.parent_agent_id=CASE
             WHEN pth.id IS NULL OR pth.id = COALESCE(parent.default_thread_id, parent.id)
                 THEN COALESCE(parent.agent_id, pth.agent_id)
             ELSE COALESCE(pth.agent_id, parent.agent_id)
         END
         AND reviewed.child_attempt_id=reported.attempt_id
         AND reviewed.decision IS NOT NULL
         AND (reviewed.child_status=reported.outcome
              OR (reviewed.decision='wait' AND reviewed.child_status='completed'
                  AND reported.task_status='blocked' AND reported.response_status='completed')))";

pub(super) fn recovery_grant_sql() -> String {
    format!(
        "EXISTS (
        SELECT 1 FROM task_delegation_notifications n
        JOIN task_delegation_responses r ON r.notification_id=n.id
        JOIN ({OUTCOMES}) outcome ON outcome.child_id=n.child_task_id
          AND outcome.parent_id=n.parent_task_id AND outcome.attempt_id=n.child_attempt_id
          AND outcome.outcome=n.child_status
        JOIN tasks child_task ON child_task.id = n.child_task_id
        LEFT JOIN task_threads pth
          ON pth.id = json_extract(child_task.context, '$.parent_thread_id')
         AND pth.task_id = t.id
         AND pth.status != 'cancelled'
        WHERE n.parent_task_id=t.id AND r.response_attempt_id=q.attempt_id
          AND COALESCE(pth.agent_id, t.agent_id)=q.agent_id
          AND n.parent_agent_id=q.agent_id AND candidate.session_id=q.agent_id
          AND COALESCE(q.thread_id, q.task_id)=COALESCE(pth.id, t.default_thread_id, t.id)
          AND COALESCE(candidate.thread_id, candidate.task_id)=COALESCE(pth.id, t.default_thread_id, t.id)
          AND NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=t.id)
    )"
    )
}

/// Drop only unstarted turns created solely to deliver a now obsolete alert.
/// Journal and transcript history remain intact, and active worker leases are
/// never touched. Called before dispatch and inside parent completion roll-up.
pub(super) fn retire_stale_in_transaction(
    tx: &Transaction<'_>,
    task_id: Option<&str>,
) -> Result<()> {
    let mut stmt = tx.prepare(&format!("SELECT candidate.id, q.id, t.id, candidate.session_id,
            COALESCE(candidate.thread_id, q.thread_id, t.default_thread_id, t.id)
        FROM task_delegation_automatic_responses automatic
        JOIN work_attempts candidate ON candidate.id=automatic.response_attempt_id
        JOIN task_queue q ON q.attempt_id=candidate.id
        JOIN tasks t ON t.id=q.task_id AND t.id=candidate.task_id
        WHERE (?1 IS NULL OR t.id=?1) AND q.status='queued' AND candidate.status='queued'
          AND candidate.started_at IS NULL AND candidate.container_id IS NULL
          AND NOT EXISTS (SELECT 1 FROM workflow_step_executions e WHERE e.continuation_attempt_id=candidate.id)
          AND (t.status IN ('completed','cancelled') OR NOT ({}))", recovery_grant_sql()))?;
    let stale = stmt
        .query_map([task_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let reason = "Delegated result is no longer current; unused notification response superseded";
    for (attempt, queue, task, agent, thread_id) in stale {
        tx.execute("UPDATE work_attempts SET status='cancelled', completed_at=CURRENT_TIMESTAMP, result=NULL WHERE id=?1", [&attempt])?;
        tx.execute("UPDATE task_queue SET status='failed', completed_at=CURRENT_TIMESTAMP, harness_response=?2 WHERE id=?1", params![queue,reason])?;
        tx.execute(
            "UPDATE tasks SET active_attempt_id=NULL WHERE id=?1 AND active_attempt_id=?2",
            params![task, attempt],
        )?;
        crate::tasks::threads::TaskThreadManager::sync_thread_status_in_transaction(
            tx,
            &thread_id,
            "interrupted",
            Some(&attempt),
        )?;
        super::board::refresh_logical_session_status(tx, &agent)?;
        tx.execute(
            "INSERT INTO session_events(session_id,attempt_id,task_id,thread_id,source_type,source_id,event_type,summary)
             VALUES(?1,?2,?3,?4,'task',?3,'delegation_superseded',?5)",
            params![agent, attempt, task, thread_id, reason],
        )?;
    }
    Ok(())
}

/// Runs with the dispatch writer lock. Notifications, prompt messages and their
/// response attempt commit together; retries and restart scans are idempotent.
pub(super) fn reconcile_in_transaction(tx: &Transaction<'_>) -> Result<()> {
    retire_stale_in_transaction(tx, None)?;
    let mut stmt = tx.prepare(&format!(
        "SELECT outcome.child_id, outcome.parent_id, outcome.title, outcome.agent_id,
                outcome.attempt_id, outcome.outcome, outcome.error_message,
                COALESCE(pth.agent_id, parent.agent_id) AS owner_agent_id,
                COALESCE(pth.id, parent.default_thread_id, parent.id) AS target_thread_id
         FROM ({OUTCOMES}) outcome
         JOIN tasks child_task ON child_task.id = outcome.child_id
         JOIN tasks parent ON parent.id = outcome.parent_id
         LEFT JOIN task_threads pth
           ON pth.id = json_extract(child_task.context, '$.parent_thread_id')
          AND pth.task_id = parent.id
          AND pth.status != 'cancelled'
         JOIN agents owner ON owner.id = COALESCE(pth.agent_id, parent.agent_id)
          AND owner.project_id = parent.project_id
         WHERE outcome.outcome IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM task_threads input
               WHERE input.id=COALESCE(pth.id,parent.default_thread_id,parent.id)
                 AND input.task_id=parent.id AND input.status='waiting_for_input')
           AND parent.status NOT IN ('completed','cancelled') AND parent.hidden=0
           AND parent.provenance!='native_plan'
           AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.id=parent.project_id
               AND p.deletion_started_at IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=parent.id)
           AND NOT EXISTS (SELECT 1 FROM task_delegation_notifications n
               WHERE n.parent_task_id=parent.id
                 AND n.parent_agent_id=COALESCE(pth.agent_id, parent.agent_id)
                 AND n.child_task_id=outcome.child_id
                 AND n.child_attempt_id=outcome.attempt_id AND n.child_status=outcome.outcome)
         ORDER BY parent.id, outcome.child_id"
    ))?;
    let notifications = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (child, parent, title, agent, child_attempt, status, error, owner, target_thread_id) in
        notifications
    {
        let details = serde_json::json!({
            "task_id": child, "title": title, "agent_id": agent, "status": status,
            "error": error, "attempt_id": child_attempt,
        });
        let heading = if status == "completed" {
            "Delegated result ready for review"
        } else {
            "Delegated task needs attention"
        };
        let content = format!(
            "{heading}: {title}\nTask: {child}\nAttempt: {child_attempt}\nAgent: {}\nStatus: {status}\n{}\n\nReview this result in the parent task. Use review_delegated_task with this task and attempt ID to accept completed work, request revisions, or keep incomplete work waiting. A finished response alone does not mean the assignment is complete. Required delegated work still needs to be resolved before completion.",
            agent.as_deref().unwrap_or("Unassigned"),
            error.as_deref().unwrap_or("Open the child task for details."),
        );
        let message = TaskConversation::insert_text_message_for_thread_in_transaction(
            tx,
            &parent,
            &target_thread_id,
            "system",
            &content,
        )?;
        let response = TaskQueue::enqueue_delegation_notification_for_thread_in_transaction(
            tx,
            &parent,
            &target_thread_id,
            &owner,
            message.id,
            &message.timestamp,
        )?;
        tx.execute(
            "INSERT INTO task_delegation_notifications
             (parent_task_id, child_task_id, child_attempt_id, child_status, parent_agent_id, message_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![parent, child, child_attempt, status, owner, message.id],
        )?;
        let notification_id = tx.last_insert_rowid();
        tx.execute("INSERT INTO task_delegation_responses(response_attempt_id,notification_id) VALUES(?1,?2)", params![response,notification_id])?;
        tx.execute(
            "INSERT INTO session_events
             (session_id, attempt_id, task_id, thread_id, source_type, source_id, event_type, summary, payload)
             VALUES (?1, ?2, ?3, ?4, 'task', ?3, ?7, ?5, ?6)",
            params![
                owner,
                response,
                parent,
                target_thread_id,
                format!("{heading}: {title}"),
                details.to_string(),
                if status == "completed" {
                    "delegation_result"
                } else {
                    "delegation_attention"
                }
            ],
        )?;
    }
    // After the parent reports a blocker, a reply, explicit resume or scheduled check must
    // also be able to handle it. Reuse the journal without creating a new message
    // or any new work. Workflow-owned responses retain their exclusive prompt.
    tx.execute(&format!("INSERT OR IGNORE INTO task_delegation_responses(response_attempt_id,notification_id)
        SELECT q.attempt_id,n.id FROM task_delegation_notifications n
        JOIN tasks t ON t.id=n.parent_task_id
        JOIN tasks child_task ON child_task.id = n.child_task_id
        LEFT JOIN task_threads pth
          ON pth.id = json_extract(child_task.context, '$.parent_thread_id')
         AND pth.task_id = t.id
         AND pth.status != 'cancelled'
        JOIN ({OUTCOMES}) outcome ON outcome.child_id=n.child_task_id
          AND outcome.parent_id=t.id AND outcome.attempt_id=n.child_attempt_id AND outcome.outcome=n.child_status
        JOIN task_queue q ON q.task_id=t.id AND q.agent_id=n.parent_agent_id AND q.status='queued'
          AND COALESCE(q.thread_id, q.task_id)=COALESCE(pth.id, t.default_thread_id, t.id)
        JOIN work_attempts a ON a.id=q.attempt_id AND a.session_id=n.parent_agent_id AND a.status='queued'
          AND COALESCE(a.thread_id, a.task_id)=COALESCE(pth.id, t.default_thread_id, t.id)
        WHERE COALESCE(pth.agent_id, t.agent_id)=n.parent_agent_id
          AND t.status NOT IN ('completed','cancelled')
          AND NOT EXISTS (SELECT 1 FROM connect_work w WHERE w.kind='task_turn' AND w.local_id=t.id)
          AND NOT EXISTS (SELECT 1 FROM workflow_step_executions e WHERE e.continuation_attempt_id=a.id)"), [])?;
    Ok(())
}

/// Only journal-owned system messages can supply this recovery context. A
/// missing/deleted message must fail closed instead of rerunning the task brief.
pub(crate) fn prompt(db: &Database, task_id: &str, attempt_id: &str) -> Result<Option<String>> {
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(&format!(
            "SELECT m.content, EXISTS(SELECT 1 FROM ({OUTCOMES}) outcome
                LEFT JOIN task_threads pth
                  ON pth.id = outcome.parent_thread_id
                 AND pth.task_id = t.id
                 AND pth.status != 'cancelled'
                WHERE outcome.child_id=n.child_task_id AND outcome.parent_id=n.parent_task_id
                  AND outcome.attempt_id=n.child_attempt_id AND outcome.outcome=n.child_status
                  AND CASE
                      WHEN pth.id IS NULL OR pth.id = COALESCE(t.default_thread_id, t.id)
                          THEN COALESCE(t.agent_id, pth.agent_id)
                      ELSE COALESCE(pth.agent_id, t.agent_id)
                  END = n.parent_agent_id
                  AND a.session_id=n.parent_agent_id
                  AND COALESCE(a.thread_id, a.task_id)=COALESCE(pth.id, t.default_thread_id, t.id))
             FROM task_delegation_notifications n
             JOIN task_delegation_responses r ON r.notification_id=n.id
             JOIN tasks t ON t.id=n.parent_task_id
             JOIN work_attempts a ON a.id=r.response_attempt_id AND a.task_id=t.id
             LEFT JOIN task_messages m ON m.id=n.message_id AND m.task_id=n.parent_task_id AND m.role='system'
             WHERE n.parent_task_id=?1 AND r.response_attempt_id=?2 ORDER BY n.id"
        ))?;
        let rows = stmt.query_map(params![task_id, attempt_id], |row| Ok((row.get::<_, Option<String>>(0)?,row.get::<_,bool>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() { return Ok(None); }
        let content = rows.into_iter().filter(|(_,current)| *current).map(|(text,_)| text)
            .collect::<Option<Vec<_>>>().ok_or_else(||
            Error::Task("Delegation recovery is missing its notification message".into()))?;
        if content.is_empty() {
            // The child may resolve after claim, or this response may also own
            // user guidance. Preserve that work without replaying stale errors
            // or falling back to the original task description.
            return Ok(Some("Previously reported delegated results are no longer current. Check current task state and handle any pending user guidance. Do not retry or replace work based on an old notification, or restart the parent's original work. Keep required reviews and completion gates intact.".into()));
        }
        let additional = content.len().saturating_sub(20);
        let mut reports = content.into_iter().take(20).collect::<Vec<_>>().join("\n\n");
        if additional > 0 {
            reports.push_str(&format!("\n\n{additional} additional delegated reports are saved. Use list_project_tasks and get_project_task to review the remaining children and their current results."));
        }
        Ok(Some(format!("Delegated work has a result or needs attention. Handle this notification in the existing parent task, like a scheduled coordination wake-up. Inspect each child's latest state and saved result before acting. Use review_delegated_task to accept only work that satisfies its assignment, request revisions with concrete guidance, or wait for an external dependency. An incomplete report or missing authorization is not completed work. Do not blindly retry or create replacement tasks. Keep required reviews and completion gates intact. Do not restart the parent's original work just to handle this notification.\n\n{reports}")))
    })
}

pub(crate) fn is_recovery(db: &Database, attempt_id: &str) -> Result<bool> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT 1 FROM task_delegation_responses WHERE response_attempt_id=?1 LIMIT 1",
            [attempt_id],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(Error::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agents::registry::AgentRegistry,
        sessions::SessionManager,
        tasks::board::{CreateTask, Task, TaskBoard},
    };
    use std::sync::Arc;

    fn setup() -> (Arc<Database>, TaskBoard, TaskQueue, Task, Task) {
        setup_db(Arc::new(Database::open_memory().unwrap()))
    }
    fn setup_db(db: Arc<Database>) -> (Arc<Database>, TaskBoard, TaskQueue, Task, Task) {
        for agent in ["parent", "reviewer"] {
            AgentRegistry::new(db.clone())
                .ensure(agent, "native")
                .unwrap();
        }
        db.conn()
            .execute(
                "UPDATE agents SET project_id='parent' WHERE id='reviewer'",
                [],
            )
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let parent = board
            .create(&CreateTask {
                title: "Benchmark already finished".into(),
                agent_id: Some("parent".into()),
                ..Default::default()
            })
            .unwrap();
        let child = board
            .create(&CreateTask {
                title: "Required review".into(),
                agent_id: Some("reviewer".into()),
                parent_task_id: Some(parent.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let queue = TaskQueue::new(db.clone());
        (db, board, queue, parent, child)
    }
    fn fail(db: &Arc<Database>, board: &TaskBoard, queue: &TaskQueue, child: &Task) -> String {
        let item = queue
            .enqueue(&child.id, child.agent_id.as_deref().unwrap())
            .unwrap();
        let attempt = item.attempt_id.unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                &attempt,
                "failed",
                "Environment mismatch",
                None,
                Some("Retained environment needs different container settings"),
            )
            .unwrap();
        queue.fail(item.id, "Environment mismatch").unwrap();
        board.update_status(&child.id, "blocked", None).unwrap();
        attempt
    }
    fn count(db: &Database, table: &str) -> i64 {
        db.conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
    fn reconcile(db: &Database) {
        db.with_conn(|conn| -> Result<()> {
            let tx = conn.unchecked_transaction()?;
            reconcile_in_transaction(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    }
    fn finish(db: &Arc<Database>, queue: &TaskQueue, item: &super::super::queue::QueueItem) {
        SessionManager::new(db.clone())
            .transition_attempt(
                item.attempt_id.as_deref().unwrap(),
                "completed",
                "Reported blocker",
                None,
                None,
            )
            .unwrap();
        queue.complete(item.id, "Reported blocker").unwrap();
    }

    #[test]
    fn failed_delegation_wakes_parent_once_and_preserves_completion_gate() {
        for by_agent in [true, false] {
            let (db, board, queue, parent, child) = setup();
            let saved = TaskConversation::new(db.clone())
                .add_user_message_with_attachments_and_enqueue(
                    &parent.id,
                    Some("parent"),
                    "Benchmark finished; inspect results",
                    &[],
                )
                .unwrap();
            let queued_before: i64 = db
                .conn()
                .query_row(
                    "SELECT id FROM task_queue WHERE task_id=?1",
                    [&parent.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                super::super::planning::has_eligible_response(&db.conn(), &parent.id).unwrap(),
                "explicit guidance is runnable even before a child reports a blocker"
            );
            fail(&db, &board, &queue, &child);
            // Failure occurred before any native session was started.
            let claimed = if by_agent {
                queue.claim("parent")
            } else {
                queue.claim_next()
            }
            .unwrap()
            .unwrap();
            assert_eq!(claimed.id, queued_before, "Reuse the saved wake-up");
            let recovery = prompt(&db, &parent.id, claimed.attempt_id.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert!(recovery.contains(&child.id));
            assert!(recovery.contains("container settings"));
            assert!(recovery.contains("Required review"));
            assert!(!board.subtasks_complete(&parent.id).unwrap());
            assert!(board
                .complete_and_roll_up(&parent.id, Some("parent"))
                .unwrap()
                .is_empty());
            finish(&db, &queue, &claimed);
            for _ in 0..3 {
                assert!(TaskQueue::new(db.clone()).claim_next().unwrap().is_none());
            }
            assert_eq!(count(&db, "task_delegation_notifications"), 1);
            assert_eq!(count(&db, "task_messages"), 2);
            let messages = TaskConversation::new(db.clone())
                .get_messages(&parent.id)
                .unwrap();
            assert_eq!(messages[0].id, saved.0.id);
            assert_eq!(messages[1].role, "system");
            // A real new child attempt failing is a new outcome, not a poll replay.
            fail(&db, &board, &queue, &child);
            assert!(queue.claim("parent").unwrap().is_some());
            assert_eq!(count(&db, "task_delegation_notifications"), 2);
        }
    }

    #[test]
    fn several_child_failures_coalesce_without_bypassing_agent_ownership() {
        let (db, board, queue, parent, child) = setup();
        let initial = queue.enqueue(&parent.id, "parent").unwrap();
        // Model an already-running parent creating children during its turn.
        db.conn()
            .execute(
                "UPDATE task_queue SET status='running' WHERE id=?1",
                [initial.id],
            )
            .unwrap();
        SessionManager::new(db.clone())
            .transition_attempt(
                initial.attempt_id.as_deref().unwrap(),
                "running",
                "Working",
                None,
                None,
            )
            .unwrap();
        fail(&db, &board, &queue, &child);
        let second = board
            .create(&CreateTask {
                title: "Second review".into(),
                agent_id: Some("reviewer".into()),
                parent_task_id: Some(parent.id.clone()),
                ..Default::default()
            })
            .unwrap();
        fail(&db, &board, &queue, &second);
        assert!(queue.claim("parent").unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 2);
        let responses: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(DISTINCT response_attempt_id) FROM task_delegation_responses",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(responses, 1);
        finish(&db, &queue, &initial);
        let recovery = queue.claim("parent").unwrap().unwrap();
        let text = prompt(&db, &parent.id, recovery.attempt_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(text.contains(&child.id) && text.contains(&second.id));
    }

    #[test]
    fn recovery_does_not_override_scheduling_dependencies_or_terminal_parent() {
        for constraint in [
            "backlog",
            "scheduled",
            "dependency",
            "completed",
            "cancelled",
            "deleting",
            "connect",
            "wrong_agent",
        ] {
            let (db, board, queue, parent, child) = setup();
            fail(&db, &board, &queue, &child);
            match constraint {
                "backlog" => {
                    db.conn()
                        .execute("UPDATE tasks SET backlog=1 WHERE id=?1", [&parent.id])
                        .unwrap();
                }
                "scheduled" => {
                    db.conn()
                        .execute(
                            "UPDATE tasks SET start_after='2999-01-01T00:00:00Z' WHERE id=?1",
                            [&parent.id],
                        )
                        .unwrap();
                }
                "dependency" => {
                    let dep = board
                        .create(&CreateTask {
                            title: "Prerequisite".into(),
                            agent_id: Some("parent".into()),
                            ..Default::default()
                        })
                        .unwrap();
                    board.add_dependency(&parent.id, &dep.id).unwrap();
                }
                "completed" | "cancelled" => {
                    db.conn()
                        .execute(
                            "UPDATE tasks SET status=?1 WHERE id=?2",
                            params![constraint, parent.id],
                        )
                        .unwrap();
                }
                "deleting" => {
                    db.conn().execute("UPDATE projects SET deletion_started_at=CURRENT_TIMESTAMP WHERE id='parent'",[]).unwrap();
                }
                "connect" => {
                    // The real Connect authority fixture is also covered by the Connect suite.
                    db.conn().execute_batch("INSERT INTO connect_bindings(id,instance_id,local_project_id,local_agent_id,generation,active,binding_json) VALUES('binding','instance','parent','parent',1,1,'{}')").unwrap();
                    db.conn().execute("INSERT INTO connect_work(instance_id,binding_id,kind,work_id,local_id) VALUES('instance','binding','task_turn','remote',?1)",[&parent.id]).unwrap();
                }
                "wrong_agent" => {
                    db.conn()
                        .execute(
                            "UPDATE agents SET project_id='reviewer' WHERE id='parent'",
                            [],
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert!(queue.claim("parent").unwrap().is_none(), "{constraint}");
            if matches!(
                constraint,
                "completed" | "cancelled" | "deleting" | "connect" | "wrong_agent"
            ) {
                assert_eq!(
                    count(&db, "task_delegation_notifications"),
                    0,
                    "{constraint}"
                );
            }
        }
    }

    #[test]
    fn resolved_or_retried_child_invalidates_the_exception_but_history_remains() {
        let (db, board, queue, parent, child) = setup();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        queue.enqueue(&child.id, "reviewer").unwrap();
        // Original raw blocked state can remain while a retry is queued.
        assert!(queue.claim("parent").unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
        assert_eq!(count(&db, "task_messages"), 1);
        assert!(!board.subtasks_complete(&parent.id).unwrap());
    }

    #[test]
    fn cancelled_and_input_waiting_children_notify_but_plan_rows_do_not() {
        for state in ["cancelled", "waiting_for_input", "blocked"] {
            let (db, board, queue, parent, child) = setup();
            board.update_status(&child.id, state, None).unwrap();
            let recovery = queue.claim("parent").unwrap().unwrap();
            assert_eq!(recovery.task_id, parent.id);
            assert!(
                prompt(&db, &parent.id, recovery.attempt_id.as_deref().unwrap())
                    .unwrap()
                    .unwrap()
                    .contains(state)
            );
        }
        let (db, board, queue, _, child) = setup();
        db.conn()
            .execute(
                "UPDATE tasks SET provenance='native_plan' WHERE id=?1",
                [&child.id],
            )
            .unwrap();
        board.update_status(&child.id, "blocked", None).unwrap();
        assert!(queue.claim_next().unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 0);
    }
    #[test]
    fn notification_queue_and_message_are_atomic_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (db, board, queue, parent, child) = setup_db(Arc::new(Database::open(&path).unwrap()));
        fail(&db, &board, &queue, &child);
        db.conn().execute_batch("CREATE TRIGGER abort_notification BEFORE INSERT ON task_delegation_notifications BEGIN SELECT RAISE(ABORT, 'interrupted transaction'); END;").unwrap();
        assert!(queue.claim_next().is_err());
        assert_eq!(count(&db, "task_messages"), 0);
        assert_eq!(count(&db, "task_queue"), 1);
        db.conn()
            .execute_batch("DROP TRIGGER abort_notification")
            .unwrap();
        reconcile(&db);
        drop(queue);
        drop(board);
        drop(db);
        let db = Arc::new(Database::open(&path).unwrap());
        let queue = TaskQueue::new(db.clone());
        let item = queue.claim("parent").unwrap().unwrap();
        assert_eq!(item.task_id, parent.id);
        assert_eq!(count(&db, "task_messages"), 1);
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
        finish(&db, &queue, &item);
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn stale_assignment_and_cancelled_parent_cannot_use_queued_recovery_grant() {
        for change in ["assignment", "cancel"] {
            let (db, board, queue, parent, child) = setup();
            fail(&db, &board, &queue, &child);
            reconcile(&db);
            if change == "assignment" {
                db.conn()
                    .execute(
                        "UPDATE tasks SET agent_id='reviewer' WHERE id=?1",
                        [&parent.id],
                    )
                    .unwrap();
            } else {
                board.update_status(&parent.id, "cancelled", None).unwrap();
            }
            assert!(queue.claim("parent").unwrap().is_none());
            assert_eq!(
                count(&db, "task_delegation_notifications"),
                if change == "assignment" { 2 } else { 1 }
            );
            if change == "assignment" {
                assert!(queue.claim("reviewer").unwrap().is_some());
            }
        }
    }

    #[test]
    fn child_deletion_does_not_remove_recovery_prompt_identity() {
        let (db, board, queue, parent, child) = setup();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        let item = queue.claim("parent").unwrap().unwrap();
        board.delete(&child.id).unwrap();
        assert!(prompt(&db, &parent.id, item.attempt_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .contains("no longer current"));
        assert!(is_recovery(&db, item.attempt_id.as_deref().unwrap()).unwrap());
    }

    #[test]
    fn user_reply_after_recovery_can_handle_the_same_blocker_without_another_alert() {
        let (db, board, queue, parent, child) = setup();
        fail(&db, &board, &queue, &child);
        let initial = queue.claim("parent").unwrap().unwrap();
        finish(&db, &queue, &initial);
        assert!(queue.claim("parent").unwrap().is_none());
        TaskConversation::new(db.clone())
            .add_user_message_with_attachments_and_enqueue(
                &parent.id,
                Some("parent"),
                "Settings restored; retry that review",
                &[],
            )
            .unwrap();
        let response = queue.claim("parent").unwrap().unwrap();
        assert_ne!(initial.id, response.id);
        assert!(
            prompt(&db, &parent.id, response.attempt_id.as_deref().unwrap())
                .unwrap()
                .unwrap()
                .contains(&child.id)
        );
        finish(&db, &queue, &response);
        assert!(queue.claim("parent").unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
        assert_eq!(count(&db, "task_delegation_responses"), 2);
        assert_eq!(count(&db, "task_messages"), 2);
        // Explicit resume can queue a turn without a new message too.
        let resumed = queue.enqueue(&parent.id, "parent").unwrap();
        assert_eq!(queue.claim("parent").unwrap().unwrap().id, resumed.id);
        assert!(is_recovery(&db, resumed.attempt_id.as_deref().unwrap()).unwrap());
        finish(&db, &queue, &resumed);
        assert!(queue.claim("parent").unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
    }
    #[test]
    fn resolved_delegation_retires_unstarted_notification_only_responses() {
        for resolution in ["completed", "retry", "deleted"] {
            for by_agent in [false, true] {
                let (db, board, queue, parent, child) = setup();
                fail(&db, &board, &queue, &child);
                reconcile(&db);
                let attempt: String = db
                    .conn()
                    .query_row(
                        "SELECT response_attempt_id FROM task_delegation_responses",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                match resolution {
                    "completed" => {
                        board.update_status(&child.id, "completed", None).unwrap();
                    }
                    "retry" => {
                        queue.enqueue(&child.id, "reviewer").unwrap();
                    }
                    _ => {
                        board.delete(&child.id).unwrap();
                    }
                }
                let next = if by_agent {
                    queue.claim("parent")
                } else {
                    queue.claim_next()
                }
                .unwrap();
                assert!(
                    next.is_none_or(|item| item.task_id != parent.id),
                    "{resolution} by_agent={by_agent}"
                );
                let retired = SessionManager::new(db.clone())
                    .get_attempt(&attempt)
                    .unwrap();
                assert_eq!(retired.status, "cancelled");
                assert!(retired.result.is_none());
                let main_thread = crate::tasks::threads::TaskThreadManager::new(db.clone())
                    .get_for_task(&parent.id, parent.default_thread_id.as_deref().unwrap())
                    .unwrap();
                assert_eq!(main_thread.status, "idle");
                assert!(main_thread.active_attempt_id.is_none());
                assert_eq!(
                    count(&db, "task_delegation_notifications"),
                    1,
                    "history preserved"
                );
            }
        }
    }

    #[test]
    fn finished_delegation_delivers_its_result_before_parent_roll_up() {
        let (db, board, queue, parent, child) = setup();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        let retry = queue.enqueue(&child.id, "reviewer").unwrap();
        finish(&db, &queue, &retry);
        let completed = board
            .complete_and_roll_up(&child.id, Some("reviewer"))
            .unwrap();
        assert!(
            completed.iter().all(|t| t.id != parent.id),
            "the parent must receive the completed worker result before roll-up"
        );
        let response = queue.claim("parent").unwrap().unwrap();
        assert!(
            prompt(&db, &parent.id, response.attempt_id.as_deref().unwrap())
                .unwrap()
                .unwrap()
                .contains("result")
        );
        finish(&db, &queue, &response);
        assert!(board
            .complete_and_roll_up(&parent.id, None)
            .unwrap()
            .iter()
            .any(|task| task.id == parent.id));
    }

    #[test]
    fn resolved_alert_preserves_ordinary_admission_and_user_guidance() {
        for admission in ["before", "after", "enqueue", "continuation", "ensure"] {
            let (db, board, queue, parent, child) = setup();
            let conversation = TaskConversation::new(db.clone());
            if admission == "before" {
                conversation
                    .add_user_message_with_attachments_and_enqueue(
                        &parent.id,
                        Some("parent"),
                        "Read the completed benchmark",
                        &[],
                    )
                    .unwrap();
            }
            fail(&db, &board, &queue, &child);
            reconcile(&db);
            let original: String = db
                .conn()
                .query_row(
                    "SELECT response_attempt_id FROM task_delegation_responses",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            match admission {
                "after" => {
                    conversation
                        .add_user_message_with_attachments_and_enqueue(
                            &parent.id,
                            Some("parent"),
                            "Read the completed benchmark",
                            &[],
                        )
                        .unwrap();
                }
                "enqueue" => {
                    queue.enqueue(&parent.id, "parent").unwrap();
                }
                "continuation" => {
                    queue.enqueue_continuation(&parent.id, "parent").unwrap();
                }
                "ensure" => {
                    queue.ensure_enqueued(&parent.id, "parent").unwrap();
                }
                _ => {}
            }
            board.update_status(&child.id, "completed", None).unwrap();
            assert!(
                board
                    .complete_and_roll_up(&parent.id, None)
                    .unwrap()
                    .is_empty(),
                "{admission} owns a real response"
            );
            let item = queue.claim("parent").unwrap().unwrap();
            assert_eq!(item.attempt_id.as_deref(), Some(original.as_str()));
            let text = prompt(&db, &parent.id, &original).unwrap().unwrap();
            assert!(text.contains("no longer current"));
            assert!(!text.contains("container settings"));
            assert_eq!(count(&db, "task_delegation_notifications"), 1);
            if matches!(admission, "before" | "after") {
                assert!(conversation
                    .get_messages(&parent.id)
                    .unwrap()
                    .iter()
                    .any(|m| m.role == "user" && m.content == "Read the completed benchmark"));
            }
        }
    }

    #[test]
    fn recovery_prompt_filters_resolved_children_but_preserves_live_outcomes() {
        let (db, board, queue, parent, child) = setup();
        let second = board
            .create(&CreateTask {
                title: "Still blocked review".into(),
                agent_id: Some("reviewer".into()),
                parent_task_id: Some(parent.id.clone()),
                ..Default::default()
            })
            .unwrap();
        fail(&db, &board, &queue, &child);
        fail(&db, &board, &queue, &second);
        reconcile(&db);
        board.update_status(&child.id, "completed", None).unwrap();
        // Historical transcript can be removed without invalidating a different,
        // still-current alert. Missing current messages continue to fail closed.
        db.conn().execute("DELETE FROM task_messages WHERE id=(SELECT message_id FROM task_delegation_notifications WHERE child_task_id=?1)",[&child.id]).unwrap();
        let item = queue.claim("parent").unwrap().unwrap();
        let attempt = item.attempt_id.as_deref().unwrap();
        let text = prompt(&db, &parent.id, attempt).unwrap().unwrap();
        assert!(!text.contains(&child.id));
        assert!(text.contains(&second.id));
        assert!(text.contains("container settings"));
        board.update_status(&second.id, "completed", None).unwrap();
        reconcile(&db);
        assert_eq!(
            queue.get(item.id).unwrap().status,
            "running",
            "claimed dispatch lease is untouched"
        );
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(attempt)
                .unwrap()
                .status,
            "preparing"
        );
        assert!(prompt(&db, &parent.id, attempt)
            .unwrap()
            .unwrap()
            .contains("no longer current"));
    }

    #[test]
    fn retry_on_a_sibling_does_not_adopt_an_automatic_delegation_response() {
        let (db, board, queue, parent, child) = setup();
        let sibling = crate::tasks::threads::TaskThreadManager::new(db.clone())
            .create(&parent.id, &Default::default())
            .unwrap();
        let work = queue
            .enqueue_for_thread(&parent.id, &sibling.id, "parent")
            .unwrap();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        assert_eq!(count(&db, "task_delegation_automatic_responses"), 1);
        queue
            .ensure_enqueued_for_thread(&parent.id, Some(&sibling.id), "parent")
            .unwrap();
        board.update_status(&child.id, "completed", None).unwrap();
        reconcile(&db);
        assert_eq!(queue.pending_count("parent").unwrap(), 1);
        assert_eq!(queue.get(work.id).unwrap().status, "queued");
    }

    #[test]
    fn child_notifications_cannot_answer_a_parked_parent_question() {
        use crate::tasks::threads::{TaskThreadManager, UpdateTaskThread};
        let (db, board, queue, parent, child) = setup();
        let threads = TaskThreadManager::new(db.clone());
        threads
            .update(
                &parent.id,
                &parent.id,
                &UpdateTaskThread {
                    status: Some("waiting_for_input".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        assert_eq!(count(&db, "task_delegation_notifications"), 0);
        assert_eq!(threads.get(&parent.id).unwrap().status, "waiting_for_input");
        TaskConversation::new(db.clone())
            .add_user_message_with_attachments_and_enqueue(
                &parent.id,
                Some("parent"),
                "Proceed",
                &[],
            )
            .unwrap();
        reconcile(&db);
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
        assert_eq!(queue.pending_count("parent").unwrap(), 1);
    }

    #[test]
    fn stale_notification_only_response_retires_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (db, board, queue, parent, child) = setup_db(Arc::new(Database::open(&path).unwrap()));
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        board.update_status(&child.id, "completed", None).unwrap();
        drop(queue);
        drop(board);
        drop(db);
        let db = Arc::new(Database::open(&path).unwrap());
        let queue = TaskQueue::new(db.clone());
        assert!(queue.claim("parent").unwrap().is_none());
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
        assert_eq!(count(&db, "task_messages"), 1);
        assert!(TaskBoard::new(db)
            .complete_and_roll_up(&parent.id, None)
            .unwrap()
            .iter()
            .any(|t| t.id == parent.id));
    }

    #[test]
    fn stale_cleanup_preserves_started_and_workflow_owned_responses() {
        for owner in ["started", "workflow"] {
            let (db, board, queue, parent, child) = setup();
            fail(&db, &board, &queue, &child);
            reconcile(&db);
            let attempt: String = db
                .conn()
                .query_row(
                    "SELECT response_attempt_id FROM task_delegation_responses",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if owner == "started" {
                db.conn()
                    .execute(
                        "UPDATE work_attempts SET started_at=CURRENT_TIMESTAMP WHERE id=?1",
                        [&attempt],
                    )
                    .unwrap();
            } else {
                db.conn().execute_batch("INSERT INTO workflows(id,name,yaml_content) VALUES('wf','wf',''); INSERT INTO workflow_instances(id,workflow_id) VALUES('run','wf');").unwrap();
                db.conn().execute("INSERT INTO workflow_step_executions(id,instance_id,flow_name,step_id,status,continuation_attempt_id) VALUES('step','run','main','check','running',?1)",[&attempt]).unwrap();
            }
            board.update_status(&child.id, "completed", None).unwrap();
            reconcile(&db);
            assert!(board
                .complete_and_roll_up(&parent.id, None)
                .unwrap()
                .is_empty());
            assert_eq!(
                SessionManager::new(db.clone())
                    .get_attempt(&attempt)
                    .unwrap()
                    .status,
                "queued"
            );
        }
    }

    #[test]
    fn migration_keeps_unknown_response_origin_and_filters_obsolete_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (db, board, queue, parent, child) = setup_db(Arc::new(Database::open(&path).unwrap()));
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        // Recreate the v52 persisted schema: origin was
        // unknown, so upgrading must not guess that a response is disposable.
        board.update_status(&child.id, "completed", None).unwrap();
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
            DROP TRIGGER IF EXISTS dashboard_task_message_insert;
            DROP TRIGGER IF EXISTS dashboard_task_message_update;
            DROP INDEX idx_task_messages_thread;
            DROP INDEX idx_work_attempts_thread;
            DROP INDEX idx_task_queue_thread;
            DROP INDEX idx_session_events_thread;
            ALTER TABLE task_messages DROP COLUMN thread_id;
            ALTER TABLE work_attempts DROP COLUMN thread_id;
            ALTER TABLE task_queue DROP COLUMN thread_id;
            ALTER TABLE session_events DROP COLUMN thread_id;
            ALTER TABLE workflow_step_executions DROP COLUMN thread_id;
            ALTER TABLE task_pull_requests DROP COLUMN thread_id;
            ALTER TABLE schedules DROP COLUMN continuation_thread_id;
            ALTER TABLE tasks DROP COLUMN default_thread_id;
            ALTER TABLE tasks DROP COLUMN stage;
            DROP TABLE task_threads;
            PRAGMA foreign_keys = ON;
            DROP TABLE task_delegation_automatic_responses;
            DROP TABLE task_directories;
            ALTER TABLE workflows DROP COLUMN quota_deferred_until;
            ALTER TABLE workflows DROP COLUMN quota_deferred_reason;
            ALTER TABLE schedules DROP COLUMN quota_gate;
            ALTER TABLE schedules DROP COLUMN quota_deferred_until;
            ALTER TABLE schedules DROP COLUMN quota_deferred_reason;
            ALTER TABLE work_attempts DROP COLUMN error_dismissed_at;
            ALTER TABLE tasks DROP COLUMN parent_review_required;
            DROP INDEX idx_workflows_project;
            ALTER TABLE workflows DROP COLUMN project_id;
            ALTER TABLE workflows DROP COLUMN revision;
            DROP INDEX idx_workflow_step_parent;
            ALTER TABLE workflow_step_executions DROP COLUMN parent_execution_id;
            ALTER TABLE workflow_step_executions DROP COLUMN command_started_at;
            ALTER TABLE workflow_step_executions DROP COLUMN command_result;
            ALTER TABLE workflow_instances DROP COLUMN current_execution_id;
            UPDATE config SET value='52' WHERE key='schema_version';",
            )
            .unwrap();
        drop(queue);
        drop(board);
        drop(db);
        let db = Arc::new(Database::open(&path).unwrap());
        assert_eq!(count(&db, "task_delegation_automatic_responses"), 0);
        let queue = TaskQueue::new(db.clone());
        let item = queue.claim("parent").unwrap().unwrap();
        assert!(prompt(&db, &parent.id, item.attempt_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .contains("no longer current"));
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
    }

    #[test]
    fn retry_failure_creates_new_response_after_stale_alert_is_retired() {
        let (db, board, queue, parent, child) = setup();
        fail(&db, &board, &queue, &child);
        reconcile(&db);
        let old: String = db
            .conn()
            .query_row(
                "SELECT response_attempt_id FROM task_delegation_responses",
                [],
                |r| r.get(0),
            )
            .unwrap();
        queue.enqueue(&child.id, "reviewer").unwrap();
        reconcile(&db);
        assert_eq!(
            SessionManager::new(db.clone())
                .get_attempt(&old)
                .unwrap()
                .status,
            "cancelled"
        );
        fail(&db, &board, &queue, &child);
        let item = queue.claim("parent").unwrap().unwrap();
        assert_ne!(item.attempt_id.as_deref(), Some(old.as_str()));
        assert!(prompt(&db, &parent.id, item.attempt_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .contains("container settings"));
        assert_eq!(count(&db, "task_delegation_notifications"), 2);
    }

    #[test]
    fn secondary_thread_delegation_delivers_live_recovery_prompt_and_allows_review() {
        let db = Arc::new(Database::open_memory().unwrap());
        for agent in ["planner", "coder", "worker"] {
            AgentRegistry::new(db.clone())
                .ensure(agent, "native")
                .unwrap();
        }
        db.conn()
            .execute_batch(
                "UPDATE agents SET project_id='planner' WHERE id IN ('coder', 'worker');",
            )
            .unwrap();
        let board = TaskBoard::new(db.clone());
        let queue = TaskQueue::new(db.clone());
        let threads = crate::tasks::threads::TaskThreadManager::new(db.clone());

        let parent = board
            .create(&CreateTask {
                title: "Multi-agent feature".into(),
                agent_id: Some("planner".into()),
                ..Default::default()
            })
            .unwrap();
        let coder_thread = threads
            .create(
                &parent.id,
                &crate::tasks::threads::CreateTaskThread {
                    title: Some("Coder".into()),
                    agent_id: Some("coder".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let children = board
            .create_batch_for_agent_thread(
                &[crate::tasks::board::BatchTaskInput {
                    ref_name: None,
                    title: "Run targeted benchmark".into(),
                    description: None,
                    agent_id: Some("worker".into()),
                    priority: None,
                    backlog: false,
                    start_after: None,
                    depends_on: None,
                    new_session: false,
                }],
                Some(&parent.id),
                Some(&coder_thread.id),
                "coder",
            )
            .unwrap();
        let child = &children[0];
        let child_item = queue.claim("worker").unwrap().unwrap();
        let child_attempt = child_item.attempt_id.clone().unwrap();
        assert!(board.get(&child.id).unwrap().parent_review_required);
        SessionManager::new(db.clone())
            .transition_attempt(
                &child_attempt,
                "completed",
                "Benchmark passed",
                Some("All 12 benchmarks passed."),
                None,
            )
            .unwrap();
        queue
            .complete(child_item.id, "All 12 benchmarks passed.")
            .unwrap();
        board.complete_and_roll_up(&child.id, None).unwrap();

        reconcile(&db);
        // Main's planner should not receive coder's delegated result; coder should.
        assert!(queue.claim("planner").unwrap().is_none());
        let coder_item = queue.claim("coder").unwrap().unwrap();
        assert_eq!(
            coder_item.thread_id.as_deref(),
            Some(coder_thread.id.as_str())
        );
        let text = prompt(&db, &parent.id, coder_item.attempt_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            text.contains("All 12 benchmarks passed."),
            "expected live delegation report, got: {text}"
        );
        assert!(
            !text.contains("no longer current"),
            "secondary thread prompt should remain current: {text}"
        );

        // Coder can accept the delegated result, and OUTCOMES stops reporting it.
        let revision = board.get(&child.id).unwrap().revision;
        let (accepted, _) = crate::tasks::delegation_review::review(
            db.clone(),
            "coder",
            &child.id,
            &crate::tasks::delegation_review::ReviewRequest {
                parent_task_id: parent.id.clone(),
                expected_attempt_id: child_attempt,
                expected_revision: revision,
                decision: crate::tasks::delegation_review::ReviewDecision::Accept,
                guidance: None,
            },
        )
        .unwrap();
        assert_eq!(accepted.status, crate::tasks::board::TaskStatus::Completed);
        let event_thread: String = db.conn().query_row(
            "SELECT thread_id FROM session_events WHERE task_id=?1 AND event_type='delegation_review'",
            [&parent.id], |row| row.get(0),
        ).unwrap();
        assert_eq!(event_thread, coder_thread.id);
        reconcile(&db);
        assert_eq!(count(&db, "task_delegation_notifications"), 1);
    }
}
