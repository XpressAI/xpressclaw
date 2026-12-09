<script lang="ts" module>
	import { createLazyComponentRegistry, type AnyLazyComponent } from '$lib/lazyComponent';

	const tabLoaders = {
		runner: () => import('./RunnerTab.svelte'),
		workspace: () => import('./WorkspaceTab.svelte'),
		tasks: () => import('./TasksTab.svelte'),
		schedules: () => import('./SchedulesTab.svelte'),
		files: () => import('./FilesTab.svelte'),
	};

	type LazyTabSection = keyof typeof tabLoaders;
	const tabComponents = createLazyComponentRegistry<LazyTabSection>(tabLoaders);
</script>

<script lang="ts">
	import { showMessage } from '$lib/userDialogs';
	import { onMount, onDestroy, untrack } from 'svelte';
	import { goto } from '$app/navigation';
	import { agents, setup } from '$lib/api';
	import type { Agent, LiveConfig } from '$lib/api';
	import { isTransientRefreshError, subscribeLiveUpdates, usePaneActive } from '$lib/liveUpdates';
	import { agentRuntimeSummary, agentRuntimeTitle, harnessMark, statusColor } from '$lib/utils';
	import { projectPath, type ProjectSection } from '$lib/workspace';

	import ProjectLink from '$lib/components/ProjectLink.svelte';
	import SessionTab from './SessionTab.svelte';

	let { agentId, section = 'session', route = '' }: { agentId: string; section?: ProjectSection; route?: string } = $props();

	let agent = $state<Agent | null>(null);
	let error = $state<string | null>(null);
	let agentConfig = $state<LiveConfig['agents'][0] | null>(null);
	let configLoadedForAgent = '';
	let configLoading = false;
	let activeTab = $derived(section);
	const initialTabSection = untrack(() => activeTab);
	let initialTabLoad: Promise<AnyLazyComponent> | null =
		initialTabSection !== 'session' && !tabComponents.has(initialTabSection)
			? tabComponents.load(initialTabSection)
			: null;
	initialTabLoad?.catch(() => {});
	let ActiveTabComponent = $state<AnyLazyComponent | null>(
		initialTabSection === 'session' ? null : tabComponents.get(initialTabSection)
	);
	let tabLoadError = $state<string | null>(null);
	let tabRetryNonce = $state(0);
	let tabFailedRetries = $state(0);
	let saveMessage = $state('');
	let showDeleteConfirm = $state(false);
	let deleting = $state(false);
	let saving = $state(false);
	// Incremented to signal the active tab to save
	let saveSignal = $state(0);

	const paneActive = usePaneActive();
	let unsubscribeLiveUpdates: (() => void) | null = null;
	let agentFetchGen = 0;
	let appliedAgentGen = 0;

	const tabs: { id: ProjectSection; label: string }[] = [
		{ id: 'session', label: 'Work' },
		{ id: 'tasks', label: 'Tasks' },
		{ id: 'schedules', label: 'Automations' },
		{ id: 'files', label: 'Files' },
		{ id: 'runner', label: 'Harness' },
		{ id: 'workspace', label: 'Environment' },
	];

	$effect(() => {
		const targetTab = activeTab;
		const currentRetry = tabRetryNonce;
		if (targetTab === 'session') {
			initialTabLoad = null;
			ActiveTabComponent = null;
			tabLoadError = null;
			tabFailedRetries = 0;
			return;
		}
		const cached = tabComponents.get(targetTab);
		if (cached) {
			initialTabLoad = null;
			ActiveTabComponent = cached;
			tabLoadError = null;
			tabFailedRetries = 0;
			return;
		}
		ActiveTabComponent = null;
		tabLoadError = null;
		let cancelled = false;
		const pending =
			initialTabLoad && targetTab === initialTabSection && currentRetry === 0
				? initialTabLoad
				: tabComponents.load(targetTab);
		initialTabLoad = null;
		pending
			.then((component) => {
				if (!cancelled) {
					ActiveTabComponent = component;
					tabLoadError = null;
					tabFailedRetries = 0;
				}
			})
			.catch((err) => {
				if (!cancelled) {
					tabLoadError = err instanceof Error && err.message ? err.message : 'Could not load this tab.';
					if (currentRetry > 0) tabFailedRetries += 1;
				}
			});
		return () => {
			cancelled = true;
		};
	});

	$effect(() => {
		if (!agent) return;
		if ((activeTab === 'runner' || activeTab === 'workspace') && configLoadedForAgent !== agent.id && !configLoading) {
			void ensureAgentConfig(agent);
		}
	});

	function handleOnlineTabRetry() {
		if (tabLoadError) tabRetryNonce += 1;
	}

	onMount(() => {
		window.addEventListener('online', handleOnlineTabRetry);
		void loadAgent(agentId);
		unsubscribeLiveUpdates = subscribeLiveUpdates(
			['agents', 'sessions', 'tasks'],
			() => refreshAgentStatus(agentId, true),
			{ active: paneActive, fallbackIntervalMs: 5000 }
		);
	});

	onDestroy(() => {
		window.removeEventListener('online', handleOnlineTabRetry);
		unsubscribeLiveUpdates?.();
		unsubscribeLiveUpdates = null;
	});

	async function ensureAgentConfig(current: Agent) {
		if (configLoading) return;
		configLoading = true;
		try {
			const config = await setup.getConfig();
			if (agent?.id === current.id) {
				agentConfig = config.agents.find((a) => a.name === current.name) ?? null;
				configLoadedForAgent = current.id;
			}
		} catch {
			// Tab handles null agentConfig gracefully.
		} finally {
			configLoading = false;
		}
	}

	async function refreshAgentStatus(id: string, rethrowTransient = false) {
		const gen = ++agentFetchGen;
		try {
			const fresh = await agents.get(id);
			if (gen < appliedAgentGen) return;
			appliedAgentGen = gen;
			if (agent && agent.id === id) {
				agent.status = fresh.status;
				agent.desired_status = fresh.desired_status;
				agent.observed_status = fresh.observed_status;
				agent.container_id = fresh.container_id;
				agent.error_message = fresh.error_message;
				agent.restart_count = fresh.restart_count;
				agent.started_at = fresh.started_at;
				agent.stopped_at = fresh.stopped_at;
			} else if (agentId === id) {
				agent = fresh;
			}
			error = null;
		} catch (err) {
			if (rethrowTransient && isTransientRefreshError(err)) throw err;
		}
	}

	async function loadAgent(id: string) {
		const gen = ++agentFetchGen;
		error = null;
		configLoadedForAgent = '';
		agentConfig = null;
		const needConfig = activeTab === 'runner' || activeTab === 'workspace';
		if (needConfig) configLoading = true;

		try {
			const [loadedAgent, loadedConfig] = await Promise.all([
				agents.get(id),
				needConfig ? setup.getConfig().catch(() => null) : Promise.resolve(null),
			]);
			if (loadedAgent && loadedConfig) {
				agentConfig = loadedConfig.agents.find((a) => a.name === loadedAgent.name) ?? null;
				configLoadedForAgent = loadedAgent.id;
			}
			if (gen >= appliedAgentGen) {
				appliedAgentGen = gen;
				agent = loadedAgent;
			}
		} catch (e) {
			if (gen >= appliedAgentGen) error = String(e);
		} finally {
			if (needConfig) configLoading = false;
		}
	}

	async function handleDelete() {
		if (!agent || deleting) return;
		deleting = true;
		try {
			await agents.delete(agent.id);
			window.location.href = '/agents';
		} catch (e) {
			deleting = false;
			showDeleteConfirm = false;
			void showMessage(String(e));
		}
	}

	function sessionTitle(): string {
		return agent?.title || agent?.name || '';
	}

	function saveCurrentTab() {
		saveSignal++;
	}

	function selectTab(tab: ProjectSection) {
		goto(projectPath(agentId, tab), { keepFocus: true, noScroll: true });
	}

	async function handleSave(data: Parameters<typeof agents.updateConfig>[1]) {
		if (!agent) return;
		saving = true;
		saveMessage = '';
		try {
			const result = await agents.updateConfig(agent.id, data);
			saveMessage = 'Saved. New attempts will use this configuration.';
			if (agentConfig) {
				agentConfig = { ...agentConfig, ...result.agent };
			}
			setTimeout(() => { saveMessage = ''; }, 3000);
		} catch (e) {
			saveMessage = `Error: ${e}`;
		}
		saving = false;
	}
</script>

<div class="flex flex-col h-full">
	<!-- Header -->
	<div class="agent-header shrink-0 space-y-3 border-b border-border px-4 py-3 sm:px-6 sm:py-4">
		<div class="flex items-center gap-2 text-sm text-muted-foreground" class:agent-breadcrumbs={!!agent}>
			{#if agent?.project_id}<ProjectLink projectId={agent.project_id} separator />{/if}
			<a href="/agents" class="hover:text-foreground">Agents</a>
			<span>/</span>
			<span class="text-foreground">{sessionTitle()}</span>
		</div>

		{#if error}
			<div class="rounded-lg border border-destructive/50 bg-destructive/10 p-4 text-sm text-destructive">{error}</div>
		{:else if agent}
			<div class="flex items-start justify-between gap-3">
				<div class="flex min-w-0 items-center gap-3">
					<div class="w-10 h-10 rounded-full bg-primary/20 flex items-center justify-center text-sm font-semibold text-primary">
						{harnessMark(agent.backend)}
					</div>
					<div class="min-w-0">
						<div class="flex min-w-0 items-baseline gap-1.5">
							{#if agent.project_id}<span class="agent-compact-project hidden min-w-0 max-w-[45%] shrink-0 items-baseline gap-1.5 text-sm text-muted-foreground"><ProjectLink projectId={agent.project_id} separator /></span>{/if}
							<h1 class="min-w-0 truncate text-lg font-bold sm:text-xl">{sessionTitle()}</h1>
						</div>
						<p class="truncate text-sm text-muted-foreground" title={agentRuntimeTitle(agent)}>
							<span class="{statusColor(agent.status)}">{agent.status === 'waiting_for_input' ? 'waiting for you' : agent.status.replaceAll('_', ' ')}</span>
							&middot; {agentRuntimeSummary(agent)}
						</p>
					</div>
				</div>
				<div class="flex items-center gap-2">
					{#if saveMessage}
						<span class="text-xs {saveMessage.startsWith('Error') ? 'text-destructive' : 'text-emerald-500'}">{saveMessage}</span>
					{/if}
					<button onclick={() => { showDeleteConfirm = true; }} aria-label="Delete agent"
						class="rounded-md border border-destructive/50 px-3 py-1.5 text-sm font-medium text-destructive hover:bg-destructive/10 transition-colors">
						<span class="hidden sm:inline">Delete</span><span class="sm:hidden">×</span>
					</button>
				</div>
			</div>

			{#if agent.error_message}
				<div class="rounded-lg border border-destructive/50 bg-destructive/5 p-2 text-xs text-destructive">{agent.error_message}</div>
			{/if}
		{/if}
	</div>

	<!-- Tab bar -->
	{#if agent}
		<div class="shrink-0 border-b border-border px-4">
			<div class="flex gap-0 -mb-px overflow-x-auto scrollbar-hide" role="tablist" aria-label="Agent sections">
				{#each tabs as tab}
					<button
						type="button"
						role="tab"
						aria-selected={activeTab === tab.id}
						onclick={() => selectTab(tab.id)}
						class="px-3 py-2 text-xs whitespace-nowrap transition-colors border-b-2 {activeTab === tab.id
							? 'border-primary text-foreground font-medium'
							: 'border-transparent text-muted-foreground hover:text-foreground hover:border-border'}">
						{tab.label}
					</button>
				{/each}
			</div>
		</div>

		<!-- Tab content -->
		<div class="flex-1 min-h-0 {activeTab === 'files' ? 'overflow-hidden' : 'overflow-y-auto px-3 py-4 sm:px-6'}">
			{#if activeTab === 'session'}
				<SessionTab agentId={agent.id} />
			{:else if ActiveTabComponent}
				{#if activeTab === 'runner'}
					<ActiveTabComponent {agentConfig} agentId={agent.id} onSave={handleSave} {saveSignal} />
				{:else if activeTab === 'workspace'}
					<ActiveTabComponent agentId={agent.id} {agentConfig} onSave={handleSave} />
				{:else if activeTab === 'files'}
					<ActiveTabComponent agentId={agent.id} {route} />
				{:else}
					<ActiveTabComponent agentId={agent.id} />
				{/if}
			{:else if tabLoadError}
				<div role="alert" data-tab-load-error class="flex min-h-40 flex-col items-center justify-center gap-3 p-6 text-center">
					<p class="text-sm text-destructive">Could not load this section. Check your connection and try again.</p>
					<div class="flex items-center gap-2">
						<button
							type="button"
							onclick={() => { tabRetryNonce += 1; }}
							class="rounded-md bg-primary px-4 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90"
						>
							Retry
						</button>
						{#if tabFailedRetries > 0}
							<button
								type="button"
								onclick={() => window.location.reload()}
								class="rounded-md border border-border bg-card px-4 py-1.5 text-xs font-medium hover:bg-accent"
							>
								Reload page
							</button>
						{/if}
					</div>
				</div>
			{:else}
				<div class="flex min-h-40 items-center justify-center text-sm text-muted-foreground">Loading…</div>
			{/if}
		</div>

		<!-- Persistent save bar for config tabs -->
		{#if activeTab === 'runner'}
			<div class="shrink-0 border-t border-border bg-background px-6 py-3 flex items-center justify-end gap-3">
				{#if saveMessage}
					<span class="text-xs {saveMessage.startsWith('Error') ? 'text-destructive' : 'text-emerald-500'}">{saveMessage}</span>
				{/if}
				<button onclick={saveCurrentTab} disabled={saving}
					class="rounded-md bg-primary px-6 py-2 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50">
					{saving ? 'Saving...' : 'Save Changes'}
				</button>
			</div>
		{/if}
	{:else if !error}
		<div class="flex-1 flex items-center justify-center text-sm text-muted-foreground">Loading...</div>
	{/if}
</div>

{#if showDeleteConfirm && agent}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/50">
		<div class="rounded-lg border border-border bg-card p-6 space-y-4 max-w-md mx-4">
			<h2 class="text-lg font-semibold">Delete {sessionTitle()}?</h2>
			<p class="text-sm text-muted-foreground">
				This removes the agent, its harness configuration, and its workspace association. Existing task history may still reference it. This action cannot be undone.
			</p>
			<div class="flex justify-end gap-2">
				<button onclick={() => { showDeleteConfirm = false; }}
					class="rounded-md border border-border px-4 py-2 text-sm hover:bg-accent">Cancel</button>
				<button onclick={handleDelete} disabled={deleting}
					class="rounded-md bg-destructive px-4 py-2 text-sm text-destructive-foreground hover:bg-destructive/90 disabled:opacity-50">
					{deleting ? 'Deleting...' : 'Delete'}
				</button>
			</div>
		</div>
	</div>
{/if}

<style>
	/* Short and phone-width panes fold the breadcrumbs into the title line. */
	:global([data-short-pane]) .agent-header,
	:global([data-narrow-pane]) .agent-header { padding: 6px 12px; }
	:global([data-short-pane]) .agent-breadcrumbs,
	:global([data-narrow-pane]) .agent-breadcrumbs { display: none; }
	:global([data-short-pane]) .agent-compact-project,
	:global([data-narrow-pane]) .agent-compact-project { display: flex; }
	:global([data-short-pane]) .agent-header h1,
	:global([data-narrow-pane]) .agent-header h1 { font-size: 16px; }
</style>
