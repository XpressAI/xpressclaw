import { expect, test, type Page } from '@playwright/test';

interface MockTask {
	id: string;
	title: string;
	description: string | null;
	status: string;
	priority: number;
	agent_id: string | null;
	project_id: string | null;
	parent_task_id: string | null;
	sop_id: string | null;
	conversation_id: string | null;
	created_at: string;
	updated_at: string;
	completed_at: string | null;
	context: Record<string, unknown> | null;
	depends_on: string[];
	dependents: string[];
	blocked_by: string[];
	ready: boolean;
	activity_status: string;
	revision: number;
}

async function setupForkMocks(page: Page) {
	const stamp = '2026-12-18T12:00:00Z';
	const tasksById = new Map<string, MockTask>([
		[
			'task-no-session',
			{
				id: 'task-no-session',
				title: 'Draft proposal',
				description: null,
				status: 'pending',
				priority: 0,
				agent_id: 'atlas',
				project_id: 'proj-1',
				parent_task_id: null,
				sop_id: null,
				conversation_id: null,
				created_at: stamp,
				updated_at: stamp,
				completed_at: null,
				context: null,
				depends_on: [],
				dependents: [],
				blocked_by: [],
				ready: true,
				activity_status: 'pending',
				revision: 0,
			},
		],
		[
			'task-source',
			{
				id: 'task-source',
				title: 'Investigate caching',
				description: 'Check cache headers',
				status: 'completed',
				priority: 5,
				agent_id: 'atlas',
				project_id: 'proj-1',
				parent_task_id: null,
				sop_id: null,
				conversation_id: null,
				created_at: stamp,
				updated_at: stamp,
				completed_at: stamp,
				context: null,
				depends_on: [],
				dependents: [],
				blocked_by: [],
				ready: true,
				activity_status: 'completed',
				revision: 1,
			},
		],
	]);

	const forkRequests: Array<{ id: string; body: Record<string, unknown> }> = [];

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
				agent_count: 1,
				conversation_count: 0,
				task_count: tasksById.size,
				icon: null,
			}];
		} else if (path === '/api/agents') {
			data = [{
				id: 'atlas',
				name: 'atlas',
				title: 'Atlas',
				project_id: 'proj-1',
				status: 'idle',
				backend: 'native',
				workspace: '/workspace',
				runner: { kind: 'codex' },
				tools: [],
				model: 'codex',
			}];
		} else if (path === '/api/tasks') {
			data = {
				tasks: Array.from(tasksById.values()),
				counts: { total: tasksById.size },
			};
		} else if (path === '/api/tasks/attention' || path === '/api/tasks/recent-by-agent') {
			data = { tasks: [] };
		} else if (path === '/api/settings/sync') {
			data = { projects: [] };
		} else if (path.startsWith('/api/tasks/')) {
			const rest = path.slice('/api/tasks/'.length);
			const [taskId, subroute] = rest.split('/');
			if (!subroute && method === 'GET') {
				const found = tasksById.get(taskId);
				if (found) {
					data = found;
				} else {
					status = 404;
					data = { error: 'Not found' };
				}
			} else if (subroute === 'fork' && method === 'POST') {
				const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
				forkRequests.push({ id: taskId, body });
				const source = tasksById.get(taskId)!;
				const forked: MockTask = {
					...source,
					id: 'task-forked',
					title: typeof body.title === 'string' && body.title.trim()
						? body.title.trim()
						: `Fork: ${source.title}`,
					description: String(body.prompt ?? ''),
					status: 'in_progress',
					completed_at: null,
					activity_status: 'in_progress',
					context: {
						origin: 'task_fork',
						fork_source_task_id: source.id,
						fork_source_task_title: source.title,
					},
				};
				tasksById.set(forked.id, forked);
				status = 201;
				data = forked;
			} else if (subroute === 'messages') {
				const messages = taskId === 'task-forked'
					? [{
						id: 1,
						task_id: taskId,
						role: 'user',
						content: 'Try an alternate caching strategy',
						created_at: stamp,
						attachments: [],
						visualizations: [],
					}]
					: [];
				data = {
					messages,
					has_more_before: false,
					has_more_after: false,
					total: messages.length,
				};
			} else if (subroute === 'activity') {
				const attempts = taskId === 'task-source'
					? [{
						id: 'attempt-1',
						session_id: 'atlas',
						task_id: 'task-source',
						queue_id: 1,
						kind: 'task',
						runner: 'codex',
						status: 'completed',
						prompt: '',
						native_session_id: 'native-thread-1',
						container_id: null,
						result: 'Done',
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
				};
			} else if (subroute === 'config') {
				data = {
					availability: 'unavailable',
					context: null,
					config_options: [],
					modes: null,
					pending: {},
				};
			} else if (subroute === 'directories') {
				data = [];
			} else {
				data = {};
			}
		} else if (path.includes('/workspace/git')) {
			data = { is_git: false, changes: [], worktrees: [] };
		} else if (path.includes('/sessions/')) {
			if (path.endsWith('/events') || path.endsWith('/commands')) {
				data = [];
			} else {
				data = { status: 'idle', commands: [] };
			}
		}

		await route.fulfill({
			status,
			contentType: 'application/json',
			body: JSON.stringify(data),
		});
	});

	return { forkRequests };
}

test('disables Fork session until the task has a saved agent session', async ({ page }) => {
	await setupForkMocks(page);
	await page.goto('/tasks/task-no-session');

	const forkButton = page.locator('[data-fork-session]');
	await expect(forkButton).toBeVisible();
	await expect(forkButton).toBeDisabled();
	await expect(forkButton).toHaveAttribute('title', /saved agent session/i);
});

test('forks a task session via dialog and opens the forked task with lineage badge', async ({ page }) => {
	const { forkRequests } = await setupForkMocks(page);
	await page.goto('/tasks/task-source');

	const forkButton = page.locator('[data-fork-session]');
	await expect(forkButton).toBeVisible();
	await expect(forkButton).toBeEnabled();
	await forkButton.click();

	const dialog = page.locator('[data-fork-session-dialog]');
	await expect(dialog).toBeVisible();

	await dialog.getByLabel('Separate task').check();

	const titleInput = dialog.getByLabel('Title');
	await expect(titleInput).toHaveValue('Fork: Investigate caching');
	await titleInput.fill('Caching experiment B');

	const promptInput = dialog.getByLabel('Prompt');
	await promptInput.fill('Try an alternate caching strategy');
	await dialog.getByRole('button', { name: 'Fork session', exact: true }).click();

	await expect(page).toHaveURL(/\/tasks\/task-forked$/);
	expect(forkRequests).toEqual([
		{
			id: 'task-source',
			body: {
				title: 'Caching experiment B',
				prompt: 'Try an alternate caching strategy',
			},
		},
	]);

	await expect(page.getByText('Forked Agent session')).toBeVisible();
	const sourceLink = page.locator('[data-fork-source-link]');
	await expect(sourceLink).toContainText('Forked from Investigate caching');
	await expect(sourceLink).toHaveAttribute('href', '/tasks/task-source');
});
