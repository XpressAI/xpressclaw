import { expect, test, type Page } from '@playwright/test';

interface MockThread {
	id: string;
	task_id: string;
	title: string;
	kind: string;
	agent_id: string | null;
	status: string;
	fork_source_thread_id: string | null;
	workflow_step_execution_id: string | null;
	session_config: unknown;
	context: Record<string, unknown> | null;
	active_attempt_id: string | null;
	sort_order: number;
	created_at: string;
	updated_at: string;
	completed_at: string | null;
}

interface MockMessage {
	id: number;
	task_id: string;
	thread_id: string;
	agent_id?: string | null;
	role: string;
	content: string;
	timestamp: string;
	attachments: unknown[];
	visualizations: unknown[];
}

async function setupThreadMocks(page: Page) {
	const stamp = '2026-12-23T06:00:00Z';
	let taskStatus = 'in_progress';
	let blockedSubtask = true;
	let nextMsgId = 10;

	const threads: MockThread[] = [
		{
			id: 'task-1',
			task_id: 'task-1',
			title: 'Main',
			kind: 'main',
			agent_id: 'planner',
			status: 'completed',
			fork_source_thread_id: null,
			workflow_step_execution_id: null,
			session_config: null,
			context: null,
			active_attempt_id: null,
			sort_order: 0,
			created_at: stamp,
			updated_at: stamp,
			completed_at: stamp,
		},
	];

	const messagesByThread = new Map<string, MockMessage[]>([
		[
			'task-1',
			[
				{
					id: 1,
					task_id: 'task-1',
					thread_id: 'task-1',
					role: 'user',
					content: 'Design the new caching strategy',
					timestamp: stamp,
					attachments: [],
					visualizations: [],
				},
				{
					id: 2,
					task_id: 'task-1',
					thread_id: 'task-1',
					agent_id: 'planner',
					role: 'assistant',
					content: 'Spec: use two-tier LRU with stale-while-revalidate.',
					timestamp: stamp,
					attachments: [],
					visualizations: [],
				},
			],
		],
	]);

	const createThreadRequests: Array<Record<string, unknown>> = [];
	const forkThreadRequests: Array<{ threadId: string; body: Record<string, unknown> }> = [];
	const statusRequests: Array<Record<string, unknown>> = [];
	const configQueries: Array<string | null> = [];
	const activityQueries: Array<string | null> = [];

	await page.addInitScript(() => {
		localStorage.removeItem('xpressclaw.workspace.v1');
	});

	await page.route('**/api/**', async (route) => {
		const request = route.request();
		const url = new URL(request.url());
		const path = url.pathname;
		const method = request.method();

		let status = 200;
		let data: unknown = [];

		if (path === '/api/health') {
			data = { status: 'ok', version: '0.6.6' };
		} else if (path === '/api/setup/status') {
			data = { setup_complete: true };
		} else if (path === '/api/setup/check-docker') {
			data = { available: true };
		} else if (path === '/api/auth/status') {
			data = { authenticated: true, required: false };
		} else if (path === '/api/projects') {
			data = [{
				id: 'proj-1',
				name: 'Core',
				description: null,
				created_at: stamp,
				updated_at: stamp,
				agent_count: 2,
				conversation_count: 0,
				task_count: 1,
				icon: null,
			}];
		} else if (path === '/api/agents') {
			data = [
				{
					id: 'planner',
					name: 'planner',
					title: 'Planner GPT',
					project_id: 'proj-1',
					status: 'idle',
					backend: 'native',
					workspace: '/workspace',
					runner: { kind: 'codex' },
					tools: [],
					model: 'codex',
				},
				{
					id: 'coder',
					name: 'coder',
					title: 'Implementer Opus',
					project_id: 'proj-1',
					status: 'idle',
					backend: 'native',
					workspace: '/workspace',
					runner: { kind: 'claude' },
					tools: [],
					model: 'claude',
				},
			];
		} else if (path === '/api/tasks') {
			data = { tasks: [], counts: { total: 1 } };
		} else if (path === '/api/tasks/attention' || path === '/api/tasks/recent-by-agent') {
			data = { tasks: [] };
		} else if (path === '/api/settings/sync') {
			data = { projects: [] };
		} else if (path === '/api/tasks/task-1' && method === 'GET') {
			data = {
				id: 'task-1',
				title: 'Caching overhaul',
				description: 'Plan and implement caching',
				status: taskStatus,
				priority: 5,
				agent_id: 'planner',
				project_id: 'proj-1',
				parent_task_id: null,
				sop_id: null,
				conversation_id: null,
				default_thread_id: 'task-1',
				stage: null,
				threads,
				created_at: stamp,
				updated_at: stamp,
				completed_at: taskStatus === 'completed' ? stamp : null,
				context: null,
				depends_on: [],
				dependents: [],
				blocked_by: [],
				ready: true,
				activity_status: taskStatus,
				revision: 1,
			};
		} else if (path === '/api/tasks/task-1/threads' && method === 'POST') {
			const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
			createThreadRequests.push(body);
			const newThread: MockThread = {
				id: 'thread-impl',
				task_id: 'task-1',
				title: String(body.title ?? 'Implementer'),
				kind: 'thread',
				agent_id: String(body.agent_id ?? 'coder'),
				status: 'queued',
				fork_source_thread_id: null,
				workflow_step_execution_id: null,
				session_config: null,
				context: body.handoff_from_thread_id
					? {
						session_mode: 'new',
						handoff_from_thread_id: body.handoff_from_thread_id,
						handoff_from_thread_title: 'Main',
					}
					: { session_mode: 'new' },
				active_attempt_id: null,
				sort_order: threads.length,
				created_at: stamp,
				updated_at: stamp,
				completed_at: null,
			};
			threads.push(newThread);
			const msg: MockMessage = {
				id: nextMsgId++,
				task_id: 'task-1',
				thread_id: newThread.id,
				role: 'user',
				content: `Context handed off from thread "Main":\n\nSpec: use two-tier LRU with stale-while-revalidate.\n\n---\n\n${String(body.prompt ?? '')}`,
				timestamp: stamp,
				attachments: [],
				visualizations: [],
			};
			messagesByThread.set(newThread.id, [msg]);
			status = 201;
			data = { thread: newThread, message: msg, queued: true };
		} else if (path === '/api/tasks/task-1/threads/task-1/fork' && method === 'POST') {
			const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
			forkThreadRequests.push({ threadId: 'task-1', body });
			const forkedThread: MockThread = {
				id: 'thread-fork',
				task_id: 'task-1',
				title: String(body.title ?? 'Fork: Caching overhaul'),
				kind: 'fork',
				agent_id: 'planner',
				status: 'queued',
				fork_source_thread_id: 'task-1',
				workflow_step_execution_id: null,
				session_config: null,
				context: { session_mode: 'fork', fork_source_thread_id: 'task-1' },
				active_attempt_id: null,
				sort_order: threads.length,
				created_at: stamp,
				updated_at: stamp,
				completed_at: null,
			};
			threads.push(forkedThread);
			const msg: MockMessage = {
				id: nextMsgId++,
				task_id: 'task-1',
				thread_id: forkedThread.id,
				role: 'user',
				content: String(body.prompt ?? ''),
				timestamp: stamp,
				attachments: [],
				visualizations: [],
			};
			messagesByThread.set(forkedThread.id, [msg]);
			status = 201;
			data = { thread: forkedThread, message: msg, queued: true };
		} else if (path === '/api/tasks/task-1/messages' && method === 'GET') {
			const threadId = url.searchParams.get('thread_id') ?? 'task-1';
			const msgs = messagesByThread.get(threadId) ?? [];
			data = {
				messages: msgs,
				has_more_before: false,
				has_more_after: false,
				total: msgs.length,
			};
		} else if (path === '/api/tasks/task-1/activity' && method === 'GET') {
			activityQueries.push(url.searchParams.get('thread_id'));
			const threadId = url.searchParams.get('thread_id') ?? 'task-1';
			const attempts = threadId === 'task-1'
				? [{
					id: 'attempt-main-1',
					session_id: 'planner',
					task_id: 'task-1',
					thread_id: 'task-1',
					queue_id: 1,
					kind: 'task',
					runner: 'codex',
					status: 'completed',
					prompt: '',
					native_session_id: 'acp-native-main-1',
					container_id: null,
					result: 'Spec: use two-tier LRU with stale-while-revalidate.',
					error_message: null,
					created_at: stamp,
					started_at: stamp,
					completed_at: stamp,
					context_used: null,
					context_size: null,
				}]
				: [];
			data = {
				attempts,
				events: [],
				delegated_work: [],
				has_more_before: false,
				has_more_after: false,
			};
		} else if (path === '/api/tasks/task-1/config' && method === 'GET') {
			const threadId = url.searchParams.get('thread_id');
			configQueries.push(threadId);
			if (threadId === 'thread-impl') {
				data = {
					availability: 'ready',
					context: { agent_id: 'coder', runner_kind: 'claude' },
					revision: 'rev-impl-1',
					config_options: [
						{
							id: 'model',
							name: 'Model',
							category: 'model',
							type: 'select',
							currentValue: 'claude-opus',
							options: [
								{ value: 'claude-opus', name: 'Claude Opus' },
								{ value: 'claude-sonnet', name: 'Claude Sonnet' },
							],
						},
					],
					modes: null,
					pending: {},
					notice: '',
				};
			} else {
				data = {
					availability: 'unavailable',
					context: null,
					config_options: [],
					modes: null,
					pending: {},
				};
			}
		} else if (path === '/api/tasks/task-1/status' && method === 'PATCH') {
			const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
			statusRequests.push(body);
			if (body.status === 'completed' && blockedSubtask && !body.force) {
				status = 409;
				data = { error: 'all subtasks must be completed first' };
			} else {
				blockedSubtask = false;
				taskStatus = String(body.status ?? 'completed');
				for (const t of threads) t.status = taskStatus;
				data = {
					id: 'task-1',
					title: 'Caching overhaul',
					description: 'Plan and implement caching',
					status: taskStatus,
					priority: 5,
					agent_id: 'planner',
					project_id: 'proj-1',
					parent_task_id: null,
					sop_id: null,
					conversation_id: null,
					default_thread_id: 'task-1',
					stage: null,
					threads,
					created_at: stamp,
					updated_at: stamp,
					completed_at: stamp,
					context: null,
					depends_on: [],
					dependents: [],
					blocked_by: [],
					ready: true,
					activity_status: taskStatus,
					revision: 2,
				};
			}
		} else if (path.includes('/workspace/git')) {
			data = { is_git: false, changes: [], worktrees: [] };
		} else if (path.includes('/sessions/')) {
			data = [];
		}

		await route.fulfill({
			status,
			contentType: 'application/json',
			body: JSON.stringify(data),
		});
	});

	return { createThreadRequests, forkThreadRequests, statusRequests, configQueries, activityQueries };
}

test('creates a cross-agent handoff thread, forks in-task, switches threads, and force-completes', async ({ page }) => {
	const { createThreadRequests, forkThreadRequests, statusRequests, configQueries, activityQueries } = await setupThreadMocks(page);
	await page.goto('/tasks/task-1');

	// Initial Main thread visible with its transcript and explicitly thread-scoped activity
	await expect(page.locator('[data-task-threads-bar]')).toBeVisible();
	await expect(page.locator('[data-task-thread-tab="task-1"]')).toHaveAttribute('aria-selected', 'true');
	await expect(page.getByText('Spec: use two-tier LRU with stale-while-revalidate.')).toBeVisible();
	expect(activityQueries).toContain('task-1');

	// Create a new thread assigned to Implementer Opus with handoff from Main
	await page.locator('[data-new-thread-button]').click();
	const newDialog = page.locator('[data-new-thread-dialog]');
	await expect(newDialog).toBeVisible();
	await newDialog.getByLabel('Title').fill('Implementer');
	await newDialog.getByLabel('Agent').selectOption('coder');
	await expect(newDialog.getByRole('checkbox')).toBeChecked();
	await newDialog.getByLabel('Prompt').fill('Build the two-tier LRU cache.');
	await newDialog.getByRole('button', { name: 'Start thread' }).click();

	await expect(page).toHaveURL(/\/tasks\/task-1\?thread=thread-impl$/);
	await expect(page.locator('[data-task-thread-tab="thread-impl"]')).toHaveAttribute('aria-selected', 'true');
	await expect(page.locator('[data-handoff-source-thread-link]')).toContainText('Handed off from Main');
	await expect(page.getByText('Build the two-tier LRU cache.')).toBeVisible();
	await expect(page.locator('[data-task-transcript]').getByText('Plan and implement caching')).toHaveCount(0);
	expect(createThreadRequests).toEqual([
		{
			title: 'Implementer',
			agent_id: 'coder',
			handoff_from_thread_id: 'task-1',
			prompt: 'Build the two-tier LRU cache.',
		},
	]);
	expect(configQueries).toContain('thread-impl');
	await expect(page.getByText('Claude Opus')).toBeVisible();

	// Switch back to Main via the handoff lineage pill
	await page.locator('[data-handoff-source-thread-link]').click();
	await expect(page).toHaveURL(/\/tasks\/task-1$/);
	await expect(page.locator('[data-task-thread-tab="task-1"]')).toHaveAttribute('aria-selected', 'true');

	// Fork Main in-place as a new thread inside the same task
	await page.locator('[data-fork-session]').click();
	const forkDialog = page.locator('[data-fork-session-dialog]');
	await expect(forkDialog).toBeVisible();
	await expect(forkDialog.getByLabel('New thread in this task')).toBeChecked();
	await forkDialog.getByLabel('Title').fill('Alternative LFU');
	await forkDialog.getByLabel('Prompt').fill('Compare LFU eviction instead.');
	await forkDialog.getByRole('button', { name: 'Fork thread', exact: true }).click();

	await expect(page).toHaveURL(/\/tasks\/task-1\?thread=thread-fork$/);
	await expect(page.locator('[data-task-thread-tab="thread-fork"]')).toHaveAttribute('aria-selected', 'true');
	await expect(page.locator('[data-fork-source-thread-link]')).toContainText('Forked from Main');
	await expect(page.getByText('Compare LFU eviction instead.')).toBeVisible();
	expect(forkThreadRequests).toEqual([
		{
			threadId: 'task-1',
			body: {
				title: 'Alternative LFU',
				prompt: 'Compare LFU eviction instead.',
			},
		},
	]);

	// Attempt to complete -> blocked by subtask (409) -> Force complete succeeds!
	await page.getByRole('button', { name: 'Complete task' }).click();
	const forceBtn = page.locator('[data-force-complete-task]');
	await expect(forceBtn).toBeVisible();
	await forceBtn.click();

	await expect(forceBtn).toBeHidden();
	expect(statusRequests).toEqual([
		{ status: 'completed' },
		{ status: 'completed', force: true },
	]);
});
