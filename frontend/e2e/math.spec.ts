import { expect, test, type Page } from '@playwright/test';

test.use({ serviceWorkers: 'block' });

const timestamp = '2026-11-05T12:00:00Z';
const task = {
	id: 'math-task',
	title: 'Inline math',
	description: '',
	status: 'completed',
	activity_status: 'completed',
	agent_id: 'agent',
	created_at: timestamp,
	updated_at: timestamp,
	context: {},
	depends_on: [],
	dependents: [],
	blocked_by: [],
	ready: true,
};
const conversation = {
	id: 'math-chat',
	title: 'Inline math',
	project_id: null,
	participants: [],
	created_at: timestamp,
	updated_at: timestamp,
};
const message = (content: string, extra = {}) => ({
	id: 1,
	role: 'assistant',
	agent_id: 'agent',
	sender_type: 'agent',
	sender_id: 'agent',
	sender_name: 'Agent',
	content,
	attachments: [],
	created_at: timestamp,
	timestamp,
	...extra,
});

async function mockApi(
	page: Page,
	state: { messages: object[]; speechEnabled?: boolean; speechInputs?: string[] }
) {
	await page.route('**/api/**', (route) => {
		const request = route.request();
		const path = new URL(request.url()).pathname;
		const json = (body: unknown) => route.fulfill({ json: body });
		if (path === '/api/auth/bootstrap') return json({ authenticated: true, authentication_enabled: true, csrf_token: 'test' });
		if (path === '/api/health') return json({ status: 'ok', version: 'test', build: 'test' });
		if (path === '/api/setup/check-docker') return json({ available: true, installed: true });
		if (path === '/api/setup/status') return json({ setup_complete: true });
		if (path === '/api/setup/config') return json({ llm: { providers: [] }, agents: [], mcp_servers: [], system: { budget: { daily: '0' } } });
		if (path === '/api/settings/profile') return json({ name: 'You', avatar: null });
		if (path === '/api/settings/speech') return json({ enabled: state.speechEnabled ?? false });
		if (path === '/api/speech/synthesize') {
			const body = request.postDataJSON() as { input?: string };
			state.speechInputs?.push(body.input ?? '');
			return route.fulfill({ status: 200, contentType: 'audio/mpeg', body: Buffer.from('ID3') });
		}
		if (path === '/api/agents') return json([{ id: 'agent', name: 'Agent', backend: 'codex', status: 'stopped', config: {}, created_at: timestamp }]);
		if (path === '/api/conversations') return json([conversation]);
		if (path === '/api/conversations/math-chat') return json(conversation);
		if (path === '/api/tasks' || path === '/api/tasks/recent-by-agent' || path.endsWith('/subtasks')) return json({ tasks: [], counts: {} });
		if (path === '/api/tasks/counts') return json({});
		if (path === '/api/tasks/math-task') return json(task);
		if (path === '/api/tasks/math-task/activity') return json({ attempts: [], events: [], has_more_before: false, has_more_after: false });
		if (path.endsWith('/messages')) return json(state.messages);
		if (path.endsWith('/events')) return route.fulfill({ contentType: 'text/event-stream', body: ': connected\n\n' });
		return json([]);
	});
}

for (const surface of [
	{ kind: 'tasks', id: 'math-task' },
	{ kind: 'conversations', id: 'math-chat' },
] as const) {
	test(`KaTeX renders inline and display math in ${surface.kind} with fraction borders and mobile scrolling`, async ({ page }, testInfo) => {
		const content = [
			'1. Exact identity $\\sum (H_{128}z)_j = 128 z_0$ cut runtime in half.',
			'2. Scalar **$O(\\text{capacity}\\times\\text{groups})$** grouping replaced by $O(\\text{capacity})$.',
			'3. Delimiters \\(\\alpha + \\beta = \\gamma\\), angle brackets $x <y> z$, and escaped dollars $\\$5 + \\$10 = \\$15$.',
			'',
			'Display block directly after a line:',
			'$$',
			'\\frac{\\sqrt{a_1^2 + a_2^2 + a_3^2 + a_4^2 + a_5^2 + a_6^2 + a_7^2 + a_8^2}}{2} = \\sum_{i=1}^{n} (H_{128}z)_i + \\prod_{j=1}^{m} (x_j + y_j)',
			'$$',
			'',
			'\\[',
			'E = mc^2',
			'\\]',
		].join('\n');

		await mockApi(page, { messages: [message(content)] });
		await page.goto(`/${surface.kind}/${surface.id}`);

		const assistant = page.locator('[data-message-role="assistant"]');
		const katexNodes = assistant.locator('.katex');
		await expect(katexNodes).toHaveCount(8);
		await expect(assistant.locator('.katex-display')).toHaveCount(2);

		// Raw LaTeX commands should not leak into visible HTML text.
		const visibleText = await assistant.evaluate((node) => {
			const clone = node.cloneNode(true) as HTMLElement;
			clone.querySelectorAll('.katex-mathml').forEach((el) => el.remove());
			return clone.textContent ?? '';
		});
		expect(visibleText).not.toContain('\\sum');
		expect(visibleText).not.toContain('\\text{capacity}');
		expect(visibleText).not.toContain('\\frac');
		expect(visibleText).not.toContain('\uE000');
		expect(visibleText).toContain('capacity');
		expect(visibleText).toContain('groups');

		// DOMPurify preserves KaTeX SVG radicals and MathML structure (while stripping
		// unsafe MathML <annotation> tags), and angle-bracket math renders properly.
		await expect(assistant.locator('.katex svg').first()).toBeVisible();
		await expect(assistant.locator('.katex-mathml math')).toHaveCount(8);
		const mathmlText = await assistant.locator('.katex-mathml').first().textContent();
		expect(mathmlText ?? '').not.toContain('\\sum');
		expect(visibleText).toContain('x<y>z');

		// Bold wrapping around inline math stays bold.
		await expect(assistant.locator('strong .katex')).toHaveCount(1);

		// Fraction lines must inherit text color in both light and dark themes rather than Tailwind's faint --border.
		for (const dark of [false, true]) {
			await page.evaluate((isDark) => document.documentElement.classList.toggle('dark', isDark), dark);
			const fracColors = await assistant.locator('.katex .frac-line').first().evaluate((line) => {
				const styles = getComputedStyle(line);
				return { color: styles.color, borderBottomColor: styles.borderBottomColor };
			});
			expect(fracColors.borderBottomColor).toBe(fracColors.color);
			await assistant.screenshot({ path: testInfo.outputPath(`${surface.kind}-${dark ? 'dark' : 'light'}.png`) });
		}
		await page.evaluate(() => document.documentElement.classList.remove('dark'));

		// Wide display equations scroll inside .katex-display instead of overflowing mobile viewports.
		await page.setViewportSize({ width: 390, height: 844 });
		const displayBlock = assistant.locator('.katex-display').first();
		await displayBlock.scrollIntoViewIfNeeded();
		await expect(displayBlock).toHaveCSS('overflow-x', 'auto');
		expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
	});
}

test('Currency, code blocks, raw HTML, and untrusted LaTeX are handled safely', async ({ page }) => {
	const content = [
		'Budget is $5 and $10, or ($5) to ($10), or $5-$10, or $100/$200.',
		'',
		'Escaped dollar stays literal: \\$x$.',
		'',
		'Inline code `$O(n)$` and fenced block:',
		'```tex',
		'$$',
		'\\sum_{i=1}^n i',
		'$$',
		'```',
		'',
		'Raw HTML beside math: <div>kept-as-text</div> and $a < b$.',
		'',
		'Untrusted macros: $\\href{javascript:alert(1)}{click}$ and $\\htmlClass{injected-katex-class}{x}$ and $<img src=x onerror=alert(1)>$.',
		'',
		'Broken syntax degrades cleanly: $\\unknowncommand{1} + 2$.',
	].join('\n');

	await mockApi(page, { messages: [message(content)] });
	await page.goto('/conversations/math-chat');

	const assistant = page.locator('[data-message-role="assistant"]');

	// Only the 5 real math expressions render as KaTeX (currency and code stay untouched).
	await expect(assistant.locator('.katex')).toHaveCount(5);

	// Currency and escaped dollar stay literal text.
	const paragraphs = await assistant.locator('p').allTextContents();
	expect(paragraphs[0]).toContain('$5 and $10');
	expect(paragraphs[0]).toContain('($5) to ($10)');
	expect(paragraphs[0]).toContain('$5-$10');
	expect(paragraphs[0]).toContain('$100/$200');
	expect(paragraphs[1]).toContain('$x$');

	// Inline code and fenced code block stay raw.
	await expect(assistant.locator('code').first()).toHaveText('$O(n)$');
	await expect(assistant.locator('pre code')).toContainText('\\sum_{i=1}^n i');

	// Raw HTML stays escaped text and XSS payloads do not create elements or javascript: links.
	await expect(assistant).toContainText('<div>kept-as-text</div>');
	await expect(assistant.locator('img')).toHaveCount(0);
	await expect(assistant.locator('a[href^="javascript:"]')).toHaveCount(0);
	await expect(assistant.locator('.injected-katex-class')).toHaveCount(0);
});

test('Speech synthesis reads rendered math once without raw LaTeX annotations', async ({ page }) => {
	const speechInputs: string[] = [];
	await mockApi(page, {
		messages: [message('Complexity is $O(\\text{capacity})$ here.')],
		speechEnabled: true,
		speechInputs,
	});
	await page.goto('/conversations/math-chat');

	const readButton = page.locator('[data-message-role="assistant"]').getByRole('button', { name: /Read/i });
	await readButton.click();

	await expect.poll(() => speechInputs.length).toBeGreaterThan(0);
	expect(speechInputs[0]).not.toContain('\\text');
	expect(speechInputs[0]).toContain('Complexity is');
	expect(speechInputs[0]).toContain('O(capacity)');
	// Should appear once (not duplicated by MathML + HTML).
	expect(speechInputs[0].split('capacity').length - 1).toBe(1);
});

test('Emphasis and strikethrough wrap backslash- and dollar-delimited math cleanly', async ({ page }) => {
	const content = [
		'*Evaluate \\(a*b\\) now*',
		'',
		'**Compute \\[a*b\\] now**',
		'',
		'_Compare \\(a_1 + a_2\\) and $b_1 * b_2$ here_',
		'',
		'~~Strike \\(a~~b\\) here~~',
		'',
		'*Code `\\(a*b\\)` stays raw*',
		'',
		// These two paragraphs produce identical Marked maskedSrc ("*foo ++a*b++ bar*");
		// the cache must not reuse the non-math mask from the first paragraph.
		'*foo \\*a*b\\* bar*',
		'',
		'*foo \\(a*b\\) bar*',
	].join('\n');

	await mockApi(page, { messages: [message(content)] });
	await page.goto('/conversations/math-chat');

	const assistant = page.locator('[data-message-role="assistant"]');
	await expect(assistant.locator('.katex')).toHaveCount(6);

	// Outer emphasis and strikethrough stay intact instead of splitting on inner `*`, `_`, or `~~`.
	await expect(assistant.locator('em').nth(0).locator('.katex')).toHaveCount(1);
	await expect(assistant.locator('em').nth(0)).toContainText('Evaluate');
	await expect(assistant.locator('em').nth(0)).toContainText('now');
	await expect(assistant.locator('strong .katex')).toHaveCount(1);
	await expect(assistant.locator('strong')).toContainText('Compute');
	await expect(assistant.locator('strong')).toContainText('now');
	await expect(assistant.locator('em').nth(1).locator('.katex')).toHaveCount(2);
	await expect(assistant.locator('em').nth(1)).toContainText('here');
	await expect(assistant.locator('del .katex')).toHaveCount(1);
	await expect(assistant.locator('del')).toContainText('here');
	await expect(assistant.locator('em').nth(2).locator('code')).toHaveText('\\(a*b\\)');
	await expect(assistant.locator('em').nth(2).locator('.katex')).toHaveCount(0);
	await expect(assistant.locator('em').last().locator('.katex')).toHaveCount(1);
	await expect(assistant.locator('em').last()).toContainText('foo');
	await expect(assistant.locator('em').last()).toContainText('bar');
});

for (const surface of [
	{ kind: 'tasks', id: 'math-task', scroller: '[data-task-transcript-scroll]' },
	{ kind: 'conversations', id: 'math-chat', scroller: '[data-conversation-message-pane]' },
] as const) {
	test(`Wide inline math and tables scroll inside the message box instead of the ${surface.kind} chat window`, async ({ page }) => {
		const wideInlineMath =
			'Before wide content: $AB/cacheprobe.py\\text{ and keep old checksum intact } + \\sum_{i=1}^{n} (H_{128}z)_i + \\prod_{j=1}^{m} (x_j + y_j + z_j + w_j) + \\text{very-long-unbreakable-command-path-segment-alpha-beta-gamma-delta-epsilon-zeta-eta-theta}$ after wide content.';
		const wideTable = [
			'| ColumnA | ColumnB | ColumnC | ColumnD | ColumnE | ColumnF |',
			'| --- | --- | --- | --- | --- | --- |',
			'| very-long-unbreakable-cell-value-one-0001 | very-long-unbreakable-cell-value-two-0002 | very-long-unbreakable-cell-value-three-0003 | very-long-unbreakable-cell-value-four-0004 | very-long-unbreakable-cell-value-five-0005 | very-long-unbreakable-cell-value-six-0006 |',
		].join('\n');

		await mockApi(page, {
			messages: [
				message(wideInlineMath, {
					id: 1,
					role: 'user',
					sender_type: 'user',
					sender_id: 'user',
					sender_name: 'You',
				}),
				message(wideTable, {
					id: 2,
					role: 'assistant',
					sender_type: 'agent',
					sender_id: 'agent',
					sender_name: 'Agent',
				}),
			],
		});
		await page.setViewportSize({ width: 960, height: 720 });
		await page.goto(`/${surface.kind}/${surface.id}`);

		const scroller = page.locator(surface.scroller);
		const userProse = page.locator('[data-message-role="user"] .prose-chat');
		const assistantProse = page.locator('[data-message-role="assistant"] .prose-chat');

		await expect(userProse.locator('.katex')).toHaveCount(1);
		await expect(assistantProse.locator('table')).toHaveCount(1);

		// The outer chat transcript must stay strictly vertical (no horizontal overflow).
		const scrollerMetrics = await scroller.evaluate((el) => ({
			clientWidth: el.clientWidth,
			scrollWidth: el.scrollWidth,
			overflowX: getComputedStyle(el).overflowX,
		}));
		expect(scrollerMetrics.overflowX).toBe('hidden');
		expect(scrollerMetrics.scrollWidth).toBeLessThanOrEqual(scrollerMetrics.clientWidth);

		// Each wide message box owns its own horizontal scrolling.
		for (const prose of [userProse, assistantProse]) {
			const metrics = await prose.evaluate((el) => {
				el.scrollLeft = 80;
				return {
					clientWidth: el.clientWidth,
					scrollWidth: el.scrollWidth,
					scrollLeft: el.scrollLeft,
					overflowX: getComputedStyle(el).overflowX,
				};
			});
			expect(metrics.overflowX).toBe('auto');
			expect(metrics.scrollWidth).toBeGreaterThan(metrics.clientWidth);
			expect(metrics.scrollLeft).toBeGreaterThan(0);
		}
	});
}
