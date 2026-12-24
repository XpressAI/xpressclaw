-- ADR-050: Decouple durable Tasks (Work Items) from 1..N ACP execution Threads.
-- Lossless migration: every existing Task receives one default 'main' thread
-- with id = tasks.id so all historical messages, attempts, events, and saved
-- native ACP sessions remain intact and immediately resumable.

CREATE TABLE task_threads (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    title TEXT NOT NULL DEFAULT 'Main',
    kind TEXT NOT NULL DEFAULT 'main',
    agent_id TEXT,
    status TEXT NOT NULL DEFAULT 'idle',
    fork_source_thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL,
    workflow_step_execution_id TEXT REFERENCES workflow_step_executions(id) ON DELETE SET NULL,
    session_config TEXT,
    context TEXT,
    active_attempt_id TEXT,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    completed_at TIMESTAMP
);

CREATE INDEX idx_task_threads_task ON task_threads(task_id, sort_order, created_at);
CREATE INDEX idx_task_threads_agent ON task_threads(agent_id, status);
CREATE INDEX idx_task_threads_workflow_step
    ON task_threads(workflow_step_execution_id)
    WHERE workflow_step_execution_id IS NOT NULL;

ALTER TABLE tasks ADD COLUMN default_thread_id TEXT;
ALTER TABLE tasks ADD COLUMN stage TEXT;

ALTER TABLE task_messages ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE CASCADE;
ALTER TABLE work_attempts ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL;
ALTER TABLE task_queue ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE CASCADE;
ALTER TABLE session_events ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL;
ALTER TABLE workflow_step_executions ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL;
ALTER TABLE task_pull_requests ADD COLUMN thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL;
ALTER TABLE schedules ADD COLUMN continuation_thread_id TEXT REFERENCES task_threads(id) ON DELETE SET NULL;

CREATE INDEX idx_task_messages_thread ON task_messages(thread_id, id);
CREATE INDEX idx_work_attempts_thread ON work_attempts(thread_id, created_at DESC);
CREATE INDEX idx_task_queue_thread ON task_queue(thread_id, status, id);
CREATE INDEX idx_session_events_thread ON session_events(thread_id, id);

INSERT OR IGNORE INTO task_threads (
    id, task_id, title, kind, agent_id, status, active_attempt_id, sort_order,
    created_at, updated_at, completed_at
)
SELECT
    id,
    id,
    'Main',
    'main',
    agent_id,
    CASE
        WHEN status = 'pending' AND EXISTS (
            SELECT 1 FROM task_queue q
            WHERE q.task_id = tasks.id AND q.status = 'queued'
        ) THEN 'queued'
        WHEN status = 'pending' THEN 'idle'
        ELSE status
    END,
    active_attempt_id,
    0,
    created_at,
    updated_at,
    completed_at
FROM tasks;

UPDATE tasks
SET default_thread_id = id
WHERE default_thread_id IS NULL;

UPDATE task_messages
SET thread_id = task_id
WHERE thread_id IS NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = task_messages.task_id);

UPDATE work_attempts
SET thread_id = task_id
WHERE thread_id IS NULL
  AND task_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = work_attempts.task_id);

UPDATE task_queue
SET thread_id = task_id
WHERE thread_id IS NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = task_queue.task_id);

UPDATE session_events
SET thread_id = task_id
WHERE thread_id IS NULL
  AND task_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = session_events.task_id);

UPDATE workflow_step_executions
SET thread_id = task_id
WHERE thread_id IS NULL
  AND task_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = workflow_step_executions.task_id);

UPDATE task_pull_requests
SET thread_id = task_id
WHERE thread_id IS NULL
  AND EXISTS (SELECT 1 FROM task_threads t WHERE t.id = task_pull_requests.task_id);

-- Attribute secondary-thread task messages to their owning thread's effective
-- Agent in the dashboard event log rather than always Main's Agent.
DROP TRIGGER IF EXISTS dashboard_task_message_insert;
CREATE TRIGGER dashboard_task_message_insert
AFTER INSERT ON task_messages
WHEN NEW.role IN ('user', 'assistant')
BEGIN
    INSERT INTO dashboard_events (
        event_id, event_kind, occurred_at, project_id, project_name,
        agent_id, agent_name, source_kind, source_label,
        target_type, target_id, target_title, href, severity,
        needs_attention, preview
    )
    SELECT
        'task-message:' || NEW.id,
        CASE WHEN NEW.role = 'assistant' THEN 'agent_response' ELSE 'task_message' END,
        COALESCE(strftime('%Y-%m-%dT%H:%M:%fZ', NEW.timestamp),
                 strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        t.project_id, p.name, COALESCE(th.agent_id, t.agent_id), a.name,
        CASE WHEN NEW.role = 'assistant' THEN 'agent' ELSE 'user' END,
        CASE WHEN NEW.role = 'assistant' THEN COALESCE(a.name, 'Agent') ELSE 'You' END,
        'task', t.id, t.title, '/tasks/' || t.id,
        'info', 0,
        CASE WHEN trim(NEW.content) = '' THEN 'Image attachment'
             ELSE substr(trim(replace(replace(NEW.content, char(10), ' '), char(13), ' ')), 1, 240)
        END
    FROM tasks t
    LEFT JOIN task_threads th ON th.id = NEW.thread_id AND th.task_id = t.id
    LEFT JOIN projects p ON p.id = t.project_id
    LEFT JOIN agents a ON a.id = COALESCE(th.agent_id, t.agent_id)
    WHERE t.id = NEW.task_id AND t.hidden = 0;
END;

DROP TRIGGER IF EXISTS dashboard_task_message_update;
CREATE TRIGGER dashboard_task_message_update
AFTER UPDATE OF content ON task_messages
WHEN NEW.role IN ('user', 'assistant')
 AND NEW.content != OLD.content
 AND trim(NEW.content) != ''
BEGIN
    INSERT INTO dashboard_events (
        event_id, event_kind, occurred_at, project_id, project_name,
        agent_id, agent_name, source_kind, source_label,
        target_type, target_id, target_title, href, severity,
        needs_attention, preview
    )
    SELECT
        'task-message:' || NEW.id,
        CASE WHEN NEW.role = 'assistant' THEN 'agent_response' ELSE 'task_message' END,
        strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
        t.project_id, p.name, COALESCE(th.agent_id, t.agent_id), a.name,
        CASE WHEN NEW.role = 'assistant' THEN 'agent' ELSE 'user' END,
        CASE WHEN NEW.role = 'assistant' THEN COALESCE(a.name, 'Agent') ELSE 'You' END,
        'task', t.id, t.title, '/tasks/' || t.id,
        'info', 0,
        substr(trim(replace(replace(NEW.content, char(10), ' '), char(13), ' ')), 1, 240)
    FROM tasks t
    LEFT JOIN task_threads th ON th.id = NEW.thread_id AND th.task_id = t.id
    LEFT JOIN projects p ON p.id = t.project_id
    LEFT JOIN agents a ON a.id = COALESCE(th.agent_id, t.agent_id)
    WHERE t.id = NEW.task_id AND t.hidden = 0;
END;
