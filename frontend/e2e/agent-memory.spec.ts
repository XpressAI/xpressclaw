import { expect, test, type Page } from '@playwright/test';

async function setupAgentMemoryMocks(
	page: Page,
	options: { runtime?: 'podman' | 'docker'; memoryTotalMb?: number; initialLimitMb?: number | null } = {},
) {
	const runtime = options.runtime ?? 'podman';
	const memoryTotalMb = options.memoryTotalMb ?? 3870;
	let savedMemoryLimitMb: number | null | undefined = options.initialLimitMb ?? null;
	const patchRequests: Array<Record<string, unknown>> = [];
	const stamp = '2026-12-21T04:00:00Z';

	await page.addInitScript(() => {
		localStorage.removeItem('xpressclaw.workspace.v1');
	});

	await page.route('**/api/**', async (route) => {
		const request = route.request();
		const url = new URL(request.url());
		const path = url.pathname;
		const method = request.method();

		let data: unknown = [];

		if (path === '/api/health') {
			data = { status: 'ok', version: '0.6.6' };
		} else if (path === '/api/setup/status') {
			data = { setup_complete: true };
		} else if (path === '/api/auth/status') {
			data = { authenticated: true, required: false };
		} else if (path === '/api/setup/check-docker') {
			data = {
				available: true,
				installed: true,
				can_start: false,
				runtime,
				version: '5.4.0',
				socket: '/tmp/podman.sock',
				rootless: true,
				memory_total_mb: memoryTotalMb,
				ssh_agent_forwarding_unsupported_reason: null,
				error: null,
			};
		} else if (path === '/api/setup/agent-catalog') {
			data = {
				agents: [{
					kind: 'opencode',
					name: 'OpenCode',
					install_url: 'https://opencode.ai/docs/',
					image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest',
					host_image: 'ghcr.io/xpressai/xpressclaw-runner-opencode-docker:latest',
				}],
			};
		} else if (path === '/api/setup/config') {
			data = {
				agents: [{
					name: 'atlas',
					backend: 'opencode',
					model: null,
					llm: null,
					runner: {
						kind: 'opencode',
						image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest',
						workspace: '/workspace',
						project_name: 'Atlas',
						model: null,
						session_config: {},
						mcp_servers: [],
						environment: {},
						startup_commands: [],
						command: [],
						subscription_auth: true,
						ssh_agent_forwarding: false,
						container_engine: 'none',
						proxy: 'inherit',
						memory_limit_mb: savedMemoryLimitMb,
					},
					tools: ['filesystem', 'shell'],
					skills: [],
					volumes: [],
					budget: null,
					rate_limit: null,
					wake_on: null,
					idle_prompt: null,
				}],
				mcp_servers: [],
			};
		} else if (path === '/api/setup/mcp-servers') {
			data = { servers: [] };
		} else if (path === '/api/projects') {
			data = [{
				id: 'proj-1',
				name: 'Core',
				description: null,
				created_at: stamp,
				updated_at: stamp,
				agent_count: 1,
				conversation_count: 0,
				task_count: 0,
				icon: null,
			}];
		} else if (path === '/api/agents') {
			data = [{
				id: 'atlas',
				name: 'atlas',
				title: 'Atlas',
				project_id: 'proj-1',
				status: 'idle',
				backend: 'opencode',
				workspace: '/workspace',
				runner: {
					kind: 'opencode',
					memory_limit_mb: savedMemoryLimitMb,
				},
				tools: [],
				model: null,
			}];
		} else if (path === '/api/agents/atlas') {
			data = {
				id: 'atlas',
				name: 'atlas',
				title: 'Atlas',
				project_id: 'proj-1',
				status: 'idle',
				backend: 'opencode',
				config: {
					model: null,
					llm: null,
					runner: {
						kind: 'opencode',
						image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest',
						workspace: '/workspace',
						project_name: 'Atlas',
						model: null,
						session_config: {},
						mcp_servers: [],
						environment: {},
						startup_commands: [],
						command: [],
						subscription_auth: true,
						ssh_agent_forwarding: false,
						container_engine: 'none',
						proxy: 'inherit',
						memory_limit_mb: savedMemoryLimitMb,
					},
					tools: ['filesystem', 'shell'],
					skills: [],
					volumes: [],
					budget: null,
					rate_limit: null,
					wake_on: null,
					idle_prompt: null,
				},
			};
		} else if (path === '/api/agents/atlas/config' && method === 'PATCH') {
			const body = JSON.parse(request.postData() ?? '{}') as Record<string, unknown>;
			patchRequests.push(body);
			const runner = body.runner as Record<string, unknown> | undefined;
			if (runner && 'memory_limit_mb' in runner) {
				savedMemoryLimitMb = runner.memory_limit_mb as number | null;
			}
			data = {
				agent: {
					name: 'atlas',
					title: 'Atlas',
					backend: 'opencode',
					runner,
					volumes: body.volumes ?? [],
				},
				needs_restart: false,
			};
		} else if (path === '/api/agents/atlas/environment') {
			data = { preserved_environments: [] };
		} else if (path.startsWith('/api/sessions/atlas/readiness')) {
			data = {
				status: 'ready',
				authentication_status: 'authenticated',
				runner_update: null,
				harness_runtime: null,
			};
		} else if (path.startsWith('/api/sessions/atlas/events')) {
			data = [];
		} else if (path.startsWith('/api/sessions/atlas')) {
			data = { status: 'idle', commands: [] };
		} else if (path === '/api/tasks') {
			data = { tasks: [], counts: { total: 0 } };
		} else if (path === '/api/tasks/attention' || path === '/api/tasks/recent-by-agent') {
			data = { tasks: [] };
		} else if (path === '/api/settings/sync') {
			data = { projects: [] };
		} else if (path.includes('/workspace/git')) {
			data = { is_git: false, changes: [], worktrees: [] };
		}

		await route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify(data),
		});
	});

	return { patchRequests };
}

test('compares agent memory limit against Podman VM RAM and saves custom/preset/unlimited limits', async ({ page }) => {
	const { patchRequests } = await setupAgentMemoryMocks(page, {
		runtime: 'podman',
		memoryTotalMb: 3870,
		initialLimitMb: null,
	});

	await page.goto('/agents/atlas?tab=runner');

	const card = page.locator('[data-agent-memory-card]');
	await expect(card).toBeVisible();
	await expect(card.locator('[data-runtime-memory-summary]')).toContainText('Podman VM RAM: 3.8 GB');

	const select = card.locator('#runner-memory-limit');
	await expect(select).toHaveValue('default');
	await expect(card.locator('[data-memory-comparison="ok"]')).toContainText('2 GB limit fits within the 3.8 GB');

	// Picking 4 GB on a 3.8 GB Podman VM shows a danger warning and Podman resize command.
	await select.selectOption('4096');
	const danger = card.locator('[data-memory-comparison="danger"]');
	await expect(danger).toBeVisible();
	await expect(danger).toContainText('exceeds the 3.8 GB available to your Podman VM');
	await expect(danger).toContainText('podman machine set --memory');

	const saveButton = page.getByRole('button', { name: 'Save Changes' });

	// Save 8 GB preset
	await select.selectOption('8192');
	await saveButton.click();
	await expect.poll(() => patchRequests.length).toBe(1);
	expect((patchRequests[0].runner as Record<string, unknown>).memory_limit_mb).toBe(8192);
	await expect(saveButton).toBeEnabled();

	// Invalid custom input (blank or < 512 MiB) blocks saving instead of resetting to default.
	await select.selectOption('custom');
	const customInput = card.locator('#runner-memory-custom-mb');
	await customInput.fill('');
	await expect(card.getByRole('alert')).toContainText('Enter at least 512 MiB');
	await saveButton.click();
	await expect(customInput).toBeFocused();
	expect(patchRequests.length).toBe(1);

	await customInput.fill('256');
	await expect(card.getByRole('alert')).toContainText('Enter at least 512 MiB');
	await saveButton.click();
	expect(patchRequests.length).toBe(1);

	// Save custom value (6144 MiB)
	await customInput.fill('6144');
	await expect(card.locator('[data-memory-comparison="danger"]')).toContainText('6 GB limit exceeds');
	await saveButton.click();
	await expect.poll(() => patchRequests.length).toBe(2);
	expect((patchRequests[1].runner as Record<string, unknown>).memory_limit_mb).toBe(6144);
	await expect(saveButton).toBeEnabled();

	// Save unlimited (0)
	await select.selectOption('unlimited');
	await expect(card.locator('[data-memory-comparison="warn"]')).toContainText('Unlimited containers can consume all 3.8 GB');
	await saveButton.click();
	await expect.poll(() => patchRequests.length).toBe(3);
	expect((patchRequests[2].runner as Record<string, unknown>).memory_limit_mb).toBe(0);
});
