import { expect, test } from '@playwright/test';

test('shows stage and thread badges on cards and groups board by pipeline stages', async ({ page }) => {
	const stamp = '2026-12-23T06:40:00Z';
	const mockTasks = [
		{
			id: 'task-plan',
			title: 'OAuth2 PKCE spec',
			description: 'Plan PKCE flow',
			status: 'in_progress',
			priority: 5,
			agent_id: 'gpt-planner',
			project_id: 'proj-1',
			parent_task_id: null,
			sop_id: null,
			conversation_id: null,
			default_thread_id: 'task-plan',
			stage: 'Planner',
			thread_count: 2,
			active_thread_count: 1,
			created_at: stamp,
			updated_at: stamp,
			completed_at: null,
			context: null,
			depends_on: [],
			dependents: [],
			blocked_by: [],
			ready: true,
			activity_status: 'in_progress',
			revision: 1,
			planning: { lane: 'working', disabled_reason: null, queued: false, actual_started_at: stamp },
		},
		{
			id: 'task-qa',
			title: 'Caching overhaul',
			description: 'Verify two-tier cache',
			status: 'in_progress',
			priority: 5,
			agent_id: 'gemini-qa',
			project_id: 'proj-1',
			parent_task_id: null,
			sop_id: null,
			conversation_id: null,
			default_thread_id: 'task-qa',
			stage: 'QA',
			thread_count: 4,
			active_thread_count: 1,
			created_at: stamp,
			updated_at: stamp,
			completed_at: null,
			context: null,
			depends_on: [],
			dependents: [],
			blocked_by: [],
			ready: true,
			activity_status: 'in_progress',
			revision: 2,
			planning: { lane: 'working', disabled_reason: null, queued: false, actual_started_at: stamp },
		},
		{
			id: 'task-plain',
			title: 'Fix typo in README',
			description: null,
			status: 'pending',
			priority: 0,
			agent_id: 'gpt-planner',
			project_id: 'proj-1',
			parent_task_id: null,
			sop_id: null,
			conversation_id: null,
			default_thread_id: 'task-plain',
			stage: null,
			thread_count: 1,
			active_thread_count: 0,
			created_at: stamp,
			updated_at: stamp,
			completed_at: null,
			context: null,
			depends_on: [],
			dependents: [],
			blocked_by: [],
			ready: true,
			activity_status: 'pending',
			revision: 1,
			planning: { lane: 'queue', disabled_reason: null, queued: true, actual_started_at: null },
		},
	];

	await page.addInitScript(() => {
		localStorage.removeItem('xpressclaw.workspace.v1');
		localStorage.removeItem('xpressclaw.tasks.boardGroup');
	});

	await page.route('**/api/**', async (route) => {
		const url = new URL(route.request().url());
		const path = url.pathname;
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
			data = [{ id: 'proj-1', name: 'Core', description: null, created_at: stamp, updated_at: stamp, agent_count: 2, conversation_count: 0, task_count: 3, icon: null }];
		} else if (path === '/api/agents') {
			data = [
				{ id: 'gpt-planner', name: 'gpt-planner', title: 'GPT Planner', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'codex' }, tools: [], model: 'codex' },
				{ id: 'gemini-qa', name: 'gemini-qa', title: 'Gemini QA', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'antigravity' }, tools: [], model: 'gemini' },
			];
		} else if (path === '/api/tasks/planning') {
			data = { tasks: mockTasks, total: mockTasks.length, counts: { working: 2, queue: 1 } };
		} else if (path === '/api/tasks') {
			data = { tasks: mockTasks, counts: { in_progress: 2, pending: 1 } };
		} else if (path === '/api/tasks/attention' || path === '/api/tasks/recent-by-agent') {
			data = { tasks: [] };
		} else if (path === '/api/settings/sync') {
			data = { projects: [] };
		}

		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(data) });
	});

	await page.goto('/tasks?view=board');

	// Verify stage and thread badges render on cards in default Lanes board
	const qaCard = page.locator('[data-planning-card="task-qa"]');
	await expect(qaCard.locator('[data-card-stage]')).toHaveText('QA');
	await expect(qaCard.locator('[data-card-threads]')).toContainText('4 threads');

	// Switch to Stages swimlane grouping
	const grouping = page.locator('[data-board-grouping]');
	await grouping.getByRole('button', { name: 'Stages' }).click();

	const stageBoard = page.locator('[data-task-stage-board]');
	await expect(stageBoard).toBeVisible();
	await expect(stageBoard.locator('[data-stage-lane="Planner"] [data-planning-card="task-plan"]')).toBeVisible();
	await expect(stageBoard.locator('[data-stage-lane="QA"] [data-planning-card="task-qa"]')).toBeVisible();
	await expect(stageBoard.locator('[data-stage-lane="Unstaged"] [data-planning-card="task-plain"]')).toBeVisible();
});
