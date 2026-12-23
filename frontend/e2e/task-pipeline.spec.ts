import { expect, test } from '@playwright/test';

test('runs a multi-stage pipeline on an existing task and switches to the first stage thread', async ({ page }) => {
	const stamp = '2026-12-23T06:30:00Z';
	let taskStage: string | null = null;
	const threads = [
		{
			id: 'task-pipe',
			task_id: 'task-pipe',
			title: 'Main',
			kind: 'main',
			agent_id: 'gpt-planner',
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
	const messagesByThread = new Map<string, Array<Record<string, unknown>>>([
		[
			'task-pipe',
			[
				{
					id: 1,
					task_id: 'task-pipe',
					thread_id: 'task-pipe',
					role: 'assistant',
					agent_id: 'gpt-planner',
					content: 'Brainstorm summary ready for pipeline execution.',
					timestamp: stamp,
					attachments: [],
					visualizations: [],
				},
			],
		],
	]);
	const runRequests: Array<Record<string, unknown>> = [];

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
				agent_count: 4,
				conversation_count: 0,
				task_count: 1,
				icon: null,
			}];
		} else if (path === '/api/agents') {
			data = [
				{ id: 'gpt-planner', name: 'gpt-planner', title: 'GPT Planner', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'codex' }, tools: [], model: 'codex' },
				{ id: 'opus-coder', name: 'opus-coder', title: 'Opus Coder', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'claude' }, tools: [], model: 'claude' },
				{ id: 'gemini-qa', name: 'gemini-qa', title: 'Gemini QA', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'antigravity' }, tools: [], model: 'gemini' },
				{ id: 'claude-rev', name: 'claude-rev', title: 'Claude Reviewer', project_id: 'proj-1', status: 'idle', backend: 'native', workspace: '/workspace', runner: { kind: 'claude' }, tools: [], model: 'claude' },
			];
		} else if (path === '/api/workflows' && method === 'GET') {
			data = [
				{
					id: 'wf-saved',
					project_id: 'proj-1',
					name: 'Standard PR Pipeline',
					description: 'Saved workflow',
					yaml_content: '',
					enabled: true,
					default_for_tasks: false,
					version: 1,
					created_at: stamp,
					updated_at: stamp,
					last_triggered_at: null,
					trigger_count: 0,
					trigger_error: null,
				},
			];
		} else if (path === '/api/tasks') {
			data = { tasks: [], counts: { total: 1 } };
		} else if (path === '/api/tasks/attention' || path === '/api/tasks/recent-by-agent') {
			data = { tasks: [] };
		} else if (path === '/api/settings/sync') {
			data = { projects: [] };
		} else if (path === '/api/tasks/task-pipe' && method === 'GET') {
			data = {
				id: 'task-pipe',
				title: 'Add OAuth2 PKCE',
				description: 'Initial exploration',
				status: 'in_progress',
				priority: 5,
				agent_id: 'gpt-planner',
				project_id: 'proj-1',
				parent_task_id: null,
				sop_id: null,
				conversation_id: null,
				default_thread_id: 'task-pipe',
				stage: taskStage,
				threads,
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
			};
		} else if (path === '/api/tasks/task-pipe/run-workflow' && method === 'POST') {
			const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
			runRequests.push(body);
			const stages = (body.stages as Array<{ label: string; agent_id: string; prompt?: string }>) ?? [];
			const first = stages[0] ?? { label: 'Planner', agent_id: 'gpt-planner', prompt: 'Plan' };
			taskStage = first.label;
			const stageThread = {
				id: 'thread-stage-1',
				task_id: 'task-pipe',
				title: first.label,
				kind: 'workflow_step',
				agent_id: first.agent_id,
				status: 'queued',
				fork_source_thread_id: null,
				workflow_step_execution_id: 'exec-1',
				session_config: null,
				context: { origin: 'workflow', session_mode: 'new' },
				active_attempt_id: null,
				sort_order: threads.length,
				created_at: stamp,
				updated_at: stamp,
				completed_at: null,
			};
			threads.push(stageThread);
			messagesByThread.set('thread-stage-1', [
				{
					id: 2,
					task_id: 'task-pipe',
					thread_id: 'thread-stage-1',
					role: 'user',
					content: `${first.prompt ?? ''}\n\nTask context: Add OAuth2 PKCE\nBrainstorm summary ready for pipeline execution.`,
					timestamp: stamp,
					attachments: [],
					visualizations: [],
				},
			]);
			status = 201;
			data = {
				instance_id: 'inst-1',
				workflow_id: 'wf-inline-1',
				task: {
					id: 'task-pipe',
					title: 'Add OAuth2 PKCE',
					description: 'Initial exploration',
					status: 'in_progress',
					priority: 5,
					agent_id: 'gpt-planner',
					project_id: 'proj-1',
					parent_task_id: null,
					sop_id: null,
					conversation_id: null,
					default_thread_id: 'task-pipe',
					stage: taskStage,
					threads,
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
				},
				threads,
				first_thread_id: 'thread-stage-1',
			};
		} else if (path === '/api/tasks/task-pipe/messages' && method === 'GET') {
			const tid = url.searchParams.get('thread_id') ?? 'task-pipe';
			const msgs = messagesByThread.get(tid) ?? [];
			data = { messages: msgs, has_more_before: false, has_more_after: false, total: msgs.length };
		} else if (path === '/api/tasks/task-pipe/activity' && method === 'GET') {
			data = { attempts: [], events: [], delegated_work: [], has_more_before: false, has_more_after: false };
		} else if (path === '/api/tasks/task-pipe/config' && method === 'GET') {
			data = { availability: 'unavailable', context: null, config_options: [], modes: null, pending: {} };
		} else if (path.includes('/workspace/git')) {
			data = { is_git: false, changes: [], worktrees: [] };
		}

		await route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(data) });
	});

	await page.goto('/tasks/task-pipe');
	await expect(page.locator('[data-run-pipeline-button]')).toBeVisible();
	await page.locator('[data-run-pipeline-button]').click();

	const dialog = page.locator('[data-run-pipeline-dialog]');
	await expect(dialog).toBeVisible();
	await expect(dialog.locator('[data-pipeline-stage-row]')).toHaveCount(4);
	await expect(dialog.getByLabel('Stage 1 label')).toHaveValue('Planner');
	await expect(dialog.getByLabel('Stage 2 label')).toHaveValue('Implementer');
	await expect(dialog.getByLabel('Stage 3 label')).toHaveValue('QA');
	await expect(dialog.getByLabel('Stage 4 label')).toHaveValue('Reviewer');

	await dialog.getByRole('button', { name: 'Start pipeline' }).click();

	await expect(page).toHaveURL(/\/tasks\/task-pipe\?thread=thread-stage-1$/);
	await expect(page.locator('[data-task-stage]')).toContainText('Planner');
	await expect(page.locator('[data-task-thread-tab="thread-stage-1"]')).toHaveAttribute('aria-selected', 'true');
	await expect(page.getByText('Brainstorm summary ready for pipeline execution.')).toBeVisible();
	expect(runRequests).toHaveLength(1);
	expect(runRequests[0].handoff_thread_id).toBe('task-pipe');
	expect((runRequests[0].stages as unknown[]).length).toBe(4);
});
