import { defineConfig, devices } from '@playwright/test';

// The executable override is Chromium-specific. It is spread into the Chromium
// projects only; putting it in the top-level `use` would hand the Chromium
// binary to the WebKit browser type, which fails at launch.
const chromiumExecutablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH;
const chromiumLaunch = chromiumExecutablePath ? { launchOptions: { executablePath: chromiumExecutablePath } } : {};

export default defineConfig({
	testDir: './e2e',
	fullyParallel: true,
	forbidOnly: Boolean(process.env.CI),
	retries: process.env.CI ? 2 : 0,
	reporter: process.env.CI ? 'github' : 'list',
	use: {
		baseURL: 'http://127.0.0.1:4173',
		trace: 'retain-on-failure',
		// API mocks must stay in Playwright's request routing layer.
		serviceWorkers: 'block',
	},
	projects: [
		{
			name: 'mermaid-webkit',
			use: { ...devices['Desktop Safari'] },
			testMatch: /mermaid\.spec\.ts/,
		},
		{
			name: 'downloads-webkit',
			use: { ...devices['Desktop Safari'] },
			testMatch: /file-downloads\.spec\.ts/,
		},
		{
			name: 'speech-webkit',
			use: { ...devices['Desktop Safari'] },
			testMatch: /speech\.spec\.ts/,
		},
		{
			name: 'chromium',
			use: { ...devices['Desktop Chrome'], ...chromiumLaunch },
		},
		// Safari and the desktop app's WKWebView are supported engines, and
		// gesture handling is where engines differ most, so tab dragging and
		// external links run on WebKit as well as Chromium.
		{
			name: 'webkit',
			use: { ...devices['Desktop Safari'] },
			testMatch: /workspace\.spec\.ts/,
			// Tab gestures, mobile editing and external links run on both engines.
			grep: /Markdown preview renders|MCP header form saves|Linux window controls|dragging a tab|keyboard tab dragging|abandons the drag|marks where it will land|compact tab strip|compact strip|never starts a drag|freshly split pane|drag in flight|deleted mid-drag|touch swipe|mobile editing|adaptive workspace|external links|project workflow schedules|workflow connections|delegated worker results await parent acceptance|delegated work keeps coordination replies runnable|prerequisite waits explain queued messages|Agent sign-in|attempt errors|phone task transcript|Project cleanup/,
		},
		// Chromium can inject real touch input through CDP, including native
		// panning, which WebKit's driver cannot; this profile reproduces phone
		// scrolling faithfully enough to catch a drag sensor that blocks it.
		{
			name: 'touch-chromium',
			use: { ...devices['iPhone 14'], browserName: 'chromium', ...chromiumLaunch },
			testMatch: /workspace\.spec\.ts/,
			grep: /touch swipe/,
		},
	],
	webServer: {
		command: 'npm run dev -- --host 127.0.0.1 --port 4173',
		url: 'http://127.0.0.1:4173',
		reuseExistingServer: !process.env.CI,
	},
});
