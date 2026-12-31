import { expect, test, type Page, type Route } from '@playwright/test';

// Service-worker fetches bypass Playwright's page-level API mocks.
test.use({ serviceWorkers: 'block' });

const timestamp = '2026-09-24T12:00:00Z';
const agent = { id: 'voice-agent', name: 'Voice Agent', title: 'Voice Agent', backend: 'codex', project_id: null, status: 'stopped', config: {}, created_at: timestamp };
const conversation = { id: 'voice-chat', title: 'Voice chat', project_id: null, participants: [], created_at: timestamp, updated_at: timestamp };
const task = { id: 'voice-task', title: 'Voice task', description: '', status: 'completed', activity_status: 'completed', agent_id: agent.id, created_at: timestamp, updated_at: timestamp, context: {}, depends_on: [], dependents: [], blocked_by: [], ready: true };
const defaults = { enabled: true, base_url: 'https://speech.example/v1', has_api_key: true, stt_model: 'local-stt', tts_model: 'local-tts', voice: 'test-voice' };

async function json(route: Route, body: unknown, status = 200) {
	await route.fulfill({ status, json: body });
}

async function mockApi(page: Page, options: { enabled?: boolean; reply?: string; result?: string } = {}) {
	const state = { settings: { ...defaults, enabled: options.enabled ?? true }, saved: [] as Record<string, unknown>[], sent: [] as unknown[] };
	await page.route('**/api/**', async (route) => {
		const request = route.request();
		const path = new URL(request.url()).pathname;
		if (path === '/api/auth/bootstrap') return json(route, { authenticated: true, authentication_enabled: true, csrf_token: 'speech-csrf' });
		if (path === '/api/health') return json(route, { status: 'ok', version: 'test', build: 'test' });
		if (path === '/api/setup/check-docker') return json(route, { available: true, installed: true });
		if (path === '/api/setup/status') return json(route, { setup_complete: true });
		if (path === '/api/setup/config') return json(route, { llm: { providers: [] }, agents: [], mcp_servers: [], system: { budget: { daily: '0' } } });
		if (path === '/api/settings/profile') return json(route, { name: 'You', avatar: null });
		if (path === '/api/settings/speech') {
			if (request.method() === 'PUT') {
				expect(request.headers()['x-xpressclaw-csrf']).toBe('speech-csrf');
				const payload = request.postDataJSON();
				state.saved.push(payload);
				const { api_key, ...fields } = payload;
				state.settings = { ...fields, has_api_key: api_key === undefined ? state.settings.has_api_key : !!api_key };
			}
			return json(route, state.settings);
		}
		if (path === '/api/agents') return json(route, [agent]);
		if (path === '/api/agents/voice-agent') return json(route, agent);
		if (path === '/api/sessions/voice-agent') return json(route, { session: { status: 'idle' }, active_attempts: [], queued_attempts: [], recent_attempts: [], recent_events: [], artifacts: [] });
		if (path === '/api/sessions/voice-agent/readiness') return json(route, { ready: true });
		if (path === '/api/conversations') return json(route, [conversation]);
		if (path === '/api/conversations/voice-chat') return json(route, conversation);
		if (path === '/api/tasks' || path === '/api/tasks/recent-by-agent' || path.endsWith('/subtasks')) return json(route, { tasks: [], counts: {} });
		if (path === '/api/tasks/counts') return json(route, {});
		if (path === '/api/tasks/voice-task') return json(route, task);
		if (path === '/api/tasks/voice-task/activity') return json(route, {
			attempts: options.result ? [{
				id: 'voice-attempt', session_id: agent.id, task_id: task.id, kind: 'message', runner: 'codex',
				status: 'completed', prompt: '', result: options.result, created_at: timestamp, completed_at: timestamp,
			}] : [],
			events: [], has_more_before: false, has_more_after: false
		});
		if (path.endsWith('/messages')) {
			if (request.method() === 'POST') { state.sent.push(request.postDataJSON()); return json(route, {}); }
			return json(route, [1, 2].map((id) => ({
				id, conversation_id: conversation.id, role: 'assistant', sender_type: 'agent', sender_id: agent.id, sender_name: agent.title,
				content: options.reply ?? `Reply **${id}** to read.`, message_type: 'message', metadata: {}, attachments: [], created_at: timestamp, timestamp
			})));
		}
		if (path.startsWith('/api/conversations/') && path.endsWith('/events')) return route.fulfill({ contentType: 'text/event-stream', body: ': connected\n\n' });
		return json(route, []);
	});
	return state;
}

declare global {
	interface Window {
		speechTest: { stopped: number; played: number; closed: number; released: number; deny: boolean; uploaded: string[]; resolvePermission?: () => void; endPlayback?: () => void };
	}
}

async function mockMedia(page: Page, mime = 'audio/webm;codecs=opus', deferredPermission = false) {
	await page.addInitScript(({ mime, deferredPermission }) => {
		window.speechTest = { stopped: 0, played: 0, closed: 0, released: 0, deny: false, uploaded: [] };
		const fetch = window.fetch.bind(window);
		window.fetch = async (input, init) => {
			if (String(input).endsWith('/api/speech/transcriptions') && init?.body instanceof FormData) {
				// WebKit's interception protocol omits file bytes from postData().
				// Inspect the real FormData without replacing the browser upload.
				window.speechTest.uploaded.push(await (init.body.get('file') as Blob).text());
			}
			return fetch(input, init);
		};
		Object.defineProperty(navigator, 'mediaDevices', { configurable: true, value: {
			async getUserMedia() {
				if (window.speechTest.deny) throw new DOMException('Denied', 'NotAllowedError');
				if (deferredPermission) await new Promise<void>((resolve) => { window.speechTest.resolvePermission = resolve; });
				return { getTracks: () => [{ stop: () => { window.speechTest.stopped += 1; } }] };
			}
		} });
		class FakeRecorder {
			state = 'inactive';
			mimeType = mime;
			ondataavailable?: (event: { data: Blob }) => void;
			onstop?: () => void;
			static isTypeSupported(type: string) { return type === mime; }
			start() { this.state = 'recording'; }
			stop() {
				this.state = 'inactive';
				queueMicrotask(() => {
					this.ondataavailable?.({ data: new Blob(['final-recorded-audio'], { type: mime }) });
					this.onstop?.();
				});
			}
		}
		Object.defineProperty(window, 'MediaRecorder', { configurable: true, value: FakeRecorder });
		let inClick = false;
		document.addEventListener('click', () => {
			inClick = true;
			setTimeout(() => { inClick = false; }, 0);
		}, true);
		class FakeAudioContext {
			destination = {};
			async resume() {
				if (!inClick) throw new DOMException('Playback must start during a click', 'NotAllowedError');
			}
			async close() { window.speechTest.closed += 1; }
			async decodeAudioData() { return {}; }
			createBufferSource() {
				const source = {
					onended: null as (() => void) | null,
					connect() {},
					disconnect() { window.speechTest.released += 1; },
					stop() {},
					start() {
						window.speechTest.played += 1;
						window.speechTest.endPlayback = () => source.onended?.();
					}
				};
				return source;
			}
		}
		Object.defineProperty(window, 'AudioContext', { configurable: true, value: FakeAudioContext });
	}, { mime, deferredPermission });
}

test('speech settings save the API key and read aloud voice, and can remove the key', async ({ page }) => {
	const state = await mockApi(page, { enabled: false });
	await page.goto('/settings/speech');
	await expect(page.getByRole('heading', { name: 'Speech', exact: true })).toBeVisible();
	await page.getByRole('radio', { name: /API Access/ }).check();
	await page.getByRole('textbox', { name: 'Transcription API key' }).fill('new-private-key');
	await page.getByRole('button', { name: 'Save API details' }).click();
	await expect(page.getByRole('textbox', { name: 'Transcription API key' })).toHaveValue('');
	expect(state.saved.at(-1)).toMatchObject({ enabled: true, api_key: 'new-private-key' });
	expect(await page.evaluate(() => JSON.stringify({ ...localStorage, ...sessionStorage }))).not.toContain('new-private-key');
	await page.getByLabel('Voice', { exact: true }).fill('another-voice');
	await page.getByRole('button', { name: 'Save read aloud' }).click();
	await expect.poll(() => state.saved.at(-1)?.voice).toBe('another-voice');
	expect(state.saved.at(-1)).not.toHaveProperty('api_key');
	await page.getByRole('button', { name: 'Remove saved key' }).click();
	await expect.poll(() => state.saved.at(-1)?.api_key).toBe('');
});

for (const [path, mime, extension] of [
	['/conversations/voice-chat', 'audio/webm;codecs=opus', 'webm'],
	['/tasks/voice-task', 'audio/mp4', 'mp4'],
	['/', 'audio/webm;codecs=opus', 'webm'],
	['/agents/voice-agent', 'audio/mp4', 'mp4'],
] as const) {
	test(`dictation fills an editable draft without sending: ${path} (${extension})`, async ({ page }) => {
		const state = await mockApi(page);
		await mockMedia(page, mime);
		let uploads = 0;
		await page.route('**/api/speech/transcriptions', async (route) => {
			const request = route.request();
			expect(request.headers()['x-xpressclaw-csrf']).toBe('speech-csrf');
			expect(request.headers()['content-type']).toContain('multipart/form-data; boundary=');
			expect(request.postData()).toContain(`filename="recording.${extension}"`);
			uploads += 1;
			await json(route, { text: ' dictated words ' });
		});
		await page.goto(path);
		const draft = page.locator('textarea').first();
		await draft.fill('Typed words');
		// The microphone is the control immediately before Send in every composer,
		// and it stays there while the recording status is shown.
		const microphone = page.getByRole('button', { name: 'Dictate message' });
		const sendButton = page.getByRole('button', { name: /^Send( message| work)?$/ });
		const gapToSend = async (control: typeof microphone) => {
			const [microphoneBox, sendBox] = [await control.boundingBox(), await sendButton.boundingBox()];
			expect(Math.abs((microphoneBox!.y + microphoneBox!.height / 2) - (sendBox!.y + sendBox!.height / 2))).toBeLessThan(2);
			return sendBox!.x - (microphoneBox!.x + microphoneBox!.width);
		};
		const idleGap = await gapToSend(microphone);
		expect(idleGap).toBeGreaterThanOrEqual(0);
		expect(idleGap).toBeLessThanOrEqual(16);
		await microphone.click();
		await expect(page.getByRole('button', { name: 'Finish dictation' })).toBeVisible();
		expect(await gapToSend(page.getByRole('button', { name: 'Finish dictation' }))).toBe(idleGap);
		await page.getByRole('button', { name: 'Finish dictation' }).click();
		await expect(draft).toHaveValue('Typed words dictated words');
		expect(uploads).toBe(1);
		expect(await page.evaluate(() => window.speechTest.uploaded)).toEqual(['final-recorded-audio']);
		expect(state.sent).toEqual([]);
		expect(await page.evaluate(() => window.speechTest.stopped)).toBe(1);
	});
}

test('cancel stops recording and navigation releases a pending microphone permission', async ({ page }) => {
	await mockApi(page);
	await mockMedia(page, 'audio/webm;codecs=opus', true);
	let uploads = 0;
	await page.route('**/api/speech/transcriptions', async (route) => { uploads += 1; await json(route, { text: 'Must not be inserted' }); });
	await page.goto('/conversations/voice-chat');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(page.getByRole('button', { name: 'Cancel dictation' })).toBeVisible();
	await page.getByRole('button', { name: 'Cancel dictation' }).click();
	await page.evaluate(() => window.speechTest.resolvePermission?.());
	await expect.poll(() => page.evaluate(() => window.speechTest.stopped)).toBe(1);
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await page.evaluate(() => window.speechTest.resolvePermission?.());
	await expect(page.getByRole('button', { name: 'Finish dictation' })).toBeVisible();
	await page.getByRole('button', { name: 'Cancel dictation' }).click();
	await expect.poll(() => page.evaluate(() => window.speechTest.stopped)).toBe(2);
	await expect(page.locator('textarea').first()).toHaveValue('');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	// Client-side navigation unmounts the composer without destroying the mock window.
	await page.getByRole('link', { name: 'Settings', exact: true }).click();
	await expect(page.getByRole('heading', { name: 'Profile', exact: true })).toBeVisible();
	await page.evaluate(() => window.speechTest.resolvePermission?.());
	await expect.poll(() => page.evaluate(() => window.speechTest.stopped)).toBe(3);
	expect(uploads).toBe(0);
});

test('permission and provider failures preserve the typed draft', async ({ page }) => {
	await mockApi(page);
	await mockMedia(page);
	await page.route('**/api/speech/transcriptions', (route) => json(route, { error: 'Speech provider returned HTTP 401.' }, 502));
	await page.goto('/conversations/voice-chat');
	await page.locator('textarea').first().fill('Keep my draft');
	await page.evaluate(() => { window.speechTest.deny = true; });
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(page.getByRole('alert')).toContainText('Microphone access was denied');
	await page.evaluate(() => { window.speechTest.deny = false; });
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(page.getByRole('alert')).toContainText('HTTP 401');
	await expect(page.locator('textarea').first()).toHaveValue('Keep my draft');
});

test('read aloud retries CSRF, reads long prose in chunks, and stops competing playback', async ({ page }) => {
	const prose = 'A sentence to read. '.repeat(350).trim();
	await mockApi(page, { reply: `**${prose}**\n\n\`\`\`ts\nsecretCodeBlock();\n\`\`\`` });
	await mockMedia(page);
	let rejected = false;
	const inputs: string[] = [];
	await page.route('**/api/speech/synthesize', async (route) => {
		expect(route.request().headers()['x-xpressclaw-csrf']).toBe('speech-csrf');
		if (!rejected) { rejected = true; return json(route, { error: 'CSRF token is invalid or expired' }, 403); }
		inputs.push(route.request().postDataJSON().input);
		await route.fulfill({ contentType: 'audio/mpeg', body: Buffer.from('test-audio') });
	});
	await page.goto('/conversations/voice-chat');
	const replies = page.locator('[data-message-role="assistant"]');
	await expect(replies).toHaveCount(2);
	expect(inputs).toEqual([]);
	await replies.first().getByRole('button', { name: 'Read aloud', exact: true }).click();
	await expect.poll(() => page.evaluate(() => window.speechTest.played)).toBe(1);
	await page.evaluate(() => window.speechTest.endPlayback?.());
	await expect.poll(() => page.evaluate(() => window.speechTest.played)).toBe(2);
	expect(inputs.join(' ')).toBe(prose);
	expect(inputs.every((input) => input.length <= 4000)).toBe(true);
	await replies.last().getByRole('button', { name: 'Read aloud', exact: true }).click();
	await expect.poll(() => page.evaluate(() => window.speechTest.played)).toBe(3);
	await expect(replies.first().getByRole('button', { name: 'Read aloud', exact: true })).toBeVisible();
	await replies.last().getByRole('button', { name: 'Stop reading aloud' }).click();
	await expect.poll(() => page.evaluate(() => window.speechTest.released)).toBe(3);
	expect(await page.evaluate(() => window.speechTest.closed)).toBe(2);
});

// Stands in for the browser's Web Speech API, which has no recognition backend in test browsers.
async function mockDeviceRecognition(page: Page, available = true) {
	await page.addInitScript((available) => {
		const scope = window as unknown as Record<string, unknown>;
		delete scope.SpeechRecognition;
		delete scope.webkitSpeechRecognition;
		if (!available) return;
		class FakeRecognition {
			onstart: (() => void) | null = null;
			onresult: ((event: unknown) => void) | null = null;
			onerror: ((event: { error: string }) => void) | null = null;
			onend: (() => void) | null = null;
			start() {
				queueMicrotask(() => {
					this.onstart?.();
					// Chrome reports words while they are still being revised.
					this.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'spoken on' } }] });
				});
			}
			stop() {
				queueMicrotask(() => {
					this.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: ' spoken on the device ' } }] });
					this.onend?.();
				});
			}
			abort() { queueMicrotask(() => { this.onerror?.({ error: 'aborted' }); this.onend?.(); }); }
		}
		scope.webkitSpeechRecognition = FakeRecognition;
	}, available);
}

for (const path of ['/conversations/voice-chat', '/']) {
	test(`device dictation fills the draft without a transcription service: ${path}`, async ({ page }) => {
		const state = await mockApi(page, { enabled: false });
		await mockDeviceRecognition(page);
		let uploads = 0;
		await page.route('**/api/speech/transcriptions', async (route) => { uploads += 1; await json(route, { text: 'Must not be used' }); });
		await page.goto(path);
		const draft = page.locator('textarea').first();
		await draft.fill('Typed words');
		await page.getByRole('button', { name: 'Dictate message' }).click();
		// Words appear in the draft as they are heard, with no status beside the microphone.
		await expect(draft).toHaveValue('Typed words spoken on');
		await expect(page.getByRole('status').filter({ hasText: /Recording|spoken/ })).toHaveCount(0);
		// Enter finishes dictation without sending the message.
		await draft.press('Enter');
		await expect(draft).toHaveValue('Typed words spoken on the device');
		expect(uploads).toBe(0);
		expect(state.sent).toEqual([]);
	});
}

test('speech settings let the device microphone be tried', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await mockDeviceRecognition(page);
	await page.goto('/settings/speech');
	const tryBox = page.locator('[data-dictation-test]');
	await tryBox.getByRole('button', { name: 'Dictate message' }).click();
	await tryBox.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(tryBox.getByRole('textbox', { name: 'Dictation test' })).toHaveValue('spoken on the device');
});

test('onboarding saves the dictation choice and lets API Access be tried in the same box', async ({ page }) => {
	const state = await mockApi(page, { enabled: false });
	await page.route('**/api/setup/status', (route) => json(route, { setup_complete: false }));
	await mockDeviceRecognition(page);
	await mockMedia(page);
	await page.route('**/api/speech/transcriptions', async (route) => { await json(route, { text: 'heard through the API' }); });
	await page.goto('/setup');
	const section = page.locator('[data-setup-dictation]');
	const tryBox = section.locator('[data-dictation-test]');
	await expect(section.getByRole('radio', { name: /Device Microphone/ })).toBeChecked();
	await expect(section.getByRole('textbox', { name: 'Transcription API key' })).toHaveCount(0);
	// Selecting API Access expands its fields.
	await section.getByRole('radio', { name: /API Access/ }).check();
	await expect.poll(() => state.saved.at(-1)?.dictation_source).toBe('service');
	await section.getByRole('textbox', { name: 'Transcription API key' }).fill('onboarding-key');
	await section.getByRole('button', { name: 'Save API details' }).click();
	await expect(section.getByRole('status').filter({ hasText: 'Saved' })).toBeVisible();
	expect(state.saved.at(-1)).toMatchObject({ enabled: true, api_key: 'onboarding-key', base_url: defaults.base_url });
	await expect(page).toHaveURL(/\/setup/);
	await tryBox.getByRole('button', { name: 'Dictate message' }).click();
	await tryBox.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(tryBox.getByRole('textbox', { name: 'Dictation test' })).toHaveValue('heard through the API');
});

test('the saved choice of this device wins over an enabled transcription service', async ({ page }) => {
	const state = await mockApi(page);
	(state.settings as Record<string, unknown>).dictation_source = 'device';
	await mockMedia(page);
	await mockDeviceRecognition(page);
	let uploads = 0;
	await page.route('**/api/speech/transcriptions', async (route) => { uploads += 1; await json(route, { text: 'from the service' }); });
	await page.goto('/conversations/voice-chat');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(page.locator('textarea').first()).toHaveValue('spoken on the device');
	expect(uploads).toBe(0);
});

test('speech controls stay hidden while disabled', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await mockDeviceRecognition(page, false);
	await page.goto('/conversations/voice-chat');
	await expect(page.locator('textarea').first()).toBeVisible();
	await expect(page.getByRole('button', { name: 'Dictate message' })).toHaveCount(0);
	await expect(page.getByRole('button', { name: 'Read aloud', exact: true })).toHaveCount(0);
});

for (const prose of [true, false]) {
	test(`read aloud excludes reasoning and tool details ${prose ? 'from spoken prose' : 'when no prose remains'}`, async ({ page }) => {
		const reply = [
			prose ? 'The **public** answer.' : '',
			'<think>Private completed reasoning.</think>',
			'<tool_call name="private_tool">{"argument":"private tool argument"}</tool_call>',
			prose ? 'The public conclusion.' : '',
			'<think>Private unfinished reasoning.',
		].join('\n\n');
		await mockApi(page, { reply });
		await mockMedia(page);
		const inputs: string[] = [];
		await page.route('**/api/speech/synthesize', async (route) => {
			inputs.push(route.request().postDataJSON().input);
			await route.fulfill({ contentType: 'audio/mpeg', body: Buffer.from('test-audio') });
		});
		await page.goto('/conversations/voice-chat');
		const message = page.locator('[data-message-role="assistant"]').first();
		await expect(message.locator('.ai-inline-trace')).toHaveCount(2);
		await expect(message.locator('.ai-inline-tool')).toHaveCount(1);
		await message.getByRole('button', { name: 'Read aloud', exact: true }).click();
		if (prose) {
			await expect.poll(() => inputs).toEqual(['The public answer. The public conclusion.']);
		} else {
			await expect(message.getByRole('alert')).toContainText('There is no prose to read aloud');
			expect(inputs).toEqual([]);
		}
	});
}

for (const prose of [true, false]) {
	test(`task-result read aloud excludes visualization references ${prose ? 'from spoken prose' : 'when no prose remains'}`, async ({ page }) => {
		const result = [
			prose ? 'The **public** answer.' : '',
			'visualize{"path":"/workspace/private-chart.html","title":"Private chart"}',
			prose ? 'More public detail.' : '',
			'visualize{"path":"/workspace/private-table.html","mode":"wide"}',
			prose ? 'The public conclusion.' : '',
		].join('\n\n');
		await mockApi(page, { result });
		await mockMedia(page);
		const inputs: string[] = [];
		await page.route('**/api/speech/synthesize', async (route) => {
			inputs.push(route.request().postDataJSON().input);
			await route.fulfill({ contentType: 'audio/mpeg', body: Buffer.from('test-audio') });
		});
		await page.goto('/tasks/voice-task');
		const resultSection = page.locator('section:has(> [data-task-result-content])');
		await resultSection.getByRole('button', { name: 'Read aloud', exact: true }).click();
		if (prose) {
			await expect.poll(() => inputs).toEqual(['The public answer. More public detail. The public conclusion.']);
		} else {
			await expect(resultSection.getByRole('alert')).toContainText('There is no prose to read aloud');
			expect(inputs).toEqual([]);
		}
	});
}

for (const [stage, tail] of [
	['tag name', '<tool_call'],
	['opening tag', '<tool_call name="private_tool'],
	['arguments', `<tool_call name="private_tool">{"argument":"${'private tool argument. '.repeat(250)}`],
	['closing tag', '<tool_call name="private_tool">{"argument":"private tool argument"}</tool_ca'],
] as const) {
	for (const prose of [true, false]) {
		test(`read aloud excludes unfinished task tool calls at ${stage} ${prose ? 'from spoken prose' : 'when no prose remains'}`, async ({ page }) => {
			const reply = [
				prose ? 'The **public** answer.' : '',
				'<think>Private completed reasoning.</think>',
				'<tool_call name="completed_tool">{"argument":"completed private argument"}</tool_call>',
				prose ? 'The public conclusion.' : '',
				tail,
			].join('\n\n');
			await mockApi(page, { reply });
			await mockMedia(page);
			const inputs: string[] = [];
			await page.route('**/api/speech/synthesize', async (route) => {
				inputs.push(route.request().postDataJSON().input);
				await route.fulfill({ contentType: 'audio/mpeg', body: Buffer.from('test-audio') });
			});
			await page.goto('/tasks/voice-task');
			const message = page.locator('[data-message-role="assistant"]').first();
			await message.getByRole('button', { name: 'Read aloud', exact: true }).click();
			if (prose) {
				await expect.poll(() => inputs).toEqual(['The public answer. The public conclusion.']);
			} else {
				await expect(message.getByRole('alert')).toContainText('There is no prose to read aloud');
				expect(inputs).toEqual([]);
			}
		});
	}
}

test('cancelled transcription cannot append a late result to the draft', async ({ page }) => {
	await mockApi(page);
	await mockMedia(page);
	let release!: () => void;
	const pending = new Promise<void>((resolve) => { release = resolve; });
	await page.route('**/api/speech/transcriptions', async (route) => {
		await pending;
		await json(route, { text: 'Late transcript' }).catch(() => {});
	});
	await page.goto('/conversations/voice-chat');
	await page.locator('textarea').first().fill('Keep this');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	const upload = page.waitForRequest('**/api/speech/transcriptions');
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	await upload;
	await page.getByRole('button', { name: 'Cancel dictation' }).click();
	release();
	await expect(page.getByRole('button', { name: 'Dictate message' })).toBeEnabled();
	await expect(page.locator('textarea').first()).toHaveValue('Keep this');
});

test('read aloud can cancel generation and recover from a provider error', async ({ page }) => {
	await mockApi(page);
	await mockMedia(page);
	let release!: () => void;
	const pending = new Promise<void>((resolve) => { release = resolve; });
	let requests = 0;
	await page.route('**/api/speech/synthesize', async (route) => {
		requests += 1;
		if (requests === 1) await pending;
		await json(route, { error: 'Speech provider unavailable' }, 502).catch(() => {});
	});
	await page.goto('/conversations/voice-chat');
	const reply = page.locator('[data-message-role="assistant"]').first();
	const generation = page.waitForRequest('**/api/speech/synthesize');
	await reply.getByRole('button', { name: 'Read aloud', exact: true }).click();
	await generation;
	await reply.getByRole('button', { name: 'Stop reading aloud' }).click();
	release();
	await reply.getByRole('button', { name: 'Read aloud', exact: true }).click();
	await expect(reply.getByRole('alert')).toHaveText('Speech provider unavailable');
	expect(await page.evaluate(() => window.speechTest.played)).toBe(0);
	await expect(reply.getByRole('button', { name: 'Read aloud', exact: true })).toBeEnabled();
});

test('read aloud decodes and plays provider audio through the native browser audio context', async ({ page }) => {
	await mockApi(page);
	await page.addInitScript(() => {
		window.speechTest = { stopped: 0, played: 0, closed: 0, released: 0, deny: false, uploaded: [] };
		const NativeAudioContext = window.AudioContext;
		window.AudioContext = class extends NativeAudioContext {
			createBufferSource() {
				const source = super.createBufferSource();
				const start = source.start.bind(source);
				source.start = () => { window.speechTest.played += 1; start(); };
				return source;
			}
		};
	});
	// A short silent PCM clip exercises the real decoder and playback lifecycle.
	const wav = Buffer.alloc(1644);
	wav.write('RIFF', 0); wav.writeUInt32LE(wav.length - 8, 4); wav.write('WAVEfmt ', 8);
	wav.writeUInt32LE(16, 16); wav.writeUInt16LE(1, 20); wav.writeUInt16LE(1, 22);
	wav.writeUInt32LE(8000, 24); wav.writeUInt32LE(16000, 28); wav.writeUInt16LE(2, 32);
	wav.writeUInt16LE(16, 34); wav.write('data', 36); wav.writeUInt32LE(wav.length - 44, 40);
	await page.route('**/api/speech/synthesize', (route) => route.fulfill({ contentType: 'audio/wav', body: wav }));
	await page.goto('/conversations/voice-chat');
	const reply = page.locator('[data-message-role="assistant"]').first();
	await reply.getByRole('button', { name: 'Read aloud', exact: true }).click();
	await expect.poll(() => page.evaluate(() => window.speechTest.played)).toBe(1);
	await expect(reply.getByRole('button', { name: 'Read aloud', exact: true })).toBeVisible();
	await expect(reply.getByRole('alert')).toHaveCount(0);
});

test('device dictation does not duplicate repeated final segments and keeps unfinalized words on stop', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await page.addInitScript(() => {
		const scope = window as unknown as Record<string, unknown>;
		delete scope.SpeechRecognition;
		class CumulativeRecognition {
			onstart: (() => void) | null = null;
			onresult: ((event: unknown) => void) | null = null;
			onerror: ((event: { error: string }) => void) | null = null;
			onend: (() => void) | null = null;
			start() {
				queueMicrotask(() => {
					this.onstart?.();
					// Simulate Chrome Android / WebKit repeating resultIndex = 0 across results,
					// plus an interim tail that is never promoted to isFinal before onend.
					this.onresult?.({
						resultIndex: 0,
						results: [{ isFinal: true, 0: { transcript: 'first phrase' } }],
					});
					this.onresult?.({
						resultIndex: 0,
						results: [
							{ isFinal: true, 0: { transcript: 'first phrase' } },
							{ isFinal: false, 0: { transcript: 'second phrase' } },
						],
					});
				});
			}
			stop() {
				queueMicrotask(() => { this.onend?.(); });
			}
			abort() { queueMicrotask(() => { this.onend?.(); }); }
		}
		scope.webkitSpeechRecognition = CumulativeRecognition;
	});
	await page.goto('/conversations/voice-chat');
	const draft = page.locator('textarea').first();
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('first phrase second phrase');
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	// Only finalized text is kept when finals exist, without duplicating "first phrase".
	await expect(draft).toHaveValue('first phrase');
	await expect(page.getByRole('alert')).toHaveCount(0);
});

test('device dictation keeps interim words if the browser stops without finalizing them', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await page.addInitScript(() => {
		const scope = window as unknown as Record<string, unknown>;
		delete scope.SpeechRecognition;
		class InterimOnlyRecognition {
			onstart: (() => void) | null = null;
			onresult: ((event: unknown) => void) | null = null;
			onerror: ((event: { error: string }) => void) | null = null;
			onend: (() => void) | null = null;
			start() {
				queueMicrotask(() => {
					this.onstart?.();
					this.onresult?.({
						resultIndex: 0,
						results: [{ isFinal: false, 0: { transcript: 'quick note' } }],
					});
				});
			}
			stop() { queueMicrotask(() => { this.onend?.(); }); }
			abort() { queueMicrotask(() => { this.onend?.(); }); }
		}
		scope.webkitSpeechRecognition = InterimOnlyRecognition;
	});
	await page.goto('/conversations/voice-chat');
	const draft = page.locator('textarea').first();
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('quick note');
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(draft).toHaveValue('quick note');
	await expect(page.getByRole('alert')).toHaveCount(0);
});

test('speech settings validate blank API fields and disable test dictation on plain HTTP', async ({ page }) => {
	await mockApi(page, { enabled: true });
	await page.addInitScript(() => {
		Object.defineProperty(window, 'isSecureContext', { configurable: true, value: false });
	});
	await page.goto('/settings/speech');
	const tryBox = page.locator('[data-dictation-test]');
	await expect(tryBox).toContainText('The microphone needs HTTPS or localhost');
	await expect(tryBox.getByRole('button', { name: 'Dictate message' })).toBeDisabled();

	await page.getByRole('textbox', { name: 'Transcription API base URL' }).fill('');
	await page.getByRole('button', { name: 'Save API details' }).click();
	await expect(page.getByRole('alert')).toContainText('Enter both the transcription API base URL and model');
});

test('clicking Send while device dictation is listening preserves spoken text if sending fails', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await mockDeviceRecognition(page);
	await page.route('**/api/conversations/voice-chat/messages', async (route) => {
		if (route.request().method() === 'POST') {
			return json(route, { error: 'Temporary send failure' }, 500);
		}
		return route.fallback();
	});
	await page.goto('/conversations/voice-chat');
	const draft = page.locator('textarea').first();
	await draft.fill('Typed prefix');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('Typed prefix spoken on');
	// Click Send while dictation is still active; sending disables DictationButton,
	// which must stop dictation without restoring the pre-dictation draft.
	await page.getByRole('button', { name: 'Send', exact: true }).click();
	await expect(page.getByRole('button', { name: 'Dictate message' })).toBeEnabled();
	await expect(draft).toHaveValue('Typed prefix spoken on');
});

test('switching task threads while device dictation is listening does not overwrite the destination draft', async ({ page }) => {
	await mockApi(page, { enabled: false });
	const threads = [
		{ id: 'voice-task', task_id: 'voice-task', title: 'Main', kind: 'main', agent_id: agent.id, status: 'completed', fork_source_thread_id: null, workflow_step_execution_id: null, session_config: null, context: null, active_attempt_id: null, sort_order: 0, created_at: timestamp, updated_at: timestamp, completed_at: timestamp },
		{ id: 'voice-thread-2', task_id: 'voice-task', title: 'Follow-up', kind: 'fork', agent_id: agent.id, status: 'completed', fork_source_thread_id: 'voice-task', workflow_step_execution_id: null, session_config: null, context: null, active_attempt_id: null, sort_order: 1, created_at: timestamp, updated_at: timestamp, completed_at: timestamp },
	];
	await page.route('**/api/tasks/voice-task', (route) => json(route, { ...task, default_thread_id: 'voice-task', threads }));
	await page.route('**/api/tasks/voice-task/threads', (route) => json(route, { threads }));
	await page.addInitScript(() => {
		const scope = window as unknown as Record<string, unknown>;
		delete scope.SpeechRecognition;
		class ControllableRecognition {
			onstart: (() => void) | null = null;
			onresult: ((event: unknown) => void) | null = null;
			onerror: ((event: { error: string }) => void) | null = null;
			onend: (() => void) | null = null;
			aborted = false;
			start() {
				scope.__activeRecognition = this;
				queueMicrotask(() => {
					this.onstart?.();
					this.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'main thread speech' } }] });
				});
			}
			stop() { queueMicrotask(() => { this.onend?.(); }); }
			abort() {
				this.aborted = true;
				queueMicrotask(() => { this.onerror?.({ error: 'aborted' }); this.onend?.(); });
			}
		}
		scope.webkitSpeechRecognition = ControllableRecognition;
	});
	await page.goto('/tasks/voice-task');
	const draft = page.locator('textarea').first();
	// Seed a saved draft on the second thread first.
	await page.getByRole('tab', { name: 'Follow-up' }).click();
	await draft.fill('Follow-up draft');
	// Switch back to Main and start live device dictation.
	await page.getByRole('tab', { name: 'Main' }).click();
	await draft.fill('Main prefix');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('Main prefix main thread speech');
	// Switch to Follow-up while still listening, then simulate a late recognition event.
	await page.getByRole('tab', { name: 'Follow-up' }).click();
	await expect(draft).toHaveValue('Follow-up draft');
	await page.evaluate(() => {
		const rec = (window as unknown as { __activeRecognition?: { onresult?: (event: unknown) => void; aborted?: boolean } }).__activeRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'late leaked speech' } }] });
	});
	await expect(draft).toHaveValue('Follow-up draft');
	expect(await page.evaluate(() => Boolean((window as unknown as { __activeRecognition?: { aborted?: boolean } }).__activeRecognition?.aborted))).toBe(true);
	// Switching back to Main shows Main's draft kept the words spoken before switching.
	await page.getByRole('tab', { name: 'Main' }).click();
	await expect(draft).toHaveValue('Main prefix main thread speech');
});

test('manual edits during live device dictation are preserved across progress, finalization, and errors', async ({ page }) => {
	await mockApi(page, { enabled: false });
	await page.addInitScript(() => {
		const scope = window as unknown as Record<string, unknown>;
		delete scope.SpeechRecognition;
		class EditableRecognition {
			onstart: (() => void) | null = null;
			onresult: ((event: unknown) => void) | null = null;
			onerror: ((event: { error: string }) => void) | null = null;
			onend: (() => void) | null = null;
			start() {
				scope.__editableRecognition = this;
				queueMicrotask(() => {
					this.onstart?.();
					this.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'spoken on' } }] });
				});
			}
			stop() {
				queueMicrotask(() => {
					this.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'spoken on the device' } }] });
					this.onend?.();
				});
			}
			abort() { queueMicrotask(() => { this.onerror?.({ error: 'aborted' }); this.onend?.(); }); }
		}
		scope.webkitSpeechRecognition = EditableRecognition;
	});
	await page.goto('/conversations/voice-chat');
	const draft = page.locator('textarea').first();
	await draft.fill('Typed');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('Typed spoken on');

	// Edit the prefix before the live tail; subsequent recognition keeps the edited prefix.
	await draft.fill('Edited spoken on');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'spoken on the' } }] });
	});
	await expect(draft).toHaveValue('Edited spoken on the');

	// Edit inside/after the live tail; finalization appends only new words after the edit.
	await draft.fill('Edited spoken on the!');
	await page.getByRole('button', { name: 'Finish dictation' }).click();
	await expect(draft).toHaveValue('Edited spoken on the! device');

	// Start another dictation, manually edit the draft, and trigger a recognition error;
	// the manual edit must not be reverted.
	await draft.fill('Second note');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('Second note spoken on');
	await draft.fill('Second note edited manually');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onerror?: (event: { error: string }) => void } }).__editableRecognition;
		rec?.onerror?.({ error: 'network' });
	});
	await expect(page.getByRole('alert')).toContainText('Speech recognition could not be reached');
	await expect(draft).toHaveValue('Second note edited manually');

	// Correcting an interim mishearing ("turn write" -> "turn right!") must keep
	// receiving subsequent words even when recognition later revises the absorbed phrase.
	await draft.fill('');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('spoken on');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'turn write' } }] });
	});
	await expect(draft).toHaveValue('turn write');
	await draft.fill('turn right!');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'turn right at the next street then stop' } }] });
	});
	await expect(draft).toHaveValue('turn right! at the next street then stop');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void; onend?: () => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'turn right at the next street then stop now' } }] });
		rec?.onend?.();
	});
	await expect(draft).toHaveValue('turn right! at the next street then stop now');

	// Revising a multi-word absorbed phrase to fewer tokens ("two hundred" -> "200")
	// must not drop the first newly spoken word after the revised phrase.
	await draft.fill('');
	await page.getByRole('button', { name: 'Dictate message' }).click();
	await expect(draft).toHaveValue('spoken on');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'two hundred' } }] });
	});
	await expect(draft).toHaveValue('two hundred');
	await draft.fill('200');
	await page.evaluate(() => {
		const rec = (window as unknown as { __editableRecognition?: { onresult?: (event: unknown) => void; onend?: () => void } }).__editableRecognition;
		rec?.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: '200 dollars please' } }] });
		rec?.onend?.();
	});
	await expect(draft).toHaveValue('200 dollars please');
});

test('Enter only finishes dictation inside the originating composer', async ({ page }) => {
	const state = await mockApi(page, { enabled: false });
	await mockDeviceRecognition(page);
	await page.goto('/settings/speech');
	const tryBox = page.locator('[data-dictation-test]');
	const tryInput = tryBox.getByRole('textbox', { name: 'Dictation test' });
	await tryBox.getByRole('button', { name: 'Dictate message' }).click();
	await expect(tryBox.getByRole('button', { name: 'Finish dictation' })).toBeVisible();
	await expect(tryInput).toHaveValue('spoken on');

	// Pressing Enter in an unrelated form input outside the recording composer must keep
	// dictation running and let the focused form handle Enter normally.
	const voiceInput = page.getByLabel('Voice', { exact: true });
	await voiceInput.fill('custom-voice');
	await voiceInput.press('Enter');
	await expect.poll(() => state.saved.at(-1)?.voice).toBe('custom-voice');
	await expect(tryBox.getByRole('button', { name: 'Finish dictation' })).toBeVisible();

	// Pressing Enter inside the recording composer's own textarea finishes dictation.
	await tryInput.press('Enter');
	await expect(tryInput).toHaveValue('spoken on the device');
	await expect(tryBox.getByRole('button', { name: 'Dictate message' })).toBeVisible();
});
