<script lang="ts">
	import AntigravityAuth from '$lib/components/AntigravityAuth.svelte';
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/stores';
	import { auth, instanceSettings, projects as projectsApi, setup } from '$lib/api';
	import { copyText, openExternal } from '$lib/utils';
	import DirectoryPicker from '$lib/components/DirectoryPicker.svelte';
	import DictationChoice from '$lib/components/DictationChoice.svelte';
	import HostSshAccess from '$lib/components/HostSshAccess.svelte';
	import type {
		AcpAgentCatalogEntry,
		AgentAccessDefaults,
		DockerStatus,
		Project,
		ProjectEnvironmentSuggestion
	} from '$lib/api';

	const customRunner: AcpAgentCatalogEntry = {
		kind: 'custom',
		name: 'Other ACP harness',
		mark: '+',
		description: 'Any containerized coding harness that speaks ACP over stdio.',
		command: [],
		login_command: '',
		install_url: '',
		image: '',
		host_image: '',
		installed: false,
		configured: false,
		status: 'not_installed',
		executable: null
	};

	type InstancePosture = 'guarded' | 'permissive' | 'custom';
	type AgentAccessLevel = 'default' | 'sandboxed' | 'trusted' | 'custom';

	interface DesktopProfile {
		id: string;
		name: string;
		url: string;
		authentication: 'password' | 'startup_token' | 'none';
		local: boolean;
		active: boolean;
		health: string;
	}

	let isAddSession = $derived(
		['add-session', 'add-agent'].includes($page.url.searchParams.get('mode') ?? '')
	);
	let targetProjectId = $derived($page.url.searchParams.get('project_id')?.trim() || '');
	let cancelPath = $derived(
		targetProjectId ? `/projects/${encodeURIComponent(targetProjectId)}` : '/agents'
	);

	// Desktop remote-connection mode (first-run only, opt-in panel on desktop)
	let isDesktop = $state(false);
	let desktopProfiles = $state<DesktopProfile[]>([]);
	let onboardingMode = $state<'local' | 'remote'>('local');
	let remoteProfileName = $state('');
	let remoteProfileUrl = $state('');
	let remoteProfileAuth = $state<'password' | 'startup_token' | 'none'>('password');
	let remoteProfileCredential = $state('');
	let remoteProfileTrustNoAuth = $state(false);
	let remoteSaving = $state(false);
	let remoteError = $state('');

	// Instance posture / defaults (used on first-run setup and inherited when adding agents)
	let instancePosture = $state<InstancePosture>('guarded');
	let defaultProxyEnabled = $state(true);
	let defaultContainerEngine = $state<'none' | 'host'>('none');
	let defaultSshForwarding = $state(false);
	let allowRemoteAccess = $state(false);
	let loadedInstancePort = $state(8935);
	let remoteBindAuth = $state<'none' | 'password'>('none');
	let remoteBindPassword = $state('');
	let remoteBindTrustAck = $state(false);
	let loadedDefaults = $state<AgentAccessDefaults>({
		proxy: 'inherit',
		container_engine: 'none',
		ssh_agent_forwarding: false
	});
	let loadedProxyEnabled = $state(true);

	// Existing projects (used when adding an agent later so we don't mint ugly slug projects)
	let existingProjects = $state<Project[]>([]);
	let projectAssignment = $state<'existing' | 'new'>('new');
	let selectedExistingProjectId = $state('');
	let projectTitle = $state('');
	let lastSuggestedProjectTitle = '';

	// Harness catalog
	let agentCatalog = $state<AcpAgentCatalogEntry[]>([]);
	let agentCatalogLoading = $state(true);
	let runnerOptions = $derived([...agentCatalog, customRunner]);
	const MIN_VISIBLE_RUNNERS = 4;
	let harnessExpanded = $state(false);
	// Installed harnesses are always visible, padded with not-installed ones
	// to at least MIN_VISIBLE_RUNNERS entries. The selected harness stays
	// visible even if it would otherwise be collapsed.
	let visibleRunnerOptions = $derived.by(() => {
		if (harnessExpanded || runnerOptions.length <= MIN_VISIBLE_RUNNERS) return runnerOptions;
		const visible: AcpAgentCatalogEntry[] = runnerOptions.filter((runner) => runner.installed);
		for (const runner of runnerOptions) {
			if (visible.length >= MIN_VISIBLE_RUNNERS) break;
			if (!visible.includes(runner)) visible.push(runner);
		}
		const selected = runnerOptions.find((runner) => runner.kind === runnerKind);
		if (selected && !visible.includes(selected)) visible.push(selected);
		return visible;
	});
	let hiddenRunnerCount = $derived(runnerOptions.length - visibleRunnerOptions.length);

	// Agent fields
	let runnerKind = $state('codex');
	let runnerImage = $state('ghcr.io/xpressai/xpressclaw-runner-codex:latest');
	let runnerModel = $state('');
	let runnerCommand = $state('');
	let subscriptionAuth = $state(true);
	let agentAccessLevel = $state<AgentAccessLevel>('default');
	let sshAgentForwarding = $state(false);
	let containerEngine = $state<'none' | 'host'>('none');
	let agentProxyMode = $state<'inherit' | 'direct'>('inherit');
	let workspaceMode = $state<'existing' | 'managed'>('existing');
	let workspacePath = $state('');
	let agentName = $state('');
	let lastSuggestedAgentName = '';
	let hostOs = $state('');
	let workspaceFolders = $state<string[]>([]);
	let newFolderPath = $state('');
	let folderPicker = $state<'workspace' | 'additional' | null>(null);
	let environmentSuggestions = $state<ProjectEnvironmentSuggestion[]>([]);
	let environmentLoading = $state(false);
	let inspectedWorkspace = $state('');
	let gitUsesSsh = $state(false);
	let startupCommandText = $state('');

	// Runtime status
	let dockerStatus = $state<DockerStatus | null>(null);
	let dockerLoading = $state(true);
	let startingDocker = $state(false);
	let saving = $state(false);
	let skipping = $state(false);
	let saveError = $state('');

	let activeProxyEnabled = $derived(isAddSession ? loadedProxyEnabled : defaultProxyEnabled);

	let effectiveDefaultAccess = $derived<AgentAccessDefaults>(
		isAddSession
			? loadedDefaults
			: {
					proxy:
						!defaultProxyEnabled || defaultContainerEngine === 'host' ? 'direct' : 'inherit',
					container_engine: defaultContainerEngine,
					ssh_agent_forwarding: defaultSshForwarding
				}
	);

	let contextLabel = $derived(
		agentName.trim() ||
			(workspaceMode === 'managed'
				? 'New agent'
				: workspacePath.split(/[\\/]/).filter(Boolean).pop() || runnerKind)
	);

	let resolvedProjectTitle = $derived(
		projectTitle.trim() ||
			(workspaceMode === 'existing'
				? workspacePath.split(/[\\/]/).filter(Boolean).pop() || ''
				: '') ||
			agentName.trim() ||
			'My Project'
	);

	let readyHarnesses = $derived(agentCatalog.filter((agent) => agent.status === 'ready'));
	let installedHarnesses = $derived(agentCatalog.filter((agent) => agent.installed));

	function normalizeDir(path: string | null | undefined): string {
		const trimmed = (path ?? '').replace(/\\/g, '/').replace(/\/+$/, '');
		return /^[A-Za-z]:(?:\/|$)/.test(trimmed) ? trimmed.toLowerCase() : trimmed;
	}

	function looksLikeProjectDirectory(
		cwd: string | null | undefined,
		home: string | null | undefined
	): boolean {
		const normalized = normalizeDir(cwd);
		if (!normalized || normalized === '/' || /^[A-Za-z]:$/.test(normalized)) return false;
		const normalizedHome = normalizeDir(home);
		if (normalizedHome && normalized === normalizedHome) return false;
		if (normalized === '/Applications' || normalized.startsWith('/Applications/')) return false;
		return true;
	}

	function pickBestRunner(catalog: AcpAgentCatalogEntry[]): AcpAgentCatalogEntry | null {
		return (
			catalog.find((agent) => agent.status === 'ready') ??
			catalog.find((agent) => agent.installed) ??
			catalog.find((agent) => agent.kind === 'codex') ??
			catalog[0] ??
			null
		);
	}

	function applyImageForEngine(kind: string, engine: 'none' | 'host') {
		const defaults = new Set<string>([
			...runnerOptions.flatMap((runner) => [
				runner.image,
				runner.host_image,
				runner.image.replace('ghcr.io/xpressai/', ''),
				runner.host_image.replace('ghcr.io/xpressai/', '')
			])
		]);
		const replaceImage = !runnerImage.trim() || defaults.has(runnerImage.trim());
		const runner = runnerOptions.find((option) => option.kind === kind);
		if (runner && runner.kind !== 'custom' && replaceImage) {
			runnerImage = engine === 'host' ? runner.host_image : runner.image;
		}
	}

	function applyAccessPreset(level: AgentAccessLevel) {
		agentAccessLevel = level;
		if (level === 'default') {
			containerEngine = effectiveDefaultAccess.container_engine;
			sshAgentForwarding = effectiveDefaultAccess.ssh_agent_forwarding;
			agentProxyMode = effectiveDefaultAccess.proxy;
		} else if (level === 'sandboxed') {
			containerEngine = 'none';
			sshAgentForwarding = false;
			agentProxyMode = 'inherit';
		} else if (level === 'trusted') {
			containerEngine = 'host';
			sshAgentForwarding = true;
			agentProxyMode = 'direct';
		}
		applyImageForEngine(runnerKind, containerEngine);
	}

	function selectPosture(posture: InstancePosture) {
		instancePosture = posture;
		if (posture === 'guarded') {
			defaultProxyEnabled = true;
			defaultContainerEngine = 'none';
			defaultSshForwarding = false;
			allowRemoteAccess = false;
		} else if (posture === 'permissive') {
			defaultProxyEnabled = false;
			defaultContainerEngine = 'host';
			defaultSshForwarding = true;
		}
		if (agentAccessLevel === 'default') {
			applyAccessPreset('default');
		}
	}

	function syncPostureAfterCustomDefault() {
		instancePosture = 'custom';
		if (agentAccessLevel === 'default') {
			applyAccessPreset('default');
		}
	}

	function syncAgentAccessAfterManualToggle() {
		const def = effectiveDefaultAccess;
		if (
			containerEngine === def.container_engine &&
			sshAgentForwarding === def.ssh_agent_forwarding &&
			agentProxyMode === def.proxy
		) {
			agentAccessLevel = 'default';
		} else if (
			containerEngine === 'none' &&
			!sshAgentForwarding &&
			agentProxyMode === 'inherit'
		) {
			agentAccessLevel = 'sandboxed';
		} else if (
			containerEngine === 'host' &&
			sshAgentForwarding &&
			agentProxyMode === 'direct'
		) {
			agentAccessLevel = 'trusted';
		} else {
			agentAccessLevel = 'custom';
		}
	}

	$effect(() => {
		if (activeProxyEnabled && containerEngine === 'host' && agentProxyMode === 'inherit') {
			agentProxyMode = 'direct';
		}
		// Keep the access-level pill synchronized when HostSshAccess toggles bind:enabled.
		void sshAgentForwarding;
		syncAgentAccessAfterManualToggle();
	});

	function suggestedAgentName(path: string, harnessName?: string): string {
		const folder = path.split(/[\\/]/).filter(Boolean).pop();
		if (isAddSession && folder) return `${folder}-agent`;
		if (harnessName) return harnessName;
		return folder ? `${folder}-agent` : 'new-agent';
	}

	function suggestedProjectName(path: string): string {
		const folder = path.split(/[\\/]/).filter(Boolean).pop();
		return folder || '';
	}

	function suggestNamesFromWorkspace(path: string) {
		const folderProject = suggestedProjectName(path);
		if (!projectTitle.trim() || projectTitle === lastSuggestedProjectTitle) {
			projectTitle = folderProject;
		}
		lastSuggestedProjectTitle = folderProject;

		const currentRunner = runnerOptions.find((option) => option.kind === runnerKind);
		const nextAgent = suggestedAgentName(path, isAddSession ? undefined : currentRunner?.name);
		if (!agentName.trim() || agentName === lastSuggestedAgentName) {
			agentName = nextAgent;
		}
		lastSuggestedAgentName = nextAgent;
	}

	function selectRunner(kind: string) {
		const runner = runnerOptions.find((option) => option.kind === kind);
		if (!runner) return;
		runnerKind = runner.kind;
		runnerImage = containerEngine === 'host' ? runner.host_image : runner.image;
		runnerCommand = '';
		runnerModel = '';
		subscriptionAuth = runner.kind !== 'custom';
		if (!isAddSession && (!agentName.trim() || agentName === lastSuggestedAgentName)) {
			const nextName = runner.kind === 'custom' ? 'Custom agent' : runner.name;
			agentName = nextName;
			lastSuggestedAgentName = nextName;
		}
	}

	function setContainerEngine(enabled: boolean) {
		containerEngine = enabled ? 'host' : 'none';
		if (enabled && (isAddSession ? loadedProxyEnabled : defaultProxyEnabled)) {
			agentProxyMode = 'direct';
		}
		applyImageForEngine(runnerKind, containerEngine);
		syncAgentAccessAfterManualToggle();
	}

	async function copyLoginCommand(command: string) {
		try {
			await copyText(command);
		} catch {
			// The command remains visible and selectable if clipboard
			// permissions are unavailable.
		}
	}

	function startupCommands(): string[] {
		return startupCommandText
			.split('\n')
			.map((line) => line.trim())
			.filter(Boolean);
	}

	function toggleStartupCommand(suggestion: ProjectEnvironmentSuggestion, enabled: boolean) {
		if (!suggestion.command) return;
		let commands = startupCommands().filter((command) => command !== suggestion.command);
		if (enabled) {
			commands = [...commands, suggestion.command];
			if (suggestion.requires_host_engine && containerEngine !== 'host') {
				setContainerEngine(true);
			}
		}
		startupCommandText = commands.join('\n');
	}

	async function inspectEnvironment() {
		const path = workspacePath.trim();
		if (!path || environmentLoading) return;
		environmentLoading = true;
		try {
			const result = await setup.projectEnvironment(path);
			environmentSuggestions = result.suggestions;
			inspectedWorkspace = result.workspace;
			gitUsesSsh = result.git_uses_ssh;
		} catch {
			environmentSuggestions = [];
			inspectedWorkspace = path;
			gitUsesSsh = false;
		} finally {
			environmentLoading = false;
		}
	}

	function addFolder() {
		const folder = newFolderPath.trim();
		if (!folder || workspaceFolders.includes(folder)) return;
		workspaceFolders = [...workspaceFolders, folder];
		newFolderPath = '';
	}

	async function recheckDocker() {
		dockerLoading = true;
		try {
			dockerStatus = await setup.checkDocker();
		} catch {
			dockerStatus = {
				available: false,
				installed: false,
				can_start: false,
				runtime: null,
				version: null,
				socket: null,
				rootless: null,
				ssh_agent_forwarding_unsupported_reason: null,
				error: 'Could not check the container runtime'
			};
		}
		dockerLoading = false;
	}

	async function startDockerRuntime() {
		if (startingDocker) return;
		startingDocker = true;
		try {
			await setup.startDocker();
			await new Promise((resolve) => setTimeout(resolve, 2000));
			await recheckDocker();
		} catch {
			// Recheck anyway so the banner reflects current state.
			await recheckDocker();
		} finally {
			startingDocker = false;
		}
	}

	function additionalVolumes(): string[] {
		return workspaceFolders.map((folder) => {
			if (containerEngine === 'host' && hostOs !== 'windows') return `${folder}:${folder}:z`;
			const basename = folder.split(/[\\/]/).filter(Boolean).pop() || 'shared';
			return `${folder}:/workspace/${basename}:z`;
		});
	}

	async function loadDesktopProfiles() {
		if (!isDesktop) return;
		try {
			const { invoke } = await import('@tauri-apps/api/core');
			desktopProfiles = await invoke<DesktopProfile[]>('list_instance_profiles');
		} catch {
			desktopProfiles = [];
		}
	}

	async function connectExistingProfile(id: string) {
		remoteError = '';
		try {
			const { invoke } = await import('@tauri-apps/api/core');
			await invoke('select_instance_profile', { id });
		} catch (cause) {
			remoteError = cause instanceof Error ? cause.message : String(cause);
		}
	}

	async function saveAndConnectRemote(event: SubmitEvent) {
		event.preventDefault();
		if (remoteSaving) return;
		remoteSaving = true;
		remoteError = '';
		try {
			const { invoke } = await import('@tauri-apps/api/core');
			const saved = await invoke<DesktopProfile>('save_instance_profile', {
				input: {
					id: null,
					name: remoteProfileName.trim(),
					url: remoteProfileUrl.trim(),
					authentication: remoteProfileAuth,
					credential: remoteProfileCredential || null,
					confirm_unauthenticated_remote: remoteProfileTrustNoAuth
				}
			});
			await invoke('select_instance_profile', { id: saved.id });
		} catch (cause) {
			remoteError = cause instanceof Error ? cause.message : String(cause);
		} finally {
			remoteProfileCredential = '';
			remoteSaving = false;
		}
	}

	function validateRemoteListener(): string | null {
		if (isAddSession || !allowRemoteAccess) return null;
		if (remoteBindAuth === 'none' && !remoteBindTrustAck) {
			return 'Confirm that this machine is only reachable on a trusted LAN or tailnet.';
		}
		if (remoteBindAuth === 'password') {
			const passwordLength = Array.from(remoteBindPassword).length;
			if (passwordLength < 12 || passwordLength > 1024) {
				return 'Instance password must be between 12 and 1024 characters.';
			}
		}
		return null;
	}

	async function maybeApplyRemoteListener(destination: string): Promise<boolean> {
		if (isAddSession || !allowRemoteAccess) return false;
		const submittedPassword = remoteBindAuth === 'password' ? remoteBindPassword : '';
		const updated = await instanceSettings.update({
			bind: '0.0.0.0',
			port: loadedInstancePort,
			authentication_enabled: remoteBindAuth === 'password',
			acknowledge_unauthenticated_remote: remoteBindAuth === 'none' && remoteBindTrustAck,
			...(submittedPassword ? { password: submittedPassword } : {})
		});
		remoteBindPassword = '';
		if (submittedPassword && updated.effective?.authentication_enabled) {
			// Updating the password revokes prior sessions; establish a fresh
			// session before navigating away from setup.
			await auth.login(submittedPassword);
		}
		if (isDesktop && submittedPassword) {
			const { invoke } = await import('@tauri-apps/api/core');
			await invoke('store_active_profile_credential', {
				credential: submittedPassword
			}).catch(() => {});
		}
		if (
			!submittedPassword &&
			updated.effective?.authentication_enabled &&
			updated.saved?.authentication_enabled !== updated.effective.authentication_enabled
		) {
			window.location.assign(`/login?return_to=${encodeURIComponent(destination)}`);
			return true;
		}
		return false;
	}

	async function skipStarterProject() {
		if (skipping || saving) return;
		const remoteValidationError = validateRemoteListener();
		if (remoteValidationError) {
			saveError = remoteValidationError;
			return;
		}
		skipping = true;
		saveError = '';
		try {
			await setup.complete({
				agents: [],
				agent_defaults: effectiveDefaultAccess,
				proxy_enabled: defaultProxyEnabled,
				isolation: 'docker'
			});
			const redirected = await maybeApplyRemoteListener('/');
			if (!redirected) {
				await goto('/');
			}
		} catch (error) {
			saveError = error instanceof Error ? error.message : 'Could not save instance defaults';
		} finally {
			skipping = false;
		}
	}

	async function createSession() {
		const needsWorkspace = workspaceMode === 'existing' && !workspacePath.trim();
		const needsCustomCommand = runnerKind === 'custom' && !runnerCommand.trim();
		const remoteValidationError = validateRemoteListener();
		if (remoteValidationError) {
			saveError = remoteValidationError;
			return;
		}
		if (
			!agentName.trim() ||
			needsWorkspace ||
			!runnerImage.trim() ||
			needsCustomCommand ||
			saving
		) {
			return;
		}
		saving = true;
		saveError = '';

		const session = {
			project_id: isAddSession
				? projectAssignment === 'existing'
					? selectedExistingProjectId || targetProjectId || undefined
					: undefined
				: undefined,
			project_title:
				isAddSession && projectAssignment === 'new' && projectTitle.trim()
					? projectTitle.trim()
					: undefined,
			backend: runnerKind,
			runner_kind: runnerKind,
			runner_image: runnerImage.trim(),
			runner_workspace: workspaceMode === 'existing' ? workspacePath.trim() : undefined,
			workspace_mode: workspaceMode,
			project_name: agentName.trim(),
			runner_model: runnerModel.trim() || undefined,
			runner_command: runnerCommand
				.split('\n')
				.map((line) => line.trim())
				.filter(Boolean),
			startup_commands: startupCommands(),
			subscription_auth: subscriptionAuth,
			ssh_agent_forwarding: sshAgentForwarding,
			runner_container_engine: containerEngine,
			runner_proxy: agentProxyMode,
			volumes: additionalVolumes()
		};

		try {
			if (isAddSession) {
				const created = await setup.addSession(session);
				await goto(`/agents/${created.session_id}`);
			} else {
				const completed = await setup.complete({
					agents: [session],
					project_title: resolvedProjectTitle,
					agent_defaults: effectiveDefaultAccess,
					proxy_enabled: defaultProxyEnabled,
					isolation: 'docker'
				});
				const destination = completed.project_id
					? `/projects/${encodeURIComponent(completed.project_id)}`
					: '/';
				const redirected = await maybeApplyRemoteListener(destination);
				if (!redirected) {
					await goto(destination);
				}
			}
		} catch (error) {
			saveError = error instanceof Error ? error.message : 'Could not create the agent';
		} finally {
			saving = false;
		}
	}

	onMount(async () => {
		// Keep old bookmarks working while making the native-session URL canonical.
		if ($page.url.searchParams.get('mode') === 'add-agent') {
			await goto('/setup?mode=add-session', { replaceState: true });
		}

		isDesktop = '__TAURI_INTERNALS__' in window;

		const [systemResult, catalogResult, defaultsResult, projectsResult, instanceResult] =
			await Promise.allSettled([
				setup.systemInfo(),
				setup.agentCatalog(),
				setup.getDefaults(),
				isAddSession ? projectsApi.list() : Promise.resolve([]),
				isAddSession ? Promise.resolve(null) : instanceSettings.get()
			]);

		if (
			instanceResult.status === 'fulfilled' &&
			instanceResult.value?.saved?.port &&
			instanceResult.value.saved.port > 0
		) {
			loadedInstancePort = instanceResult.value.saved.port;
		}

		if (defaultsResult.status === 'fulfilled' && defaultsResult.value?.agent_defaults) {
			loadedDefaults = defaultsResult.value.agent_defaults;
			loadedProxyEnabled = defaultsResult.value.proxy_enabled ?? true;
			defaultProxyEnabled = loadedProxyEnabled;
			defaultContainerEngine = loadedDefaults.container_engine;
			defaultSshForwarding = loadedDefaults.ssh_agent_forwarding;
			if (
				!loadedProxyEnabled &&
				loadedDefaults.container_engine === 'host' &&
				loadedDefaults.ssh_agent_forwarding
			) {
				instancePosture = 'permissive';
			} else if (
				loadedProxyEnabled &&
				loadedDefaults.container_engine === 'none' &&
				!loadedDefaults.ssh_agent_forwarding
			) {
				instancePosture = 'guarded';
			} else {
				instancePosture = 'custom';
			}
		}

		if (projectsResult.status === 'fulfilled' && Array.isArray(projectsResult.value)) {
			existingProjects = projectsResult.value;
			if (targetProjectId) {
				projectAssignment = 'existing';
				selectedExistingProjectId = targetProjectId;
			} else if (existingProjects.length > 0) {
				projectAssignment = 'existing';
				selectedExistingProjectId = existingProjects[0].id;
			} else {
				projectAssignment = 'new';
			}
		} else if (targetProjectId) {
			projectAssignment = 'existing';
			selectedExistingProjectId = targetProjectId;
		}

		if (catalogResult.status === 'fulfilled') {
			agentCatalog = catalogResult.value.agents ?? [];
			const preferred = pickBestRunner(agentCatalog);
			if (preferred) {
				runnerKind = preferred.kind;
				runnerImage = containerEngine === 'host' ? preferred.host_image : preferred.image;
			}
		}
		agentCatalogLoading = false;

		if (systemResult.status === 'fulfilled') {
			hostOs = systemResult.value.os;
			const cwd = systemResult.value.working_directory;
			const home = systemResult.value.home_directory;
			if (looksLikeProjectDirectory(cwd, home)) {
				workspacePath = cwd ?? '';
				suggestNamesFromWorkspace(workspacePath);
			} else {
				// Avoid prefilling `/` or `$HOME` when launched from Desktop.
				workspaceMode = isAddSession ? 'existing' : 'managed';
				const selectedRunner = runnerOptions.find((option) => option.kind === runnerKind);
				if (!isAddSession) {
					agentName = selectedRunner?.name ?? 'Codex';
					lastSuggestedAgentName = agentName;
				}
			}
		}

		if (isAddSession && agentName.trim() === '' && workspaceMode === 'existing' && workspacePath) {
			suggestNamesFromWorkspace(workspacePath);
		}
		applyAccessPreset('default');

		if (workspacePath) await inspectEnvironment();
		await Promise.allSettled([recheckDocker(), loadDesktopProfiles()]);
	});
</script>

<div class="rounded-2xl border border-border bg-card shadow-sm">
	<div class="flex items-start justify-between border-b border-border px-4 py-5 sm:px-6">
		<div>
			<p class="text-xs font-medium uppercase tracking-wider text-primary">
				{isAddSession ? 'Agent' : 'Onboarding'}
			</p>
			<h2 class="mt-1 text-xl font-semibold text-foreground">
				{isAddSession ? 'Create an agent' : 'Set up XpressClaw'}
			</h2>
			<p class="mt-1 text-sm text-muted-foreground">
				{isAddSession
					? 'Choose a Project, a coding harness, and how much host access this Agent should have.'
					: 'Choose your default access posture for this machine, or connect to an existing remote instance.'}
			</p>
		</div>
		{#if isAddSession}
			<button
				type="button"
				onclick={() => goto(cancelPath)}
				aria-label="Cancel"
				class="ml-4 rounded-md p-2 text-xl leading-none text-muted-foreground hover:bg-accent hover:text-foreground"
			>&times;</button>
		{/if}
	</div>

	{#if !isAddSession && isDesktop}
		<div class="border-b border-border bg-muted/20 px-4 py-3 sm:px-6">
			<div class="grid grid-cols-2 rounded-lg border border-border bg-background/70 p-1">
				<button
					type="button"
					onclick={() => (onboardingMode = 'local')}
					class="rounded-md px-3 py-2 text-xs font-medium transition-colors {onboardingMode === 'local'
						? 'bg-primary text-primary-foreground shadow-sm'
						: 'text-muted-foreground hover:text-foreground'}"
				>
					Set up this machine
				</button>
				<button
					type="button"
					onclick={() => (onboardingMode = 'remote')}
					class="rounded-md px-3 py-2 text-xs font-medium transition-colors {onboardingMode === 'remote'
						? 'bg-primary text-primary-foreground shadow-sm'
						: 'text-muted-foreground hover:text-foreground'}"
				>
					Connect to another instance
				</button>
			</div>
		</div>
	{/if}

	{#if !isAddSession && isDesktop && onboardingMode === 'remote'}
		<div class="space-y-6 p-4 sm:p-6">
			{#if desktopProfiles.filter((profile) => !profile.local).length > 0}
				<section class="space-y-2">
					<h3 class="text-sm font-medium text-foreground">Saved remote instances</h3>
					<div class="space-y-2">
						{#each desktopProfiles.filter((profile) => !profile.local) as profile}
							<div class="flex items-center justify-between gap-3 rounded-xl border border-border bg-background px-4 py-3">
								<div class="min-w-0">
									<p class="truncate text-sm font-medium text-foreground">{profile.name}</p>
									<p class="truncate font-mono text-xs text-muted-foreground">{profile.url}</p>
								</div>
								<button
									type="button"
									onclick={() => connectExistingProfile(profile.id)}
									class="shrink-0 rounded-lg bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90"
								>
									Connect
								</button>
							</div>
						{/each}
					</div>
				</section>
			{/if}

			<form class="space-y-4" onsubmit={saveAndConnectRemote}>
				<div>
					<h3 class="text-sm font-medium text-foreground">Connect to an existing XpressClaw instance</h3>
					<p class="mt-0.5 text-xs text-muted-foreground">
						No local Docker setup or local Agents required. Desktop connects directly to your remote server or VM.
					</p>
				</div>
				<div class="grid gap-3 sm:grid-cols-2">
					<label class="space-y-1 text-xs">
						<span class="font-medium text-foreground">Profile name</span>
						<input
							bind:value={remoteProfileName}
							required
							maxlength="80"
							placeholder="Dev VM"
							class="w-full rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
						/>
					</label>
					<label class="space-y-1 text-xs">
						<span class="font-medium text-foreground">Instance URL</span>
						<input
							bind:value={remoteProfileUrl}
							required
							maxlength="2048"
							type="url"
							placeholder="http://dev-vm.tailnet:8935"
							class="w-full rounded-lg border border-input bg-background px-3 py-2 font-mono text-sm focus:outline-none focus:ring-2 focus:ring-ring"
						/>
					</label>
				</div>
				<div class="grid gap-3 sm:grid-cols-2">
					<label class="space-y-1 text-xs">
						<span class="font-medium text-foreground">Authentication</span>
						<select
							bind:value={remoteProfileAuth}
							class="w-full rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
						>
							<option value="password">Password</option>
							<option value="startup_token">Startup token</option>
							<option value="none">No authentication (trusted network)</option>
						</select>
					</label>
					{#if remoteProfileAuth !== 'none'}
						<label class="space-y-1 text-xs">
							<span class="font-medium text-foreground">
								{remoteProfileAuth === 'password' ? 'Instance password' : 'Startup token'}
							</span>
							<input
								bind:value={remoteProfileCredential}
								required
								maxlength="4096"
								type="password"
								autocomplete="off"
								class="w-full rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
							/>
						</label>
					{/if}
				</div>
				{#if remoteProfileAuth === 'none'}
					<label class="flex cursor-pointer items-start gap-2.5 rounded-lg border border-border bg-muted/20 p-3 text-xs text-muted-foreground">
						<input type="checkbox" bind:checked={remoteProfileTrustNoAuth} class="mt-0.5 rounded border-border" />
						<span>I confirm this remote instance is reachable only through a private LAN, Tailscale/tailnet, or SSH tunnel.</span>
					</label>
				{/if}
				{#if remoteError}
					<p class="rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-xs text-destructive" role="alert">{remoteError}</p>
				{/if}
				<div class="flex items-center justify-between border-t border-border pt-4">
					<button
						type="button"
						onclick={() => (onboardingMode = 'local')}
						class="text-xs text-muted-foreground hover:text-foreground"
					>
						Set up locally instead
					</button>
					<button
						type="submit"
						disabled={remoteSaving || !remoteProfileName.trim() || !remoteProfileUrl.trim() || (remoteProfileAuth === 'none' && !remoteProfileTrustNoAuth)}
						class="rounded-lg bg-primary px-5 py-2.5 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:cursor-not-allowed disabled:opacity-50"
					>
						{remoteSaving ? 'Connecting…' : 'Connect to instance'}
					</button>
				</div>
			</form>
		</div>
	{:else}
		<form class="space-y-7 p-4 sm:p-6" onsubmit={(event) => { event.preventDefault(); createSession(); }}>
			<!-- Environment readiness at the top so issues are visible immediately -->
			<section>
				{#if dockerLoading}
					<div class="flex items-center gap-3 rounded-lg border border-border px-4 py-2.5">
						<span class="h-4 w-4 animate-spin rounded-full border-2 border-primary border-t-transparent"></span>
						<span class="text-xs text-muted-foreground">Checking Docker or Podman...</span>
					</div>
				{:else if dockerStatus?.available}
					<div class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-emerald-500/25 bg-emerald-500/5 px-4 py-2.5">
						<div class="flex min-w-0 items-center gap-2.5">
							<span class="flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-emerald-500/15 text-[11px] text-emerald-600">&#10003;</span>
							<p class="truncate text-xs text-foreground">
								<strong>{dockerStatus.runtime === 'podman' ? 'Podman' : 'Docker'} ready</strong>
								<span class="text-muted-foreground">
									{dockerStatus.rootless ? ' · Rootless' : ''}{dockerStatus.version ? ` · ${dockerStatus.version}` : ''}
								</span>
							</p>
						</div>
						{#if !agentCatalogLoading && installedHarnesses.length > 0}
							<span class="text-[11px] text-muted-foreground">
								{readyHarnesses.length > 0
									? `${readyHarnesses.length} harness${readyHarnesses.length === 1 ? '' : 'es'} ready`
									: `${installedHarnesses.length} installed`}
							</span>
						{/if}
					</div>
				{:else}
					<div class="rounded-lg border border-amber-500/30 bg-amber-500/5 px-4 py-3">
						<div class="flex items-start justify-between gap-4">
							<div>
								<p class="text-sm font-medium text-foreground">Container runtime not available</p>
								<p class="mt-0.5 text-xs text-muted-foreground">You can finish setup now, and work will start once Docker or Podman is running.</p>
							</div>
							<div class="flex shrink-0 items-center gap-2">
								{#if dockerStatus?.can_start}
									<button type="button" onclick={startDockerRuntime} disabled={startingDocker} class="rounded-md bg-primary px-2.5 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50">
										{startingDocker ? 'Starting…' : 'Start Docker'}
									</button>
								{/if}
								<button type="button" onclick={recheckDocker} class="rounded-md border border-border px-2.5 py-1.5 text-xs hover:bg-accent">Retry</button>
							</div>
						</div>
						<div class="mt-2.5 flex gap-3 text-xs">
							<button type="button" onclick={() => openExternal('https://docs.docker.com/get-docker/')} class="text-primary hover:underline">Docker setup</button>
							<button type="button" onclick={() => openExternal('https://podman.io/getting-started/installation')} class="text-primary hover:underline">Podman setup</button>
						</div>
					</div>
				{/if}
			</section>

			<!-- First-run only: Instance default trust posture -->
			{#if !isAddSession}
				<section class="space-y-3">
					<div>
						<h3 class="text-sm font-medium text-foreground">Default access for this machine</h3>
						<p class="mt-0.5 text-xs text-muted-foreground">
							Pick how permissive new Agents should be by default. You can always give individual Agents more or less access later.
						</p>
					</div>
					<div class="grid gap-3 sm:grid-cols-3">
						<button
							type="button"
							onclick={() => selectPosture('guarded')}
							aria-pressed={instancePosture === 'guarded'}
							class="rounded-xl border p-3.5 text-left transition-colors {instancePosture === 'guarded'
								? 'border-primary bg-primary/5 ring-1 ring-primary/20'
								: 'border-border hover:border-primary/40 hover:bg-accent/30'}"
						>
							<span class="block text-sm font-medium text-foreground">Guarded</span>
							<span class="mt-1 block text-xs leading-relaxed text-muted-foreground">
								Good for a personal laptop. Managed web proxy on; host Docker and SSH stay opt-in per Agent.
							</span>
						</button>
						<button
							type="button"
							onclick={() => selectPosture('permissive')}
							aria-pressed={instancePosture === 'permissive'}
							class="rounded-xl border p-3.5 text-left transition-colors {instancePosture === 'permissive'
								? 'border-primary bg-primary/5 ring-1 ring-primary/20'
								: 'border-border hover:border-primary/40 hover:bg-accent/30'}"
						>
							<span class="block text-sm font-medium text-foreground">Permissive</span>
							<span class="mt-1 block text-xs leading-relaxed text-muted-foreground">
								Good for a dedicated VM or private network. Direct network, host SSH, and host Docker/Podman on by default.
							</span>
						</button>
						<button
							type="button"
							onclick={() => selectPosture('custom')}
							aria-pressed={instancePosture === 'custom'}
							class="rounded-xl border p-3.5 text-left transition-colors {instancePosture === 'custom'
								? 'border-primary bg-primary/5 ring-1 ring-primary/20'
								: 'border-border hover:border-primary/40 hover:bg-accent/30'}"
						>
							<span class="block text-sm font-medium text-foreground">Custom</span>
							<span class="mt-1 block text-xs leading-relaxed text-muted-foreground">
								Choose proxy, host SSH, host container engine, and remote access individually.
							</span>
						</button>
					</div>

					{#if instancePosture === 'permissive' || instancePosture === 'custom'}
						<div class="space-y-3 rounded-xl border border-border bg-muted/20 p-4 text-xs">
							{#if instancePosture === 'custom'}
								<label class="flex cursor-pointer items-start gap-2.5">
									<input
										type="checkbox"
										checked={defaultProxyEnabled}
										onchange={(event) => {
											defaultProxyEnabled = event.currentTarget.checked;
											syncPostureAfterCustomDefault();
										}}
										class="mt-0.5 rounded border-border"
									/>
									<span>
										<span class="block font-medium text-foreground">Enable managed network proxy</span>
										<span class="text-muted-foreground">Filter web domains and strip headers on container traffic.</span>
									</span>
								</label>
								<label class="flex cursor-pointer items-start gap-2.5">
									<input
										type="checkbox"
										checked={defaultContainerEngine === 'host'}
										onchange={(event) => {
											defaultContainerEngine = event.currentTarget.checked ? 'host' : 'none';
											syncPostureAfterCustomDefault();
										}}
										class="mt-0.5 rounded border-border"
									/>
									<span>
										<span class="block font-medium text-foreground">Host Docker/Podman access by default</span>
										<span class="text-muted-foreground">Let new Agents run Docker Compose, Buildx, and host container commands.</span>
									</span>
								</label>
								<label class="flex cursor-pointer items-start gap-2.5">
									<input
										type="checkbox"
										checked={defaultSshForwarding}
										onchange={(event) => {
											defaultSshForwarding = event.currentTarget.checked;
											syncPostureAfterCustomDefault();
										}}
										class="mt-0.5 rounded border-border"
									/>
									<span>
										<span class="block font-medium text-foreground">Share host SSH access by default</span>
										<span class="text-muted-foreground">Share <code>~/.ssh</code> and SSH agent forwarding with new Agents (useful for remote builds or SSH to host).</span>
									</span>
								</label>
							{/if}

							<label class="flex cursor-pointer items-start gap-2.5">
								<input type="checkbox" bind:checked={allowRemoteAccess} class="mt-0.5 rounded border-border" />
								<span>
									<span class="block font-medium text-foreground">Allow connections from other devices (LAN / tailnet)</span>
									<span class="text-muted-foreground">Listen on <code>0.0.0.0:{loadedInstancePort}</code> after next restart so your laptop can connect to this instance.</span>
								</span>
							</label>

							{#if allowRemoteAccess}
								<div class="space-y-2.5 rounded-lg border border-border bg-background p-3">
									<div class="flex flex-wrap gap-3">
										<label class="flex cursor-pointer items-center gap-1.5">
											<input type="radio" name="remote-bind-auth" value="none" bind:group={remoteBindAuth} />
											<span>Trusted private network (no login)</span>
										</label>
										<label class="flex cursor-pointer items-center gap-1.5">
											<input type="radio" name="remote-bind-auth" value="password" bind:group={remoteBindAuth} />
											<span>Require password</span>
										</label>
									</div>
									{#if remoteBindAuth === 'password'}
										<input
											type="password"
											bind:value={remoteBindPassword}
											minlength="12"
											placeholder="Set instance password (12+ characters)"
											class="w-full rounded-md border border-input bg-background px-3 py-1.5 text-xs focus:outline-none focus:ring-2 focus:ring-ring"
										/>
									{:else}
										<label class="flex cursor-pointer items-start gap-2 text-muted-foreground">
											<input type="checkbox" bind:checked={remoteBindTrustAck} class="mt-0.5 rounded border-border" />
											<span>Confirm this machine is only reachable on a trusted LAN or tailnet.</span>
										</label>
									{/if}
								</div>
							{/if}
						</div>
					{/if}
				</section>
			{/if}

			<!-- Project selection / naming -->
			<section class="space-y-3">
				<div>
					<h3 class="text-sm font-medium text-foreground">
						{isAddSession ? 'Project' : 'First Project'}
					</h3>
					<p class="mt-0.5 text-xs text-muted-foreground">
						{isAddSession
							? 'A Project groups related Agents, Conversations, Tasks, and shared memory.'
							: 'Projects hold your Agents, Conversations, and Tasks. You can skip this and add Projects later.'}
					</p>
				</div>

				{#if isAddSession && existingProjects.length > 0 && !targetProjectId}
					<div class="grid grid-cols-2 rounded-lg border border-border bg-muted/30 p-1">
						<button
							type="button"
							onclick={() => (projectAssignment = 'existing')}
							class="rounded-md px-3 py-1.5 text-xs font-medium {projectAssignment === 'existing'
								? 'bg-background text-foreground shadow-sm'
								: 'text-muted-foreground hover:text-foreground'}"
						>
							Add to existing Project
						</button>
						<button
							type="button"
							onclick={() => (projectAssignment = 'new')}
							class="rounded-md px-3 py-1.5 text-xs font-medium {projectAssignment === 'new'
								? 'bg-background text-foreground shadow-sm'
								: 'text-muted-foreground hover:text-foreground'}"
						>
							Create new Project
						</button>
					</div>
				{/if}

				{#if isAddSession && projectAssignment === 'existing'}
					{#if targetProjectId}
						{@const matchedProject = existingProjects.find((p) => p.id === targetProjectId)}
						<div class="rounded-lg border border-border bg-muted/20 px-3.5 py-2.5 text-xs text-muted-foreground">
							Adding Agent to Project: <strong class="text-foreground">{matchedProject?.name ?? targetProjectId}</strong>
						</div>
					{:else}
						<div>
							<label for="existing-project-select" class="mb-1.5 block text-xs font-medium text-foreground">Project</label>
							<select
								id="existing-project-select"
								bind:value={selectedExistingProjectId}
								class="w-full rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
							>
								{#each existingProjects as project}
									<option value={project.id}>{project.name}</option>
								{/each}
							</select>
						</div>
					{/if}
				{:else}
					<label class="block">
						<span class="mb-1.5 block text-xs font-medium text-foreground">Project name</span>
						<input
							id="project-title"
							type="text"
							bind:value={projectTitle}
							placeholder={workspaceMode === 'existing' ? 'Derived from folder name (e.g. my-app)' : 'My Project'}
							class="w-full rounded-lg border border-input bg-background px-3.5 py-2.5 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
						/>
					</label>
				{/if}
			</section>

			<!-- Harness selection -->
			<section>
				<div class="mb-3">
					<h3 class="text-sm font-medium text-foreground">Harness</h3>
					<p class="mt-0.5 text-xs text-muted-foreground">Detected tools are shown first. Sign in on this computer once; XpressClaw reuses that login inside the isolated ACP runner.</p>
				</div>
				{#if agentCatalogLoading}
					<div class="mb-3 flex items-center gap-2 text-xs text-muted-foreground">
						<span class="h-3.5 w-3.5 animate-spin rounded-full border-2 border-primary border-t-transparent"></span>
						Detecting installed harnesses...
					</div>
				{/if}
				<div id="harness-grid" class="grid gap-3 sm:grid-cols-2">
					{#each visibleRunnerOptions as runner}
						<div
							class="rounded-xl border transition-colors {runnerKind === runner.kind
								? 'border-primary bg-primary/5 ring-1 ring-primary/20'
								: 'border-border hover:border-primary/40 hover:bg-accent/30'}"
						>
							<button type="button" onclick={() => selectRunner(runner.kind)} class="w-full p-4 text-left">
								<span class="flex items-start justify-between gap-3">
									<span class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-muted text-xs font-semibold text-foreground">{runner.mark}</span>
									{#if runner.kind !== 'custom'}
										<span class="rounded-full px-2 py-0.5 text-[10px] font-medium uppercase tracking-wide {runner.status === 'ready'
											? 'bg-emerald-500/15 text-emerald-600'
											: runner.status === 'sign_in'
												? 'bg-amber-500/15 text-amber-600'
												: 'bg-muted text-muted-foreground'}">
											{runner.status === 'ready' ? 'Ready' : runner.status === 'sign_in' ? 'Sign in' : 'Not installed'}
										</span>
									{/if}
								</span>
								<span class="mt-3 block text-sm font-medium text-foreground">{runner.name}</span>
								<span class="mt-1 block text-xs leading-relaxed text-muted-foreground">{runner.description}</span>
							</button>
							{#if runner.kind !== 'custom' && runner.status !== 'ready'}
								<div class="flex items-center justify-between gap-2 border-t border-border/70 px-4 py-2.5">
									{#if runner.status === 'sign_in'}
										<code class="min-w-0 flex-1 truncate text-[11px] text-muted-foreground">{runner.login_command}</code>
										<button type="button" onclick={() => copyLoginCommand(runner.login_command)} class="shrink-0 text-xs font-medium text-primary hover:underline">Copy</button>
									{:else}
										<span class="text-[11px] text-muted-foreground">Install and sign in on this computer</span>
										<button type="button" onclick={() => openExternal(runner.install_url)} class="shrink-0 text-xs font-medium text-primary hover:underline">Install</button>
									{/if}
								</div>
							{/if}
						</div>
					{/each}
				</div>
				{#if runnerOptions.length > MIN_VISIBLE_RUNNERS}
					<button
						type="button"
						aria-expanded={harnessExpanded}
						aria-controls="harness-grid"
						onclick={() => (harnessExpanded = !harnessExpanded)}
						class="mt-3 inline-flex items-center gap-1.5 text-sm font-medium text-primary hover:underline"
					>
						{harnessExpanded ? 'Show fewer harnesses' : `Show ${hiddenRunnerCount} more harness${hiddenRunnerCount === 1 ? '' : 'es'}`}
						<span class="text-xs transition-transform {harnessExpanded ? 'rotate-180' : ''}" aria-hidden="true">&#9662;</span>
					</button>
				{/if}
			</section>

			<!-- Agent name & workspace -->
			<section>
				<h3 class="mb-2 text-sm font-medium text-foreground">Agent &amp; workspace</h3>
				<label for="project-name" class="mb-1.5 block text-xs font-medium text-foreground">Agent name</label>
				<input
					id="project-name"
					type="text"
					bind:value={agentName}
					placeholder={workspaceMode === 'existing' ? 'Derived from workspace folder' : 'New agent'}
					class="mb-4 w-full rounded-lg border border-input bg-background px-3.5 py-2.5 text-sm focus:outline-none focus:ring-2 focus:ring-ring"
				/>
				<h4 class="mb-2 text-xs font-medium text-foreground">Workspace</h4>
				<div class="mb-3 grid grid-cols-2 rounded-lg border border-border bg-muted/30 p-1">
					<button type="button" onclick={() => (workspaceMode = 'existing')} class="rounded-md px-3 py-2 text-xs font-medium {workspaceMode === 'existing' ? 'bg-background text-foreground shadow-sm' : 'text-muted-foreground hover:text-foreground'}">Existing folder</button>
					<button type="button" onclick={() => (workspaceMode = 'managed')} class="rounded-md px-3 py-2 text-xs font-medium {workspaceMode === 'managed' ? 'bg-background text-foreground shadow-sm' : 'text-muted-foreground hover:text-foreground'}">Start without a folder</button>
				</div>
				{#if workspaceMode === 'existing'}
					<label for="workspace-path" class="mb-1.5 block text-xs font-medium text-foreground">Repository or workspace folder</label>
					<div class="flex gap-2">
						<input
							id="workspace-path"
							type="text"
							bind:value={workspacePath}
							onchange={() => suggestNamesFromWorkspace(workspacePath)}
							placeholder="/home/me/projects/my-app"
							class="min-w-0 flex-1 rounded-lg border border-input bg-background px-3.5 py-2.5 font-mono text-sm focus:outline-none focus:ring-2 focus:ring-ring"
						/>
						<button type="button" onclick={() => (folderPicker = 'workspace')} class="rounded-lg border border-border px-3.5 py-2.5 text-sm hover:bg-accent">Browse…</button>
					</div>
					<p class="mt-1.5 text-xs text-muted-foreground">
						The folder must exist on the control-plane machine.
						{containerEngine === 'host'
							? ' Mounted at the same absolute path so Compose bind mounts resolve correctly.'
							: ' Mounted at /workspace.'}
						Appears as <strong>{contextLabel}</strong>.
					</p>
					{#if gitUsesSsh}
						<p class="mt-2 rounded-md border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-xs leading-relaxed text-amber-600">
							This repository has an SSH remote. Enable host SSH access below if it is not covered by XpressClaw's scoped GitHub credential.
						</p>
					{/if}
				{:else}
					<p class="mt-1.5 text-xs leading-relaxed text-muted-foreground">
						XpressClaw creates an empty persistent workspace. Your first message can ask the Agent to clone a repository or start from scratch.
					</p>
				{/if}
			</section>

			<!-- Per-agent access level & host capabilities -->
			<section class="space-y-4">
				<div>
					<h3 class="text-sm font-medium text-foreground">Agent access level</h3>
					<p class="mt-0.5 text-xs text-muted-foreground">
						Override the instance default for this Agent—for example, trust one harness with host SSH/Docker while keeping another sandboxed.
					</p>
				</div>
				<div class="grid grid-cols-2 gap-2 sm:grid-cols-4">
					<button
						type="button"
						onclick={() => applyAccessPreset('default')}
						aria-pressed={agentAccessLevel === 'default'}
						class="rounded-lg border px-3 py-2 text-left text-xs transition-colors {agentAccessLevel === 'default'
							? 'border-primary bg-primary/5 font-medium text-foreground'
							: 'border-border text-muted-foreground hover:border-primary/40 hover:text-foreground'}"
					>
						<span class="block">Instance default</span>
						<span class="mt-0.5 block text-[10px] font-normal text-muted-foreground">
							{effectiveDefaultAccess.container_engine === 'host' || effectiveDefaultAccess.ssh_agent_forwarding
								? 'Permissive'
								: 'Guarded'}
						</span>
					</button>
					<button
						type="button"
						onclick={() => applyAccessPreset('sandboxed')}
						aria-pressed={agentAccessLevel === 'sandboxed'}
						class="rounded-lg border px-3 py-2 text-left text-xs transition-colors {agentAccessLevel === 'sandboxed'
							? 'border-primary bg-primary/5 font-medium text-foreground'
							: 'border-border text-muted-foreground hover:border-primary/40 hover:text-foreground'}"
					>
						<span class="block">Sandboxed</span>
						<span class="mt-0.5 block text-[10px] font-normal text-muted-foreground">Container only</span>
					</button>
					<button
						type="button"
						onclick={() => applyAccessPreset('trusted')}
						aria-pressed={agentAccessLevel === 'trusted'}
						class="rounded-lg border px-3 py-2 text-left text-xs transition-colors {agentAccessLevel === 'trusted'
							? 'border-primary bg-primary/5 font-medium text-foreground'
							: 'border-border text-muted-foreground hover:border-primary/40 hover:text-foreground'}"
					>
						<span class="block">Trusted</span>
						<span class="mt-0.5 block text-[10px] font-normal text-muted-foreground">Direct + SSH + Docker</span>
					</button>
					<button
						type="button"
						onclick={() => (agentAccessLevel = 'custom')}
						aria-pressed={agentAccessLevel === 'custom'}
						class="rounded-lg border px-3 py-2 text-left text-xs transition-colors {agentAccessLevel === 'custom'
							? 'border-primary bg-primary/5 font-medium text-foreground'
							: 'border-border text-muted-foreground hover:border-primary/40 hover:text-foreground'}"
					>
						<span class="block">Custom</span>
						<span class="mt-0.5 block text-[10px] font-normal text-muted-foreground">Pick each toggle</span>
					</button>
				</div>

				<div class="space-y-3">
					<div class="rounded-xl border border-border bg-muted/20 p-4">
						<label class="flex cursor-pointer items-start gap-3">
							<input
								type="checkbox"
								checked={containerEngine === 'host'}
								onchange={(event) => setContainerEngine(event.currentTarget.checked)}
								class="mt-0.5 rounded border-border"
							/>
							<span>
								<span class="block text-sm font-medium text-foreground">Give the harness host Docker or Podman access</span>
								<span class="mt-0.5 block text-xs leading-relaxed text-muted-foreground">Use Docker Compose, Buildx, and the host engine's image cache from inside the runner.</span>
							</span>
						</label>
						{#if containerEngine === 'host'}
							<p class="mt-3 rounded-md border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-xs leading-relaxed text-amber-600">
								The harness can control host containers, images, volumes, and any paths the engine can mount. Enable this only for harnesses and images you trust.
							</p>
						{/if}
					</div>

					<div class="rounded-xl border border-border bg-muted/20 p-4">
						<HostSshAccess
							bind:enabled={sshAgentForwarding}
							agentForwardingUnsupportedReason={dockerStatus?.ssh_agent_forwarding_unsupported_reason ?? null}
						/>
					</div>

					<div class="rounded-xl border border-border bg-muted/20 p-4">
						{#if runnerKind === 'custom'}
							<div>
								<p class="text-sm font-medium text-foreground">Authentication is image-defined</p>
								<p class="mt-0.5 text-xs leading-relaxed text-muted-foreground">Add any required credential directories as mounts below. XpressClaw only knows the standard login locations for its built-in harnesses.</p>
							</div>
						{:else}
							<label class="flex cursor-pointer items-start gap-3">
								<input type="checkbox" bind:checked={subscriptionAuth} class="mt-0.5 rounded border-border" />
								<span>
									<span class="block text-sm font-medium text-foreground">Use my existing {runnerOptions.find((runner) => runner.kind === runnerKind)?.name} login</span>
									<span class="mt-0.5 block text-xs leading-relaxed text-muted-foreground">Mount the harness's standard login directory so its subscription and native sessions can continue across tasks.</span>
								</span>
							</label>
							{#if runnerKind === 'antigravity'}<AntigravityAuth />{/if}
						{/if}
					</div>
				</div>
			</section>

			{#if workspaceMode === 'existing'}
				<section class="rounded-xl border border-border bg-muted/20 p-4">
					<div class="flex items-start justify-between gap-3">
						<div>
							<h3 class="text-sm font-medium text-foreground">Environment setup</h3>
							<p class="mt-0.5 text-xs leading-relaxed text-muted-foreground">XpressClaw detects standard project manifests and suggests optional setup commands. Nothing runs unless you select it.</p>
						</div>
						<button type="button" onclick={inspectEnvironment} disabled={!workspacePath.trim() || environmentLoading} class="shrink-0 rounded-md border border-border px-3 py-1.5 text-xs hover:bg-accent disabled:opacity-50">
							{environmentLoading ? 'Inspecting…' : inspectedWorkspace === workspacePath ? 'Rescan' : 'Inspect'}
						</button>
					</div>
					{#if environmentSuggestions.length > 0}
						<div class="mt-3 space-y-2">
							{#each environmentSuggestions as suggestion}
								<label class="flex items-start gap-3 rounded-lg border border-border bg-background px-3 py-2.5 {suggestion.command ? 'cursor-pointer' : ''}">
									<input
										type="checkbox"
										class="mt-0.5 rounded border-border"
										disabled={!suggestion.command}
										checked={Boolean(suggestion.command && startupCommands().includes(suggestion.command))}
										onchange={(event) => toggleStartupCommand(suggestion, event.currentTarget.checked)}
									/>
									<span class="min-w-0 flex-1">
										<span class="flex flex-wrap items-center gap-2 text-xs font-medium text-foreground">
											{suggestion.name}
											<code class="font-normal text-muted-foreground">{suggestion.detected_file}</code>
											{#if suggestion.requires_host_engine}<span class="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[9px] uppercase text-amber-600">Host engine</span>{/if}
										</span>
										<span class="mt-0.5 block text-[11px] leading-relaxed text-muted-foreground">{suggestion.description}</span>
										{#if suggestion.command}<code class="mt-1 block truncate text-[11px] text-primary">{suggestion.command}</code>{/if}
									</span>
								</label>
							{/each}
						</div>
						<p class="mt-2 text-[11px] text-muted-foreground">Selected commands run in the workspace before every short-lived ACP task. Keep them idempotent.</p>
					{:else if inspectedWorkspace && !environmentLoading}
						<p class="mt-3 rounded-lg border border-dashed border-border px-3 py-3 text-center text-xs text-muted-foreground">No supported environment manifests were detected.</p>
					{/if}
				</section>
			{/if}

			<details class="group rounded-xl border border-border">
				<summary class="cursor-pointer list-none px-4 py-3 text-sm font-medium text-foreground">
					<span class="inline-flex items-center gap-2">
						<span class="text-muted-foreground transition-transform group-open:rotate-90">&#9656;</span>
						Advanced container options
					</span>
				</summary>
				<div class="space-y-5 border-t border-border px-4 py-4">
					<div>
						<label for="agent-proxy-mode" class="mb-1 block text-xs font-medium text-foreground">Network egress</label>
						<select
							id="agent-proxy-mode"
							bind:value={agentProxyMode}
							onchange={syncAgentAccessAfterManualToggle}
							class="w-full rounded-md border border-input bg-background px-3 py-2 text-xs focus:outline-none focus:ring-2 focus:ring-ring"
						>
							<option value="inherit" disabled={activeProxyEnabled && containerEngine === 'host'}>Use instance proxy setting</option>
							<option value="direct">Connect directly (bypass managed proxy)</option>
						</select>
						{#if activeProxyEnabled && containerEngine === 'host'}
							<p class="mt-1 text-xs text-muted-foreground">Host Docker/Podman access requires direct networking while the managed proxy is enabled.</p>
						{/if}
					</div>

					<div>
						<label for="runner-image" class="mb-1 block text-xs font-medium text-foreground">Runner image</label>
						<input
							id="runner-image"
							type="text"
							bind:value={runnerImage}
							class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs focus:outline-none focus:ring-2 focus:ring-ring"
						/>
						<p class="mt-1 text-xs text-muted-foreground">{containerEngine === 'host' ? 'The built-in Docker variant adds Docker CLI, Compose, and Buildx.' : 'Use the minimal harness image or a compatible derivative.'}</p>
					</div>

					<div>
						<label for="runner-model" class="mb-1 block text-xs font-medium text-foreground">Model</label>
						<input
							id="runner-model"
							type="text"
							bind:value={runnerModel}
							placeholder="Harness default"
							class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs focus:outline-none focus:ring-2 focus:ring-ring"
						/>
						<p class="mt-1 text-xs text-muted-foreground">Optional ACP model value ID. Invalid values are rejected with the choices advertised by the harness.</p>
					</div>

					<div>
						<label for="runner-command" class="mb-1 block text-xs font-medium text-foreground">ACP server command {runnerKind === 'custom' ? '(required)' : '(optional override)'}</label>
						<textarea
							id="runner-command"
							bind:value={runnerCommand}
							rows="4"
							placeholder={'my-agent\nacp\n--cwd\n{workspace}'}
							class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs focus:outline-none focus:ring-2 focus:ring-ring"
						></textarea>
						<p class="mt-1 text-xs text-muted-foreground">One argument per line. The process must speak ACP over stdin/stdout. Available placeholder: <code>{'{workspace}'}</code>.</p>
					</div>

					<div>
						<label for="startup-commands" class="mb-1 block text-xs font-medium text-foreground">Workspace startup commands</label>
						<textarea
							id="startup-commands"
							bind:value={startupCommandText}
							rows="3"
							placeholder={'npm ci\ndocker compose up -d'}
							class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs focus:outline-none focus:ring-2 focus:ring-ring"
						></textarea>
						<p class="mt-1 text-xs text-muted-foreground">One shell command per line, run before each ACP task. Commands have the same workspace and container permissions as the harness.</p>
					</div>

					<div>
						<label for="additional-folder" class="mb-1 block text-xs font-medium text-foreground">Additional folder mounts</label>
						{#if workspaceFolders.length > 0}
							<div class="mb-2 space-y-2">
								{#each workspaceFolders as folder, index}
									<div class="flex items-center gap-2 rounded-md border border-border bg-background px-3 py-2">
										<span class="min-w-0 flex-1 truncate font-mono text-xs">{folder}</span>
										<button
											type="button"
											onclick={() => { workspaceFolders = workspaceFolders.filter((_, itemIndex) => itemIndex !== index); }}
											aria-label={`Remove ${folder}`}
											class="text-muted-foreground hover:text-destructive"
										>&times;</button>
									</div>
								{/each}
							</div>
						{/if}
						<div class="flex gap-2">
							<input
								id="additional-folder"
								type="text"
								bind:value={newFolderPath}
								onkeydown={(event) => { if (event.key === 'Enter') { event.preventDefault(); addFolder(); } }}
								placeholder="/home/me/projects/shared"
								class="min-w-0 flex-1 rounded-md border border-input bg-background px-3 py-2 font-mono text-xs focus:outline-none focus:ring-2 focus:ring-ring"
							/>
							<button type="button" onclick={addFolder} disabled={!newFolderPath.trim()}
								class="rounded-md border border-border px-3 py-2 text-xs hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50">Add</button>
							<button type="button" onclick={() => (folderPicker = 'additional')}
								class="rounded-md border border-border px-3 py-2 text-xs hover:bg-accent">Browse…</button>
						</div>
					</div>
				</div>
			</details>

			{#if !isAddSession}
				<section data-setup-dictation class="rounded-xl border border-border bg-muted/20 p-4">
					<h3 class="mb-1 text-sm font-medium text-foreground">Dictation <span class="font-normal text-muted-foreground">(optional)</span></h3>
					<DictationChoice serviceFields />
				</section>
			{/if}

			{#if saveError}
				<p class="rounded-lg border border-destructive/30 bg-destructive/5 px-4 py-3 text-sm text-destructive">{saveError}</p>
			{/if}

			<div class="flex flex-wrap items-center justify-between gap-3 border-t border-border pt-5">
				{#if isAddSession}
					<button type="button" onclick={() => goto(cancelPath)} class="rounded-lg px-4 py-2 text-sm text-muted-foreground hover:bg-accent hover:text-foreground">Cancel</button>
				{:else}
					<button
						type="button"
						onclick={skipStarterProject}
						disabled={skipping || saving}
						class="rounded-lg border border-border px-4 py-2 text-sm text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
					>
						{skipping ? 'Opening workspace…' : 'Skip for now'}
					</button>
				{/if}
				<button
					type="submit"
					disabled={saving || skipping || !agentName.trim() || (workspaceMode === 'existing' && !workspacePath.trim()) || !runnerImage.trim() || (runnerKind === 'custom' && !runnerCommand.trim())}
					class="rounded-lg bg-primary px-5 py-2.5 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:cursor-not-allowed disabled:opacity-50"
				>
					{saving ? 'Creating...' : (isAddSession ? 'Create agent' : 'Finish setup')}
				</button>
			</div>
		</form>
	{/if}
</div>

{#if folderPicker}
	<DirectoryPicker
		title={folderPicker === 'workspace' ? 'Choose workspace folder' : 'Choose additional folder'}
		initialPath={folderPicker === 'workspace' ? workspacePath : newFolderPath || workspacePath}
		onclose={() => (folderPicker = null)}
		onselect={(path) => {
			if (folderPicker === 'workspace') {
				workspacePath = path;
				suggestNamesFromWorkspace(path);
				void inspectEnvironment();
			} else {
				newFolderPath = path;
				addFolder();
			}
			folderPicker = null;
		}}
	/>
{/if}
