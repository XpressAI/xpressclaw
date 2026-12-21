<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import McpHeaderFields from '$lib/components/McpHeaderFields.svelte';
	import { buildMcpHeaders, editMcpHeaders } from '$lib/mcpHeaders';
	import { agents, mcpServers, sessions, setup } from '$lib/api';
	import { useReportPaneRetainState } from '$lib/liveUpdates';
	import { canonicalHarnessKind, harnessName, inferHarnessKindFromBackend, openExternal } from '$lib/utils';
	import DirectoryPicker from '$lib/components/DirectoryPicker.svelte';
	import HostSshAccess from '$lib/components/HostSshAccess.svelte';
	import AntigravityAuth from '$lib/components/AntigravityAuth.svelte';
	import AgentSignIn from '$lib/components/AgentSignIn.svelte';
	import type { AcpAgentCatalogEntry, AcpConfigOption, AcpModeState, LiveConfig, McpServerDefinition, McpVerificationResult, NativeRunnerConfig, PreservedEnvironment, RunnerReadiness } from '$lib/api';

	interface Props {
		agentConfig: LiveConfig['agents'][0] | null;
		agentId: string;
		saveSignal: number;
		onSave: (data: { runner: NativeRunnerConfig; volumes: string[] }) => void;
	}

	let { agentConfig, agentId, saveSignal, onSave }: Props = $props();
	const reportPaneRetainState = useReportPaneRetainState();
	let kind = $state('auto');
	let image = $state('');
	let workspace = $state('');
	let projectName = $state('');
	let model = $state('');
	let subscriptionAuth = $state(true);
	let showSignIn = $state(false);
	let sshAgentForwarding = $state(false);
	let sshAgentForwardingUnsupportedReason = $state<string | null>(null);
	let proxyMode = $state<'inherit' | 'direct'>('inherit');
	let containerEngine = $state<'none' | 'host'>('none');
	const DEFAULT_MEMORY_LIMIT_MB = 2048;
	const MIN_MEMORY_LIMIT_MB = 512;
	const MEMORY_PRESETS = [1024, 2048, 4096, 8192, 16384, 32768] as const;
	let memoryMode = $state<'default' | 'unlimited' | 'custom' | string>('default');
	let customMemoryMb = $state<string | number>('4096');
	let customMemoryInputEl = $state<HTMLInputElement>();
	let runtimeName = $state<'docker' | 'podman' | null>(null);
	let runtimeMemoryTotalMb = $state<number | null>(null);
	let commandText = $state('');
	let configOptions = $state<AcpConfigOption[]>([]);
	let sessionConfig = $state<Record<string, string | boolean>>({});
	let selectedMcpServers = $state<string[]>([]);
	let serverCatalog = $state<McpServerDefinition[]>([]);
	let environmentText = $state('');
	let startupCommandsText = $state('');
	let volumesText = $state('');
	let showWorkspacePicker = $state(false);
	let agentCatalog = $state<AcpAgentCatalogEntry[]>([]);
	let addingMcp = $state(false);
	let mcpName = $state('');
	let mcpType = $state<'stdio' | 'http' | 'sse'>('stdio');
	let mcpCommandOrUrl = $state('');
	let mcpArgs = $state('');
	let mcpEnvironment = $state('');
	let mcpHeaderDraft = $state(editMcpHeaders());
	let mcpHeaderResult = $derived(mcpType === 'stdio' ? null : buildMcpHeaders(mcpHeaderDraft));
	let editingMcpName = $state<string | null>(null);
	let confirmDeleteMcp = $state<string | null>(null);
	let mcpError = $state('');
	let verifyingMcp = $state<string | null>(null);
	let mcpVerification = $state<Record<string, McpVerificationResult>>({});
	let updatingRunnerImage = $state(false);
	let confirmingRebuild = $state(false);
	let preservedEnvironments = $state<PreservedEnvironment[]>([]);
	let rebuildingEnvironment = $state(false);
	let rebuildResult = $state<{ message: string; error: boolean } | null>(null);
	let runnerImageUpdate = $state<{ message: string; error: boolean } | null>(null);
	let runnerReadiness = $state<RunnerReadiness | null>(null);
	let readinessRequest = 0;
	let savedKind = $state('');
	let savedContainerEngine = $state<'none' | 'host'>('none');
	let modelOptions = $derived(selectChoices(configOptions.find((option) => option.category === 'model' || option.id === 'model')));
	const mcpRegistryUrl = 'https://registry.modelcontextprotocol.io/';
	const skillsDocumentation: Record<string, string> = {
		codex: 'https://learn.chatgpt.com/docs/build-skills',
		claude: 'https://code.claude.com/docs/en/skills',
		'github-copilot': 'https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-skills',
		opencode: 'https://opencode.ai/docs/skills/',
		jouzu: 'https://github.com/shisa-ai/jouzu/blob/main/docs/profiles.md',
		qwen: 'https://qwenlm.github.io/qwen-code-docs/en/users/features/skills/',
		cline: 'https://docs.cline.bot/customization/skills'
	};
	const fallbackAgents = [
		{ kind: 'antigravity', name: 'Google Antigravity', install_url: 'https://antigravity.google/docs/cli/acp/', image: 'ghcr.io/xpressai/xpressclaw-runner-antigravity:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-antigravity-docker:latest' },
		{ kind: 'codex', name: 'Codex', install_url: 'https://developers.openai.com/codex/cli/', image: 'ghcr.io/xpressai/xpressclaw-runner-codex:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-codex-docker:latest' },
		{ kind: 'claude', name: 'Claude Agent', install_url: 'https://docs.anthropic.com/en/docs/claude-code/setup', image: 'ghcr.io/xpressai/xpressclaw-runner-claude:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-claude-docker:latest' },
		{ kind: 'opencode', name: 'OpenCode', install_url: 'https://opencode.ai/docs/', image: 'ghcr.io/xpressai/xpressclaw-runner-opencode:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-opencode-docker:latest' },
		{ kind: 'jouzu', name: 'Jouzu', install_url: 'https://platform.shisa.ai/en/jouzu/', image: 'ghcr.io/xpressai/xpressclaw-runner-jouzu:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-jouzu-docker:latest' },
		{ kind: 'deepseek-harness', name: 'DeepSeek Harness', install_url: 'https://github.com/openma-ai/deepseek-harness-acp', image: 'ghcr.io/xpressai/xpressclaw-runner-deepseek-harness:latest', host_image: 'ghcr.io/xpressai/xpressclaw-runner-deepseek-harness-docker:latest' }
	];
	let agentOptions = $derived(agentCatalog.length > 0 ? agentCatalog : fallbackAgents);
	let selectedAgent = $derived(agentOptions.find((agent) => agent.kind === kind));
	let extensionDocumentationUrl = $derived(skillsDocumentation[kind] ?? selectedAgent?.install_url ?? '');
	let hasSkillsGuide = $derived(Boolean(skillsDocumentation[kind]));

	$effect(() => {
		reportPaneRetainState(
			addingMcp
			|| editingMcpName !== null
			|| showSignIn
			|| Boolean(mcpName.trim() || mcpCommandOrUrl.trim())
		);
	});

	onDestroy(() => {
		reportPaneRetainState(false);
	});

	function defaultImage(): string {
		const agent = agentOptions.find((option) => option.kind === kind);
		if (!agent) return '';
		return containerEngine === 'host' ? agent.host_image : agent.image;
	}

	function isManagedDefaultImage(candidate: string): boolean {
		return agentOptions.some((agent) => {
			return [agent.image, agent.host_image].some((published) => {
				const variants = [published, published.replace('ghcr.io/xpressai/', '')];
				return variants.some((current) => {
					if (candidate === current) return true;
					const currentSeparator = current.lastIndexOf(':');
					const candidateSeparator = candidate.lastIndexOf(':');
					if (currentSeparator < 0 || candidateSeparator < 0) return false;
					const sameRepository = candidate.slice(0, candidateSeparator) === current.slice(0, currentSeparator);
					const tag = candidate.slice(candidateSeparator + 1);
					return sameRepository && (tag === 'latest' || /^[0-9a-f]{40}$/.test(tag));
				});
			});
		});
	}

	function imageRepository(candidate: string): string {
		const digestSeparator = candidate.indexOf('@sha256:');
		if (digestSeparator >= 0) return candidate.slice(0, digestSeparator);
		const tagSeparator = candidate.lastIndexOf(':');
		return tagSeparator >= 0 ? candidate.slice(0, tagSeparator) : candidate;
	}

	function isPublishedDigest(candidate: string): boolean {
		if (!/@sha256:[0-9a-f]{64}$/.test(candidate)) return false;
		return agentOptions.some((agent) => {
			return [agent.image, agent.host_image]
				.map(imageRepository)
				.includes(imageRepository(candidate));
		});
	}

	let canUpdateRunnerImage = $derived(Boolean(selectedAgent && kind !== 'custom'
		&& kind === savedKind && containerEngine === savedContainerEngine
		&& (!image.trim() || isManagedDefaultImage(image.trim()) || isPublishedDigest(image.trim()))));

	function selectChoices(option: AcpConfigOption | undefined): { value: string; name: string; description?: string | null }[] {
		if (!option || !Array.isArray(option.options)) return [];
		return option.options.flatMap((entry) => 'options' in entry ? entry.options : [entry]);
	}

	function formatMemoryMb(mb: number): string {
		if (mb >= 1024) {
			const gb = mb / 1024;
			return `${Number.isInteger(gb) ? gb : gb.toFixed(1)} GB`;
		}
		return `${mb} MiB`;
	}

	let effectiveMemoryMb = $derived.by((): number | null => {
		if (memoryMode === 'default') return DEFAULT_MEMORY_LIMIT_MB;
		if (memoryMode === 'unlimited') return null;
		if (memoryMode === 'custom') {
			const raw = String(customMemoryMb ?? '').trim();
			if (!raw) return Number.NaN;
			const parsed = Number(raw);
			return Number.isFinite(parsed) ? Math.round(parsed) : Number.NaN;
		}
		const preset = Number(memoryMode);
		return Number.isFinite(preset) ? preset : DEFAULT_MEMORY_LIMIT_MB;
	});

	let memoryValidationError = $derived(
		memoryMode === 'custom'
		&& (effectiveMemoryMb === null || !Number.isFinite(effectiveMemoryMb) || effectiveMemoryMb < MIN_MEMORY_LIMIT_MB)
			? `Enter at least ${MIN_MEMORY_LIMIT_MB} MiB, or choose Unlimited.`
			: ''
	);

	let runtimeLabel = $derived(runtimeName === 'podman' ? 'Podman VM' : 'Docker runtime');

	let memoryUsagePercent = $derived(
		runtimeMemoryTotalMb && effectiveMemoryMb !== null && Number.isFinite(effectiveMemoryMb) && effectiveMemoryMb > 0
			? Math.round((effectiveMemoryMb / runtimeMemoryTotalMb) * 100)
			: null
	);

	let memoryComparison = $derived.by((): { level: 'ok' | 'warn' | 'danger'; message: string; podmanCommand?: string } | null => {
		if (!runtimeMemoryTotalMb) return null;
		if (memoryMode === 'unlimited') {
			return {
				level: 'warn',
				message: `Unlimited containers can consume all ${formatMemoryMb(runtimeMemoryTotalMb)} available to your ${runtimeLabel}, which may stall other agents or the container daemon.`
			};
		}
		if (effectiveMemoryMb === null || !Number.isFinite(effectiveMemoryMb) || effectiveMemoryMb < MIN_MEMORY_LIMIT_MB) {
			return null;
		}
		const suggestedVmMb = Math.max(8192, Math.ceil((effectiveMemoryMb * 1.5) / 1024) * 1024);
		const podmanCommand = runtimeName === 'podman'
			? `podman machine stop && podman machine set --memory ${suggestedVmMb} && podman machine start`
			: undefined;
		if (effectiveMemoryMb > runtimeMemoryTotalMb) {
			return {
				level: 'danger',
				message: `This agent's ${formatMemoryMb(effectiveMemoryMb)} limit exceeds the ${formatMemoryMb(runtimeMemoryTotalMb)} available to your ${runtimeLabel}. A memory spike can freeze the entire ${runtimeLabel} instead of stopping cleanly inside the container.`,
				podmanCommand
			};
		}
		if (effectiveMemoryMb >= runtimeMemoryTotalMb * 0.8) {
			return {
				level: 'warn',
				message: `This agent can use up to ${memoryUsagePercent}% of the ${formatMemoryMb(runtimeMemoryTotalMb)} available to your ${runtimeLabel}, leaving little headroom for the VM or other agents.`,
				podmanCommand
			};
		}
		return {
			level: 'ok',
			message: `${formatMemoryMb(effectiveMemoryMb)} limit fits within the ${formatMemoryMb(runtimeMemoryTotalMb)} available to your ${runtimeLabel} (${memoryUsagePercent}%).`
		};
	});

	function selectDefaultImage() {
		image = defaultImage();
		if (kind === 'custom') subscriptionAuth = false;
	}

	function setContainerEngine(enabled: boolean) {
		const replaceImage = !image.trim() || isManagedDefaultImage(image.trim()) || canUpdateRunnerImage;
		containerEngine = enabled ? 'host' : 'none';
		if (kind !== 'custom' && replaceImage) image = defaultImage();
	}

	async function updateRunnerImage() {
		if (updatingRunnerImage) return;
		const id = agentId;
		updatingRunnerImage = true;
		runnerImageUpdate = null;
		try {
			const result = await agents.updateRunnerImage(id);
			if (id !== agentId) return;
			if (!result.live_update && result.image) image = result.image;
			void refreshRunnerReadiness(id);
			const version = result.version ? ` ${result.version}` : '';
			const cliNote = result.bundled_cli_version ? ` (CLI ${result.bundled_cli_version})` : '';
			if (result.live_update) {
				const busyNote = result.busy_agents && result.busy_agents.length > 0
					? ` Active turns will switch automatically on their next turn.`
					: '';
				runnerImageUpdate = {
					message: result.changed
						? `Updated ${result.kind ?? kind} harness to${version}${cliNote}. Your container and installed tools were preserved—no rebuild needed.${busyNote}`
						: `The latest ${result.kind ?? kind} harness${version}${cliNote} is already active. Your container and installed tools are preserved.${busyNote}`,
					error: false
				};
			} else {
				runnerImageUpdate = {
					message: result.changed
						? `Downloaded the latest published harness${version}. Your existing environment is preserved. Rebuild it explicitly to apply the image update.`
						: `The latest published harness${version} is selected. Existing environments keep their installed image until rebuilt.`,
					error: false
				};
			}
		} catch (cause) {
			if (id !== agentId) return;
			runnerImageUpdate = {
				message: cause instanceof Error ? cause.message : 'Could not update the harness.',
				error: true
			};
		} finally {
			if (id === agentId) updatingRunnerImage = false;
		}
	}

	async function rebuildEnvironment() {
		if (!confirmingRebuild || rebuildingEnvironment) return;
		const id = agentId;
		rebuildingEnvironment = true;
		rebuildResult = null;
		try {
			const result = await agents.rebuildEnvironment(id);
			if (id !== agentId) return;
			preservedEnvironments = result.preserved_environments;
			confirmingRebuild = false;
			void refreshRunnerReadiness(id);
			rebuildResult = { message: 'Ready for a fresh environment. New work will use your saved settings and selected image.', error: false };
		} catch (error) {
			if (id !== agentId) return;
			rebuildResult = { message: error instanceof Error ? error.message : String(error), error: true };
		} finally {
			if (id === agentId) rebuildingEnvironment = false;
		}
	}

	function validConfigOptions(value: unknown): AcpConfigOption[] {
		if (!Array.isArray(value)) return [];
		return value.filter((option): option is AcpConfigOption => {
			if (typeof option !== 'object' || option === null) return false;
			const item = option as Record<string, unknown>;
			return typeof item.id === 'string' && typeof item.name === 'string'
				&& (item.type === 'select' || item.type === 'boolean');
		});
	}

	async function refreshRunnerReadiness(id: string) {
		const request = ++readinessRequest;
		try {
			const result = await sessions.readiness(id);
			if (id === agentId && request === readinessRequest) runnerReadiness = result;
		} catch {}
	}

	function modeOption(value: unknown): AcpConfigOption | null {
		if (typeof value !== 'object' || value === null) return null;
		const modes = value as unknown as AcpModeState;
		if (typeof modes.currentModeId !== 'string' || !Array.isArray(modes.availableModes)) return null;
		return {
			id: 'mode', name: 'Mode', category: 'mode', type: 'select',
			currentValue: modes.currentModeId,
			options: modes.availableModes.map((mode) => ({ value: mode.id, name: mode.name, description: mode.description }))
		};
	}

	function applyAdvertisedControls(events: Awaited<ReturnType<typeof sessions.events>>) {
		const advertised = [...events].reverse().find((event) => event.event_type === 'session_config_options');
		const options = validConfigOptions(advertised?.payload.config_options);
		if (!options.some((option) => option.category === 'mode' || option.id === 'mode')) {
			const legacyMode = modeOption(advertised?.payload.modes);
			if (legacyMode) options.unshift(legacyMode);
		}
		configOptions = options;
	}

	onMount(async () => {
		try {
			const [events, catalog, agents, docker] = await Promise.all([
				sessions.events(agentId, { eventType: 'session_config_options', limit: 1 }).catch(() => []),
				mcpServers.list().catch(() => ({ servers: [] })),
				setup.agentCatalog().catch(() => ({ agents: [] })),
				setup.checkDocker().catch(() => null)
			]);
			applyAdvertisedControls(events);
			serverCatalog = catalog.servers;
			agentCatalog = agents.agents;
			runtimeName = docker?.runtime ?? null;
			runtimeMemoryTotalMb = typeof docker?.memory_total_mb === 'number' && docker.memory_total_mb > 0
				? docker.memory_total_mb
				: null;
			sshAgentForwardingUnsupportedReason =
				docker?.ssh_agent_forwarding_unsupported_reason ?? null;
		} catch {
			configOptions = [];
			serverCatalog = [];
		}
	});

	$effect(() => {
		const id = agentId;
		let disposed = false;
		updatingRunnerImage = false;
		rebuildingEnvironment = false;
		preservedEnvironments = [];
		rebuildResult = null;
		runnerImageUpdate = null;
		confirmingRebuild = false;
		runnerReadiness = null;
		void refreshRunnerReadiness(id);
		void agents.environment(id).then((result) => {
			if (!disposed) preservedEnvironments = result.preserved_environments;
		}).catch(() => {});
		return () => { disposed = true; readinessRequest++; };
	});

	let initializedAgentId = '';
	let initializedConfig: LiveConfig['agents'][0] | null = null;
	$effect(() => {
		const config = agentConfig;
		if (!config?.runner || (config === initializedConfig && agentId === initializedAgentId)) return;
		initializedConfig = config;
		initializedAgentId = agentId;

		const configuredKind = config.runner.kind;
		kind = configuredKind === 'auto'
			? inferHarnessKindFromBackend(config.backend)
			: canonicalHarnessKind(configuredKind);
		containerEngine = config.runner.container_engine ?? 'none';
		proxyMode = config.runner.proxy ?? 'inherit';
		const configuredMemoryMb = config.runner.memory_limit_mb;
		if (configuredMemoryMb === null || configuredMemoryMb === undefined) {
			memoryMode = 'default';
		} else if (configuredMemoryMb === 0) {
			memoryMode = 'unlimited';
		} else if ((MEMORY_PRESETS as readonly number[]).includes(configuredMemoryMb)) {
			memoryMode = String(configuredMemoryMb);
		} else {
			memoryMode = 'custom';
			customMemoryMb = String(configuredMemoryMb);
		}
		savedKind = kind;
		savedContainerEngine = containerEngine;
		image = isManagedDefaultImage(config.runner.image) ? defaultImage() : config.runner.image;
		workspace = config.runner.workspace ?? '';
		projectName = config.runner.project_name ?? '';
		model = config.runner.model ?? '';
		sessionConfig = { ...config.runner.session_config };
		selectedMcpServers = [...config.runner.mcp_servers];
		environmentText = Object.entries(config.runner.environment).map(([key, value]) => `${key}=${value}`).join('\n');
		startupCommandsText = (config.runner.startup_commands ?? []).join('\n');
		volumesText = config.volumes.join('\n');
		subscriptionAuth = config.runner.subscription_auth;
		sshAgentForwarding = config.runner.ssh_agent_forwarding ?? false;
		commandText = config.runner.command.join('\n');
	});

	let lastSignal = 0;
	$effect(() => {
		if (saveSignal > 0 && saveSignal !== lastSignal) {
			lastSignal = saveSignal;
			if (memoryValidationError) {
				customMemoryInputEl?.scrollIntoView({ behavior: 'smooth', block: 'center' });
				customMemoryInputEl?.focus();
				return;
			}
			const memoryLimitMb = memoryMode === 'default'
				? null
				: memoryMode === 'unlimited'
					? 0
					: effectiveMemoryMb;
			onSave({
				runner: {
					kind,
					image: image.trim() || defaultImage(),
					workspace: workspace.trim() || null,
					project_name: projectName.trim() || null,
					// Generic ACP model controls supersede the pre-discovery
					// compatibility preference once the harness advertises them.
					model: modelOptions.length > 0 ? null : (model.trim() || null),
					session_config: sessionConfig,
					mcp_servers: selectedMcpServers,
					environment: Object.fromEntries(environmentText.split('\n').map((line) => line.trim()).filter(Boolean).map((line) => {
						const separator = line.indexOf('=');
						return separator === -1 ? [line, ''] : [line.slice(0, separator).trim(), line.slice(separator + 1)];
					}).filter(([key]) => key)),
					startup_commands: startupCommandsText.split('\n').map((line) => line.trim()).filter(Boolean),
					command: commandText.split('\n').map((line) => line.trim()).filter(Boolean),
					subscription_auth: subscriptionAuth,
					ssh_agent_forwarding: sshAgentForwarding,
					container_engine: containerEngine,
					proxy: proxyMode,
					memory_limit_mb: memoryLimitMb
				},
				volumes: volumesText.split('\n').map((line) => line.trim()).filter(Boolean)
			});
		}
	});

	function toggleMcp(name: string) {
		selectedMcpServers = selectedMcpServers.includes(name)
			? selectedMcpServers.filter((item) => item !== name)
			: [...selectedMcpServers, name];
	}

	function parseKeyValueLines(value: string): Record<string, string> {
		return Object.fromEntries(value.split('\n').map((line) => line.trim()).filter(Boolean).map((line) => {
			const separator = line.indexOf('=');
			return separator === -1 ? [line, ''] : [line.slice(0, separator).trim(), line.slice(separator + 1)];
		}).filter(([key]) => key));
	}

	function formatKeyValueLines(value: Record<string, string> | string[] | undefined): string {
		if (!value || Array.isArray(value)) return '';
		return Object.entries(value).map(([key, entry]) => `${key}=${entry}`).join('\n');
	}

	function resetMcpForm() {
		addingMcp = false;
		editingMcpName = null;
		mcpName = '';
		mcpType = 'stdio';
		mcpCommandOrUrl = '';
		mcpArgs = '';
		mcpEnvironment = '';
		mcpHeaderDraft = editMcpHeaders();
		mcpError = '';
	}

	function openNewMcp() {
		resetMcpForm();
		addingMcp = true;
	}

	function editMcpServer(server: McpServerDefinition) {
		editingMcpName = server.name;
		mcpName = server.name;
		mcpType = server.type === 'http' || server.type === 'sse' ? server.type : 'stdio';
		mcpCommandOrUrl = server.type === 'stdio' ? (server.command ?? '') : (server.url ?? '');
		mcpArgs = server.args.join('\n');
		mcpEnvironment = formatKeyValueLines(server.env);
		mcpHeaderDraft = editMcpHeaders(server.headers);
		mcpError = '';
		addingMcp = true;
	}

	async function saveMcpServer() {
		mcpError = '';
		if (!mcpName.trim() || !mcpCommandOrUrl.trim() || mcpHeaderResult?.error) return;
		try {
			const definition: McpServerDefinition = {
				name: mcpName.trim(), type: mcpType,
				command: mcpType === 'stdio' ? mcpCommandOrUrl.trim() : null,
				url: mcpType === 'stdio' ? null : mcpCommandOrUrl.trim(),
				args: mcpType === 'stdio' ? mcpArgs.split('\n').map((line) => line.trim()).filter(Boolean) : [],
				env: mcpType === 'stdio' ? parseKeyValueLines(mcpEnvironment) : {},
				headers: mcpHeaderResult?.headers ?? {}
			};
			await mcpServers.upsert(definition);
			mcpVerification = Object.fromEntries(Object.entries(mcpVerification).filter(([key]) => key !== definition.name));
			serverCatalog = (await mcpServers.list()).servers;
			if (!selectedMcpServers.includes(definition.name)) selectedMcpServers = [...selectedMcpServers, definition.name];
			resetMcpForm();
		} catch (error) {
			mcpError = String(error);
		}
	}

	async function deleteMcpServer(name: string) {
		if (confirmDeleteMcp !== name) {
			confirmDeleteMcp = name;
			return;
		}
		mcpError = '';
		try {
			await mcpServers.delete(name);
			selectedMcpServers = selectedMcpServers.filter((item) => item !== name);
			mcpVerification = Object.fromEntries(Object.entries(mcpVerification).filter(([key]) => key !== name));
			serverCatalog = (await mcpServers.list()).servers;
			confirmDeleteMcp = null;
			if (editingMcpName === name) resetMcpForm();
		} catch (error) {
			mcpError = String(error);
		}
	}

	async function verifyMcpServer(server: McpServerDefinition) {
		if (verifyingMcp) return;
		verifyingMcp = server.name;
		mcpVerification = Object.fromEntries(Object.entries(mcpVerification).filter(([key]) => key !== server.name));
		try {
			mcpVerification = {
				...mcpVerification,
				[server.name]: await mcpServers.verify(server.name, agentId)
			};
		} catch (error) {
			mcpVerification = {
				...mcpVerification,
				[server.name]: {
					ok: false,
					status: 'verification_failed',
					message: error instanceof Error ? error.message : 'Could not verify MCP server',
					suggestion: 'Check the saved server configuration and try again.'
				}
			};
		} finally {
			verifyingMcp = null;
		}
	}

	function verificationTone(result: McpVerificationResult): string {
		if (result.ok) return 'border-emerald-500/25 bg-emerald-500/10 text-emerald-600';
		if (result.status === 'authentication_required' || result.status === 'command_path_incorrect') {
			return 'border-amber-500/25 bg-amber-500/10 text-amber-600';
		}
		return 'border-destructive/25 bg-destructive/5 text-destructive';
	}
</script>

{#if showSignIn}
	<AgentSignIn {agentId} onclose={() => showSignIn = false} onauthenticated={() => void refreshRunnerReadiness(agentId)} />
{/if}

<div class="mx-auto max-w-3xl space-y-6">
	<div class="ai-card p-5">
		<h2 class="text-sm font-semibold">ACP harness</h2>
		<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
			XpressClaw talks to this coding harness over the Agent Client Protocol. New tasks branch from this agent's active conversation when the harness supports it, while follow-ups stay with their task; the harness keeps ownership of its reasoning, tools, and subagents.
		</p>

		<div class="mt-5 grid gap-4 sm:grid-cols-2">
			<div class={modelOptions.length > 0 ? 'sm:col-span-2' : ''}>
				<label for="runner-kind" class="mb-1 block text-xs font-medium text-muted-foreground">Harness</label>
				<select id="runner-kind" bind:value={kind} onchange={selectDefaultImage} class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm outline-none focus:ring-1 focus:ring-ring">
					{#each agentOptions as agent}
						<option value={agent.kind}>{agent.name}</option>
					{/each}
					{#if kind !== 'custom' && !agentOptions.some((agent) => agent.kind === kind)}
						<option value={kind}>Other ACP harness ({kind})</option>
					{/if}
					<option value="custom">Other ACP harness</option>
				</select>
			</div>
			{#if modelOptions.length === 0}<div>
				<label for="runner-model" class="mb-1 block text-xs font-medium text-muted-foreground">Model</label>
				<input id="runner-model" list="runner-model-options" bind:value={model} placeholder="Harness default" class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-sm outline-none focus:ring-1 focus:ring-ring" />
				<datalist id="runner-model-options">
					{#each modelOptions as option}
						<option value={option.value}>{option.name}</option>
					{/each}
				</datalist>
				<p class="mt-1 text-[11px] text-muted-foreground">
					{modelOptions.length > 0 ? `${modelOptions.length} choices reported by the harness. ` : 'Choices appear after the harness starts its first session. '}
					Leave blank to use the harness default.
				</p>
			</div>{/if}
		</div>

		<div class="mt-4">
			<label for="runner-workspace" class="mb-1 block text-xs font-medium text-muted-foreground">Workspace folder</label>
			<div class="flex gap-2">
				<input id="runner-workspace" bind:value={workspace} placeholder="~/projects/my-app" class="min-w-0 flex-1 rounded-md border border-input bg-background px-3 py-2 font-mono text-sm outline-none focus:ring-1 focus:ring-ring" />
				<button type="button" onclick={() => (showWorkspacePicker = true)} class="rounded-md border border-border px-3 py-2 text-xs hover:bg-accent">Browse…</button>
			</div>
			<p class="mt-1 text-[11px] text-muted-foreground">
				{containerEngine === 'host'
					? 'Mounted read-write at the same absolute path so Docker Compose bind mounts resolve on the host.'
					: 'Mounted read-write at /workspace.'}
			</p>
		</div>

		<div class="mt-4">
			<label for="runner-project-name" class="mb-1 block text-xs font-medium text-muted-foreground">Agent name</label>
			<input id="runner-project-name" bind:value={projectName} placeholder="Derived from workspace folder" class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm outline-none focus:ring-1 focus:ring-ring" />
		</div>

		<div class="mt-4">
			<label for="runner-image" class="mb-1 block text-xs font-medium text-muted-foreground">Base environment image &amp; live harness runtime</label>
			{#if runnerReadiness?.harness_runtime}
				{@const rt = runnerReadiness.harness_runtime}
				<div class="mb-3 rounded-md border {rt.host_mismatch ? 'border-amber-500/40 bg-amber-500/5' : 'border-border bg-secondary/20'} px-3 py-2 text-xs space-y-1">
					<div class="flex flex-wrap items-center gap-x-3 gap-y-1 text-muted-foreground">
						<span>
							Active harness: <code class="text-foreground">{rt.effective_version ?? rt.manifest_version}</code>
							{#if rt.active_version}
								<span class="text-[11px] text-emerald-600 dark:text-emerald-400">(live volume)</span>
							{/if}
						</span>
						{#if rt.bundled_cli_version}
							<span>Bundled CLI: <code class="text-foreground">{rt.bundled_cli_version}</code></span>
						{/if}
						{#if rt.host_version}
							<span>Host CLI: <code class="text-foreground">{rt.host_version}</code></span>
						{/if}
						<a href="/settings/harnesses" class="ml-auto underline underline-offset-2 hover:text-foreground">Manage all harnesses</a>
					</div>
					{#if rt.host_mismatch && rt.mismatch_reason}
						<p class="text-amber-700 dark:text-amber-300">{rt.mismatch_reason} Update the harness below to keep it in sync without rebuilding your container.</p>
					{/if}
				</div>
			{/if}
			{#if runnerReadiness?.runner_update}
				<p data-runner-upgrade-details class="mb-3 text-xs text-muted-foreground">
					Harness update available: current environment {runnerReadiness.runner_update.current_version}; downloaded {runnerReadiness.runner_update.available_version}.
					The downloaded version takes effect after an environment rebuild.
				</p>
			{/if}
			<div class="flex gap-2">
				<input id="runner-image" bind:value={image} class="min-w-0 flex-1 rounded-md border border-input bg-background px-3 py-2 font-mono text-sm outline-none focus:ring-1 focus:ring-ring" />
				{#if canUpdateRunnerImage}
					<button type="button" onclick={updateRunnerImage} disabled={updatingRunnerImage} class="shrink-0 rounded-md border border-border px-3 py-2 text-xs hover:bg-accent disabled:opacity-50">
						{updatingRunnerImage ? 'Updating…' : runnerReadiness?.harness_runtime?.supports_live_update ? 'Update harness' : 'Download harness update'}
					</button>
				{/if}
			</div>
			<p class="mt-1 text-[11px] text-muted-foreground">
				{#if runnerReadiness?.harness_runtime?.supports_live_update}
					Updating installs the latest upstream harness into the shared runtime volume and applies it across agents without rebuilding containers or losing installed tools.
				{:else}
					The Agent keeps its container, installed tools, and files across turns and image updates. Downloading an image selects it for the next explicit rebuild. Custom images must start an ACP server over stdio.
				{/if}
			</p>
			{#if runnerImageUpdate}
				<div role={runnerImageUpdate.error ? 'alert' : 'status'} class="mt-2 flex items-start justify-between gap-2 rounded-md border px-3 py-2 text-xs {runnerImageUpdate.error ? 'border-destructive/30 bg-destructive/5 text-destructive' : 'border-emerald-500/25 bg-emerald-500/10 text-emerald-600'}">
					<span>{runnerImageUpdate.message}</span>
					<button type="button" aria-label="Dismiss harness update message" onclick={() => (runnerImageUpdate = null)} class="shrink-0 opacity-70 hover:opacity-100">×</button>
				</div>
			{/if}
			<div class="mt-4 border-t border-border pt-3">
				<p class="text-xs text-muted-foreground">Saved settings are applied automatically on the next turn, preserving installed tools and files. Rebuild only to start a fresh base OS container (live harness updates do not require rebuilding). Finish active work before rebuilding; queued work can remain.</p>
				{#if confirmingRebuild}
					<div role="alert" class="mt-2 rounded-md border border-destructive/30 p-3 text-xs">
						<p>Rebuilding permanently deletes installed tools and files outside mounted folders. Workspace folders and mounted volumes are retained. Stopped helper containers and the old environment they depend on are preserved separately. Running helpers must be stopped first.</p>
						<div class="mt-3 flex flex-wrap gap-2">
							<button type="button" onclick={rebuildEnvironment} disabled={rebuildingEnvironment} class="rounded-md bg-destructive px-3 py-2 text-destructive-foreground disabled:opacity-50">{rebuildingEnvironment ? 'Rebuilding…' : 'Discard environment and rebuild'}</button>
							<button type="button" onclick={() => confirmingRebuild = false} disabled={rebuildingEnvironment} class="rounded-md border border-border px-3 py-2">Cancel</button>
						</div>
					</div>
				{:else}
					<button type="button" onclick={() => { confirmingRebuild = true; rebuildResult = null; }} class="mt-2 rounded-md border border-border px-3 py-2 text-xs">Rebuild environment…</button>
				{/if}
				{#if rebuildResult}<p role={rebuildResult.error ? 'alert' : 'status'} class="mt-2 text-xs {rebuildResult.error ? 'text-destructive' : 'text-muted-foreground'}">{rebuildResult.message}</p>{/if}
				{#if preservedEnvironments.length > 0}
					<details class="mt-3 rounded-md border border-border p-3 text-xs">
						<summary class="cursor-pointer">Preserved environments ({preservedEnvironments.length})</summary>
						<p class="mt-2 text-muted-foreground">Stopped helpers keep their files and their original environment. The Agent uses its replacement. These copies continue to use disk space and are kept until explicitly removed.</p>
						{#each preservedEnvironments as saved (saved.container_id)}
							<div class="mt-3">
								<p>{saved.dependents.length ? saved.dependents.join(', ') : 'No remaining helper dependencies'}</p>
								<p class="mt-1 break-all font-mono text-muted-foreground">{saved.name}</p>
							</div>
						{/each}
					</details>
				{/if}
			</div>
		</div>
	</div>

	<div class="ai-card p-5" data-agent-memory-card>
		<div class="flex flex-wrap items-baseline justify-between gap-2">
			<h2 class="text-sm font-semibold">Container memory limit</h2>
			{#if runtimeMemoryTotalMb}
				<span data-runtime-memory-summary class="text-xs text-muted-foreground">
					{runtimeLabel} RAM: <strong class="font-medium text-foreground">{formatMemoryMb(runtimeMemoryTotalMb)}</strong> ({runtimeMemoryTotalMb.toLocaleString()} MiB)
				</span>
			{/if}
		</div>
		<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
			Caps memory for this agent's container. Defaults to 2 GB so runaway builds or browsers stop cleanly inside the container instead of locking up a smaller Podman or Docker VM. Changes apply automatically on the next turn.
		</p>

		<div class="mt-4 flex flex-col gap-3 sm:flex-row sm:items-end">
			<div class="flex-1">
				<label for="runner-memory-limit" class="mb-1 block text-xs font-medium text-muted-foreground">Memory limit</label>
				<select
					id="runner-memory-limit"
					bind:value={memoryMode}
					onchange={() => {
						const raw = String(customMemoryMb ?? '').trim();
						if (memoryMode === 'custom' && (!raw || Number(raw) < MIN_MEMORY_LIMIT_MB)) {
							customMemoryMb = String(DEFAULT_MEMORY_LIMIT_MB);
						}
					}}
					class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm outline-none focus:ring-1 focus:ring-ring"
				>
					<option value="default">Default (2 GB)</option>
					<option value="1024">1 GB (1,024 MiB)</option>
					<option value="2048">2 GB (2,048 MiB)</option>
					<option value="4096">4 GB (4,096 MiB)</option>
					<option value="8192">8 GB (8,192 MiB)</option>
					<option value="16384">16 GB (16,384 MiB)</option>
					<option value="32768">32 GB (32,768 MiB)</option>
					<option value="unlimited">Unlimited (bounded by runtime)</option>
					<option value="custom">Custom (MiB)…</option>
				</select>
			</div>
			{#if memoryMode === 'custom'}
				<div class="sm:w-44">
					<label for="runner-memory-custom-mb" class="mb-1 block text-xs font-medium text-muted-foreground">Custom limit (MiB)</label>
					<input
						bind:this={customMemoryInputEl}
						id="runner-memory-custom-mb"
						type="number"
						min={MIN_MEMORY_LIMIT_MB}
						step="256"
						bind:value={customMemoryMb}
						class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-sm outline-none focus:ring-1 focus:ring-ring"
					/>
				</div>
			{/if}
		</div>

		{#if memoryValidationError}
			<p role="alert" class="mt-2 text-xs text-destructive">{memoryValidationError}</p>
		{/if}

		{#if runtimeMemoryTotalMb && memoryComparison}
			<div class="mt-4 space-y-2" data-memory-comparison={memoryComparison.level}>
				{#if memoryUsagePercent !== null}
					<div class="space-y-1">
						<div class="flex items-center justify-between text-[11px] text-muted-foreground">
							<span>Agent limit vs {runtimeLabel} RAM</span>
							<span class="tabular-nums">{formatMemoryMb(effectiveMemoryMb ?? DEFAULT_MEMORY_LIMIT_MB)} / {formatMemoryMb(runtimeMemoryTotalMb)} ({memoryUsagePercent}%)</span>
						</div>
						<div class="h-1.5 w-full overflow-hidden rounded-full bg-secondary">
							<div
								class="h-full rounded-full transition-all {memoryComparison.level === 'danger' ? 'bg-destructive' : memoryComparison.level === 'warn' ? 'bg-amber-500' : 'bg-emerald-500'}"
								style:width="{Math.min(100, Math.max(2, memoryUsagePercent))}%"
							></div>
						</div>
					</div>
				{/if}
				<div
					role={memoryComparison.level === 'ok' ? 'status' : 'alert'}
					class="rounded-md border px-3 py-2 text-xs leading-relaxed {memoryComparison.level === 'danger'
						? 'border-destructive/30 bg-destructive/5 text-destructive'
						: memoryComparison.level === 'warn'
							? 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300'
							: 'border-border bg-secondary/20 text-muted-foreground'}"
				>
					<p>{memoryComparison.message}</p>
					{#if memoryComparison.podmanCommand}
						<p class="mt-1.5 text-[11px]">To give your Podman VM more RAM on macOS/Windows:</p>
						<code class="mt-1 block overflow-x-auto rounded bg-background/80 px-2 py-1 font-mono text-[11px] text-foreground">{memoryComparison.podmanCommand}</code>
					{/if}
				</div>
			</div>
		{/if}
	</div>

	<div class="ai-card p-5">
		<h2 class="text-sm font-semibold">Harness capabilities</h2>
		<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
			These controls come directly from this ACP harness. They become available after its first turn and are applied before every new task turn.
		</p>
		{#if configOptions.length === 0}
			<div class="mt-4 rounded-md border border-dashed border-border px-3 py-4 text-center text-xs text-muted-foreground">
				Run one task to discover this harness's modes, models, reasoning levels, and custom controls.
			</div>
		{:else}
			<div class="mt-4 grid gap-4 sm:grid-cols-2">
				{#each configOptions as option}
					<div>
						<label for={`config-${option.id}`} class="mb-1 block text-xs font-medium text-muted-foreground">{option.name}</label>
						{#if option.type === 'boolean'}
							<label class="flex min-h-9 items-center gap-2 rounded-md border border-input bg-background px-3 text-sm">
								<input id={`config-${option.id}`} type="checkbox"
									checked={Boolean(sessionConfig[option.id] ?? option.currentValue)}
									onchange={(event) => sessionConfig = { ...sessionConfig, [option.id]: event.currentTarget.checked }} />
								Enabled
							</label>
						{:else}
							<select id={`config-${option.id}`}
								value={String(sessionConfig[option.id] ?? option.currentValue)}
								onchange={(event) => sessionConfig = { ...sessionConfig, [option.id]: event.currentTarget.value }}
								class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm outline-none focus:ring-1 focus:ring-ring">
								{#each selectChoices(option) as choice}
									<option value={choice.value}>{choice.name}</option>
								{/each}
							</select>
						{/if}
						{#if option.description}<p class="mt-1 text-[11px] text-muted-foreground">{option.description}</p>{/if}
					</div>
				{/each}
			</div>
		{/if}
	</div>

	<div class="ai-card p-5">
		<div class="flex items-start justify-between gap-3">
			<div>
				<h2 class="text-sm font-semibold">MCP servers</h2>
				<p class="mt-1 text-xs leading-relaxed text-muted-foreground">Attach only the servers this harness needs. Stdio commands are paths inside its image; HTTP and SSE servers can be remote.</p>
			</div>
			<div class="flex shrink-0 flex-wrap justify-end gap-2">
				<button type="button" onclick={() => openExternal(mcpRegistryUrl)} class="rounded-md border border-border px-3 py-1.5 text-xs hover:bg-accent">Registry</button>
				<button type="button" onclick={openNewMcp} class="rounded-md border border-border px-3 py-1.5 text-xs hover:bg-accent">+ Server</button>
			</div>
		</div>

		{#if serverCatalog.length === 0 && !addingMcp}
			<div class="mt-4 rounded-md border border-dashed border-border px-3 py-4 text-center text-xs text-muted-foreground">No MCP servers configured.</div>
		{:else}
			<div class="mt-4 space-y-2">
				{#each serverCatalog as server}
					<div class="rounded-md border border-border/70 px-3 py-2.5 hover:bg-accent/30" data-mcp-server={server.name}>
						<div class="flex items-start gap-3">
							<input type="checkbox" class="mt-0.5 h-4 w-4 rounded border-input" checked={selectedMcpServers.includes(server.name)} onchange={() => toggleMcp(server.name)} />
							<span class="min-w-0 flex-1">
								<span class="block text-sm font-medium">{server.name} <span class="ml-1 text-[10px] font-normal uppercase text-muted-foreground">{server.type}</span></span>
								<span class="block truncate font-mono text-[11px] text-muted-foreground">{server.command || server.url}</span>
							</span>
							<button type="button" onclick={() => verifyMcpServer(server)} disabled={verifyingMcp !== null} class="text-[11px] text-muted-foreground hover:text-foreground disabled:opacity-50">
								{verifyingMcp === server.name ? 'Verifying…' : 'Verify'}
							</button>
							<button type="button" onclick={() => editMcpServer(server)} class="text-[11px] text-muted-foreground hover:text-foreground">Edit</button>
							<button type="button" onclick={() => deleteMcpServer(server.name)} class="text-[11px] {confirmDeleteMcp === server.name ? 'text-destructive' : 'text-muted-foreground hover:text-destructive'}">
								{confirmDeleteMcp === server.name ? 'Confirm' : 'Delete'}
							</button>
						</div>
						{#if mcpVerification[server.name]}
							{@const result = mcpVerification[server.name]}
							<p aria-live="polite" class="mt-2 rounded-md border px-3 py-2 text-[11px] leading-relaxed {verificationTone(result)}">
								{result.message}{#if result.suggestion} {result.suggestion}{/if}
							</p>
						{/if}
					</div>
				{/each}
			</div>
		{/if}

		{#if addingMcp}
			<div role="group" aria-label="MCP server configuration" class="mt-4 space-y-3 rounded-lg border border-border bg-background/50 p-3">
				<div class="grid gap-3 sm:grid-cols-3">
					<label class="min-w-0"><span class="mb-1 block text-xs font-medium text-muted-foreground">Server name</span>
						<input bind:value={mcpName} disabled={editingMcpName !== null} placeholder="Server name" class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm disabled:opacity-60" /></label>
					<label class="min-w-0"><span class="mb-1 block text-xs font-medium text-muted-foreground">Transport</span>
						<select bind:value={mcpType} class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm"><option value="stdio">stdio</option><option value="http">HTTP</option><option value="sse">SSE</option></select></label>
					<label class="min-w-0"><span class="mb-1 block text-xs font-medium text-muted-foreground">{mcpType === 'stdio' ? 'Command inside the runner' : 'Server URL'}</span>
						<input bind:value={mcpCommandOrUrl} placeholder={mcpType === 'stdio' ? '/absolute/path/in/container' : 'https://server.example/mcp'} class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs" /></label>
				</div>
				{#if mcpType === 'stdio'}
					<textarea bind:value={mcpArgs} rows="3" placeholder="One argument per line" class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs"></textarea>
					<textarea bind:value={mcpEnvironment} rows="3" placeholder={'Environment, one KEY=value per line\nAPI_TOKEN=...'} class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs"></textarea>
				{:else}
					{#key mcpHeaderDraft}<McpHeaderFields bind:draft={mcpHeaderDraft} error={mcpHeaderResult?.error} />{/key}
				{/if}
				<p class="text-[11px] text-muted-foreground">Values are stored in the local XpressClaw configuration and supplied only to harnesses that enable this server.</p>
				{#if mcpError}<p class="text-xs text-destructive">{mcpError}</p>{/if}
				<div class="flex justify-end gap-2"><button type="button" onclick={resetMcpForm} class="rounded-md border border-border px-3 py-1.5 text-xs">Cancel</button><button type="button" onclick={saveMcpServer} disabled={!mcpName.trim() || !mcpCommandOrUrl.trim() || !!mcpHeaderResult?.error} class="rounded-md bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-40">{editingMcpName ? 'Save' : 'Add and enable'}</button></div>
			</div>
		{/if}
	</div>

	<div class="ai-card p-5">
		<div class="flex flex-wrap items-start justify-between gap-3">
			<h2 class="text-sm font-semibold">Skills, plugins, hooks, and native configuration</h2>
			{#if extensionDocumentationUrl}
				<button type="button" onclick={() => openExternal(extensionDocumentationUrl)} class="shrink-0 rounded-md border border-border px-3 py-1.5 text-xs hover:bg-accent">
					{hasSkillsGuide ? `${selectedAgent?.name ?? harnessName(kind)} skills guide` : `${selectedAgent?.name ?? harnessName(kind)} docs`}
				</button>
			{/if}
		</div>
		<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
			With host login enabled, the harness's normal configuration directory is mounted read-write, so its installed skills, plugins, hooks, custom agents, and settings load normally. Project-local configuration is loaded from the workspace. Add explicit mounts for any other configuration directories.
		</p>
		<label for="customization-volumes" class="mt-4 mb-1 block text-xs font-medium text-muted-foreground">Additional mounts</label>
		<textarea id="customization-volumes" bind:value={volumesText} rows="4" placeholder={'~/my-claude-plugin:/home/node/.claude/plugins/my-plugin:ro,z\n~/shared-skills:/home/node/.codex/skills:ro'} class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs outline-none focus:ring-1 focus:ring-ring"></textarea>
		<p class="mt-1 text-[11px] text-muted-foreground">One <code>host-path:container-path[:options]</code> mount per line. Options are <code>ro</code>, <code>rw</code>, <code>z</code> (shared SELinux label), or <code>Z</code> (private label), separated by commas. These are trusted harness inputs and may execute code through hooks or plugins.</p>

		<label for="harness-environment" class="mt-4 mb-1 block text-xs font-medium text-muted-foreground">Harness environment</label>
		<textarea id="harness-environment" bind:value={environmentText} rows="4" placeholder={'CODEX_CONFIG={"features":{"example":true}}\nCLAUDE_CONFIG_DIR=/home/node/.claude'} class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs outline-none focus:ring-1 focus:ring-ring"></textarea>
		<p class="mt-1 text-[11px] text-muted-foreground">One <code>NAME=value</code> entry per line. Values are stored in the local XpressClaw configuration.</p>

		<label for="startup-commands" class="mt-4 mb-1 block text-xs font-medium text-muted-foreground">Workspace startup commands</label>
		<textarea id="startup-commands" bind:value={startupCommandsText} rows="4" placeholder={'npm ci\ndocker compose up -d'} class="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs outline-none focus:ring-1 focus:ring-ring"></textarea>
		<p class="mt-1 text-[11px] text-muted-foreground">One idempotent shell command per line. Commands run in the workspace before every short-lived ACP task.</p>
	</div>

	<div class="ai-card space-y-5 p-5">
		<div class="space-y-2">
			<label for="agent-proxy" class="block text-sm font-medium">Network proxy</label>
			<select id="agent-proxy" bind:value={proxyMode} class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm">
				<option value="inherit">Use instance proxy (default)</option>
				<option value="direct">Connect directly</option>
			</select>
			<p class="text-xs text-muted-foreground">Direct connections skip the instance domain and header rules. Changes apply on the next turn. <a href="/settings/proxy" class="underline">Proxy settings</a></p>
		</div>
		<HostSshAccess bind:enabled={sshAgentForwarding}
			agentForwardingUnsupportedReason={sshAgentForwardingUnsupportedReason} />
	</div>

	<div class="ai-card p-5">
		<div class="flex items-start gap-3">
			<input
				id="container-engine"
				type="checkbox"
				checked={containerEngine === 'host'}
				onchange={(event) => setContainerEngine(event.currentTarget.checked)}
				class="mt-0.5 h-4 w-4 rounded border-input"
			/>
			<div>
				<label for="container-engine" class="text-sm font-medium">Host Docker or Podman access</label>
				<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
					Mount the control plane's Docker-compatible socket and use a runner variant containing Docker CLI, Compose, and Buildx.
				</p>
				{#if containerEngine === 'host'}
					<p class="mt-2 rounded-md border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-xs leading-relaxed text-amber-600">
						This grants the harness control of host containers, images, volumes, and any paths the engine can mount. Use only with harnesses and images you trust.
					</p>
				{/if}
			</div>
		</div>
	</div>

	<div class="ai-card p-5">
		<h2 class="text-sm font-semibold">Provider sign-in</h2>
		<div class="mt-3 flex items-center gap-3">
			<button type="button" onclick={() => showSignIn = true} disabled={kind !== savedKind} class="rounded bg-primary px-3 py-1.5 text-sm text-primary-foreground disabled:opacity-50">Sign in</button>
			<span class="text-xs text-muted-foreground">{kind !== savedKind ? 'Save the harness selection before signing in.' : runnerReadiness?.authentication_status === 'authenticated' ? 'Signed in' : 'Connect this Agent to its provider in XpressClaw.'}</span>
		</div>
		{#if kind === 'antigravity'}<AntigravityAuth />{/if}
		<div class="mt-4 flex items-start gap-3 border-t border-border pt-4">
			<input id="subscription-auth" type="checkbox" bind:checked={subscriptionAuth} disabled={kind === 'custom'} class="mt-0.5 h-4 w-4 rounded border-input disabled:opacity-50" />
			<div>
				<label for="subscription-auth" class="text-sm font-medium">Use host login and harness configuration</label>
				<p class="mt-1 text-xs leading-relaxed text-muted-foreground">
					{kind === 'custom'
						? 'Custom harnesses manage their own authentication; add any required directories in the mounts above.'
						: "Mount the selected harness's standard configuration directory into each worker. This includes its subscription login plus installed skills, plugins, hooks, custom agents, and user settings. Git SSH authentication is configured separately above."}
				</p>
				{#if subscriptionAuth}
					<p class="mt-2 rounded-md border border-amber-500/20 bg-amber-500/10 px-3 py-2 text-xs text-amber-600">
						The worker can refresh the mounted OAuth credentials. Use trusted images only.
					</p>
				{/if}
			</div>
		</div>
	</div>

	<div class="ai-card p-5">
		<h2 class="text-sm font-semibold">ACP server command</h2>
		<p class="mt-1 text-xs text-muted-foreground">{kind === 'custom' ? 'Required for custom harnesses.' : 'Optional override for the built-in adapter.'} Enter one argument per line. Available placeholder: <code>{'{workspace}'}</code>.</p>
		<textarea bind:value={commandText} rows="7" placeholder={'my-agent\nacp\n--cwd\n{workspace}'} class="mt-3 w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs outline-none focus:ring-1 focus:ring-ring"></textarea>
	</div>
</div>

{#if showWorkspacePicker}
	<DirectoryPicker
		title="Choose workspace folder"
		initialPath={workspace}
		onclose={() => (showWorkspacePicker = false)}
		onselect={(path) => {
			workspace = path;
			showWorkspacePicker = false;
		}}
	/>
{/if}
