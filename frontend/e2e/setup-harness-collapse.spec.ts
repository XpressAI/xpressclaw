import { expect, test } from '@playwright/test';

// Installed entries come first, mirroring the server's agent-catalog sort.
// The page appends a synthetic "Other ACP harness" entry after these.
const catalog = {
	agents: [
		{
			kind: 'codex', name: 'Codex', mark: 'C', description: 'Codex over ACP.',
			command: ['codex-acp'], login_command: 'codex login', install_url: 'https://developers.openai.com/codex/cli/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-codex:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-codex-docker:latest',
			installed: true, configured: true, status: 'ready', executable: 'codex',
		},
		{
			kind: 'claude-code', name: 'Claude Code', mark: 'CC', description: 'Claude Code over ACP.',
			command: ['claude-acp'], login_command: 'claude login', install_url: 'https://docs.anthropic.com/claude-code',
			image: 'ghcr.io/xpressai/xpressclaw-runner-claude:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-claude-docker:latest',
			installed: true, configured: false, status: 'sign_in', executable: 'claude',
		},
		{
			kind: 'opencode', name: 'OpenCode', mark: 'O', description: 'OpenCode over ACP.',
			command: ['opencode', 'acp'], login_command: 'opencode auth login', install_url: 'https://opencode.ai/docs/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-opencode-docker:latest',
			installed: false, configured: false, status: 'not_installed', executable: null,
		},
		{
			kind: 'deepseek-harness', name: 'DeepSeek Harness', mark: 'DS',
			description: "DeepSeek Harness through openma-ai's maintained ACP adapter.",
			command: ['dsh-acp'], login_command: 'dsh-acp login',
			install_url: 'https://github.com/openma-ai/deepseek-harness-acp',
			image: 'ghcr.io/xpressai/xpressclaw-runner-deepseek-harness:latest',
			host_image: 'ghcr.io/xpressai/xpressclaw-runner-deepseek-harness-docker:latest',
			installed: false, configured: false, status: 'not_installed', executable: null,
		},
		{
			kind: 'cursor', name: 'Cursor', mark: 'Cu', description: 'Cursor over ACP.',
			command: ['cursor-acp'], login_command: 'cursor login', install_url: 'https://cursor.com/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-cursor:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-cursor-docker:latest',
			installed: false, configured: false, status: 'not_installed', executable: null,
		},
		{
			kind: 'antigravity', name: 'Antigravity', mark: 'AG', description: 'Antigravity over ACP.',
			command: ['agy', 'acp'], login_command: 'agy acp --login', install_url: 'https://antigravity.dev/',
			image: 'ghcr.io/xpressai/xpressclaw-runner-antigravity:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-antigravity-docker:latest',
			installed: false, configured: false, status: 'not_installed', executable: null,
		},
	],
};

test('setup shows installed harnesses plus enough others for four entries, hiding the rest until expanded', async ({ page }) => {
	await page.route('**/api/**', async (route) => {
		const path = new URL(route.request().url()).pathname;
		let body: unknown;
		if (path === '/api/setup/system-info') {
			body = {
				os: 'linux', arch: 'x86_64', working_directory: '/srv/repos/platform',
				ssh_agent_available: false, ssh_agent_socket: null,
			};
		} else if (path === '/api/setup/agent-catalog') {
			body = catalog;
		} else if (path === '/api/setup/check-docker') {
			body = {
				available: true, installed: true, can_start: false, runtime: 'docker',
				version: '29.6.1', socket: '/var/run/docker.sock', rootless: false,
				ssh_agent_forwarding_unsupported_reason: null, error: null,
			};
		} else if (path === '/api/setup/project-environment') {
			body = { path: '/srv/repos/platform', git_remote: 'https://github.com/XpressAI/platform.git', git_uses_ssh: false, suggestions: [] };
		} else {
			body = {};
		}
		await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
	});

	await page.goto('/setup?mode=add-session');

	// Both installed harnesses and the first two not-installed ones are shown.
	await expect(page.getByRole('button', { name: /Codex/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /Claude Code/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /OpenCode/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /DeepSeek Harness/ })).toBeVisible();

	// Remaining not-installed harnesses (and the custom entry) stay hidden.
	await expect(page.getByRole('button', { name: /Cursor/ })).toHaveCount(0);
	await expect(page.getByRole('button', { name: /Antigravity/ })).toHaveCount(0);
	await expect(page.getByRole('button', { name: /Other ACP harness/ })).toHaveCount(0);

	const expand = page.getByRole('button', { name: /Show 3 more harnesses/ });
	await expect(expand).toBeVisible();
	await expand.click();

	await expect(page.getByRole('button', { name: /Cursor/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /Antigravity/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /Other ACP harness/ })).toBeVisible();

	const collapse = page.getByRole('button', { name: /Show fewer harnesses/ });
	await expect(collapse).toBeVisible();
	await collapse.click();

	await expect(page.getByRole('button', { name: /Cursor/ })).toHaveCount(0);
	await expect(page.getByRole('button', { name: /Codex/ })).toBeVisible();
});
