# ADR 050: Multi-Thread Tasks (Decoupling Work Items from ACP Conversations)

**Status:** Proposed for review with this implementation

## Context

XpressClaw currently conflates two distinct concepts into one entity (`tasks`):

1. **The Work Item** — a durable unit of work on the Kanban board (title, spec,
   priority, pull requests, artifacts, team-shareable URL).
2. **An Execution Conversation** — one `(agent_id, runner, ACP native_session_id,
   messages, work_attempts)` thread.

This 1:1 coupling creates three sources of friction:

- **Exploratory-first work does not fit Workflows.** Engineering work often
  starts as an open-ended design discussion on a Task and only later transitions
  into a structured multi-agent pipeline (for example: Planner → Implementer →
  QA → Reviewer). Today, Workflows expect upfront definition and spawn a new
  top-level Task for each step, scattering one piece of work across multiple
  board cards and multiple URLs.
- **Overlapping threading primitives.** Separate-task forks (`POST /api/tasks/{id}/fork`),
  workflow step tasks, workflow `continue` steps (locked to one agent), and
  delegated subtasks all try to work around the single-conversation limit while
  leaving Project Channels (`conversations`) separate.
- **Status friction on completion.** A failed or non-essential side step (such
  as a QA run that could not test one environment) can leave dangling blocked or
  attention-seeking state even after a user explicitly decides the work item is
  done.

Meanwhile, ACP harnesses themselves have no concept of an XpressClaw Task — they
only operate on opaque `native_session_id`s and prompts. Decoupling Tasks from
ACP conversations requires **zero changes to harness implementations**.

## Decision

Introduce **`task_threads`** as a first-class 1..N child entity of `tasks`
(labeled **Threads** in the UI to naturally afford branching/forking and avoid
collision with Project Channels or ACP Sessions), absorbing in-task session
forking and workflow step execution while preserving every existing workspace,
container, message, and saved ACP session via a lossless SQLite migration.

### 1. Data Model (`tasks` + `task_threads`)

- **`tasks` (Work Item):** Remains the single Kanban card and shareable URL.
  Gains `default_thread_id` (pointing to its primary thread) and `stage`
  (optional active pipeline/workflow stage label such as `Plan`, `Implement`,
  `QA`, `Review`).
- **`task_threads` (ACP Conversation inside a Task):**
  - `id`, `task_id` (FK → `tasks`), `title`, `kind` (`main` | `thread` | `fork` |
    `workflow_step`), `agent_id`, `status` (`idle` | `queued` | `in_progress` |
    `waiting_for_input` | `blocked` | `completed` | `cancelled`),
    `fork_source_thread_id`, `workflow_step_execution_id`, `session_config`
    (per-thread model/reasoning overrides), `context`, `active_attempt_id`,
    `sort_order`, timestamps.
- **Execution tables gain `thread_id`:** `task_messages`, `work_attempts`,
  `task_queue`, `session_events`, and `workflow_step_executions` each gain a
  `thread_id` column referencing `task_threads(id)`.

### 2. Lossless Migration (Schema V60)

- For every existing Task, Migration V60 creates one default `main` thread with
  `id = tasks.id`, `task_id = tasks.id`, `title = 'Main'`, `agent_id = tasks.agent_id`,
  and backfills `tasks.default_thread_id = tasks.id`.
- Existing rows in `task_messages`, `work_attempts`, `task_queue`,
  `session_events`, and `workflow_step_executions` are backfilled with
  `thread_id = task_id`.
- Retained agent containers remain keyed by `(installation_id, agent_id)`, and
  all existing `work_attempts.native_session_id` values remain immediately
  resumable.
- Existing single-thread API endpoints (`/api/tasks/{id}/messages`,
  `/api/tasks/{id}/activity`, `/api/tasks/{id}/config`) remain backward
  compatible by defaulting to `task.default_thread_id` when `thread_id` is
  omitted, and accept an optional `thread_id` parameter for thread-scoped calls.

### 3. Absorbing Overlapping Primitives

- **In-task Forking:** Forking a thread (`POST /api/tasks/{id}/threads/{thread_id}/fork`)
  creates a new `kind = 'fork'` thread inside the **same Task**, branching from
  `fork_source_thread_id`'s latest saved native ACP session via `session/fork`.
- **In-task Workflow Steps (default):** Workflows started from New Work or
  attached to an existing Task default to creating one `workflow_step` thread
  per step inside that single Task (updating `task.stage`), keeping one card on
  the board and one shareable Task URL. An opt-in step setting may still spawn a
  separate top-level Task when needed.
- **User Completion Sovereignty:** Threads never block a user from marking a
  Task `completed` or `cancelled`. When a user marks a Task `completed` (or
  `cancelled`), all open/failed threads under that Task are closed/retired so no
  dangling blocked or needs-attention items remain. Passing `force: true` on
  manual task completion also closes remaining non-terminal child subtasks.
- **Channels (`conversations`)** remain distinct as ongoing multi-agent chat
  rooms without a Kanban lifecycle.

### 4. Stacked Delivery Plan

Because every merge to `main` cuts a release, this architecture is delivered as
a 4-PR stack:

1. **PR 1 (`feat/task-threads-1-core`):** ADR-050, Migration V60 + lossless
   backfill, `TaskThreadManager`, thread-scoped `TaskConversation`, `TaskQueue`,
   `SessionManager`, `native.rs` (`session_start`/`build_prompt`), `task_controls`,
   and `/api/tasks/{id}/threads/*` HTTP API + user-override completion.
2. **PR 2 (`feat/task-threads-2-ui`):** Multi-thread `TaskView.svelte` UI
   (thread switcher strip, `+ New thread` with cross-agent handoff, in-task
   `Fork thread`), thread activity/controls scoping, and Force Complete UX.
3. **PR 3 (`feat/task-threads-3-workflows`):** Default in-task workflow step
   threads, "Run workflow / pipeline on this task" from any existing Task, and
   lightweight Stage Pipeline presets.
4. **PR 4 (`feat/task-threads-4-board`):** Task card active stage/thread summary
   and optional stage/swimlane board view.
