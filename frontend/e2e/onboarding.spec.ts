import { expect, test } from '@playwright/test';

const catalog = {
	agents: [
		{
			kind: 'opencode', name: 'OpenCode', mark: 'O', description: 'OpenCode over ACP.',
			command: ['opencode', 'acp'], login_command: 'opencode auth login', install_url: 'https://opencode.ai/docs/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-opencode-docker:latest',
			installed: true, configured: true, status: 'ready', executable: '/Users/me/.opencode/bin/opencode',
		},
		{
			kind: 'codex', name: 'Codex', mark: 'C', description: 'Codex over ACP.',
			command: ['codex-acp'], login_command: 'codex login', install_url: 'https://developers.openai.com/codex/cli/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-codex:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-codex-docker:latest',
			installed: false, configured: false, status: 'not_installed', executable: null,
		},
	],
};

test('onboarding auto-selects ready harness, lets user pick permissive posture, and sends clean Project title', async ({ page }) => {
	let completedPayload: Record<string, unknown> | null = null;
	await page.route('**/api/**', async (route) => {
		const path = new URL(route.request().url()).pathname;
		let body: unknown = {};
		if (path === '/api/setup/system-info') {
			body = {
				os: 'macos', arch: 'aarch64',
				working_directory: '/Users/me',
				home_directory: '/Users/me',
				ssh_agent_available: true, ssh_agent_socket: '/tmp/ssh.sock',
			};
		} else if (path === '/api/setup/agent-catalog') {
			body = catalog;
		} else if (path === '/api/setup/defaults') {
			body = {
				proxy_enabled: true,
				agent_defaults: { proxy: 'inherit', container_engine: 'none', ssh_agent_forwarding: false },
			};
		} else if (path === '/api/setup/check-docker') {
			body = {
				available: true, installed: true, can_start: false, runtime: 'docker',
				version: '29.6.1', socket: '/var/run/docker.sock', rootless: false,
				ssh_agent_forwarding_unsupported_reason: null, error: null,
			};
		} else if (path === '/api/setup/complete') {
			completedPayload = route.request().postDataJSON() as Record<string, unknown>;
			body = { success: true, config_path: '/Users/me/.xpressclaw/xpressclaw.yaml', project_id: 'proj-1' };
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/setup');

	// Ready OpenCode harness is selected automatically instead of not-installed Codex.
	await expect(page.getByText('Use my existing OpenCode login')).toBeVisible();
	// Home directory is not prefilled as a project folder.
	await expect(page.getByText('XpressClaw creates an empty persistent workspace')).toBeVisible();

	// Choosing Permissive enables direct network, host Docker, and host SSH defaults.
	await page.getByRole('button', { name: /Permissive/ }).click();
	await expect(page.getByLabel('Share my host SSH access', { exact: true })).toBeChecked();
	await expect(page.getByLabel(/Give the harness host Docker or Podman access/)).toBeChecked();

	// Name the Project cleanly and submit.
	await page.locator('#project-title').fill('iOS Client');
	await page.getByRole('button', { name: 'Finish setup' }).click();

	await expect.poll(() => completedPayload).not.toBeNull();
	expect(completedPayload).toMatchObject({
		project_title: 'iOS Client',
		proxy_enabled: false,
		agent_defaults: {
			proxy: 'direct',
			container_engine: 'host',
			ssh_agent_forwarding: true,
		},
	});
	const agents = (completedPayload?.agents as Record<string, unknown>[]) ?? [];
	expect(agents[0]).toMatchObject({
		runner_kind: 'opencode',
		project_name: 'OpenCode',
		runner_container_engine: 'host',
		ssh_agent_forwarding: true,
		runner_proxy: 'direct',
	});
});

test('onboarding supports skipping starter Project and saving instance defaults', async ({ page }) => {
	let completedPayload: Record<string, unknown> | null = null;
	await page.route('**/api/**', async (route) => {
		const path = new URL(route.request().url()).pathname;
		let body: unknown = {};
		if (path === '/api/setup/system-info') {
			body = { os: 'linux', arch: 'x86_64', working_directory: '/', home_directory: '/home/me', ssh_agent_available: false, ssh_agent_socket: null };
		} else if (path === '/api/setup/agent-catalog') {
			body = catalog;
		} else if (path === '/api/setup/defaults') {
			body = { proxy_enabled: true, agent_defaults: { proxy: 'inherit', container_engine: 'none', ssh_agent_forwarding: false } };
		} else if (path === '/api/setup/check-docker') {
			body = { available: true, installed: true, can_start: false, runtime: 'docker', version: '29.6.1', ssh_agent_forwarding_unsupported_reason: null };
		} else if (path === '/api/setup/complete') {
			completedPayload = route.request().postDataJSON() as Record<string, unknown>;
			body = { success: true, config_path: '/home/me/.xpressclaw/xpressclaw.yaml', project_id: null };
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/setup');
	await page.getByRole('button', { name: /Permissive/ }).click();
	await page.getByRole('button', { name: 'Skip for now' }).click();

	await expect.poll(() => completedPayload).not.toBeNull();
	expect(completedPayload).toMatchObject({
		agents: [],
		proxy_enabled: false,
		agent_defaults: {
			proxy: 'direct',
			container_engine: 'host',
			ssh_agent_forwarding: true,
		},
	});
});

test('adding an Agent lets the user pick an existing Project and override access to Sandboxed', async ({ page }) => {
	let submitted: Record<string, unknown> | null = null;
	await page.route('**/api/**', async (route) => {
		const path = new URL(route.request().url()).pathname;
		let body: unknown = {};
		if (path === '/api/setup/system-info') {
			body = { os: 'linux', arch: 'x86_64', working_directory: '/srv/repos/api', home_directory: '/home/me', ssh_agent_available: false, ssh_agent_socket: null };
		} else if (path === '/api/setup/agent-catalog') {
			body = catalog;
		} else if (path === '/api/setup/defaults') {
			body = {
				proxy_enabled: false,
				agent_defaults: { proxy: 'direct', container_engine: 'host', ssh_agent_forwarding: true },
			};
		} else if (path === '/api/projects') {
			body = [
				{ id: 'proj-alpha', name: 'Alpha', description: null, icon: null, created_at: '2026-01-01', updated_at: '2026-01-01', agent_ids: [], conversation_count: 0, task_count: 0 },
				{ id: 'proj-beta', name: 'Beta', description: null, icon: null, created_at: '2026-01-02', updated_at: '2026-01-02', agent_ids: [], conversation_count: 0, task_count: 0 },
			];
		} else if (path === '/api/setup/check-docker') {
			body = { available: true, installed: true, can_start: false, runtime: 'docker', version: '29.6.1', ssh_agent_forwarding_unsupported_reason: null };
		} else if (path === '/api/setup/project-environment') {
			body = { path: '/srv/repos/api', git_uses_ssh: false, suggestions: [] };
		} else if (path === '/api/setup/add-session') {
			submitted = route.request().postDataJSON() as Record<string, unknown>;
			body = { success: true, session: 'api-agent-opencode', session_id: 'api-agent-opencode', title: 'api-agent', project_id: 'proj-beta' };
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/setup?mode=add-session');

	// Inherits permissive defaults first.
	await expect(page.getByLabel('Share my host SSH access', { exact: true })).toBeChecked();
	await expect(page.getByLabel(/Give the harness host Docker or Podman access/)).toBeChecked();

	// Pick Beta project and override this agent to Sandboxed.
	await page.getByLabel('Project', { exact: true }).selectOption('proj-beta');
	await page.getByRole('button', { name: /Sandboxed/ }).click();
	await expect(page.getByLabel('Share my host SSH access', { exact: true })).not.toBeChecked();
	await expect(page.getByLabel(/Give the harness host Docker or Podman access/)).not.toBeChecked();

	await page.getByRole('button', { name: 'Create agent' }).click();
	await expect.poll(() => submitted).not.toBeNull();
	expect(submitted).toMatchObject({
		project_id: 'proj-beta',
		runner_kind: 'opencode',
		runner_container_engine: 'none',
		ssh_agent_forwarding: false,
		runner_proxy: 'inherit',
	});
});

test('Settings -> Instance restores inherited proxy mode after disabling default host container-engine access', async ({ page }) => {
	let savedDefaults: Record<string, unknown> | null = null;
	await page.route('**/api/**', async (route) => {
		const url = new URL(route.request().url());
		const path = url.pathname;
		if (path === '/api/setup/defaults' && route.request().method() === 'PUT') {
			savedDefaults = route.request().postDataJSON() as Record<string, unknown>;
			await route.fulfill({
				status: 200,
				contentType: 'application/json',
				body: JSON.stringify(savedDefaults),
			});
			return;
		}
		let body: unknown = [];
		if (path === '/api/auth/bootstrap') {
			body = {
				instance_id: 'inst-1',
				authentication_enabled: false,
				credential_kind: 'disabled',
				authenticated: true,
				csrf_token: null,
			};
		} else if (path === '/api/health') {
			body = { status: 'ok', version: '0.1.0', build: 'test' };
		} else if (path === '/api/setup/config') {
			body = {
				instance: {
					config_path: '/home/me/.xpressclaw/xpressclaw.yaml',
					data_dir: '/home/me/.xpressclaw',
					workspace_dir: '/home/me/.xpressclaw/workspaces',
				},
				llm: { providers: [] },
				agents: [],
				mcp_servers: [],
				system: { budget: { daily: '0', monthly: null, on_exceeded: 'warn' } },
			};
		} else if (path === '/api/settings/instance') {
			body = {
				instance_id: 'inst-1',
				effective: { bind: '127.0.0.1', port: 8935, authentication_enabled: false, allow_unauthenticated_remote: false },
				saved: { bind: '127.0.0.1', port: 8935, authentication_enabled: false, allow_unauthenticated_remote: false },
				restart_required: false,
				credential_kind: 'disabled',
				password_configured: false,
				config_path: '/home/me/.xpressclaw/xpressclaw.yaml',
				data_dir: '/home/me/.xpressclaw',
				workspace_dir: '/home/me/.xpressclaw/workspaces',
				transport_encryption: 'operator_managed',
			};
		} else if (path === '/api/setup/defaults') {
			body = {
				proxy_enabled: false,
				agent_defaults: { proxy: 'direct', container_engine: 'none', ssh_agent_forwarding: false },
			};
		} else if (path === '/api/setup/check-docker') {
			body = { available: true, installed: true, can_start: false, runtime: 'docker', version: '29.6.1' };
		} else if (path === '/api/tasks/counts') {
			body = {};
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/settings/server');

	const proxyCheckbox = page.getByLabel(/Managed network proxy enabled/);
	const hostEngineCheckbox = page.getByLabel(/Host Docker\/Podman access by default/);
	await expect(proxyCheckbox).not.toBeChecked();
	await expect(hostEngineCheckbox).not.toBeChecked();

	// Enable host Docker/Podman (sets direct), then disable it and enable the managed proxy.
	await hostEngineCheckbox.check();
	await hostEngineCheckbox.uncheck();
	await proxyCheckbox.check();

	await page.getByRole('button', { name: 'Save Agent defaults' }).click();
	await expect.poll(() => savedDefaults).not.toBeNull();
	expect(savedDefaults).toMatchObject({
		proxy_enabled: true,
		agent_defaults: {
			proxy: 'inherit',
			container_engine: 'none',
			ssh_agent_forwarding: false,
		},
	});
});

test('onboarding saves setup completion before applying remote listener password and reauthenticating', async ({ page }) => {
	const callOrder: string[] = [];
	let sessionRevoked = false;
	let instancePayload: Record<string, unknown> | null = null;
	let loginPassword: string | null = null;

	await page.route('**/api/**', async (route) => {
		const path = new URL(route.request().url()).pathname;
		const method = route.request().method();
		if (path === '/api/auth/bootstrap') {
			await route.fulfill({
				status: 200,
				contentType: 'application/json',
				body: JSON.stringify({
					instance_id: 'inst-1',
					authentication_enabled: true,
					credential_kind: 'password',
					authenticated: !sessionRevoked,
					csrf_token: sessionRevoked ? null : 'csrf-test',
				}),
			});
			return;
		}
		if (path === '/api/auth/login' && method === 'POST') {
			callOrder.push('auth.login');
			const payload = route.request().postDataJSON() as { credential?: string };
			loginPassword = payload.credential ?? null;
			sessionRevoked = false;
			await route.fulfill({
				status: 200,
				contentType: 'application/json',
				body: JSON.stringify({ authenticated: true, csrf_token: 'csrf-refreshed' }),
			});
			return;
		}
		if (sessionRevoked) {
			await route.fulfill({
				status: 401,
				contentType: 'application/json',
				body: JSON.stringify({ error: 'Authentication required' }),
			});
			return;
		}
		let body: unknown = {};
		if (path === '/api/setup/system-info') {
			body = {
				os: 'linux', arch: 'x86_64',
				working_directory: '/home/me',
				home_directory: '/home/me',
				ssh_agent_available: false, ssh_agent_socket: null,
			};
		} else if (path === '/api/setup/agent-catalog') {
			body = catalog;
		} else if (path === '/api/setup/defaults') {
			body = {
				proxy_enabled: true,
				agent_defaults: { proxy: 'inherit', container_engine: 'none', ssh_agent_forwarding: false },
			};
		} else if (path === '/api/setup/check-docker') {
			body = { available: true, installed: true, can_start: false, runtime: 'docker', version: '29.6.1' };
		} else if (path === '/api/settings/instance' && method === 'GET') {
			body = {
				instance_id: 'inst-1',
				effective: { bind: '127.0.0.1', port: 9123, authentication_enabled: true, allow_unauthenticated_remote: false },
				saved: { bind: '127.0.0.1', port: 9123, authentication_enabled: true, allow_unauthenticated_remote: false },
				restart_required: false,
				credential_kind: 'password',
				password_configured: true,
				config_path: '/home/me/.xpressclaw/xpressclaw.yaml',
				data_dir: '/home/me/.xpressclaw',
				workspace_dir: '/home/me/.xpressclaw/workspaces',
				transport_encryption: 'operator_managed',
			};
		} else if (path === '/api/setup/complete') {
			callOrder.push('setup.complete');
			body = { success: true, config_path: '/home/me/.xpressclaw/xpressclaw.yaml', project_id: 'proj-remote' };
		} else if (path === '/api/settings/instance' && method === 'PUT') {
			callOrder.push('instanceSettings.update');
			instancePayload = route.request().postDataJSON() as Record<string, unknown>;
			// Updating the password revokes all existing sessions on the backend.
			sessionRevoked = true;
			body = {
				instance_id: 'inst-1',
				effective: { bind: '127.0.0.1', port: 9123, authentication_enabled: true, allow_unauthenticated_remote: false },
				saved: { bind: '0.0.0.0', port: 9123, authentication_enabled: true, allow_unauthenticated_remote: false },
				restart_required: true,
				credential_kind: 'password',
				password_configured: true,
				config_path: '/home/me/.xpressclaw/xpressclaw.yaml',
				data_dir: '/home/me/.xpressclaw',
				workspace_dir: '/home/me/.xpressclaw/workspaces',
				transport_encryption: 'operator_managed',
			};
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/setup');
	await page.getByRole('button', { name: /Permissive/ }).click();
	await page.getByLabel(/Allow connections from other devices/).check();
	await page.getByLabel('Require password').check();
	await page.getByPlaceholder(/Set instance password/).fill('correct-horse-battery-staple');
	await page.locator('#project-title').fill('Remote Box');
	await page.getByRole('button', { name: 'Finish setup' }).click();

	await expect.poll(() => callOrder).toEqual([
		'setup.complete',
		'instanceSettings.update',
		'auth.login',
	]);
	expect(instancePayload).toMatchObject({
		bind: '0.0.0.0',
		port: 9123,
		authentication_enabled: true,
		password: 'correct-horse-battery-staple',
	});
	expect(loginPassword).toBe('correct-horse-battery-staple');
});
