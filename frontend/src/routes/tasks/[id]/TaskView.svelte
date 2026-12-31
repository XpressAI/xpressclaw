<script lang="ts">
	import { showMessage } from '$lib/userDialogs';
	import DictationError from '$lib/components/DictationError.svelte';
	import DictationButton from '$lib/components/DictationButton.svelte';
	import ReadAloud from '$lib/components/ReadAloud.svelte';
	import { onMount, onDestroy } from 'svelte';
	import yaml from 'js-yaml';
	import { Check, GitFork, Layers, PanelRightClose, PanelRightOpen, Play, Plus, Settings, Square, Trash2, X } from '@lucide/svelte';
	import ContextMenu from '$lib/components/ContextMenu.svelte';
	import TaskPlanningActions from '$lib/components/planning/TaskActions.svelte';
	import { dateLabel, planningViewport } from '$lib/taskPlanning';
	import { MIN_DETAILS_WIDTH } from '$lib/workspaceLayout';
	import { goto } from '$app/navigation';
	import { tasks, agents, sessions, workspaces, workflows as workflowsApi, ApiError } from '$lib/api';
	import { isTransientRefreshError, subscribeLiveUpdates, subscribeLiveUpdatesVisibility, usePaneActive, useReportPaneRetainState, type UiDomain } from '$lib/liveUpdates';
	import { selectChoices, isModelOption, isReasoningOption, isAdditionalModelOption, reconcileConfig, duplicatesReasoningMode } from '$lib/acpConfig';
	import type { TaskControlSnapshot, AcpCommand, AcpConfigOption, AcpModeState, DelegatedWork, QueueWait, Task, TaskThread, TaskMessage, Agent, WorkAttempt, SessionEvent, ImageAttachmentUpload, GitChange, TaskDirectory, TaskDirectoryFile, WorkspaceGitStatus, MessageVisualization, Workflow } from '$lib/api';
	import { timeAgo, openExternal } from '$lib/utils';
	import { serverTimestampMs } from '$lib/serverTime';
	import { renderContent } from '$lib/formatMessage';
	import { mermaidDiagrams } from '$lib/mermaidDiagrams';
	import ActivityEventRow from '$lib/components/ActivityEventRow.svelte';
	import AgentLoading from '$lib/components/AgentLoading.svelte';
	import AgentSignIn from '$lib/components/AgentSignIn.svelte';
	import ProjectLink from '$lib/components/ProjectLink.svelte';
	import DelegatedWorkPanel from '$lib/components/DelegatedWorkPanel.svelte';
	import AiMessage from '$lib/components/AiMessage.svelte';
	import ImageAttachmentPreviews from '$lib/components/ImageAttachmentPreviews.svelte';
	import { clearComposerDraft, loadComposerDraft, saveComposerDraft } from '$lib/composerDrafts';
	import { rememberTaskAttemptDismissal, subscribeTaskErrorDismissal } from '$lib/taskErrorDismissals';
	import { appendImageFiles, imageDataUrl, MAX_IMAGE_ATTACHMENTS, pastedImageFiles, shouldHandleImagePaste } from '$lib/imageAttachments';
	import { coalesceAgentMessageFragments } from '$lib/agentMessageFragments';
	import { containerFileUrl, WORKSPACE_OPEN_SPLIT_EVENT, type WorkspaceOpenSplitDetail } from '$lib/workspace';

	let dictationError = $state('');
	let {
		taskId,
		compact = false,
		route,
		onRouteChange,
	}: {
		taskId: string;
		compact?: boolean;
		route?: string;
		onRouteChange?: (nextRoute: string) => void;
	} = $props();
	let planningTask = $state<Task | null>(null);
	let planningError = $state('');
	let planningLoading = $state(false);
	const viewId = $props.id();
	let settingsMenu = $state<{ x: number; y: number } | null>(null);
	let settingsButton = $state<HTMLButtonElement>();
	let editDialog = $state<HTMLDialogElement>();
	let editSaving = $state(false);
	let editError = $state('');
	let forkDialog = $state<HTMLDialogElement>();
	let forkPromptEl = $state<HTMLTextAreaElement>();
	let forkDialogOpen = $state(false);
	let forkDestination = $state<'thread' | 'task'>('thread');
	let forkTitle = $state('');
	let forkPrompt = $state('');
	let forkSaving = $state(false);
	let forkError = $state('');
	let threads = $state<TaskThread[]>([]);
	let activeThreadId = $state<string | null>(null);
	let threadSwitchVersion = 0;
	let switchingThread = $state(false);
	let newThreadDialog = $state<HTMLDialogElement>();
	let newThreadPromptEl = $state<HTMLTextAreaElement>();
	let newThreadDialogOpen = $state(false);
	let newThreadTitle = $state('');
	let newThreadAgentId = $state('');
	let newThreadHandoff = $state(false);
	let newThreadPrompt = $state('');
	let newThreadSaving = $state(false);
	let newThreadError = $state('');
	let pipelineDialog = $state<HTMLDialogElement>();
	let pipelineDialogOpen = $state(false);
	let pipelineMode = $state<'stages' | 'workflow'>('stages');
	let pipelineName = $state('');
	let pipelineStages = $state<Array<{ label: string; agent_id: string; prompt: string }>>([]);
	let pipelineSaveWorkflow = $state(false);
	let pipelineHandoff = $state(true);
	let pipelineWorkflowId = $state('');
	let availableWorkflows = $state<Workflow[]>([]);
	let workflowsLoading = $state(false);
	let pipelineSaving = $state(false);
	let pipelineError = $state('');
	let statusUpdating = $state(false);
	let actionError = $state('');
	let forceCompleteOffer = $state<string | null>(null);
	let signInAgentId = $state<string | null>(null);
	let authenticatedAttemptId = $state<string | null>(null);
	async function openPlanning() {
		if (platformManaged) return;
		planningError = '';
		planningLoading = true;
		try {
			planningTask = await tasks.planningTask(taskId);
		} catch (error) {
			planningError = error instanceof Error ? error.message : String(error);
		} finally {
			planningLoading = false;
		}
	}
	async function changePlanning(current: Task, action: Parameters<typeof tasks.plan>[1]) {
		try {
			const updated = await tasks.plan(current, action);
			planningTask = updated;
			if (task?.id === updated.id) {
				const refreshed = await tasks.get(updated.id).catch(() => updated);
				if (task?.id === updated.id) task = refreshed;
			}
			return updated;
		} catch (error) {
			planningTask = await tasks.planningTask(current.id).catch(() => current);
			throw error;
		}
	}
	const messageDraftScope = () => {
		const tid = scopedThreadId();
		return tid ? `task.${taskId}.thread.${tid}` : `task.${taskId}`;
	};
	let loadedDraftScope = $state<string | null>(null);
	let dictationScope = $derived(messageDraftScope());
	function taskDictationLive(scope: string) {
		return {
			get: () => messageInput,
			set: (value: string) => {
				if (messageDraftScope() !== scope) return;
				messageInput = value;
			},
		};
	}
	function appendTaskTranscript(scope: string, text: string) {
		if (messageDraftScope() !== scope) return;
		messageInput = messageInput.trimEnd() ? `${messageInput.trimEnd()} ${text}` : text;
		composerInput?.focus();
	}

	interface ElicitationOption {
		const?: unknown;
		title?: string;
		description?: string;
	}

	interface ElicitationProperty {
		type?: string;
		title?: string;
		description?: string;
		default?: unknown;
		oneOf?: ElicitationOption[];
		enum?: unknown[];
		items?: { anyOf?: ElicitationOption[]; enum?: unknown[] };
	}

	interface ElicitationField {
		key: string;
		question: string;
		property: ElicitationProperty;
		customKey: string | null;
		customProperty: ElicitationProperty | null;
	}

	interface PendingElicitationBase {
		id: string;
		eventId: number;
		attemptId: string | null;
		message: string;
	}

	interface PendingFormElicitation extends PendingElicitationBase {
		kind: 'form';
		fields: ElicitationField[];
	}

	interface PendingUnsupportedElicitation extends PendingElicitationBase {
		kind: 'unsupported';
	}
	interface PendingUrlElicitation extends PendingElicitationBase {
		kind: 'url';
		url: string;
	}

	interface PendingToolInstallElicitation extends PendingElicitationBase {
		kind: 'tool_install';
		toolId: string;
		toolName: string;
		toolType: 'plugin' | 'connector';
	}

	type PendingElicitation = PendingFormElicitation | PendingToolInstallElicitation | PendingUnsupportedElicitation | PendingUrlElicitation;

	interface ContextUsage {
		used: number;
		size: number;
		percent: number;
	}

	type TranscriptItem =
		| {
			kind: 'message';
			key: string;
			timestamp: string;
			timestampMs: number;
			role: string;
			content: string;
			messageId?: number;
			agentId?: string | null;
			attachments: { id?: string; name: string; src: string; mimeType?: string; size?: number }[];
			visualizations: MessageVisualization[];
			visualizationUrl?: (artifact: MessageVisualization) => string;
			sequence: number;
		}
		| {
			kind: 'failure';
			attempt: WorkAttempt;
			key: string;
			timestamp: string;
			timestampMs: number;
			sequence: number;
		}
		| {
			kind: 'activity';
			key: string;
			timestamp: string;
			timestampMs: number;
			event: SessionEvent;
			sequence: number;
		};

	let task = $state<Task | null>(null);
	let messages = $state<TaskMessage[]>([]);
	let attempts = $state<WorkAttempt[]>([]);
	let activityEvents = $state<SessionEvent[]>([]);
	let subtaskList = $state<Task[]>([]);
	let delegatedWork = $state<DelegatedWork[]>([]);
	let queueWait = $state<QueueWait | null>(null);
	// Prerequisites already have their own explanation above the queue line.
	let queueBlocker = $derived(queueWait && queueWait.kind !== 'dependency' ? queueWait : null);
	let planSteps = $derived(subtaskList.filter(item => item.provenance === 'native_plan'));
	let agentList = $state<Agent[]>([]);
	let taskProjectId = $derived(task?.project_id || agentList.find((agent) => agent.id === task?.agent_id)?.project_id || null);
	let allTasks = $state<Task[]>([]);
	let workspaceGit = $state<WorkspaceGitStatus | null>(null);
	let taskDirectories = $state<TaskDirectory[] | null>(null);
	let workspaceGitError = $state('');
	let error = $state<string | null>(null);
	let dismissedAttemptIds = $state<ReadonlySet<string>>(new Set());
	let dismissingAttemptError = $state(false);
	let dismissalError = $state('');
	const syncingDismissals = new Set<string>();
	let retryingLoad = $state(false);
	let loading = $state(true);
	let editing = $state(false);
	let editTitle = $state('');
	let editDesc = $state('');
	let editAgentId = $state('');
	let originalEditAgentId = $state('');
	let editPriority = $state(0);
	let editDeps = $state<string[]>([]);
	let messageInput = $state('');
	let messageDraftReady = $state(false);
	let messageSending = $state(false);
	let interrupting = $state(false);
	let messageAttachments = $state<ImageAttachmentUpload[]>([]);
	let messageAttachmentError = $state('');
	let messageImageInput = $state<HTMLInputElement>();
	let messageImagePreviews = $derived(messageAttachments.map((attachment) => ({
		name: attachment.name,
		src: imageDataUrl(attachment),
		mimeType: attachment.mime_type,
	})));
	let sessionEvents = $state<SessionEvent[]>([]);
	let configOptions = $state<AcpConfigOption[]>([]);
	let selectedConfig = $state<Record<string, string | boolean>>({});
	let availableCommands = $state<AcpCommand[]>([]);
	let modelMenuOpen = $state(false);
	let modelSearch = $state('');
	let configUpdating = $state(false);
	let configNotice = $state('');
	let controlSnapshot = $state<TaskControlSnapshot | null>(null);
	let configRequestVersion = 0;
	let configRefreshVersion: number | null = null;
	let configRefreshPromise: Promise<void> | null = null;
	let configRefreshPendingAfterUpdate = false;
	let messageInputFocused = $state(false);
	let slashMenuDismissed = $state(false);
	let selectedCommandIndex = $state(0);
	let elicitationAnswers = $state<Record<string, Record<string, unknown>>>({});
	let elicitationPage = $state<Record<string, number>>({});
	let elicitationSending = $state(false);
	let locallyResolvedElicitations = $state<Record<string, boolean>>({});
	let controlsInitializedFor = '';
	let composing = $state(false);
	const paneActive = usePaneActive();
	const reportPaneRetainState = useReportPaneRetainState();
	let unsubscribeLiveUpdates: (() => void) | null = null;
	let unsubscribeVisibility: (() => void) | null = null;
	let messagesEl = $state<HTMLDivElement>();
	let composerEl = $state<HTMLDivElement>();
	let composerInput = $state<HTMLTextAreaElement>();
	let taskViewEl = $state<HTMLDivElement>();
	let taskViewResizeObserver: ResizeObserver | null = null;
	const detailsPreferenceKey = 'xpressclaw.task.details.collapsed';
	let detailsCollapsed = $state(false);
	let detailsSidebarFits = $state(false);
	let detailsSheetOpen = $state(false);
	let detailsDialog = $state<HTMLDialogElement>();
	let showDetailsSidebar = $derived(detailsSidebarFits && !detailsCollapsed && !detailsSheetOpen);
	let prevMessageCount = 0;
	let lastActivityEventId = 0;
	let oldestContiguousActivityId: number | null = null;
	let lastCommandsEventId = 0;
	let lastTerminalCheckAt = 0;
	let terminalRecheckTimer: ReturnType<typeof setTimeout> | null = null;
	let terminalRecheckPending = false;
	let allTasksLoaded = false;
	let allTasksLoading = false;
	const MESSAGE_PAGE_SIZE = 60;
	const MAX_LIVE_MESSAGES = 240;
	const TRIMMED_LIVE_MESSAGES = 120;
	const MAX_LIVE_ACTIVITY_EVENTS = 400;
	const TRIMMED_LIVE_ACTIVITY_EVENTS = 300;
	const TERMINAL_COMPACT_RECHECK_MS = 10_000;
	let hasEarlierMessages = $state(false);
	let loadingEarlierMessages = $state(false);
	let totalMessageCount = $state(0);
	let userLoadedEarlierMessages = false;
	let remainingEarlierMessages = $derived(
		hasEarlierMessages && totalMessageCount > messages.length ? totalMessageCount - messages.length : 0
	);
	let hasEarlierActivity = $state(false);
	let loadingEarlierActivity = $state(false);
	let userLoadedEarlierActivity = false;
	let initialLoad = $state(true);
	let followLatest = $state(true);
	let showJumpToLatest = $state(false);
	let lastTranscriptScrollTop = 0;
	let lastWorkspaceGitRefresh = 0;
	let trailingGitRefresh: ReturnType<typeof setTimeout> | undefined;
	let workspaceGitRequest: AbortController | null = null;
	let pollPromise: Promise<void> | null = null;
	let scrollTimer: ReturnType<typeof setTimeout> | null = null;
	let disposed = false;

	$effect(() => {
		const scope = messageDraftScope();
		if (messageDraftReady && loadedDraftScope === scope) {
			saveComposerDraft(scope, messageInput);
		}
	});

	$effect(() => {
		const hasUnsavedState =
			messageAttachments.length > 0
			|| editing
			|| Boolean(planningTask)
			|| Object.keys(elicitationAnswers).length > 0;
		reportPaneRetainState(hasUnsavedState);
	});

	let availableDeps = $derived(
		allTasks.filter(t => t.id !== task?.id && t.status !== 'completed' && t.status !== 'cancelled')
	);
	let assistantMessageIndex = $derived.by(() => {
		const exactContents = new Set<string>();
		const prefixes180 = new Set<string>();
		for (const message of messages) {
			if (message.role !== 'assistant') continue;
			exactContents.add(message.content);
			if (message.content.length >= 180) {
				prefixes180.add(message.content.slice(0, 180));
			}
		}
		return { exactContents, prefixes180 };
	});
	let mirroredActivityEventIds = $derived.by(() => {
		const ids = new Set<number>();
		const { exactContents, prefixes180 } = assistantMessageIndex;
		if (exactContents.size === 0) return ids;
		for (const event of activityEvents) {
			if (event.payload?.item_type !== 'agent_message') continue;
			if (
				exactContents.has(event.summary)
				|| (event.summary.length >= 200 && prefixes180.has(event.summary.slice(0, 180)))
			) {
				ids.add(event.id);
			}
		}
		return ids;
	});
	let collapsedActivityEvents = $derived(collapseToolActivity(
		coalesceAgentMessageFragments(activityEvents, messages, mirroredActivityEventIds)
	));
	// The status indicator, composer controls and saved messages already represent
	// these events. Keep the raw event stream for controls, usage and diagnostics.
	const transcriptOmissions = new Set([
		'attempt_queued', 'attempt_preparing', 'attempt_running', 'attempt_completed',
		'task_message_received', 'session_fork', 'session_info', 'session_config_options',
		'session_config', 'session_mode', 'available_commands', 'delegation_superseded',
		'artifact_created', 'elicitation_pending', 'elicitation_resolved', 'usage',
	]);
	let activityTimelineEvents = $derived(collapsedActivityEvents.filter(event =>
		!transcriptOmissions.has(event.event_type) && !mirroredActivityEventIds.has(event.id)
		&& !(event.event_type === 'session_fork_fallback' && event.payload?.reason === 'unsupported')
	));
	let latestErrorAttempt = $derived(
		attempts[0]?.status === 'failed' && !['completed', 'cancelled'].includes(task?.status ?? '')
			? attempts[0] : null
	);
	let latestError = $derived(
		latestErrorAttempt && !latestErrorAttempt.error_dismissed_at && !dismissedAttemptIds.has(latestErrorAttempt.id)
			? latestErrorAttempt?.error_message ?? null
			: null
	);
	// Build message transcript entries independently of activityEvents so live
	// activity churn preserves message object & attachment array references.
	let messageTranscriptItems = $derived.by((): TranscriptItem[] => {
		const encodedTaskId = encodeURIComponent(taskId);
		return messages.map((message): TranscriptItem => {
			const visualizations = message.visualizations ?? [];
			return {
				kind: 'message',
				key: `message:${message.id}`,
				timestamp: message.timestamp,
				timestampMs: transcriptTimestamp(message.timestamp),
				role: message.role,
				content: message.content,
				messageId: message.id,
				agentId: message.agent_id,
				attachments: (message.attachments ?? []).map((attachment) => ({
					id: attachment.id,
					name: attachment.name,
					src: `/api/tasks/${encodedTaskId}/messages/${message.id}/attachments/${encodeURIComponent(attachment.id)}`,
					mimeType: attachment.mime_type,
					size: attachment.size,
				})),
				visualizations,
				visualizationUrl: visualizations.length > 0
					? (artifact) => tasks.visualizationUrl(taskId, message.id, artifact.id)
					: undefined,
				sequence: message.id,
			};
		});
	});
	let transcriptItems = $derived.by(() => {
		const items: TranscriptItem[] = [];
		const taskPrompt = task?.description?.trim();
		// When earlier messages exist on the server, the opening prompt may live on
		// an unloaded page; wait until the full history is loaded before synthesizing it.
		const promptAlreadyPersisted = Boolean(
			taskPrompt && !hasEarlierMessages && messages.some(message =>
				message.role === 'user' && message.content.trim() === taskPrompt
			)
		);

		const isDefaultThread = !activeThreadId || !task || activeThreadId === (task.default_thread_id ?? task.id);
		if (task && isDefaultThread && taskPrompt && !hasEarlierMessages && !promptAlreadyPersisted) {
			items.push({
				kind: 'message',
				key: `task-prompt:${task.id}`,
				timestamp: task.created_at,
				timestampMs: transcriptTimestamp(task.created_at),
				role: 'user',
				content: taskPrompt,
				attachments: [],
				visualizations: [],
				sequence: -1,
			});
		}
		items.push(...messageTranscriptItems);
		for (const event of activityTimelineEvents) {
			if (latestErrorAttempt?.error_message && event.attempt_id === latestErrorAttempt.id &&
				(event.event_type === 'attempt_failed' || event.event_type === 'authentication_required')) continue;
			items.push({
				kind: 'activity',
				key: `activity:${event.id}`,
				timestamp: event.created_at,
				timestampMs: transcriptTimestamp(event.created_at),
				event,
				sequence: event.id,
			});
		}
		if (latestErrorAttempt && latestError) {
			const failureTimestamp = latestErrorAttempt.completed_at ?? latestErrorAttempt.started_at ?? latestErrorAttempt.created_at;
			items.push({
				kind: 'failure', key: `failure:${latestErrorAttempt.id}`, attempt: latestErrorAttempt,
				timestamp: failureTimestamp,
				timestampMs: transcriptTimestamp(failureTimestamp),
				sequence: 0,
			});
		}

		return items.sort(compareTranscriptItems);
	});
	let pendingElicitations = $derived((() => {
		const resolved = new Set(activityEvents
			.filter(event => event.event_type === 'elicitation_resolved')
			.map(event => String(event.payload?.elicitationId ?? ''))
			.filter(Boolean));
		const liveAttempts = new Set(attempts
			.filter(attempt => !['completed', 'failed', 'cancelled', 'interrupted'].includes(attempt.status))
			.map(attempt => attempt.id));
		return activityEvents
			.filter(event => event.event_type === 'elicitation_pending')
			.filter(event => {
				const id = String(event.payload?.elicitationId ?? '');
				return id && !resolved.has(id) && !locallyResolvedElicitations[id]
					&& (!event.attempt_id || liveAttempts.has(event.attempt_id));
			})
			.map(parsePendingElicitation)
			.filter((item): item is PendingElicitation => item !== null);
	})());
	let pendingElicitation = $derived(pendingElicitations.at(-1) ?? null);
	let composerBlockedByElicitation = $derived(
		pendingElicitation?.kind === 'form' || pendingElicitation?.kind === 'tool_install' || pendingElicitation?.kind === 'url'
	);
	let runningAttempt = $derived(
		attempts.find(attempt => ['preparing', 'running', 'waiting_for_input', 'review'].includes(attempt.status)) ?? null
	);
	let workingAttempt = $derived(
		attempts.find(attempt => attempt.status === 'preparing' || attempt.status === 'running') ?? null
	);
	let queuedAttempt = $derived(attempts.find(attempt => attempt.status === 'queued') ?? null);
	let activeAttempt = $derived(runningAttempt ?? queuedAttempt);
	let usageAttempt = $derived(activeAttempt ?? attempts[0] ?? null);
	let contextUsage = $derived(contextUsageFor(usageAttempt, activityEvents));
	let latestResultAttempt = $derived(attempts[0]?.status === 'completed' ? attempts[0] : undefined);
	let latestAttemptResult = $derived(latestResultAttempt?.result ?? null);
	let latestResult = $derived(
		latestAttemptResult && !assistantMessageIndex.exactContents.has(latestAttemptResult)
			? latestAttemptResult
			: null
	);
	let authenticationRequired = $derived(Boolean(latestErrorAttempt && (
		activityEvents.some(event => event.attempt_id === latestErrorAttempt.id && event.event_type === 'authentication_required')
		|| latestErrorAttempt.error_message?.startsWith('backend error: ACP turn failed: Authentication required')
	)));
	$effect(() => subscribeTaskErrorDismissal(taskId, (attemptIds) => dismissedAttemptIds = attemptIds));
	let defaultThreadId = $derived(task?.default_thread_id ?? task?.id ?? null);
	let activeThread = $derived(
		threads.find((thread) => thread.id === activeThreadId)
		?? threads.find((thread) => thread.id === defaultThreadId)
		?? threads[0]
		?? null
	);
	let activeAgentId = $derived(activeThread?.agent_id ?? task?.agent_id ?? null);
	function scopedThreadId(): string | undefined {
		const selected = activeThreadId ?? activeThread?.id ?? null;
		const fallbackDefault = defaultThreadId ?? taskId;
		if (!selected || selected === fallbackDefault) return undefined;
		return selected;
	}
	function activityThreadId(): string {
		return activeThreadId ?? activeThread?.id ?? defaultThreadId ?? taskId;
	}
	let activeThreadForkSource = $derived.by(() => {
		const sourceId = activeThread?.fork_source_thread_id?.trim() ?? '';
		if (!sourceId) return null;
		const source = threads.find((thread) => thread.id === sourceId);
		return { id: sourceId, title: source?.title ?? sourceId };
	});
	let activeThreadHandoffSource = $derived.by(() => {
		const ctx = activeThread?.context;
		if (!ctx || typeof ctx !== 'object') return null;
		const record = ctx as Record<string, unknown>;
		const sourceId = typeof record.handoff_from_thread_id === 'string' ? record.handoff_from_thread_id.trim() : '';
		if (!sourceId) return null;
		const titleFromCtx = typeof record.handoff_from_thread_title === 'string' ? record.handoff_from_thread_title.trim() : '';
		const source = threads.find((thread) => thread.id === sourceId);
		return { id: sourceId, title: source?.title ?? (titleFromCtx || sourceId) };
	});
	let activeThreadHasAssistantReply = $derived(
		messages.some((message) => message.role === 'assistant' && message.content.trim().length > 0)
	);
	let platformManaged = $derived(task?.provenance === 'xpress_ai_connect');
	const FORKABLE_ATTEMPT_STATUSES = new Set(['completed', 'interrupted', 'running', 'waiting_for_input', 'review']);
	let canForkSession = $derived(Boolean(
		task && !platformManaged && activeAgentId
		&& attempts.some((attempt) =>
			attempt.session_id === activeAgentId
			&& Boolean(attempt.native_session_id?.trim())
			&& FORKABLE_ATTEMPT_STATUSES.has(attempt.status)
		)
	));
	let forkSourceTask = $derived.by(() => {
		const context = task?.context;
		if (!context || typeof context !== 'object') return null;
		const record = context as Record<string, unknown>;
		const id = typeof record.fork_source_task_id === 'string' ? record.fork_source_task_id.trim() : '';
		if (!id) return null;
		const title = typeof record.fork_source_task_title === 'string' && record.fork_source_task_title.trim()
			? record.fork_source_task_title.trim()
			: id;
		return { id, title };
	});
	let blockingDelegates = $derived(delegatedWork.filter(item => item.blocks_parent));
	let failedDelegates = $derived(blockingDelegates.filter(item => ['blocked', 'failed', 'cancelled', 'interrupted', 'waiting_for_input'].includes(item.activity_status)));
	let waitingForDelegation = $derived(
		blockingDelegates.length > 0 && !runningAttempt && !pendingElicitation
		&& ['pending', 'in_progress'].includes(task?.status ?? '')
		&& !['awaiting_review', 'awaiting_parent_review', 'waiting_for_dependencies', 'backlog', 'scheduled', 'queued'].includes(task?.activity_status ?? '')
	);
	let taskActivityStatus = $derived(waitingForDelegation ? (failedDelegates.length ? 'blocked' : 'waiting_for_subtasks') : task?.activity_status ?? task?.status ?? '');
	function delegatedAgentName(item: DelegatedWork): string {
		const agent = agentList.find(agent => agent.id === item.agent_id);
		return agent?.title || agent?.name || item.agent_id || 'an assigned Agent';
	}
	let messagePlaceholder = $derived(
		!activeAgentId
			? 'Assign an agent to chat about this task'
			: composerBlockedByElicitation
				? pendingElicitation?.kind === 'tool_install'
					? 'Choose whether to install the suggested tool above...'
					: 'Answer the agent’s question above...'
			: pendingElicitation?.kind === 'unsupported'
				? 'Reply to continue with different guidance...'
			: (activeThread?.status ?? task?.status) === 'waiting_for_input'
				? 'Reply to the worker...'
				: ['completed', 'blocked', 'cancelled'].includes(activeThread?.status ?? task?.status ?? '')
					? 'Ask a follow-up or request a correction...'
					: activeThread && activeThread.id !== defaultThreadId
						? `Message ${activeThread.title} (${sessionLabel(activeAgentId)})...`
						: 'Send additional context...'
	);
	let slashCommandQuery = $derived((() => {
		if (!messageInput.startsWith('/')) return null;
		const commandText = messageInput.slice(1);
		if (/\s/.test(commandText)) return null;
		return commandText.toLowerCase();
	})());
	let filteredCommands = $derived(
		slashCommandQuery === null
			? []
			: availableCommands.filter((command) => command.name.toLowerCase().includes(slashCommandQuery!))
	);
	let slashMenuOpen = $derived(
		messageInputFocused && !messageSending && !slashMenuDismissed && slashCommandQuery !== null && availableCommands.length > 0
	);
	let modelOption = $derived(configOptions.find(isModelOption) ?? null);
	let modelControlsPending = $derived(controlSnapshot?.model_pending ?? false);
	let reasoningOption = $derived(modelControlsPending ? null : configOptions.find(isReasoningOption) ?? null);
	let modelConfigOptions = $derived(modelControlsPending ? [] : configOptions.filter(isAdditionalModelOption));
	let filteredModels = $derived(modelOption ? selectChoices(modelOption).filter((choice) =>
		`${choice.name} ${choice.value} ${choice.description ?? ''}`.toLowerCase().includes(modelSearch.toLowerCase())
	) : []);
	// selectedConfig is presentation only. Chat messages never echo this map.
	let otherConfigOptions = $derived(
		configOptions.filter((option) => !isModelOption(option) && !isReasoningOption(option) && !isAdditionalModelOption(option))
	);

	function transcriptTimestamp(value: string): number {
		return serverTimestampMs(value) ?? 0;
	}

	function transcriptRank(item: TranscriptItem): number {
		if (item.kind !== 'message') return 1;
		return item.role === 'user' ? 0 : 2;
	}

	function compareTranscriptItems(left: TranscriptItem, right: TranscriptItem): number {
		return left.timestampMs - right.timestampMs
			|| transcriptRank(left) - transcriptRank(right)
			|| left.sequence - right.sequence;
	}

	function toolCallKey(event: SessionEvent): string | null {
		const toolCallId = event.payload?.toolCallId;
		if (typeof toolCallId !== 'string' || !toolCallId) return null;
		return `${event.attempt_id ?? ''}:${toolCallId}`;
	}

	function mergeToolContent(original: unknown, update: unknown): unknown {
		if (!Array.isArray(update)) return original;
		if (!Array.isArray(original)) return update;
		const updatedDiffPaths = new Set(update.flatMap(item =>
			typeof item === 'object' && item !== null && 'type' in item && item.type === 'diff' && 'path' in item && typeof item.path === 'string'
				? [item.path]
				: []
		));
		const retainedDiffs = original.filter(item =>
			typeof item === 'object' && item !== null && 'type' in item && item.type === 'diff'
				&& (!('path' in item) || typeof item.path !== 'string' || !updatedDiffPaths.has(item.path))
		);
		return [...retainedDiffs, ...update];
	}

	/** Collapse the append-only ACP start/update pair into one visible tool row. */
	function collapseToolActivity(events: SessionEvent[]): SessionEvent[] {
		const collapsed: SessionEvent[] = [];
		const toolIndexes = new Map<string, number>();
		for (const event of events) {
			const key = toolCallKey(event);
			if (event.event_type === 'tool_call') {
				collapsed.push({ ...event, payload: { ...event.payload } });
				if (key) toolIndexes.set(key, collapsed.length - 1);
				continue;
			}
			if (event.event_type !== 'tool_call_update') {
				collapsed.push(event);
				continue;
			}

			const existingIndex = key ? toolIndexes.get(key) : undefined;
			if (existingIndex !== undefined) {
				const existing = collapsed[existingIndex];
				const content = mergeToolContent(existing.payload.content, event.payload.content);
				const summary = event.summary.replace(/^Completed\s+/, '') || existing.summary;
				collapsed[existingIndex] = {
					...existing,
					summary,
					payload: {
						...existing.payload,
						...event.payload,
						sessionUpdate: 'tool_call',
						updatedAt: event.created_at,
						...(content === undefined ? {} : { content }),
					},
				};
				continue;
			}

			// A paged response can contain the update while its start event is on
			// an earlier page. Keep one useful row until that page is loaded.
			const title = typeof event.payload?.title === 'string'
				? event.payload.title
				: event.summary.replace(/^Completed\s+/, '');
			collapsed.push({
				...event,
				event_type: 'tool_call',
				summary: title,
				payload: { ...event.payload, title, sessionUpdate: 'tool_call', updatedAt: event.created_at },
			});
			if (key) toolIndexes.set(key, collapsed.length - 1);
		}
		return collapsed;
	}

	function contextUsageFor(attempt: WorkAttempt | null, events: SessionEvent[]): ContextUsage | null {
		if (!attempt) return null;
		let used = attempt.context_used;
		let size = attempt.context_size;
		if (typeof used !== 'number' || !Number.isFinite(used) || typeof size !== 'number' || !Number.isFinite(size)) {
			let legacyUsage: SessionEvent | undefined;
			for (let idx = events.length - 1; idx >= 0; idx -= 1) {
				const candidate = events[idx];
				if (candidate.event_type === 'usage' && candidate.attempt_id === attempt.id) {
					legacyUsage = candidate;
					break;
				}
			}
			used = typeof legacyUsage?.payload.used === 'number' ? legacyUsage.payload.used : null;
			size = typeof legacyUsage?.payload.size === 'number' ? legacyUsage.payload.size : null;
		}
		if (used === null || size === null || used < 0 || size <= 0) return null;
		return {
			used,
			size,
			percent: Math.min(100, Math.max(0, (used / size) * 100)),
		};
	}

	function formatTokens(value: number): string {
		return new Intl.NumberFormat('en-US').format(value);
	}

	function selectedValue(option: AcpConfigOption): string | boolean {
		return selectedConfig[option.id] ?? option.currentValue;
	}

	function selectedChoiceName(option: AcpConfigOption): string {
		const value = String(selectedValue(option));
		return selectChoices(option).find((choice) => choice.value === value)?.name ?? value;
	}

	function applySnapshot(snapshot: TaskControlSnapshot) {
		if (snapshot.context && snapshot.context.agent_id !== activeAgentId) return;
		controlSnapshot = snapshot;
		const options = validConfigOptions(snapshot.config_options);
		const mode = legacyModeOption(snapshot.modes);
		if (mode && !options.some((option) => option.category === 'mode' || option.id === 'mode')
			&& !duplicatesReasoningMode(mode, options)) options.unshift(mode);
		configOptions = options;
		selectedConfig = reconcileConfig(options, snapshot.pending);
		configNotice = snapshot.notice;
	}

	async function toggleModelMenu() {
		modelMenuOpen = !modelMenuOpen;
		if (!modelMenuOpen || !task || configUpdating) return;
		modelSearch = '';
		configNotice = '';
		++configRequestVersion;
		await refreshModelMenu(true);
	}

	async function refreshModelMenu(showErrors = false, rethrowTransient = false) {
		if (!activeAgentId || disposed) return;
		if (configUpdating) {
			configRefreshPendingAfterUpdate = true;
			return;
		}
		while (configRefreshPromise) {
			const inflight = configRefreshPromise;
			try {
				await inflight;
			} catch {
				// Run a fresh config snapshot below regardless of the prior caller's outcome.
			}
			if (!activeAgentId || configUpdating || disposed) {
				if (configUpdating) configRefreshPendingAfterUpdate = true;
				return;
			}
		}
		let run: Promise<void>;
		run = runRefreshModelMenuOnce(showErrors, rethrowTransient).finally(() => {
			if (configRefreshPromise === run) configRefreshPromise = null;
		});
		configRefreshPromise = run;
		await run;
	}

	async function runRefreshModelMenuOnce(showErrors: boolean, rethrowTransient: boolean) {
		const agentId = activeAgentId;
		if (!task || !agentId) return;
		const version = configRequestVersion;
		configRefreshVersion = version;
		const id = task.id;
		const threadParam = scopedThreadId();
		try {
			const controls = await tasks.config(id, threadParam);
			if (version === configRequestVersion && task?.id === id && scopedThreadId() === threadParam) {
				applySnapshot(controls);
			}
		} catch (e) {
			if (showErrors && version === configRequestVersion && task?.id === id && scopedThreadId() === threadParam) {
				configNotice = e instanceof Error ? e.message : String(e);
			}
			if (rethrowTransient && isTransientRefreshError(e)) {
				throw e;
			}
		} finally {
			if (configRefreshVersion === version) configRefreshVersion = null;
		}
	}

	async function setConfigOption(option: AcpConfigOption | null, value: string | boolean) {
		if (!task || configUpdating || !controlSnapshot?.context) return;
		const id = task.id;
		const threadParam = scopedThreadId();
		const version = ++configRequestVersion;
		configNotice = '';
		configUpdating = true;
		let conflict = false;
		let failure = '';
		try {
			const controls = await tasks.setConfig(id, option?.id ?? null, value, controlSnapshot.context, controlSnapshot.revision, threadParam);
			if (version !== configRequestVersion || task?.id !== id || scopedThreadId() !== threadParam) return;
			applySnapshot(controls);
		} catch (e) {
			if (version !== configRequestVersion || task?.id !== id || scopedThreadId() !== threadParam) return;
			conflict = e instanceof ApiError && e.status === 409;
			failure = e instanceof Error ? e.message : String(e);
		} finally {
			if (version === configRequestVersion) configUpdating = false;
		}
		if (version !== configRequestVersion || task?.id !== id || scopedThreadId() !== threadParam) return;
		const pendingRefresh = configRefreshPendingAfterUpdate;
		configRefreshPendingAfterUpdate = false;
		if (conflict || pendingRefresh) await refreshModelMenu();
		if (failure) configNotice = failure;
	}

	function isRecord(value: unknown): value is Record<string, unknown> {
		return typeof value === 'object' && value !== null && !Array.isArray(value);
	}

	function isElicitationOption(value: unknown): value is ElicitationOption {
		return isRecord(value)
			&& typeof value.const === 'string'
			&& typeof value.title === 'string'
			&& (value.description === undefined || typeof value.description === 'string');
	}

	function isElicitationOptionList(value: unknown): value is ElicitationOption[] {
		return Array.isArray(value) && value.length > 0 && value.every(isElicitationOption);
	}

	function isElicitationEnum(value: unknown): value is string[] {
		return Array.isArray(value) && value.length > 0 && value.every(item => typeof item === 'string');
	}

	function isSupportedElicitationProperty(property: ElicitationProperty): boolean {
		if (property.type === 'string') {
			if (property.oneOf !== undefined) return isElicitationOptionList(property.oneOf);
			if (property.enum !== undefined) return isElicitationEnum(property.enum);
			return true;
		}
		if (['number', 'integer', 'boolean'].includes(property.type ?? '')) return true;
		if (property.type !== 'array' || !isRecord(property.items)) return false;
		if (property.items.anyOf !== undefined) return isElicitationOptionList(property.items.anyOf);
		if (property.items.enum !== undefined) return isElicitationEnum(property.items.enum);
		return false;
	}

	function parseToolInstallElicitation(
		event: SessionEvent,
		id: string,
		message: string,
		properties: Record<string, unknown> | null,
	): PendingToolInstallElicitation | null {
		const meta = isRecord(event.payload._meta) ? event.payload._meta : null;
		const toolType = meta?.tool_type;
		const toolId = meta?.tool_id;
		const toolName = meta?.tool_name;
		if (
			event.payload.mode !== 'form'
			|| !properties
			|| Object.keys(properties).length !== 0
			|| meta?.codex_approval_kind !== 'tool_suggestion'
			|| meta?.suggest_type !== 'install'
			|| (toolType !== 'plugin' && toolType !== 'connector')
			|| typeof toolId !== 'string'
			|| !toolId.trim()
			|| typeof toolName !== 'string'
			|| !toolName.trim()
		) return null;

		return {
			kind: 'tool_install',
			id,
			eventId: event.id,
			attemptId: event.attempt_id,
			message,
			toolId: toolId.trim(),
			toolName: toolName.trim(),
			toolType,
		};
	}

	function parsePendingElicitation(event: SessionEvent): PendingElicitation | null {
		const id = typeof event.payload.elicitationId === 'string' ? event.payload.elicitationId : null;
		const message = typeof event.payload.message === 'string' ? event.payload.message : 'The agent needs your input.';
		const schema = isRecord(event.payload.requestedSchema) ? event.payload.requestedSchema : null;
		const properties = schema && isRecord(schema.properties) ? schema.properties : null;
		if (!id) return null;
		const fallback: PendingUnsupportedElicitation = {
			kind: 'unsupported', id, eventId: event.id, attemptId: event.attempt_id, message,
		};
		const toolInstall = parseToolInstallElicitation(event, id, message, properties);
		if (toolInstall) return toolInstall;
		if (event.payload.mode === 'url' && typeof event.payload.url === 'string') {
			try {
				const url = new URL(event.payload.url);
				if (url.protocol === 'https:' || url.protocol === 'http:') return { kind: 'url', id, eventId: event.id, attemptId: event.attempt_id, message, url: url.href };
			} catch { /* Unsupported URLs use the existing decline/cancel flow. */ }
			return fallback;
		}
		if (event.payload.mode !== 'form' || !properties) return fallback;

		const rawEntries = Object.entries(properties);
		if (rawEntries.length === 0 || !rawEntries.every(([, property]) => isRecord(property))) return fallback;
		const entries = rawEntries as [string, Record<string, unknown>][];
		const propertyMap = Object.fromEntries(entries) as Record<string, ElicitationProperty>;
		if (entries.some(([key, property]) => {
			const typedProperty = property as ElicitationProperty;
			const pairedCustomField = key.endsWith('_custom') && propertyMap[key.slice(0, -'_custom'.length)];
			return pairedCustomField ? typedProperty.type !== 'string' : !isSupportedElicitationProperty(typedProperty);
		})) return fallback;
		const mainEntries = entries.filter(([key]) => {
			if (!key.endsWith('_custom')) return true;
			return !propertyMap[key.slice(0, -'_custom'.length)];
		});
		const fields = mainEntries.map(([key, property], index): ElicitationField => {
			const typedProperty = property as ElicitationProperty;
			const customKey = propertyMap[`${key}_custom`] ? `${key}_custom` : null;
			const question = typeof typedProperty.description === 'string' && typedProperty.description.trim()
				? typedProperty.description
				: mainEntries.length === 1 ? message : typedProperty.title || `Question ${index + 1}`;
			return {
				key,
				question,
				property: typedProperty,
				customKey,
				customProperty: customKey ? propertyMap[customKey] : null,
			};
		});
		if (fields.length === 0) return fallback;
		return { kind: 'form', id, eventId: event.id, attemptId: event.attempt_id, message, fields };
	}

	function optionsFor(field: ElicitationField): { value: unknown; title: string; description?: string }[] {
		const titled = field.property.type === 'array'
			? field.property.items?.anyOf
			: field.property.oneOf;
		if (Array.isArray(titled)) {
			return titled.map(option => ({
				value: option.const,
				title: option.title || String(option.const ?? ''),
				description: option.description,
			}));
		}
		const values = field.property.type === 'array'
			? field.property.items?.enum
			: field.property.enum;
		return Array.isArray(values)
			? values.map(value => ({ value, title: String(value) }))
			: [];
	}

	function answersFor(elicitationId: string): Record<string, unknown> {
		return elicitationAnswers[elicitationId] ?? {};
	}

	function setElicitationAnswer(elicitationId: string, key: string, value: unknown) {
		elicitationAnswers = {
			...elicitationAnswers,
			[elicitationId]: { ...answersFor(elicitationId), [key]: value },
		};
	}

	function optionSelected(elicitationId: string, field: ElicitationField, value: unknown): boolean {
		const selected = answersFor(elicitationId)[field.key];
		return field.property.type === 'array'
			? Array.isArray(selected) && selected.some(item => Object.is(item, value))
			: Object.is(selected, value);
	}

	function toggleElicitationOption(elicitationId: string, field: ElicitationField, value: unknown) {
		if (field.property.type !== 'array') {
			setElicitationAnswer(elicitationId, field.key, value);
			return;
		}
		const current = answersFor(elicitationId)[field.key];
		const selected = Array.isArray(current) ? current : [];
		setElicitationAnswer(elicitationId, field.key,
			selected.some(item => Object.is(item, value))
				? selected.filter(item => !Object.is(item, value))
				: [...selected, value]);
	}

	function displayElicitationAnswer(elicitation: PendingFormElicitation, field: ElicitationField): string {
		const answers = answersFor(elicitation.id);
		const custom = field.customKey ? answers[field.customKey] : undefined;
		if (typeof custom === 'string' && custom.trim()) return custom.trim();
		const value = answers[field.key];
		if (Array.isArray(value)) return value.map(String).join(', ');
		if (value === undefined || value === null || value === '') return 'Skipped';
		return String(value);
	}

	function elicitationResponseMessage(elicitation: PendingFormElicitation): string {
		return elicitation.fields
			.map(field => `${field.question}\n${displayElicitationAnswer(elicitation, field)}`)
			.join('\n\n');
	}

	function toolInstallResponseMessage(elicitation: PendingToolInstallElicitation): string {
		return `Approved installing the ${elicitation.toolName} ${elicitation.toolType}.`;
	}

	async function respondToElicitation(elicitation: PendingElicitation, action: 'accept' | 'decline' | 'cancel') {
		if (!task || elicitationSending || (action === 'accept' && elicitation.kind === 'unsupported')) return;
		elicitationSending = true;
		try {
			await tasks.respondToElicitation(task.id, elicitation.id, {
				action,
				...(action === 'accept' && elicitation.kind === 'form' ? {
					content: answersFor(elicitation.id),
					message: elicitationResponseMessage(elicitation),
				} : action === 'accept' && elicitation.kind === 'tool_install' ? {
					content: {},
					message: toolInstallResponseMessage(elicitation),
				} : {}),
			});
			locallyResolvedElicitations = { ...locallyResolvedElicitations, [elicitation.id]: true };
			await poll();
		} catch (e) {
			void showMessage(String(e));
		} finally {
			elicitationSending = false;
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

	function legacyModeOption(value: unknown): AcpConfigOption | null {
		if (typeof value !== 'object' || value === null) return null;
		const modes = value as unknown as AcpModeState;
		if (typeof modes.currentModeId !== 'string' || !Array.isArray(modes.availableModes)) return null;
		return {
			id: 'mode', name: 'Mode', category: 'mode', type: 'select', currentValue: modes.currentModeId,
			options: modes.availableModes.map((mode) => ({ value: mode.id, name: mode.name, description: mode.description }))
		};
	}

	function resetHarnessControls(agentId: string | null) {
		const controlsScope = `${taskId}:${agentId ?? ''}`;
		if (controlsInitializedFor === controlsScope) return;
		// Invalidate in-flight reads/writes even when only the assignment, not
		// the task ID, changed. An unadvertised agent starts with no controls.
		++configRequestVersion;
		controlSnapshot = null;
		configRefreshVersion = null;
		configRefreshPromise = null;
		configRefreshPendingAfterUpdate = false;
		controlsInitializedFor = controlsScope;
		workspaceGitRequest?.abort();
		workspaceGitRequest = null;
		clearTimeout(trailingGitRefresh);
		trailingGitRefresh = undefined;
		workspaceGit = null;
		taskDirectories = null;
		workspaceGitError = '';
		lastWorkspaceGitRefresh = 0;
		lastCommandsEventId = 0;
		sessionEvents = [];
		configOptions = [];
		selectedConfig = {};
		availableCommands = [];
		configNotice = '';
		configUpdating = false;
		modelMenuOpen = false;
		modelSearch = '';
	}

	function refreshHarnessControls(events: SessionEvent[], agentId: string) {
		resetHarnessControls(agentId);
		// Activity is not a second catalog. Only the task snapshot supplies controls.

		let commandsEvent: SessionEvent | undefined;
		for (let idx = events.length - 1; idx >= 0; idx -= 1) {
			if (events[idx].event_type === 'available_commands') {
				commandsEvent = events[idx];
				break;
			}
		}
		const commands = commandsEvent?.payload.available_commands;
		availableCommands = Array.isArray(commands)
			? commands.filter((command): command is AcpCommand => typeof command === 'object' && command !== null && typeof (command as Record<string, unknown>).name === 'string' && typeof (command as Record<string, unknown>).description === 'string')
			: [];
	}

	function chooseCommand(command: AcpCommand) {
		messageInput = `${command.name.startsWith('/') ? command.name : `/${command.name}`} `;
		slashMenuDismissed = false;
		selectedCommandIndex = 0;
		setTimeout(() => composerInput?.focus(), 0);
	}

	function handleSelectionAction(action: string, selection: string) {
		const prompts: Record<string, string> = {
			Explain: 'Explain this passage',
			Improve: 'Improve this passage',
			Shorten: 'Shorten this passage',
			Tone: 'Adjust the tone of this passage',
			Grammar: 'Correct the grammar in this passage',
		};
		const selectionPrompt = `${prompts[action] ?? action}:\n\n> ${selection.replaceAll('\n', '\n> ')}`;
		messageInput = messageInput.trim() ? `${messageInput.trimEnd()}\n\n${selectionPrompt}` : selectionPrompt;
		setTimeout(() => composerInput?.focus(), 0);
	}

	function handleComposerPointerDown(event: PointerEvent) {
		if (modelMenuOpen && composerEl && !composerEl.contains(event.target as Node)) {
			modelMenuOpen = false;
		}
	}

	function updateDetailsSidebarVisibility() {
		detailsSidebarFits = (taskViewEl?.clientWidth ?? 0) >= MIN_DETAILS_WIDTH;
	}

	function toggleDetailsSidebar() {
		if (detailsSidebarFits) {
			detailsCollapsed = !detailsCollapsed;
			try { localStorage.setItem(detailsPreferenceKey, String(detailsCollapsed)); } catch { /* Storage may be unavailable. */ }
		} else {
			detailsSheetOpen = true;
		}
	}

	function openSettings(event: MouseEvent) {
		const button = event.currentTarget as HTMLButtonElement;
		const bounds = button.getBoundingClientRect();
		settingsMenu = settingsMenu ? null : { x: bounds.right - 208, y: bounds.bottom + 6 };
	}

	function chooseSetting(action: string) {
		settingsMenu = null;
		if (action === 'edit') startEditing();
		else if (action === 'fork') openForkDialog();
		else void openPlanning();
	}

	$effect(() => {
		if (editing && editDialog && !editDialog.open) editDialog.showModal();
	});
	$effect(() => {
		if (forkDialogOpen && forkDialog && !forkDialog.open) {
			forkDialog.showModal();
			forkPromptEl?.focus();
		}
	});
	$effect(() => {
		if (newThreadDialogOpen && newThreadDialog && !newThreadDialog.open) {
			newThreadDialog.showModal();
			newThreadPromptEl?.focus();
		}
	});
	$effect(() => {
		if (pipelineDialogOpen && pipelineDialog && !pipelineDialog.open) {
			pipelineDialog.showModal();
		}
	});
	$effect(() => {
		if (detailsSheetOpen && detailsDialog && !detailsDialog.open) detailsDialog.showModal();
	});

	$effect(() => {
		compact;
		taskViewEl;
		updateDetailsSidebarVisibility();
	});

	function isTaskOrDelegatesActive(): boolean {
		return Boolean(
			task && (
				['in_progress', 'pending', 'waiting_for_input'].includes(task.status)
				|| threads.some((thread) => ['queued', 'in_progress', 'waiting_for_input'].includes(thread.status))
				|| delegatedWork.some((item) => !['completed', 'cancelled'].includes(item.status))
			)
		);
	}

	function hasPendingControls(): boolean {
		return Boolean(controlSnapshot && Object.keys(controlSnapshot.pending ?? {}).length > 0);
	}

	function incrementalMessagePivot(existing: TaskMessage[]): number | undefined {
		if (existing.length < 2) return undefined;
		let earliestMutableIdx = existing.length - 1;
		for (let idx = existing.length - 1; idx >= 0; idx -= 1) {
			if (existing[idx].role === 'assistant') {
				earliestMutableIdx = idx;
				break;
			}
		}
		return earliestMutableIdx > 0 ? existing[earliestMutableIdx - 1].id : undefined;
	}

	function messagesEqual(left: TaskMessage, right: TaskMessage | undefined): boolean {
		if (left === right) return true;
		if (!right) return false;
		return (
			left.id === right.id
			&& left.role === right.role
			&& left.content === right.content
			&& left.agent_id === right.agent_id
			&& (left.attachments?.length ?? 0) === (right.attachments?.length ?? 0)
			&& JSON.stringify(left.visualizations ?? []) === JSON.stringify(right.visualizations ?? [])
		);
	}

	function mergeTaskMessages(
		existing: TaskMessage[],
		incoming: TaskMessage[],
		afterMessageId: number | undefined,
	): { merged: TaskMessage[]; changed: boolean; shouldScroll: boolean } {
		const isFullSnapshot =
			afterMessageId === undefined
			|| existing.length === 0
			|| incoming.some((msg) => msg.id <= afterMessageId);
		const merged = isFullSnapshot
			? incoming
			: [
				...existing.filter((msg) => msg.id <= afterMessageId),
				...[...incoming].sort((a, b) => a.id - b.id),
			];
		const changed =
			merged.length !== existing.length
			|| merged.some((msg, idx) => !messagesEqual(msg, existing[idx]));
		if (!changed) {
			return { merged: existing, changed: false, shouldScroll: false };
		}
		const prevLast = existing.at(-1);
		const nextLast = merged.at(-1);
		const shouldScroll =
			merged.length > existing.length
			|| Boolean(prevLast && nextLast && prevLast.id === nextLast.id && nextLast.content.length > prevLast.content.length);
		return { merged, changed: true, shouldScroll };
	}

	async function ensureAllTasksLoaded() {
		if (allTasksLoaded || allTasksLoading || disposed) return;
		allTasksLoading = true;
		try {
			const all = await tasks.list();
			if (!disposed) {
				allTasks = all.tasks;
				allTasksLoaded = true;
			}
		} catch {
			if (!disposed) allTasks = [];
		} finally {
			allTasksLoading = false;
		}
	}

	function clearTerminalRecheckTimer() {
		if (terminalRecheckTimer !== null) {
			clearTimeout(terminalRecheckTimer);
			terminalRecheckTimer = null;
		}
	}

	function scheduleTerminalRecheck(delayMs: number) {
		terminalRecheckPending = true;
		if (terminalRecheckTimer !== null) return;
		terminalRecheckTimer = setTimeout(() => {
			terminalRecheckTimer = null;
			if (disposed || !terminalRecheckPending) return;
			if (document.hidden || !paneActive()) return;
			terminalRecheckPending = false;
			void poll(false, new Set<UiDomain>(['tasks']));
		}, Math.max(50, delayMs));
	}

	function canDeferTerminalChecks(): boolean {
		return Boolean(
			!isTaskOrDelegatesActive()
			&& task !== null
			&& ['completed', 'cancelled'].includes(task.status)
			&& !latestError
		);
	}

	let lastObservedRoute: string | undefined = undefined;

	function requestedThreadFromRoute(id: string): string | null {
		if (route !== undefined) {
			const queryIndex = route.indexOf('?');
			if (queryIndex !== -1) {
				const param = new URLSearchParams(route.slice(queryIndex + 1)).get('thread')?.trim();
				if (param) return param;
			}
			return null;
		}
		if (typeof window !== 'undefined' && window.location.pathname === `/tasks/${id}`) {
			return new URLSearchParams(window.location.search).get('thread')?.trim() || null;
		}
		return null;
	}

	$effect(() => {
		const currentRoute = route;
		const currentTask = task;
		if (currentRoute === undefined || !currentTask || initialLoad) return;
		if (currentRoute === lastObservedRoute) return;
		lastObservedRoute = currentRoute;
		const defaultId = currentTask.default_thread_id ?? currentTask.id;
		const requested = requestedThreadFromRoute(currentTask.id);
		const targetThreadId = requested ?? defaultId;
		const currentActive = activeThreadId ?? defaultId;
		if (targetThreadId === currentActive) return;
		if (threads.some((thread) => thread.id === targetThreadId)) {
			void selectThread(targetThreadId);
		} else {
			void load(requested);
		}
	});

	onMount(() => {
		try { detailsCollapsed = localStorage.getItem(detailsPreferenceKey) === 'true'; } catch { /* Use the default when storage is unavailable. */ }
		document.addEventListener('pointerdown', handleComposerPointerDown);
		taskViewResizeObserver = new ResizeObserver(updateDetailsSidebarVisibility);
		if (taskViewEl) taskViewResizeObserver.observe(taskViewEl);
		updateDetailsSidebarVisibility();
		const urlThread = requestedThreadFromRoute(taskId);
		if (urlThread) activeThreadId = urlThread;
		const initialDraftScope = messageDraftScope();
		messageInput = loadComposerDraft(initialDraftScope);
		loadedDraftScope = initialDraftScope;
		messageDraftReady = true;

		const initialLoadPromise = load().finally(() => {
			if (pollPromise === initialLoadPromise) pollPromise = null;
			if (!disposed) loading = false;
		});
		pollPromise = initialLoadPromise;

		unsubscribeVisibility = subscribeLiveUpdatesVisibility(() => {
			if (disposed || !terminalRecheckPending || document.hidden || !paneActive()) return;
			clearTerminalRecheckTimer();
			terminalRecheckPending = false;
			void poll(false, new Set<UiDomain>(['tasks']));
		});

		unsubscribeLiveUpdates = subscribeLiveUpdates(
			['tasks', 'sessions', 'agents'],
			async (_revisions, ctx) => {
				if (ctx.source === 'fallback') {
					await initialLoadPromise.catch(() => {});
					if (disposed) return;
					if (isTaskOrDelegatesActive()) {
						await poll(true, ctx.changedDomains);
					}
					if (modelMenuOpen || hasPendingControls() || isTaskOrDelegatesActive()) {
						await refreshModelMenu(false, true);
					}
					return;
				}
				const activeTask = isTaskOrDelegatesActive();
				// Truly terminal tasks (completed/cancelled with no error banner) skip pure
				// session/agent churn, and in Canvas (compact) mode coalesce repeated task ticks
				// behind a trailing cooldown check so wake-ups/reopens are never dropped.
				if (canDeferTerminalChecks() && !modelMenuOpen && !hasPendingControls() && ctx.source !== 'resume') {
					if (!ctx.changedDomains.has('tasks')) return;
					const elapsed = Date.now() - lastTerminalCheckAt;
					if (compact && elapsed < TERMINAL_COMPACT_RECHECK_MS) {
						scheduleTerminalRecheck(TERMINAL_COMPACT_RECHECK_MS - elapsed);
						return;
					}
				}
				// Live SSE / revision push (including updates arriving during initial load or scheduled wake-ups!):
				await poll(true, ctx.source === 'resume' ? undefined : ctx.changedDomains);
				if (
					!controlSnapshot
					|| modelMenuOpen
					|| hasPendingControls()
					|| ((activeTask || isTaskOrDelegatesActive()) && (ctx.changedDomains.has('sessions') || ctx.changedDomains.has('agents')))
				) {
					await refreshModelMenu(false, true);
				}
			},
			{
				active: paneActive,
				fallbackIntervalMs: 3000,
				fallbackActive: () => isTaskOrDelegatesActive() || modelMenuOpen || hasPendingControls(),
			},
		);
	});

	onDestroy(() => {
		disposed = true;
		reportPaneRetainState(false);
		clearTerminalRecheckTimer();
		terminalRecheckPending = false;
		if (scrollTimer !== null) {
			clearTimeout(scrollTimer);
			scrollTimer = null;
		}
		workspaceGitRequest?.abort();
		clearTimeout(trailingGitRefresh);
		++configRequestVersion;
		unsubscribeLiveUpdates?.();
		unsubscribeLiveUpdates = null;
		unsubscribeVisibility?.();
		unsubscribeVisibility = null;
		taskViewResizeObserver?.disconnect();
		document.removeEventListener('pointerdown', handleComposerPointerDown);
	});

	function syncThreadUrl(nextThreadId: string | null) {
		if (!task) return;
		const defaultId = task.default_thread_id ?? task.id;
		const baseRoute = `/tasks/${task.id}`;
		const nextRoute = nextThreadId && nextThreadId !== defaultId
			? `${baseRoute}?thread=${encodeURIComponent(nextThreadId)}`
			: baseRoute;
		if (onRouteChange) {
			if (route !== nextRoute) onRouteChange(nextRoute);
			return;
		}
		if (typeof window === 'undefined') return;
		if (window.location.pathname !== baseRoute) return;
		const url = new URL(window.location.href);
		if (nextThreadId && nextThreadId !== defaultId) {
			url.searchParams.set('thread', nextThreadId);
		} else {
			url.searchParams.delete('thread');
		}
		const target = `${url.pathname}${url.search}${url.hash}`;
		const current = `${window.location.pathname}${window.location.search}${window.location.hash}`;
		if (target !== current) {
			void goto(target, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	async function loadThreadData(
		id: string,
		threadParam: string | undefined,
		activityThreadParam: string,
		agentId: string | null,
		switchVersion: number,
	) {
		const [loadedMessagesPage, activity] = await Promise.all([
			tasks.messagesPage(id, { limit: MESSAGE_PAGE_SIZE, thread_id: threadParam }),
			tasks.activity(id, { thread_id: activityThreadParam }),
		]);
		if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
		messages = loadedMessagesPage.messages;
		hasEarlierMessages = loadedMessagesPage.has_more_before;
		totalMessageCount = Math.max(loadedMessagesPage.total, loadedMessagesPage.messages.length);
		userLoadedEarlierMessages = false;
		applyAttempts(activity.attempts);
		delegatedWork = activity.delegated_work ?? [];
		queueWait = activity.queue_wait ?? null;
		activityEvents = activity.events;
		hasEarlierActivity = activity.has_more_before;
		prevMessageCount = messages.length;
		lastActivityEventId = activityEvents.at(-1)?.id ?? 0;
		oldestContiguousActivityId = activityEvents.at(0)?.id ?? null;
		resetHarnessControls(agentId);
		void refreshModelMenu(true);
		if (agentId) {
			void refreshWorkspaceGit(agentId);
			const events = await sessions.events(agentId, {
				eventType: 'available_commands',
				limit: 1,
			}).catch(() => []);
			if (disposed || task?.id !== id || switchVersion !== threadSwitchVersion) return;
			sessionEvents = events;
			lastCommandsEventId = events.at(-1)?.id ?? 0;
			refreshHarnessControls(sessionEvents, agentId);
		} else {
			sessionEvents = []; configOptions = []; availableCommands = []; workspaceGit = null;
		}
		scrollToBottom(true);
	}

	async function selectThread(threadId: string) {
		if (!task) return;
		const target = threads.find((thread) => thread.id === threadId);
		if (!target) return;
		if (activeThreadId === threadId && (messages.length > 0 || switchingThread)) return;
		const prevScope = loadedDraftScope ?? messageDraftScope();
		saveComposerDraft(prevScope, messageInput);
		activeThreadId = threadId;
		syncThreadUrl(threadId);
		const nextScope = messageDraftScope();
		messageInput = loadComposerDraft(nextScope);
		loadedDraftScope = nextScope;
		messageAttachments = [];
		messageAttachmentError = '';
		const switchVersion = ++threadSwitchVersion;
		switchingThread = true;
		messages = [];
		activityEvents = [];
		attempts = [];
		hasEarlierMessages = false;
		hasEarlierActivity = false;
		lastActivityEventId = 0;
		oldestContiguousActivityId = null;
		userLoadedEarlierMessages = false;
		userLoadedEarlierActivity = false;
		followLatest = true;
		showJumpToLatest = false;
		const id = task.id;
		const defaultId = task.default_thread_id ?? task.id;
		const threadParam = threadId !== defaultId ? threadId : undefined;
		try {
			await loadThreadData(id, threadParam, threadId, target.agent_id ?? task.agent_id, switchVersion);
		} catch (e) {
			if (!disposed && switchVersion === threadSwitchVersion) {
				error = String(e);
			}
		} finally {
			if (switchVersion === threadSwitchVersion) switchingThread = false;
		}
	}

	async function load(preferredThreadId?: string | null) {
		try {
			const id = taskId;
			lastObservedRoute = route;
			const requestedThreadFromUrl = preferredThreadId !== undefined
				? preferredThreadId
				: requestedThreadFromRoute(id);
			const desiredThreadId = preferredThreadId !== undefined
				? preferredThreadId
				: (activeThreadId ?? requestedThreadFromUrl);
			const switchVersion = ++threadSwitchVersion;
			const [loadedTask, loadedAgents, subResult] = await Promise.all([
				tasks.get(id),
				agents.list().catch(() => []),
				tasks.subtasks(id).catch(() => ({ tasks: [] as Task[] })),
			]);
			if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
			task = loadedTask;
			const loadedThreads = Array.isArray(loadedTask.threads) ? loadedTask.threads : [];
			threads = loadedThreads;
			const fallbackThreadId = loadedTask.default_thread_id ?? loadedThreads[0]?.id ?? loadedTask.id;
			const resolvedThreadId = desiredThreadId && loadedThreads.some((thread) => thread.id === desiredThreadId)
				? desiredThreadId
				: fallbackThreadId;
			activeThreadId = resolvedThreadId;
			if (requestedThreadFromUrl && resolvedThreadId !== requestedThreadFromUrl) {
				syncThreadUrl(resolvedThreadId);
			}
			const resolvedDraftScope = messageDraftScope();
			if (resolvedDraftScope !== loadedDraftScope) {
				messageInput = loadComposerDraft(resolvedDraftScope);
				loadedDraftScope = resolvedDraftScope;
			}
			agentList = loadedAgents;
			subtaskList = subResult.tasks;
			const resolvedParam = resolvedThreadId && resolvedThreadId !== (loadedTask.default_thread_id ?? loadedTask.id)
				? resolvedThreadId
				: undefined;
			const resolvedAgentId = (loadedThreads.find((thread) => thread.id === resolvedThreadId)?.agent_id) ?? loadedTask.agent_id;
			await loadThreadData(id, resolvedParam, resolvedThreadId, resolvedAgentId, switchVersion);
			if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
			if (!isTaskOrDelegatesActive()) lastTerminalCheckAt = Date.now();
			if (
				(loadedTask.depends_on?.length ?? 0) > 0
				|| (loadedTask.dependents?.length ?? 0) > 0
				|| (loadedTask.blocked_by?.length ?? 0) > 0
				|| Boolean(loadedTask.parent_task_id)
				|| editing
			) {
				void ensureAllTasksLoaded();
			}
			if (initialLoad) {
				initialLoad = false;
				scrollToBottom(true);
			}
		} catch (e) {
			error = String(e);
		}
	}

	async function retryTaskLoad() {
		if (retryingLoad) return;
		retryingLoad = true;
		loading = true;
		error = null;
		while (pollPromise) {
			const inflight = pollPromise;
			try {
				await inflight;
			} catch {
				// Proceed with explicit retry below.
			}
		}
		let retryPromise: Promise<void>;
		retryPromise = load().finally(() => {
			if (pollPromise === retryPromise) pollPromise = null;
		});
		pollPromise = retryPromise;
		try {
			await retryPromise;
		} finally {
			loading = false;
			retryingLoad = false;
		}
	}

	function dismissTaskError() {
		if (task) {
			error = null;
			return;
		}
		void goto('/tasks');
	}

	function applyAttempts(incoming: WorkAttempt[]) {
		const id = taskId;
		if (!sameSnapshot(attempts, incoming)) attempts = incoming;
		for (const attempt of incoming) {
			if (attempt.error_dismissed_at) {
				if (!dismissedAttemptIds.has(attempt.id)) rememberTaskAttemptDismissal(id, attempt.id);
			} else if (attempt.error_message && dismissedAttemptIds.has(attempt.id) && !syncingDismissals.has(attempt.id)) {
				// Carry dismissals made by older clients into durable task storage.
				syncingDismissals.add(attempt.id);
				void tasks.dismissAttemptError(id, attempt.id).then(saved => {
					if (!disposed && taskId === id) attempts = attempts.map(current => current.id === saved.id ? { ...current, error_dismissed_at: saved.error_dismissed_at } : current);
				}).catch(() => {}).finally(() => syncingDismissals.delete(attempt.id));
			}
		}
	}

	async function dismissAttemptError() {
		if (!latestErrorAttempt || dismissingAttemptError) return;
		const id = taskId;
		const attemptId = latestErrorAttempt.id;
		dismissingAttemptError = true;
		dismissalError = '';
		try {
			const saved = await tasks.dismissAttemptError(id, attemptId);
			rememberTaskAttemptDismissal(id, attemptId);
			if (disposed || taskId !== id) return;
			attempts = attempts.map(attempt => attempt.id === attemptId ? { ...attempt, error_dismissed_at: saved.error_dismissed_at } : attempt);
			requestAnimationFrame(() => messagesEl?.focus({ preventScroll: true }));
		} catch (cause) {
			if (!disposed && taskId === id) dismissalError = `Could not save dismissal: ${cause instanceof Error ? cause.message : String(cause)}`;
		} finally {
			if (!disposed && taskId === id) dismissingAttemptError = false;
		}
	}

	// Git is auxiliary metadata. A slow repository must not delay the task,
	// its saved messages, or terminal attempt state, or accumulate requests.
	async function refreshWorkspaceGit(agentId: string, force = false) {
		if (disposed) return;
		const id = taskId;
		if (!force && workspaceGitRequest) return;
		const delay = 10_000 - (Date.now() - lastWorkspaceGitRefresh);
		if (!force && delay > 0) {
			// A committed directory snapshot can be the last event during a long
			// command. Deliver that refresh even if it falls inside the cooldown.
			trailingGitRefresh ??= setTimeout(() => {
				trailingGitRefresh = undefined;
				if (!disposed && task?.id === id && activeAgentId === agentId) void refreshWorkspaceGit(agentId);
			}, delay);
			return;
		}
		clearTimeout(trailingGitRefresh);
		trailingGitRefresh = undefined;
		if (force && workspaceGitRequest) {
			workspaceGitRequest.abort();
			workspaceGitRequest = null;
		}
		const controller = new AbortController();
		workspaceGitRequest = controller;
		lastWorkspaceGitRefresh = Date.now();
		const timeout = setTimeout(() => controller.abort(), 10_000);
		try {
			const git = await workspaces.taskChanges(agentId, id, controller.signal);
			if (!disposed && workspaceGitRequest === controller && task?.id === id && activeAgentId === agentId) {
				workspaceGit = 'directories' in git ? null : git;
				taskDirectories = 'directories' in git ? git.directories : null;
				workspaceGitError = '';
			}
		} catch (err) {
			if (!disposed && workspaceGitRequest === controller && task?.id === id && activeAgentId === agentId) {
				workspaceGitError = controller.signal.aborted ? 'Git status timed out.' : (err instanceof Error ? err.message : String(err));
			}
		}
		finally {
			clearTimeout(timeout);
			if (workspaceGitRequest === controller) workspaceGitRequest = null;
		}
	}

	function sameSnapshot(left: unknown, right: unknown): boolean {
		try {
			return JSON.stringify(left) === JSON.stringify(right);
		} catch (err) {
			console.warn('Failed to compare task snapshot:', err);
			return false;
		}
	}

	function trimLiveActivityEvents(events: SessionEvent[]): {
		events: SessionEvent[];
		trimmed: boolean;
		oldestContiguousId: number | null;
	} {
		if (events.length <= MAX_LIVE_ACTIVITY_EVENTS) {
			return { events, trimmed: false, oldestContiguousId: oldestContiguousActivityId };
		}
		const cutoffIndex = events.length - TRIMMED_LIVE_ACTIVITY_EVENTS;
		const head = events.slice(0, cutoffIndex);
		const tail = events.slice(cutoffIndex);
		const resolvedIds = new Set(
			events
				.filter((event) => event.event_type === 'elicitation_resolved')
				.map((event) => String(event.payload?.elicitationId ?? ''))
				.filter(Boolean)
		);
		const retainedHead = head.filter((event) => {
			if (event.event_type !== 'elicitation_pending') return false;
			const id = String(event.payload?.elicitationId ?? '');
			return Boolean(id && !resolvedIds.has(id) && !locallyResolvedElicitations[id]);
		});
		return {
			events: retainedHead.length > 0 ? [...retainedHead, ...tail] : tail,
			trimmed: true,
			oldestContiguousId: tail[0]?.id ?? null,
		};
	}

	/** Poll semantic task activity without exposing the runner's terminal. */
	async function poll(rethrowTransient = false, changedDomains?: ReadonlySet<UiDomain>) {
		if (disposed) return;
		while (pollPromise) {
			const inflight = pollPromise;
			try {
				await inflight;
			} catch {
				// Run a fresh snapshot below regardless of the prior caller's outcome.
			}
			if (disposed) return;
		}
		let currentRun: Promise<void>;
		currentRun = runPollOnce(rethrowTransient, changedDomains).finally(() => {
			if (pollPromise === currentRun) pollPromise = null;
		});
		pollPromise = currentRun;
		await currentRun;
	}

	async function runPollOnce(rethrowTransient: boolean, changedDomains?: ReadonlySet<UiDomain>) {
		try {
			const id = taskId;
			const switchVersion = threadSwitchVersion;
			const threadParam = scopedThreadId();
			const activityThread = activityThreadId();
			clearTerminalRecheckTimer();
			terminalRecheckPending = false;
			const wasActiveBeforePoll = isTaskOrDelegatesActive();
			const hadActivityCursor = Boolean(lastActivityEventId);
			const afterMessageId = incrementalMessagePivot(messages);
			const fetchPollMessages = () =>
				afterMessageId !== undefined
					? tasks.messages(id, afterMessageId, threadParam).then((items) => ({
						messages: items,
						page: null as Awaited<ReturnType<typeof tasks.messagesPage>> | null,
					}))
					: tasks.messagesPage(id, { limit: MESSAGE_PAGE_SIZE, thread_id: threadParam }).then((page) => ({
						messages: page.messages,
						page,
					}));
			let newTask: Task;
			let messagePollResult: {
				messages: TaskMessage[];
				page: Awaited<ReturnType<typeof tasks.messagesPage>> | null;
			};
			let newActivity: Awaited<ReturnType<typeof tasks.activity>>;
			let subResult: { tasks: Task[] };

			// For a completed/cancelled task with no active delegates and no undismissed
			// error notice, check the single task record first on background live-update ticks
			// so unrelated global task/session ticks do not fan out across messages, activity,
			// subtasks, git, and commands. Blocked tasks and tasks showing an attempt error
			// always fetch activity so cross-browser notice dismissals appear immediately.
			if (canDeferTerminalChecks() && !initialLoad && changedDomains !== undefined) {
				newTask = await tasks.get(id);
				if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
				if (sameSnapshot(task, newTask)) {
					error = null;
					lastTerminalCheckAt = Date.now();
					return;
				}
				[messagePollResult, newActivity, subResult] = await Promise.all([
					fetchPollMessages(),
					tasks.activity(id, { after: lastActivityEventId || undefined, thread_id: activityThread }),
					tasks.subtasks(id).catch((err) => {
						if (isTransientRefreshError(err)) throw err;
						console.warn(`Failed to load subtasks for task ${id}:`, err);
						return { tasks: subtaskList };
					}),
				]);
			} else {
				[newTask, messagePollResult, newActivity, subResult] = await Promise.all([
					tasks.get(id),
					fetchPollMessages(),
					tasks.activity(id, { after: lastActivityEventId || undefined, thread_id: activityThread }),
					tasks.subtasks(id).catch((err) => {
						if (isTransientRefreshError(err)) throw err;
						console.warn(`Failed to load subtasks for task ${id}:`, err);
						return { tasks: subtaskList };
					}),
				]);
			}
			if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
			// Update task status/details in-place only when changed to avoid cascading $derived recomputations.
			if (!sameSnapshot(task, newTask)) task = newTask;
			if (Array.isArray(newTask.threads) && !sameSnapshot(threads, newTask.threads)) {
				threads = newTask.threads;
			}
			error = null;
			if (!hadActivityCursor) hasEarlierActivity = newActivity.has_more_before;
			const pollAgentId = (threads.find((thread) => thread.id === activeThreadId)?.agent_id) ?? newTask.agent_id;
			resetHarnessControls(pollAgentId);
			applyAttempts(newActivity.attempts);
			const nextDelegated = newActivity.delegated_work ?? [];
			if (!sameSnapshot(delegatedWork, nextDelegated)) delegatedWork = nextDelegated;
			const nextQueueWait = newActivity.queue_wait ?? null;
			if (!sameSnapshot(queueWait, nextQueueWait)) queueWait = nextQueueWait;
			if (!sameSnapshot(subtaskList, subResult.tasks)) subtaskList = subResult.tasks;
			let shouldScroll = false;
			if (initialLoad) {
				initialLoad = false;
				shouldScroll = true;
			}
			const previousMessageLen = messages.length;
			const mergedResult = mergeTaskMessages(messages, messagePollResult.messages, afterMessageId);
			if (messagePollResult.page) {
				hasEarlierMessages = messagePollResult.page.has_more_before;
				totalMessageCount = Math.max(messagePollResult.page.total, mergedResult.merged.length);
			}
			if (mergedResult.changed) {
				let nextMessages = mergedResult.merged;
				if (!messagePollResult.page) {
					const addedCount = Math.max(0, nextMessages.length - previousMessageLen);
					totalMessageCount = Math.max(totalMessageCount + addedCount, nextMessages.length);
				}
				if (followLatest && !userLoadedEarlierMessages && nextMessages.length > MAX_LIVE_MESSAGES) {
					nextMessages = nextMessages.slice(-TRIMMED_LIVE_MESSAGES);
					hasEarlierMessages = true;
				}
				messages = nextMessages;
				prevMessageCount = messages.length;
				if (mergedResult.shouldScroll) shouldScroll = true;
			}
			let activityPage = newActivity;
			if (activityPage.events.length > 0) {
				const known = new Set(activityEvents.map((event) => event.id));
				const appended: SessionEvent[] = [];
				let cursor = lastActivityEventId;
				while (activityPage.events.length > 0) {
					for (const event of activityPage.events) {
						if (!known.has(event.id)) {
							known.add(event.id);
							appended.push(event);
						}
						if (event.id > cursor) cursor = event.id;
					}
					if (!activityPage.has_more_after || !cursor || disposed || taskId !== id || switchVersion !== threadSwitchVersion) break;
					activityPage = await tasks.activity(id, { after: cursor, thread_id: activityThread });
				}
				if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
				if (appended.length > 0) {
					let nextEvents = [...activityEvents, ...appended];
					if (oldestContiguousActivityId === null && nextEvents.length > 0) {
						oldestContiguousActivityId = nextEvents[0].id;
					}
					if (followLatest && !userLoadedEarlierActivity) {
						const trimmedResult = trimLiveActivityEvents(nextEvents);
						nextEvents = trimmedResult.events;
						if (trimmedResult.trimmed) {
							hasEarlierActivity = true;
							oldestContiguousActivityId = trimmedResult.oldestContiguousId;
						}
					}
					activityEvents = nextEvents;
					lastActivityEventId = Math.max(cursor, nextEvents.at(-1)?.id ?? lastActivityEventId);
					shouldScroll = true;
				}
			}
			const activeAfterPoll = isTaskOrDelegatesActive();
			if (!activeAfterPoll) lastTerminalCheckAt = Date.now();
			if (pollAgentId) {
				const justFinished = wasActiveBeforePoll && !activeAfterPoll;
				const activeOrJustFinished = wasActiveBeforePoll || activeAfterPoll;
				if (activeOrJustFinished || (!workspaceGit && !taskDirectories)) {
					void refreshWorkspaceGit(pollAgentId, justFinished);
				}
				const shouldRefreshCommands =
					lastCommandsEventId === 0
					|| !changedDomains
					|| changedDomains.has('sessions')
					|| changedDomains.has('agents');
				if (shouldRefreshCommands && (activeOrJustFinished || lastCommandsEventId === 0)) {
					const latestCommandEvents = await sessions.events(pollAgentId, {
						eventType: 'available_commands',
						limit: 1,
					}).catch((err) => {
						if (isTransientRefreshError(err)) throw err;
						console.warn(`Failed to load available commands for agent ${pollAgentId}:`, err);
						return [];
					});
					if (disposed || task?.id !== id || activeAgentId !== pollAgentId || switchVersion !== threadSwitchVersion) return;
					const newestCommandId = latestCommandEvents.at(-1)?.id ?? 0;
					if (latestCommandEvents.length > 0 && newestCommandId !== lastCommandsEventId) {
						sessionEvents = latestCommandEvents;
						lastCommandsEventId = newestCommandId;
						refreshHarnessControls(sessionEvents, pollAgentId);
					}
				}
			}
			if (shouldScroll) scrollToBottom();
		} catch (err) {
			if (rethrowTransient && isTransientRefreshError(err)) {
				throw err;
			}
		}
	}

	async function loadEarlierMessages() {
		const oldestId = messages[0]?.id;
		if (!oldestId || loadingEarlierMessages || !hasEarlierMessages) return;
		userLoadedEarlierMessages = true;
		loadingEarlierMessages = true;
		const id = taskId;
		const switchVersion = threadSwitchVersion;
		const threadParam = scopedThreadId();
		const previousHeight = messagesEl?.scrollHeight ?? 0;
		const previousTop = messagesEl?.scrollTop ?? 0;
		try {
			const older = await tasks.messagesPage(id, {
				before_id: oldestId,
				limit: MESSAGE_PAGE_SIZE,
				thread_id: threadParam,
			});
			if (disposed || taskId !== id || switchVersion !== threadSwitchVersion) return;
			const known = new Set(messages.map((message) => message.id));
			const added = older.messages.filter((message) => !known.has(message.id));
			if (added.length > 0) {
				messages = [...added, ...messages].sort((left, right) => left.id - right.id);
				prevMessageCount = messages.length;
			}
			hasEarlierMessages = older.has_more_before;
			totalMessageCount = Math.max(older.total, messages.length);
			requestAnimationFrame(() => requestAnimationFrame(() => {
				if (disposed || !messagesEl) return;
				messagesEl.scrollTop = previousTop + (messagesEl.scrollHeight - previousHeight);
				lastTranscriptScrollTop = messagesEl.scrollTop;
			}));
		} catch (e) {
			error = String(e);
		} finally {
			loadingEarlierMessages = false;
		}
	}

	async function loadEarlierActivity() {
		const oldestId = oldestContiguousActivityId ?? activityEvents.at(0)?.id;
		if (!oldestId || loadingEarlierActivity || !hasEarlierActivity) return;
		userLoadedEarlierActivity = true;
		loadingEarlierActivity = true;
		const switchVersion = threadSwitchVersion;
		const activityThread = activityThreadId();
		const previousHeight = messagesEl?.scrollHeight ?? 0;
		const previousTop = messagesEl?.scrollTop ?? 0;
		try {
			const older = await tasks.activity(taskId, { before: oldestId, thread_id: activityThread });
			if (disposed || switchVersion !== threadSwitchVersion) return;
			const known = new Set(activityEvents.map((event) => event.id));
			const added = older.events.filter((event) => !known.has(event.id));
			if (added.length > 0) {
				activityEvents = [...added, ...activityEvents].sort((left, right) => left.id - right.id);
			}
			if (older.events.length > 0) {
				oldestContiguousActivityId = older.events[0].id;
			}
			hasEarlierActivity = older.has_more_before;
			requestAnimationFrame(() => requestAnimationFrame(() => {
				if (!messagesEl) return;
				messagesEl.scrollTop = previousTop + (messagesEl.scrollHeight - previousHeight);
				lastTranscriptScrollTop = messagesEl.scrollTop;
			}));
		} catch (e) {
			error = String(e);
		} finally {
			loadingEarlierActivity = false;
		}
	}

	function handleTranscriptScroll() {
		if (!messagesEl) return;
		const currentTop = messagesEl.scrollTop;
		const nearBottom = messagesEl.scrollHeight - currentTop - messagesEl.clientHeight <= 24;
		if (currentTop < lastTranscriptScrollTop - 1) {
			followLatest = false;
		} else if (nearBottom) {
			followLatest = true;
		}
		lastTranscriptScrollTop = currentTop;
		showJumpToLatest = !followLatest;
	}

	function scrollToBottom(force = false) {
		if (!force && !followLatest) {
			showJumpToLatest = true;
			return;
		}
		followLatest = true;
		showJumpToLatest = false;
		if (scrollTimer !== null) clearTimeout(scrollTimer);
		scrollTimer = setTimeout(() => {
			scrollTimer = null;
			if (disposed || !messagesEl) return;
			messagesEl.scrollTop = messagesEl.scrollHeight;
			lastTranscriptScrollTop = messagesEl.scrollTop;
		}, 50);
	}

	function jumpToLatest() {
		userLoadedEarlierActivity = false;
		userLoadedEarlierMessages = false;
		const trimmedResult = trimLiveActivityEvents(activityEvents);
		if (trimmedResult.trimmed) {
			activityEvents = trimmedResult.events;
			hasEarlierActivity = true;
			oldestContiguousActivityId = trimmedResult.oldestContiguousId;
		}
		if (messages.length > MAX_LIVE_MESSAGES) {
			messages = messages.slice(-TRIMMED_LIVE_MESSAGES);
			prevMessageCount = messages.length;
			hasEarlierMessages = true;
		}
		scrollToBottom(true);
	}

	async function sendTaskMessage(immediate = false) {
		if (messageSending || (!messageInput.trim() && messageAttachments.length === 0) || !task || platformManaged || configUpdating || composerBlockedByElicitation) return;
		const content = messageInput.trim();
		const attachments = messageAttachments;
		const sentDraftScope = loadedDraftScope ?? messageDraftScope();
		const sentSwitchVersion = threadSwitchVersion;
		const sentThreadParam = scopedThreadId();
		messageAttachmentError = '';
		modelMenuOpen = false;
		slashMenuDismissed = false;
		composerInput?.focus();
		messageSending = true;
		followLatest = true;
		showJumpToLatest = false;
		try {
			await tasks.addMessage(task.id, 'user', content, {
				threadId: sentThreadParam,
				attachments,
				delivery: immediate ? 'immediate' : 'after_tool',
			});
			// Always clear the draft belonging to the thread that was sent, and
			// only reset live composer state if the user did not switch threads
			// while the POST was in flight.
			clearComposerDraft(sentDraftScope);
			if (sentSwitchVersion === threadSwitchVersion) {
				messageInput = '';
				messageAttachments = [];
				await poll();
				scrollToBottom(true);
			}
		} catch (e) {
			if (sentSwitchVersion === threadSwitchVersion) {
				messageAttachmentError = e instanceof Error ? e.message : String(e);
			}
		} finally {
			messageSending = false;
		}
	}

	async function sendVisualizationFollowUp(prompt: string): Promise<void> {
		if (!task) throw new Error('This task is no longer available.');
		if (platformManaged) throw new Error('Continue this task in Xpress AI.');
		if (configUpdating) throw new Error('Wait for the model settings to finish updating.');
		followLatest = true;
		showJumpToLatest = false;
		await tasks.addMessage(task.id, 'user', prompt, {
			threadId: scopedThreadId(),
			delivery: 'after_tool',
		});
		await poll();
		scrollToBottom(true);
	}

	async function interruptAgent() {
		if (!activeAgentId || platformManaged || !runningAttempt || interrupting || messageSending) return;
		if (!composerBlockedByElicitation && (messageInput.trim() || messageAttachments.length > 0)) {
			await sendTaskMessage(true);
			return;
		}
		interrupting = true;
		try {
			await sessions.interruptAttempt(activeAgentId, runningAttempt.id);
			await poll();
		} catch (e) {
			messageAttachmentError = e instanceof Error ? e.message : String(e);
		} finally {
			interrupting = false;
		}
	}

	async function addMessageImages(files: File[]) {
		try {
			messageAttachments = await appendImageFiles(messageAttachments, files, true);
			messageAttachmentError = '';
		} catch (e) {
			messageAttachmentError = e instanceof Error ? e.message : String(e);
		}
	}

	function handleMessageImageInput(event: Event) {
		const input = event.currentTarget as HTMLInputElement;
		void addMessageImages(Array.from(input.files ?? [])).finally(() => (input.value = ''));
	}

	function handleMessagePaste(event: ClipboardEvent) {
		if (messageSending || !shouldHandleImagePaste(event)) return;
		event.preventDefault();
		void pastedImageFiles(event)
			.then(addMessageImages)
			.catch((e) => (messageAttachmentError = e instanceof Error ? e.message : String(e)));
	}

	function handleMessageKeydown(e: KeyboardEvent) {
		if (slashMenuOpen && filteredCommands.length > 0) {
			if (e.key === 'ArrowDown') {
				e.preventDefault();
				selectedCommandIndex = (selectedCommandIndex + 1) % filteredCommands.length;
				return;
			}
			if (e.key === 'ArrowUp') {
				e.preventDefault();
				selectedCommandIndex = (selectedCommandIndex - 1 + filteredCommands.length) % filteredCommands.length;
				return;
			}
			if (e.key === 'Enter' || e.key === 'Tab') {
				e.preventDefault();
				chooseCommand(filteredCommands[Math.min(selectedCommandIndex, filteredCommands.length - 1)]);
				return;
			}
		}
		if (e.key === 'Escape' && slashMenuOpen) {
			e.preventDefault();
			slashMenuDismissed = true;
			return;
		}
		if (e.key === 'Escape' && modelMenuOpen) {
			e.preventDefault();
			modelMenuOpen = false;
			return;
		}
		if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !composing && e.keyCode !== 229) {
			e.preventDefault();
			sendTaskMessage();
		}
	}

	function handleMessageInput() {
		selectedCommandIndex = 0;
		slashMenuDismissed = false;
		modelMenuOpen = false;
	}

	async function updateStatus(status: string, force = false, threadId?: string) {
		if (!task || platformManaged || statusUpdating) return;
		statusUpdating = true;
		actionError = '';
		forceCompleteOffer = null;
		try {
			const options = force || threadId ? { ...(force ? { force: true } : {}), ...(threadId ? { threadId } : {}) } : undefined;
			task = await tasks.updateStatus(task.id, status, options);
			await load();
		} catch (e) {
			const msg = e instanceof Error ? e.message : String(e);
			actionError = msg;
			if (
				status === 'completed'
				&& !force
				&& !task.parent_review_required
				&& e instanceof ApiError
				&& (e.status === 409 || e.status === 400)
			) {
				forceCompleteOffer = msg;
			}
		} finally {
			statusUpdating = false;
		}
	}

	function openForkDialog() {
		if (!task || !canForkSession) return;
		forkError = '';
		forkDestination = 'thread';
		const sourceLabel = activeThread && activeThread.id !== defaultThreadId
			? activeThread.title
			: task.title;
		forkTitle = sourceLabel.startsWith('Fork: ') ? sourceLabel : `Fork: ${sourceLabel}`;
		forkPrompt = '';
		forkDialogOpen = true;
	}

	async function submitFork() {
		if (!task || !canForkSession || forkSaving) return;
		const prompt = forkPrompt.trim();
		if (!prompt) {
			forkError = 'Enter a prompt for the forked session.';
			return;
		}
		forkSaving = true;
		forkError = '';
		try {
			if (forkDestination === 'thread') {
				const sourceThreadId = activeThread?.id ?? defaultThreadId ?? task.id;
				const created = await tasks.threads.fork(task.id, sourceThreadId, {
					title: forkTitle.trim() || undefined,
					prompt,
				});
				if (!threads.some((t) => t.id === created.thread.id)) {
					threads = [...threads, created.thread];
				}
				forkDialog?.close();
				await selectThread(created.thread.id);
			} else {
				const threadParam = scopedThreadId();
				const forked = await tasks.fork(task.id, {
					title: forkTitle.trim() || undefined,
					prompt,
					...(threadParam ? { thread_id: threadParam } : {}),
				});
				forkDialog?.close();
				const targetPath = `/tasks/${forked.id}`;
				if (taskViewEl?.closest('[data-canvas-node]')) {
					taskViewEl.dispatchEvent(new CustomEvent<WorkspaceOpenSplitDetail>(WORKSPACE_OPEN_SPLIT_EVENT, {
						bubbles: true,
						detail: { path: targetPath },
					}));
				} else {
					await goto(targetPath);
				}
			}
		} catch (e) {
			forkError = e instanceof Error ? e.message : String(e);
		} finally {
			forkSaving = false;
		}
	}

	function openNewThreadDialog() {
		if (!task || platformManaged) return;
		newThreadError = '';
		newThreadTitle = '';
		newThreadAgentId = activeAgentId ?? agentList[0]?.id ?? '';
		newThreadHandoff = activeThreadHasAssistantReply;
		newThreadPrompt = '';
		newThreadDialogOpen = true;
	}

	async function submitNewThread() {
		if (!task || platformManaged || newThreadSaving) return;
		const prompt = newThreadPrompt.trim();
		const handoffThreadId = newThreadHandoff && activeThread ? activeThread.id : undefined;
		if (!prompt && !handoffThreadId) {
			newThreadError = 'Enter a prompt or enable context handoff from the current thread.';
			return;
		}
		newThreadSaving = true;
		newThreadError = '';
		try {
			const created = await tasks.threads.create(task.id, {
				title: newThreadTitle.trim() || undefined,
				agent_id: newThreadAgentId || undefined,
				handoff_from_thread_id: handoffThreadId,
				prompt: prompt || undefined,
			});
			if (!threads.some((t) => t.id === created.thread.id)) {
				threads = [...threads, created.thread];
			}
			newThreadDialog?.close();
			await selectThread(created.thread.id);
		} catch (e) {
			newThreadError = e instanceof Error ? e.message : String(e);
		} finally {
			newThreadSaving = false;
		}
	}

	function handleNewThreadPromptKeydown(event: KeyboardEvent) {
		if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
			event.preventDefault();
			void submitNewThread();
		}
	}

	function defaultStageAgent(index: number): string {
		if (agentList.length === 0) return activeAgentId ?? '';
		return agentList[index % agentList.length]?.id ?? activeAgentId ?? '';
	}

	function applyPipelinePreset(preset: 'full' | 'build_review') {
		if (preset === 'full') {
			pipelineName = 'Plan → Implement → QA → Review';
			pipelineStages = [
				{ label: 'Planner', agent_id: defaultStageAgent(0), prompt: 'Create a concrete implementation plan with acceptance criteria.' },
				{ label: 'Implementer', agent_id: defaultStageAgent(1), prompt: 'Implement the plan cleanly and run relevant checks.' },
				{ label: 'QA', agent_id: defaultStageAgent(2), prompt: 'Verify edge cases, run tests, and report any regressions.' },
				{ label: 'Reviewer', agent_id: defaultStageAgent(3), prompt: 'Review the changes for correctness, clarity, and maintainability.' },
			];
		} else {
			pipelineName = 'Implement → Review';
			pipelineStages = [
				{ label: 'Implementer', agent_id: defaultStageAgent(0), prompt: 'Implement the requested changes and validate them.' },
				{ label: 'Reviewer', agent_id: defaultStageAgent(1), prompt: 'Perform a thorough code review of the implementation.' },
			];
		}
	}

	interface SavedWorkflowInputSpec {
		type?: 'string' | 'number' | 'boolean' | 'json' | 'agent';
		required?: boolean;
		default?: unknown;
		description?: string;
	}

	let pipelineWorkflowInputs = $state<Record<string, string>>({});

	function parseSavedWorkflowInputs(yamlContent: string | undefined): Array<[string, SavedWorkflowInputSpec]> {
		if (!yamlContent) return [];
		try {
			const parsed = yaml.load(yamlContent) as { inputs?: Record<string, SavedWorkflowInputSpec> } | null;
			if (!parsed?.inputs || typeof parsed.inputs !== 'object') return [];
			return Object.entries(parsed.inputs);
		} catch {
			return [];
		}
	}

	let selectedPipelineWorkflow = $derived(availableWorkflows.find((wf) => wf.id === pipelineWorkflowId) ?? null);
	let selectedPipelineWorkflowInputs = $derived(parseSavedWorkflowInputs(selectedPipelineWorkflow?.yaml_content));

	function formatSavedWorkflowDefault(value: unknown, type: SavedWorkflowInputSpec['type']): string {
		if (value === undefined || value === null) return '';
		if (type === 'json') {
			try {
				return JSON.stringify(value, null, 2);
			} catch {
				return '';
			}
		}
		return String(value);
	}

	function seedSavedWorkflowInputs(workflowId: string) {
		const wf = availableWorkflows.find((item) => item.id === workflowId);
		const entries = parseSavedWorkflowInputs(wf?.yaml_content);
		const seeded: Record<string, string> = {};
		let agentIdx = 0;
		for (const [name, spec] of entries) {
			if (name === 'task_title' && (spec.type ?? 'string') === 'string' && task) {
				seeded[name] = task.title;
			} else if (name === 'task_description' && (spec.type ?? 'string') === 'string' && task) {
				seeded[name] = task.description?.trim() || '';
			} else if (spec.default !== undefined && spec.default !== null) {
				seeded[name] = formatSavedWorkflowDefault(spec.default, spec.type);
			} else if (spec.type === 'agent') {
				seeded[name] = defaultStageAgent(agentIdx++);
			} else if (name === 'goal' && (spec.type ?? 'string') === 'string' && task) {
				seeded[name] = task.description?.trim() || task.title;
			} else if (spec.type === 'boolean') {
				seeded[name] = '';
			} else {
				seeded[name] = '';
			}
		}
		pipelineWorkflowInputs = seeded;
	}

	function savedWorkflowInputLabel(name: string): string {
		const label = name.replaceAll('_', ' ');
		return `${label.slice(0, 1).toUpperCase()}${label.slice(1)}`;
	}

	function collectSavedWorkflowInputs(): Record<string, unknown> | null {
		const values: Record<string, unknown> = {};
		for (const [name, spec] of selectedPipelineWorkflowInputs) {
			const value = pipelineWorkflowInputs[name] ?? '';
			const raw = value.trim();
			if (!raw) {
				if (spec.required && spec.default === undefined) {
					pipelineError = `${savedWorkflowInputLabel(name)} is required.`;
					return null;
				}
				continue;
			}
			if (spec.type === 'number') {
				const num = Number(raw);
				if (!Number.isFinite(num)) {
					pipelineError = `${savedWorkflowInputLabel(name)} must be a valid number.`;
					return null;
				}
				values[name] = num;
			} else if (spec.type === 'boolean') {
				if (raw !== 'true' && raw !== 'false') {
					pipelineError = `${savedWorkflowInputLabel(name)} must be Yes or No.`;
					return null;
				}
				values[name] = raw === 'true';
			} else if (spec.type === 'json') {
				try {
					values[name] = JSON.parse(value);
				} catch {
					pipelineError = `${savedWorkflowInputLabel(name)} must be valid JSON.`;
					return null;
				}
			} else {
				values[name] = value;
			}
		}
		return values;
	}

	async function openPipelineDialog() {
		if (!task || platformManaged) return;
		pipelineError = '';
		pipelineMode = 'stages';
		pipelineSaveWorkflow = false;
		pipelineHandoff = true;
		if (pipelineStages.length === 0) {
			applyPipelinePreset('full');
		}
		pipelineDialogOpen = true;
		workflowsLoading = true;
		try {
			const all = await workflowsApi.list();
			const projectId = task.project_id ?? null;
			availableWorkflows = all.filter((wf) => !wf.project_id || wf.project_id === projectId);
			if (!pipelineWorkflowId && availableWorkflows.length > 0) {
				pipelineWorkflowId = availableWorkflows[0].id;
			}
			if (pipelineWorkflowId) {
				seedSavedWorkflowInputs(pipelineWorkflowId);
			}
		} catch {
			availableWorkflows = [];
		} finally {
			workflowsLoading = false;
		}
	}

	function addPipelineStage() {
		pipelineStages = [
			...pipelineStages,
			{ label: `Stage ${pipelineStages.length + 1}`, agent_id: defaultStageAgent(pipelineStages.length), prompt: '' },
		];
	}

	function removePipelineStage(index: number) {
		pipelineStages = pipelineStages.filter((_, idx) => idx !== index);
	}

	async function submitPipeline() {
		if (!task || platformManaged || pipelineSaving) return;
		pipelineError = '';
		const handoffThreadId = pipelineHandoff && activeThread ? activeThread.id : undefined;
		let collectedWorkflowInputs: Record<string, unknown> | undefined;
		if (pipelineMode === 'workflow') {
			if (!pipelineWorkflowId) {
				pipelineError = 'Select a saved workflow to run.';
				return;
			}
			const parsed = collectSavedWorkflowInputs();
			if (!parsed) return;
			if (Object.keys(parsed).length > 0) {
				collectedWorkflowInputs = parsed;
			}
		} else {
			if (pipelineStages.length === 0) {
				pipelineError = 'Add at least one stage to the pipeline.';
				return;
			}
			for (const stage of pipelineStages) {
				if (!stage.label.trim() || !stage.agent_id.trim()) {
					pipelineError = 'Each stage needs both a name and an agent.';
					return;
				}
			}
		}
		pipelineSaving = true;
		try {
			const result = await tasks.runWorkflow(
				task.id,
				pipelineMode === 'workflow'
					? {
						workflow_id: pipelineWorkflowId,
						handoff_thread_id: handoffThreadId,
						...(collectedWorkflowInputs ? { inputs: collectedWorkflowInputs } : {}),
					}
					: {
						pipeline_name: pipelineName.trim() || undefined,
						handoff_thread_id: handoffThreadId,
						stages: pipelineStages.map((s) => ({
							label: s.label.trim(),
							agent_id: s.agent_id.trim(),
							prompt: s.prompt.trim(),
							new_session: true,
						})),
						save_as_workflow: pipelineSaveWorkflow,
					},
			);
			task = result.task;
			threads = result.threads;
			pipelineDialog?.close();
			if (result.first_thread_id) {
				await selectThread(result.first_thread_id);
			}
		} catch (e) {
			pipelineError = e instanceof Error ? e.message : String(e);
		} finally {
			pipelineSaving = false;
		}
	}

	function handleForkPromptKeydown(event: KeyboardEvent) {
		if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
			event.preventDefault();
			void submitFork();
		}
	}

	function startEditing() {
		if (!task || platformManaged) return;
		void ensureAllTasksLoaded();
		editError = '';
		editTitle = task.title;
		editDesc = task.description || '';
		editAgentId = task.agent_id || '';
		originalEditAgentId = editAgentId;
		editPriority = task.priority;
		editDeps = task.depends_on ? [...task.depends_on] : [];
		editing = true;
	}

	function toggleEditDep(id: string) {
		if (editDeps.includes(id)) {
			editDeps = editDeps.filter(d => d !== id);
		} else {
			editDeps = [...editDeps, id];
		}
	}

	async function saveEdit() {
		if (!task || platformManaged || editSaving) return;
		editSaving = true;
		editError = '';
		try {
			if (originalEditAgentId && !editAgentId) {
				throw new Error('Use Plan / schedule → Backlog to keep queued work from starting.');
			}
			// Update task fields
			await tasks.update(task.id, {
				title: editTitle,
				description: editDesc || undefined,
				// Unchanged assignments can enqueue another turn; this endpoint
				// also cannot retire queued work when clearing an assignment.
				...(editAgentId && editAgentId !== originalEditAgentId ? { agent_id: editAgentId } : {}),
				priority: editPriority,
			});
			// Add new dependencies
			const currentDeps = task.depends_on || [];
			for (const depId of editDeps) {
				if (!currentDeps.includes(depId)) {
					await tasks.addDependency(task.id, depId);
				}
			}
			await load();
			editDialog?.close();
		} catch (e) {
			editError = e instanceof Error ? e.message : String(e);
		} finally {
			editSaving = false;
		}
	}

	function statusColor(status: string): string {
		switch (status) {
			case 'completed': return 'text-emerald-400';
			case 'in_progress': return 'text-blue-400';
			case 'awaiting_review': case 'awaiting_parent_review': return 'text-violet-400';
			case 'waiting_for_subtasks': case 'waiting_for_dependencies': return 'text-amber-400';
			case 'idle': return 'text-muted-foreground';
			case 'pending': return 'text-amber-400';
			case 'blocked': return 'text-red-400';
			case 'waiting_for_input': return 'text-orange-400';
			case 'cancelled': return 'text-muted-foreground';
			default: return 'text-muted-foreground';
		}
	}

	function statusLabel(status: string): string {
		if (status === 'pending') return 'to do';
		if (status === 'in_progress') return 'working';
		if (status === 'awaiting_review') return 'awaiting review';
		if (status === 'awaiting_parent_review') return 'awaiting parent review';
		if (status === 'waiting_for_subtasks') return 'waiting for delegated work';
		if (status === 'waiting_for_dependencies') return 'waiting for dependencies';
		if (status === 'idle') return 'not running';
		return status.replaceAll('_', ' ');
	}

	function isDeferredPlanItem(subtask: Task): boolean {
		return subtask.provenance === 'native_plan' && subtask.status === 'cancelled';
	}

	function completedStepCount(): number {
		return planSteps.filter((step) => step.status === 'completed').length;
	}

	function deferredStepCount(): number {
		return planSteps.filter(isDeferredPlanItem).length;
	}

	function statusBg(status: string): string {
		switch (status) {
			case 'completed': return 'bg-emerald-500/10 border-emerald-500/30';
			case 'in_progress': return 'bg-blue-500/10 border-blue-500/30';
			case 'pending': return 'bg-amber-500/10 border-amber-500/30';
			case 'blocked': return 'bg-red-500/10 border-red-500/30';
			case 'waiting_for_input': return 'bg-orange-500/10 border-orange-500/30';
			default: return 'bg-muted/10 border-border';
		}
	}

	function priorityLabel(p: number): string {
		if (p >= 10) return 'Urgent';
		if (p >= 5) return 'High';
		if (p >= 0) return 'Normal';
		return 'Low';
	}

	function sessionLabel(id: string): string {
		const session = agentList.find(agent => agent.id === id);
		return session?.title || session?.name || id;
	}

	function taskLabel(id: string): string {
		return allTasks.find((candidate) => candidate.id === id)?.title ?? id;
	}

	function changedFileStatus(change: GitChange): string {
		if (change.status === '??') return 'U';
		if (change.status.includes('R')) return 'R';
		if (change.status.includes('A')) return 'A';
		if (change.status.includes('D')) return 'D';
		if (change.status.includes('C')) return 'C';
		return 'M';
	}

	function workspaceFileUrl(agentId: string, path?: string): string {
		const base = `/agents/${encodeURIComponent(agentId)}?tab=files`;
		if (!path) return base;
		// Worktree files keep the task scope so Files lists that worktree too.
		const inWorktree = workspaceGit?.worktrees?.some((worktree) => path.startsWith(`${worktree.path}/`));
		return `${base}${inWorktree ? `&task=${encodeURIComponent(taskId)}` : ''}&path=${encodeURIComponent(path)}`;
	}

	function directoryUrl(agentId: string, directory: TaskDirectory, file?: TaskDirectoryFile): string {
		return containerFileUrl(agentId, {
			task: taskId, directory: directory.id, folder: !file,
			path: file ? `${directory.path}/${file.path}` : directory.path,
			version: file?.has_version ? (file.status === 'D' ? 'deleted' : 'fallback') : null,
		});
	}

	function openChangedFile(event: MouseEvent) {
		if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
		event.preventDefault();
		detailsDialog?.close();
		const link = event.currentTarget as HTMLAnchorElement;
		const route = `${link.getAttribute('href')}&tree=collapsed`;
		link.dispatchEvent(new CustomEvent<WorkspaceOpenSplitDetail>(WORKSPACE_OPEN_SPLIT_EVENT, {
			bubbles: true, detail: { path: route },
		}));
	}

	function startsFreshConversation(): boolean {
		const threadCtx = activeThread?.context;
		if (threadCtx && typeof threadCtx === 'object' && (threadCtx as Record<string, unknown>).session_mode === 'new') {
			return true;
		}
		if (!task?.context || typeof task.context !== 'object') return false;
		return (task.context as Record<string, unknown>).session_mode === 'new';
	}

</script>

{#if signInAgentId}
	<AgentSignIn agentId={signInAgentId} onclose={() => signInAgentId = null}
		onauthenticated={() => authenticatedAttemptId = latestErrorAttempt?.id ?? null}
		onretry={platformManaged ? undefined : async () => { await updateStatus('in_progress', false, scopedThreadId()); if (actionError) throw new Error(actionError); }} />
{/if}

{#snippet taskDetails(current: Task)}
				<!-- Details -->
				<div class="space-y-2">
					<h3 class="text-xs font-medium text-muted-foreground uppercase tracking-wide">Details</h3>
					<dl class="space-y-1.5 text-sm">
						<div class="flex justify-between">
							<dt class="text-muted-foreground">ID</dt>
							<dd class="font-mono text-xs truncate max-w-[140px]">{current.id}</dd>
						</div>
						<div class="flex justify-between">
							<dt class="text-muted-foreground">Status</dt>
							<dd class="{statusColor(taskActivityStatus)}">{statusLabel(taskActivityStatus)}</dd>
						</div>
						<div class="flex justify-between">
							<dt class="text-muted-foreground">Priority</dt>
							<dd>{priorityLabel(current.priority)}</dd>
						</div>
						{#if current.agent_id}
							<div class="flex justify-between">
								<dt class="text-muted-foreground">Agent</dt>
								<dd><a href="/agents/{current.agent_id}" class="underline hover:text-foreground">{sessionLabel(current.agent_id)}</a></dd>
							</div>
						{/if}
						<div class="flex justify-between">
							<dt class="text-muted-foreground">Created</dt>
							<dd class="text-xs">{timeAgo(current.created_at)}</dd>
						</div>
						{#if current.completed_at}
							<div class="flex justify-between">
								<dt class="text-muted-foreground">Completed</dt>
								<dd class="text-xs">{timeAgo(current.completed_at)}</dd>
							</div>
						{/if}
					</dl>
				</div>

				{#if contextUsage}
					<div class="space-y-2" data-context-usage>
						<div class="flex items-center justify-between">
							<h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">Context window</h3>
							<span class="text-xs tabular-nums text-muted-foreground">{contextUsage.percent.toFixed(1)}%</span>
						</div>
						<div class="h-1.5 overflow-hidden rounded-full bg-secondary">
							<div class="h-full rounded-full bg-blue-500 transition-[width] duration-300" style:width={`${contextUsage.percent}%`}></div>
						</div>
						<div class="text-right text-xs tabular-nums text-muted-foreground">
							<span class="text-foreground">{formatTokens(contextUsage.used)}</span>
							<span> / {formatTokens(contextUsage.size)} tokens</span>
						</div>
					</div>
				{/if}

				{#if activeAgentId && (taskDirectories || workspaceGit || workspaceGitError)}
					{@const changedFilesAgentId = activeAgentId}
					<div class="space-y-2" data-task-changed-files>
						<div class="flex items-center justify-between gap-2">
							<h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">Changed files</h3>
							{#if !taskDirectories}<a href={workspaceFileUrl(changedFilesAgentId)} class="text-[11px] text-muted-foreground hover:text-foreground">Open files</a>{/if}
						</div>
						{#if workspaceGitError}
							<p class="text-xs text-muted-foreground" role="status">Could not refresh changed files. {workspaceGitError}
								<button class="underline" onclick={() => refreshWorkspaceGit(changedFilesAgentId, true)}>Retry</button>
							</p>
						{/if}
						{#if taskDirectories}
							{#each taskDirectories as directory (directory.id)}
								<div class="space-y-1">
									<a class="block truncate text-xs font-medium underline" title={directory.path} href={directoryUrl(changedFilesAgentId, directory)}>{directory.path}</a>
									{#if directory.notice}<p class="text-xs text-muted-foreground" role="status">{directory.notice}</p>{/if}
									{#if directory.files.length === 0 && !directory.notice}<p class="text-xs text-muted-foreground">No changes recorded</p>{/if}
									{#snippet entry(file: TaskDirectoryFile)}
										{#if file.status === 'D' && !file.has_version}
											<span class="block truncate px-1.5 text-xs text-muted-foreground" title={file.path}>D {file.path}</span>
										{:else}
											<a href={directoryUrl(changedFilesAgentId, directory, file)} onclick={openChangedFile} title={file.path}
												class="flex items-center gap-2 rounded px-1.5 py-1 text-xs hover:bg-accent">
												<span class="font-mono text-[10px] text-amber-500">{file.status}</span><span class="truncate">{file.path}</span>
											</a>
										{/if}
									{/snippet}
									{#each directory.files.slice(0,12) as file (file.path)}{@render entry(file)}{/each}
									{#if directory.files.length > 12}
										<details><summary class="cursor-pointer text-xs">Show {directory.files.length - 12} more</summary>
											{#each directory.files.slice(12) as file (file.path)}{@render entry(file)}{/each}
										</details>
									{/if}
								</div>
							{/each}
						{:else if workspaceGit?.repository && workspaceGit.files.length > 0}
							<div class="space-y-0.5">
								{#each workspaceGit.files.slice(0, 12) as change (change.path)}
									<a
										href={workspaceFileUrl(changedFilesAgentId, change.path)}
										onclick={openChangedFile}
										title={change.path}
										class="flex items-center gap-2 rounded px-1.5 py-1 text-xs text-muted-foreground hover:bg-accent hover:text-foreground"
									>
										<span class="w-3 shrink-0 font-mono text-[10px] text-amber-500">{changedFileStatus(change)}</span>
										<span class="truncate">{change.path}</span>
									</a>
								{/each}
								{#if workspaceGit.files.length > 12}
									<a href={workspaceFileUrl(changedFilesAgentId)} class="block px-1.5 pt-1 text-[11px] text-muted-foreground hover:text-foreground">
										+{workspaceGit.files.length - 12} more
									</a>
								{/if}
							</div>
						{:else if workspaceGit?.repository && !workspaceGitError}
							<p class="text-xs text-muted-foreground">Working tree clean</p>
						{:else if workspaceGit && !workspaceGitError}
							<p class="text-xs text-muted-foreground">{workspaceGit.repository_status?.message || 'No active Git repository'}</p>
						{/if}
					</div>
				{/if}

				<!-- Task plan and delegated work share the details sidebar/sheet. -->
				{#if planSteps.length > 0}
					<div class="space-y-2">
						<h3 class="text-xs font-medium text-muted-foreground uppercase tracking-wide">
							Steps ({completedStepCount()} complete{deferredStepCount() ? `, ${deferredStepCount()} deferred` : ''})
						</h3>
						<div class="space-y-1.5">
							{#each planSteps as sub}
								{@const deferred = isDeferredPlanItem(sub)}
								<div class="flex items-start gap-2 rounded p-1.5 text-sm">
									<span class="mt-0.5 flex-shrink-0 h-4 w-4 rounded border flex items-center justify-center
										{sub.status === 'completed'
											? 'bg-emerald-500/20 border-emerald-500 text-emerald-400'
											: sub.status === 'in_progress'
											? 'border-blue-400 text-blue-400'
											: 'border-muted-foreground/30'}">
										{#if sub.status === 'completed'}
											<svg class="h-3 w-3" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24">
												<path stroke-linecap="round" stroke-linejoin="round" d="M5 13l4 4L19 7" />
											</svg>
										{:else if sub.status === 'in_progress'}
											<span class="h-1.5 w-1.5 rounded-full bg-blue-400 animate-pulse"></span>
										{:else if deferred}
											<span class="text-[10px] text-muted-foreground">↳</span>
										{/if}
									</span>
									<div class="flex-1 min-w-0">
										<span class="block truncate {sub.status === 'completed' ? 'line-through text-muted-foreground' : deferred ? 'italic text-muted-foreground' : ''}">{sub.title}</span>
										{#if deferred}<span class="mt-0.5 block text-[10px] font-medium uppercase tracking-wide text-muted-foreground">Deferred · does not block completion</span>{/if}
										{#if sub.description}
											<span class="block text-xs text-muted-foreground mt-0.5 line-clamp-2">{sub.description}</span>
										{/if}
									</div>
								</div>
							{/each}
						</div>
					</div>
				{/if}

				<DelegatedWorkPanel items={delegatedWork} agents={agentList} active={showDetailsSidebar || detailsSheetOpen} />

				{#if current.parent_task_id}
					<div class="space-y-2">
						<h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">Parent task</h3>
						<a href="/tasks/{current.parent_task_id}" class="text-sm underline hover:text-foreground">{current.parent_title || 'Open parent task'}</a>
					</div>
				{/if}

				{#if forkSourceTask}
					<div class="space-y-2">
						<h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">Forked from</h3>
						<a href="/tasks/{forkSourceTask.id}" class="text-sm underline hover:text-foreground">{forkSourceTask.title}</a>
					</div>
				{/if}

				{#if current.agent_id}
					<div class="space-y-2">
						<h3 class="text-xs font-medium text-muted-foreground uppercase tracking-wide">Agent</h3>
						<a href="/agents/{current.agent_id}" class="text-sm underline hover:text-foreground">Open agent</a>
					</div>
				{/if}
				{#if current.conversation_id}
					<div class="space-y-2">
						<h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">Conversation</h3>
						<a href="/conversations/{current.conversation_id}" class="text-sm underline hover:text-foreground">Open conversation</a>
					</div>
				{/if}
{/snippet}

{#if settingsMenu}
	<div class="task-settings-menu">
		<ContextMenu x={settingsMenu.x} y={settingsMenu.y} anchor={settingsButton} label="Task settings"
			items={[
				{ id: 'edit', label: 'Edit details', disabled: !task || ['completed', 'cancelled'].includes(task.status) },
				{ id: 'plan', label: 'Plan / schedule' },
				{ id: 'fork', label: 'Fork session', disabled: !canForkSession, separatorBefore: true },
			]}
			onselect={chooseSetting} onclose={() => settingsMenu = null} />
	</div>
{/if}
{#if detailsSheetOpen && task}
	<dialog bind:this={detailsDialog} id={viewId + '-details-dialog'} use:planningViewport class="task-sheet" aria-label="Task details" onclose={() => detailsSheetOpen = false}>
		<header class="task-sheet-header">
			<h2>Task details</h2>
			<button type="button" class="task-action" aria-label="Close task details" title="Close task details" onclick={() => detailsDialog?.close()}><X size={18} aria-hidden="true" /></button>
		</header>
		<div class="task-sheet-content space-y-4">{@render taskDetails(task)}</div>
	</dialog>
{/if}
{#if planningTask}
	<TaskPlanningActions task={planningTask} {agentList} onclose={() => { planningTask = null; settingsButton?.focus({ preventScroll: true }); }} onchange={changePlanning} />
{/if}

<div bind:this={taskViewEl} class="flex min-h-0 h-full flex-col">
	<!-- Header -->
	<div class="task-header shrink-0 border-b border-border px-3 py-3 sm:px-6 sm:py-4">
		<div class="task-breadcrumbs flex items-center gap-2 text-sm text-muted-foreground mb-2">
			{#if taskProjectId}<ProjectLink projectId={taskProjectId} separator />{/if}
			<a href={taskProjectId ? `/tasks?project=${encodeURIComponent(taskProjectId)}` : '/tasks'} class="hover:text-foreground">Tasks</a>
			<span>/</span>
			<span class="text-foreground truncate">{task?.title ?? '...'}</span>
		</div>

		{#if error}
			<div role="alert" class="flex items-start gap-3 rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm text-destructive">
				<span class="min-w-0 flex-1 whitespace-pre-wrap">{error}</span>
				{#if !task || initialLoad}
					<button
						type="button"
						onclick={retryTaskLoad}
						disabled={retryingLoad}
						class="shrink-0 rounded-md border border-destructive/30 px-2.5 py-1 text-xs font-medium hover:bg-destructive/10 disabled:opacity-50"
					>{retryingLoad ? 'Retrying…' : 'Retry'}</button>
				{/if}
				<button
					type="button"
					onclick={dismissTaskError}
					aria-label={task ? 'Dismiss task error' : 'Dismiss task error and return to tasks'}
					class="flex h-6 w-6 shrink-0 items-center justify-center rounded text-lg leading-none text-destructive/70 hover:bg-destructive/10 hover:text-destructive"
				>&times;</button>
			</div>
		{:else if task}
			<div class="task-title-row flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
				<div class="min-w-0">
					<div class="task-title-line flex min-w-0 items-baseline gap-1.5">
						{#if taskProjectId}<span class="task-compact-project hidden min-w-0 max-w-[45%] shrink-0 items-baseline gap-1.5 text-sm text-muted-foreground"><ProjectLink projectId={taskProjectId} separator /></span>{/if}
						<h1 class="min-w-0 text-lg font-bold sm:text-xl">{task.title}</h1>
					</div>
					{#if task.start_after || task.backlog}
						<div class="task-header-schedule mt-1 flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
							{#if task.start_after}<span>Start no earlier than {dateLabel(task.start_after)}</span>{/if}
							{#if task.backlog}<span>Backlog</span>{/if}
						</div>
					{/if}
					<div class="task-header-metadata mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs sm:text-sm">
						<span class="flex items-center gap-1.5">
							<span data-task-activity-status={taskActivityStatus} class="h-2 w-2 rounded-full {taskActivityStatus === 'in_progress' ? 'animate-pulse' : ''}
								{taskActivityStatus === 'completed' ? 'bg-emerald-400' :
								 taskActivityStatus === 'in_progress' ? 'bg-blue-400' :
								 ['awaiting_review', 'awaiting_parent_review'].includes(taskActivityStatus) ? 'bg-violet-400' :
								 ['pending', 'waiting_for_subtasks', 'waiting_for_dependencies'].includes(taskActivityStatus) ? 'bg-amber-400' :
								 taskActivityStatus === 'waiting_for_input' ? 'bg-orange-400' :
								 taskActivityStatus === 'blocked' ? 'bg-red-400' :
								 'bg-muted-foreground'}"></span>
							<span class="{statusColor(taskActivityStatus)}">{statusLabel(taskActivityStatus)}</span>
						</span>
						{#if task.stage}
							<span data-task-stage class="inline-flex items-center gap-1 rounded-full border border-violet-500/30 bg-violet-500/10 px-2 py-0.5 text-[11px] font-medium text-violet-400">
								<Layers size={11} aria-hidden="true" />
								<span>{task.stage}</span>
							</span>
						{/if}
						{#if task.agent_id}
							<span class="text-muted-foreground">{sessionLabel(task.agent_id)}</span>
						{/if}
						<span class="text-muted-foreground">{priorityLabel(task.priority)}</span>
						<span class="text-xs text-muted-foreground">{timeAgo(task.created_at)}</span>
					</div>
				</div>
				<div class="flex shrink-0 items-center gap-1" data-task-header-actions>
					{#if !platformManaged}
						<button type="button" class="task-action" data-fork-session aria-label="Fork session" title={canForkSession ? 'Fork session into a new thread or task' : 'Available once this thread has a saved agent session'} aria-busy={forkSaving || undefined} disabled={!canForkSession || forkSaving} onclick={openForkDialog}>
							<GitFork size={17} aria-hidden="true" />
						</button>
						<button bind:this={settingsButton} type="button" class="task-action" aria-label="Task settings" title="Edit task and schedule" aria-haspopup="menu" aria-expanded={!!settingsMenu} disabled={planningLoading || statusUpdating} onclick={openSettings}>
							<Settings size={17} aria-hidden="true" />
						</button>
						{#if task.status === 'pending'}
							<button type="button" class="task-action text-primary" aria-label="Start task" title="Start task when eligible" disabled={statusUpdating} onclick={() => updateStatus('in_progress')}><Play size={17} aria-hidden="true" /></button>
						{/if}
						{#if ['in_progress', 'pending', 'waiting_for_input', 'blocked'].includes(task.status)}
							<button type="button" class="task-action text-emerald-600 dark:text-emerald-400" aria-label="Complete task" title={task.parent_review_required ? 'The parent Agent must accept this result' : 'Complete task'} disabled={statusUpdating || task.parent_review_required} onclick={() => updateStatus('completed')}><Check size={18} aria-hidden="true" /></button>
							<button type="button" class="task-action" aria-label={task.status === 'in_progress' ? 'Stop and cancel task' : 'Cancel task'} title={task.status === 'in_progress' ? 'Stop and cancel task' : 'Cancel task'} disabled={statusUpdating} onclick={() => updateStatus('cancelled')}>
								{#if task.status === 'in_progress'}<Square size={14} aria-hidden="true" />{:else}<X size={18} aria-hidden="true" />{/if}
							</button>
						{/if}
					{/if}
					<button type="button" class="task-action" aria-label={showDetailsSidebar ? 'Hide task details' : 'Show task details'} title={showDetailsSidebar ? 'Hide task details' : 'Show task details'} aria-expanded={showDetailsSidebar || detailsSheetOpen} aria-controls={viewId + (detailsSheetOpen || !detailsSidebarFits ? '-details-dialog' : '-details')} onclick={toggleDetailsSidebar}>
						{#if showDetailsSidebar}<PanelRightClose size={17} aria-hidden="true" />{:else}<PanelRightOpen size={17} aria-hidden="true" />{/if}
					</button>
				</div>
			</div>
		{/if}
		{#if !error && task}
			<div class="mt-2.5 flex items-center gap-1.5 overflow-x-auto pb-0.5 scrollbar-hide" data-task-threads-bar role="tablist" aria-label="Task threads">
				{#each (threads.length > 0 ? threads : [{ id: task.default_thread_id ?? task.id, task_id: task.id, title: 'Main', kind: 'main', agent_id: task.agent_id, status: task.status, fork_source_thread_id: null, workflow_step_execution_id: null, session_config: null, context: null, active_attempt_id: null, sort_order: 0, created_at: task.created_at, updated_at: task.updated_at, completed_at: task.completed_at }]) as thread (thread.id)}
					{@const selected = (activeThread?.id ?? task.default_thread_id ?? task.id) === thread.id}
					<button
						type="button"
						role="tab"
						aria-selected={selected}
						data-task-thread-tab={thread.id}
						data-thread-kind={thread.kind}
						onclick={() => void selectThread(thread.id)}
						class="inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs transition-colors {selected
							? 'border-primary/50 bg-primary/10 font-medium text-foreground'
							: 'border-border/70 bg-secondary/30 text-muted-foreground hover:border-border hover:bg-accent hover:text-foreground'}"
					>
						<span class="h-1.5 w-1.5 shrink-0 rounded-full {thread.status === 'in_progress' || thread.status === 'queued'
							? 'animate-pulse bg-blue-400'
							: thread.status === 'waiting_for_input'
								? 'bg-orange-400'
								: thread.status === 'blocked'
									? 'bg-red-400'
									: thread.status === 'completed'
										? 'bg-emerald-400'
										: 'bg-muted-foreground/60'}"></span>
						{#if thread.kind === 'fork'}
							<GitFork size={11} class="shrink-0 opacity-75" aria-hidden="true" />
						{:else if thread.kind === 'workflow_step'}
							<Layers size={11} class="shrink-0 text-violet-400" aria-hidden="true" />
						{/if}
						<span class="max-w-44 truncate">{thread.title}</span>
						{#if thread.agent_id && (threads.length > 1 || thread.agent_id !== task.agent_id)}
							<span class="rounded bg-background/60 px-1.5 py-0.2 text-[10px] text-muted-foreground">{sessionLabel(thread.agent_id)}</span>
						{/if}
					</button>
				{/each}
				{#if !platformManaged}
					<button
						type="button"
						data-new-thread-button
						onclick={openNewThreadDialog}
						title="Start a new thread in this task"
						class="inline-flex shrink-0 items-center gap-1 rounded-full border border-dashed border-border/80 px-2.5 py-1 text-xs text-muted-foreground transition-colors hover:border-primary/50 hover:bg-accent hover:text-foreground"
					>
						<Plus size={12} aria-hidden="true" />
						<span>New thread</span>
					</button>
					<button
						type="button"
						data-run-pipeline-button
						onclick={() => void openPipelineDialog()}
						title="Run a multi-stage pipeline or saved workflow inside this task"
						class="inline-flex shrink-0 items-center gap-1 rounded-full border border-dashed border-violet-500/40 px-2.5 py-1 text-xs text-violet-400 transition-colors hover:border-violet-400 hover:bg-violet-500/10"
					>
						<Layers size={12} aria-hidden="true" />
						<span>Run pipeline</span>
					</button>
				{/if}
			</div>
		{/if}
		{#if planningError || actionError}
			<div role="alert" class="mt-2 flex flex-wrap items-center gap-2 text-sm text-destructive">
				<span>{planningError || actionError}</span>
				{#if forceCompleteOffer && task && !platformManaged}
					<button
						type="button"
						data-force-complete-task
						disabled={statusUpdating}
						onclick={() => void updateStatus('completed', true)}
						class="rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1 text-xs font-medium text-destructive hover:bg-destructive/20 disabled:opacity-50"
					>
						{statusUpdating ? 'Completing…' : 'Force complete (close subtasks & open threads)'}
					</button>
				{/if}
			</div>
		{/if}
	</div>

	{#if forkDialogOpen && task}
		<dialog bind:this={forkDialog} use:planningViewport class="task-sheet" data-fork-session-dialog aria-label="Fork session" onclose={() => forkDialogOpen = false} oncancel={(event) => { if (forkSaving) event.preventDefault(); }}>
			<header class="task-sheet-header">
				<h2>Fork session</h2>
				<button type="button" class="task-action" aria-label="Close fork session dialog" title="Close fork session dialog" disabled={forkSaving} onclick={() => forkDialog?.close()}><X size={18} aria-hidden="true" /></button>
			</header>
			<form class="task-sheet-content" onsubmit={(event) => { event.preventDefault(); void submitFork(); }}>
				<p class="mb-3 text-xs text-muted-foreground">
					{forkDestination === 'thread'
						? 'Branch from this thread’s latest saved agent session as a new thread inside this task.'
						: 'Create a new independent task branched from this thread’s latest saved agent session.'}
				</p>
				{#if forkError}<p role="alert" class="mb-3 text-sm text-destructive">{forkError}</p>{/if}
				<fieldset disabled={forkSaving} class="min-w-0 space-y-3">
					<div class="flex gap-2" role="radiogroup" aria-label="Fork destination">
						<label class="flex flex-1 cursor-pointer items-center gap-2 rounded-md border px-2.5 py-2 text-xs transition-colors {forkDestination === 'thread' ? 'border-primary bg-primary/10 text-foreground' : 'border-border text-muted-foreground hover:bg-accent'}">
							<input type="radio" name="fork-destination" value="thread" bind:group={forkDestination} class="accent-primary" />
							<span>New thread in this task</span>
						</label>
						<label class="flex flex-1 cursor-pointer items-center gap-2 rounded-md border px-2.5 py-2 text-xs transition-colors {forkDestination === 'task' ? 'border-primary bg-primary/10 text-foreground' : 'border-border text-muted-foreground hover:bg-accent'}">
							<input type="radio" name="fork-destination" value="task" bind:group={forkDestination} class="accent-primary" />
							<span>Separate task</span>
						</label>
					</div>
					<label class="block text-xs text-muted-foreground" for={viewId + '-fork-title'}>Title</label>
					<input id={viewId + '-fork-title'} type="text" bind:value={forkTitle} placeholder={forkDestination === 'thread' ? 'Forked thread title...' : 'Forked task title...'}
						class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring" />
					<label class="block text-xs text-muted-foreground" for={viewId + '-fork-prompt'}>Prompt</label>
					<textarea bind:this={forkPromptEl} id={viewId + '-fork-prompt'} bind:value={forkPrompt} onkeydown={handleForkPromptKeydown} placeholder="What should the forked session explore next?" rows="4" required
						class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring resize-y"></textarea>
					<div class="flex gap-2">
						<button type="submit"
							class="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90">
							{forkSaving ? 'Forking…' : forkDestination === 'thread' ? 'Fork thread' : 'Fork session'}
						</button>
						<button type="button" onclick={() => forkDialog?.close()}
							class="rounded-md border border-border px-3 py-1.5 text-xs font-medium hover:bg-accent">
							Cancel
						</button>
					</div>
				</fieldset>
			</form>
		</dialog>
	{/if}

	{#if newThreadDialogOpen && task}
		<dialog bind:this={newThreadDialog} use:planningViewport class="task-sheet" data-new-thread-dialog aria-label="New thread" onclose={() => newThreadDialogOpen = false} oncancel={(event) => { if (newThreadSaving) event.preventDefault(); }}>
			<header class="task-sheet-header">
				<h2>New thread</h2>
				<button type="button" class="task-action" aria-label="Close new thread dialog" title="Close new thread dialog" disabled={newThreadSaving} onclick={() => newThreadDialog?.close()}><X size={18} aria-hidden="true" /></button>
			</header>
			<form class="task-sheet-content" onsubmit={(event) => { event.preventDefault(); void submitNewThread(); }}>
				<p class="mb-3 text-xs text-muted-foreground">Start a focused conversation in this task with any agent—for example planning, implementation, QA, or review.</p>
				{#if newThreadError}<p role="alert" class="mb-3 text-sm text-destructive">{newThreadError}</p>{/if}
				<fieldset disabled={newThreadSaving} class="min-w-0 space-y-3">
					<div class="flex flex-col gap-3 sm:flex-row">
						<div class="flex-1">
							<label class="mb-1 block text-xs text-muted-foreground" for={viewId + '-new-thread-title'}>Title</label>
							<input id={viewId + '-new-thread-title'} type="text" bind:value={newThreadTitle} placeholder="e.g. Implementer, QA, Review..."
								class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring" />
						</div>
						<div class="sm:w-48">
							<label class="mb-1 block text-xs text-muted-foreground" for={viewId + '-new-thread-agent'}>Agent</label>
							<select id={viewId + '-new-thread-agent'} bind:value={newThreadAgentId}
								class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring">
								<option value="">Task default</option>
								{#each agentList as agent}
									<option value={agent.id}>{agent.title || agent.name}</option>
								{/each}
							</select>
						</div>
					</div>
					{#if activeThread}
						<label class="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground">
							<input type="checkbox" bind:checked={newThreadHandoff} class="accent-primary" />
							<span>Hand off latest context from <strong class="font-medium text-foreground">{activeThread.title}</strong></span>
						</label>
					{/if}
					<label class="block text-xs text-muted-foreground" for={viewId + '-new-thread-prompt'}>Prompt</label>
					<textarea bind:this={newThreadPromptEl} id={viewId + '-new-thread-prompt'} bind:value={newThreadPrompt} onkeydown={handleNewThreadPromptKeydown} placeholder="Instructions for this thread..." rows="4" required={!newThreadHandoff}
						class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring resize-y"></textarea>
					<div class="flex gap-2">
						<button type="submit"
							class="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90">
							{newThreadSaving ? 'Starting…' : 'Start thread'}
						</button>
						<button type="button" onclick={() => newThreadDialog?.close()}
							class="rounded-md border border-border px-3 py-1.5 text-xs font-medium hover:bg-accent">
							Cancel
						</button>
					</div>
				</fieldset>
			</form>
		</dialog>
	{/if}

	{#if pipelineDialogOpen && task}
		<dialog bind:this={pipelineDialog} use:planningViewport class="task-sheet" data-run-pipeline-dialog aria-label="Run pipeline" onclose={() => pipelineDialogOpen = false} oncancel={(event) => { if (pipelineSaving) event.preventDefault(); }}>
			<header class="task-sheet-header">
				<h2>Run pipeline on this task</h2>
				<button type="button" class="task-action" aria-label="Close pipeline dialog" title="Close pipeline dialog" disabled={pipelineSaving} onclick={() => pipelineDialog?.close()}><X size={18} aria-hidden="true" /></button>
			</header>
			<form class="task-sheet-content" onsubmit={(event) => { event.preventDefault(); void submitPipeline(); }}>
				<p class="mb-3 text-xs text-muted-foreground">Each stage runs as a dedicated thread inside this task and hands its output to the next stage.</p>
				{#if pipelineError}<p role="alert" class="mb-3 text-sm text-destructive">{pipelineError}</p>{/if}
				<fieldset disabled={pipelineSaving} class="min-w-0 space-y-3">
					<div class="flex gap-2" role="radiogroup" aria-label="Pipeline source">
						<label class="flex flex-1 cursor-pointer items-center gap-2 rounded-md border px-2.5 py-2 text-xs transition-colors {pipelineMode === 'stages' ? 'border-primary bg-primary/10 text-foreground' : 'border-border text-muted-foreground hover:bg-accent'}">
							<input type="radio" name="pipeline-mode" value="stages" bind:group={pipelineMode} class="accent-primary" />
							<span>Stage pipeline</span>
						</label>
						<label class="flex flex-1 cursor-pointer items-center gap-2 rounded-md border px-2.5 py-2 text-xs transition-colors {pipelineMode === 'workflow' ? 'border-primary bg-primary/10 text-foreground' : 'border-border text-muted-foreground hover:bg-accent'}">
							<input type="radio" name="pipeline-mode" value="workflow" bind:group={pipelineMode} class="accent-primary" />
							<span>Saved workflow</span>
						</label>
					</div>

					{#if pipelineMode === 'stages'}
						<div class="flex flex-wrap items-center gap-1.5">
							<span class="text-[11px] text-muted-foreground">Presets:</span>
							<button type="button" onclick={() => applyPipelinePreset('full')} class="rounded-full border border-border px-2 py-0.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground">Plan → Implement → QA → Review</button>
							<button type="button" onclick={() => applyPipelinePreset('build_review')} class="rounded-full border border-border px-2 py-0.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground">Implement → Review</button>
						</div>
						<div>
							<label class="mb-1 block text-xs text-muted-foreground" for={viewId + '-pipeline-name'}>Pipeline name</label>
							<input id={viewId + '-pipeline-name'} type="text" bind:value={pipelineName} placeholder="e.g. Plan → Implement → QA → Review"
								class="w-full rounded-md border border-input bg-background px-3 py-1.5 text-sm focus:outline-none focus:ring-2 focus:ring-ring" />
						</div>
						<div class="space-y-2" data-pipeline-stages>
							{#each pipelineStages as stage, idx}
								<div class="rounded-lg border border-border/70 bg-secondary/20 p-2.5 space-y-2" data-pipeline-stage-row={idx}>
									<div class="flex items-center gap-2">
										<span class="text-[11px] font-mono text-muted-foreground">{idx + 1}.</span>
										<input type="text" aria-label={`Stage ${idx + 1} label`} bind:value={stage.label} placeholder="Stage name"
											class="min-w-0 flex-1 rounded border border-input bg-background px-2 py-1 text-xs focus:outline-none focus:ring-1 focus:ring-ring" />
										<select aria-label={`Stage ${idx + 1} agent`} bind:value={stage.agent_id}
											class="w-40 rounded border border-input bg-background px-2 py-1 text-xs focus:outline-none focus:ring-1 focus:ring-ring">
											<option value="">Select agent</option>
											{#each agentList as agent}
												<option value={agent.id}>{agent.title || agent.name}</option>
											{/each}
										</select>
										{#if pipelineStages.length > 1}
											<button type="button" aria-label={`Remove stage ${idx + 1}`} onclick={() => removePipelineStage(idx)} class="rounded p-1 text-muted-foreground hover:bg-accent hover:text-destructive">
												<Trash2 size={13} aria-hidden="true" />
											</button>
										{/if}
									</div>
									<input type="text" aria-label={`Stage ${idx + 1} prompt`} bind:value={stage.prompt} placeholder="Instructions for this stage..."
										class="w-full rounded border border-input bg-background px-2 py-1 text-xs focus:outline-none focus:ring-1 focus:ring-ring" />
								</div>
							{/each}
							<button type="button" onclick={addPipelineStage} class="inline-flex items-center gap-1 rounded-md border border-dashed border-border px-2.5 py-1 text-xs text-muted-foreground hover:bg-accent hover:text-foreground">
								<Plus size={12} aria-hidden="true" />
								<span>Add stage</span>
							</button>
						</div>
						<label class="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground">
							<input type="checkbox" bind:checked={pipelineSaveWorkflow} class="accent-primary" />
							<span>Save as reusable workflow</span>
						</label>
					{:else}
						<div>
							<label class="mb-1 block text-xs text-muted-foreground" for={viewId + '-saved-workflow'}>Workflow</label>
							{#if workflowsLoading}
								<div class="text-xs text-muted-foreground">Loading workflows…</div>
							{:else if availableWorkflows.length === 0}
								<div class="text-xs text-muted-foreground">No saved workflows available for this project. Switch to Stage pipeline to build one inline.</div>
							{:else}
								<select id={viewId + '-saved-workflow'} bind:value={pipelineWorkflowId}
									onchange={() => seedSavedWorkflowInputs(pipelineWorkflowId)}
									class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring">
									{#each availableWorkflows as wf}
										<option value={wf.id}>{wf.name}</option>
									{/each}
								</select>
							{/if}
						</div>
						{#if selectedPipelineWorkflowInputs.length > 0}
							<div class="space-y-2.5 rounded-lg border border-border/70 bg-secondary/20 p-3" data-saved-workflow-inputs>
								<div class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">Workflow inputs</div>
								{#each selectedPipelineWorkflowInputs as [name, spec] (name)}
									<div>
										<label class="mb-1 block text-xs text-muted-foreground" for={`${viewId}-wf-input-${name}`}>
											{savedWorkflowInputLabel(name)}{#if spec.required && spec.default === undefined}<span class="text-destructive"> *</span>{/if}
										</label>
										{#if spec.type === 'agent'}
											<select
												id={`${viewId}-wf-input-${name}`}
												aria-label={`Workflow input ${name}`}
												value={pipelineWorkflowInputs[name] ?? ''}
												onchange={(event) => { pipelineWorkflowInputs = { ...pipelineWorkflowInputs, [name]: event.currentTarget.value }; }}
												required={Boolean(spec.required && spec.default === undefined)}
												class="w-full rounded-md border border-input bg-background px-2.5 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
											>
												<option value="">Select agent</option>
												{#each agentList as agent}
													<option value={agent.id}>{agent.title || agent.name}</option>
												{/each}
											</select>
										{:else if spec.type === 'boolean'}
											<select
												id={`${viewId}-wf-input-${name}`}
												aria-label={`Workflow input ${name}`}
												value={pipelineWorkflowInputs[name] ?? ''}
												onchange={(event) => { pipelineWorkflowInputs = { ...pipelineWorkflowInputs, [name]: event.currentTarget.value }; }}
												required={Boolean(spec.required && spec.default === undefined)}
												class="w-full rounded-md border border-input bg-background px-2.5 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
											>
												<option value="">{spec.default !== undefined ? `Default (${String(spec.default)})` : 'Select value'}</option>
												<option value="true">Yes</option>
												<option value="false">No</option>
											</select>
										{:else if spec.type === 'number'}
											<input
												id={`${viewId}-wf-input-${name}`}
												type="number"
												step="any"
												aria-label={`Workflow input ${name}`}
												value={pipelineWorkflowInputs[name] ?? ''}
												oninput={(event) => { pipelineWorkflowInputs = { ...pipelineWorkflowInputs, [name]: event.currentTarget.value }; }}
												required={Boolean(spec.required && spec.default === undefined)}
												placeholder={spec.description || ''}
												class="w-full rounded-md border border-input bg-background px-2.5 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
											/>
										{:else if spec.type === 'json'}
											<textarea
												id={`${viewId}-wf-input-${name}`}
												rows="3"
												aria-label={`Workflow input ${name}`}
												value={pipelineWorkflowInputs[name] ?? ''}
												oninput={(event) => { pipelineWorkflowInputs = { ...pipelineWorkflowInputs, [name]: event.currentTarget.value }; }}
												required={Boolean(spec.required && spec.default === undefined)}
												placeholder={spec.description || '{}'}
												class="w-full rounded-md border border-input bg-background px-2.5 py-1.5 font-mono text-xs focus:outline-none focus:ring-1 focus:ring-ring resize-y"
											></textarea>
										{:else}
											<input
												id={`${viewId}-wf-input-${name}`}
												type="text"
												aria-label={`Workflow input ${name}`}
												value={pipelineWorkflowInputs[name] ?? ''}
												oninput={(event) => { pipelineWorkflowInputs = { ...pipelineWorkflowInputs, [name]: event.currentTarget.value }; }}
												required={Boolean(spec.required && spec.default === undefined)}
												placeholder={spec.description || ''}
												class="w-full rounded-md border border-input bg-background px-2.5 py-1.5 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
											/>
										{/if}
										{#if spec.description}<p class="mt-0.5 text-[11px] text-muted-foreground">{spec.description}</p>{/if}
									</div>
								{/each}
							</div>
						{/if}
					{/if}

					{#if activeThread}
						<label class="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground">
							<input type="checkbox" bind:checked={pipelineHandoff} class="accent-primary" />
							<span>Seed first stage with context from <strong class="font-medium text-foreground">{activeThread.title}</strong></span>
						</label>
					{/if}

					<div class="flex gap-2">
						<button type="submit"
							class="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90">
							{pipelineSaving ? 'Starting…' : 'Start pipeline'}
						</button>
						<button type="button" onclick={() => pipelineDialog?.close()}
							class="rounded-md border border-border px-3 py-1.5 text-xs font-medium hover:bg-accent">
							Cancel
						</button>
					</div>
				</fieldset>
			</form>
		</dialog>
	{/if}

	{#if editing && task}
		<dialog bind:this={editDialog} use:planningViewport class="task-sheet" aria-label="Edit task details" onclose={() => editing = false} oncancel={(event) => { if (editSaving) event.preventDefault(); }}>
			<header class="task-sheet-header">
				<h2>Edit task details</h2>
				<button type="button" class="task-action" aria-label="Close task editor" title="Close task editor" disabled={editSaving} onclick={() => editDialog?.close()}><X size={18} aria-hidden="true" /></button>
			</header>
			<form class="task-sheet-content" onsubmit={(event) => { event.preventDefault(); void saveEdit(); }}>
			{#if editError}<p role="alert" class="mb-3 text-sm text-destructive">{editError}</p>{/if}
			<fieldset disabled={editSaving} class="min-w-0 space-y-3">
			<label class="block text-xs text-muted-foreground" for={viewId + '-title'}>Title</label>
			<input id={viewId + '-title'} type="text" bind:value={editTitle} placeholder="Task title..." required
				class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring" />
			<label class="block text-xs text-muted-foreground" for={viewId + '-description'}>Description</label>
			<textarea id={viewId + '-description'} bind:value={editDesc} placeholder="Description..." rows="3"
				class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring resize-none"></textarea>
			<div class="flex flex-col gap-3 sm:flex-row">
				<div class="flex-1">
					<label for={viewId + '-agent'} class="block text-xs text-muted-foreground mb-1">Agent</label>
					<select id={viewId + '-agent'} bind:value={editAgentId} aria-describedby={originalEditAgentId ? viewId + '-assignment-help' : undefined}
						class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring">
						<option value="" disabled={!!originalEditAgentId}>Unassigned</option>
						{#each agentList as agent}
							<option value={agent.id}>{agent.title || agent.name}</option>
						{/each}
					</select>
					{#if originalEditAgentId}<p id={viewId + '-assignment-help'} class="mt-1 text-xs text-muted-foreground">Use Plan / schedule → Backlog to park work.</p>{/if}
				</div>
				<div class="w-24">
					<label for={viewId + '-priority'} class="block text-xs text-muted-foreground mb-1">Priority</label>
					<select id={viewId + '-priority'} bind:value={editPriority}
						class="w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring">
						<option value={0}>Normal</option>
						<option value={5}>High</option>
						<option value={10}>Urgent</option>
					</select>
				</div>
			</div>
			{#if availableDeps.length > 0}
				<div>
					<div class="text-xs text-muted-foreground mb-1">Depends on</div>
					<div class="flex flex-wrap gap-1.5 max-h-24 overflow-y-auto">
						{#each availableDeps as dep}
							<button type="button" onclick={() => toggleEditDep(dep.id)}
								class="rounded-md border px-2 py-1 text-xs transition-colors
									{editDeps.includes(dep.id)
										? 'border-primary bg-primary/10 text-primary'
										: 'border-border text-muted-foreground hover:border-primary/50'}">
								{dep.title}
							</button>
						{/each}
					</div>
				</div>
			{/if}
			<div class="flex gap-2">
				<button type="submit"
					class="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90">
					{editSaving ? 'Saving…' : 'Save'}
				</button>
				<button type="button" onclick={() => editDialog?.close()}
					class="rounded-md border border-border px-3 py-1.5 text-xs font-medium hover:bg-accent">
					Cancel
				</button>
			</div>
			</fieldset>
			</form>
		</dialog>
	{/if}

	{#if loading}
		<div class="flex flex-1 items-center justify-center"><AgentLoading label="Loading task" phase="loading" /></div>
	{:else if task}
		<div class="flex min-h-0 flex-1 overflow-hidden">
			<!-- Left: conversation -->
            <div class="flex min-w-0 flex-1 flex-col overflow-hidden">
				<div bind:this={messagesEl} onscroll={handleTranscriptScroll} tabindex="-1" aria-label="Task transcript" data-task-transcript-scroll class="flex-1 space-y-4 overflow-x-hidden overflow-y-auto px-3 py-4 sm:px-6 sm:py-5">
					{#if hasEarlierMessages || hasEarlierActivity}
						<div class="flex flex-wrap items-center justify-center gap-2">
							{#if hasEarlierMessages}
								<button type="button" onclick={loadEarlierMessages} disabled={loadingEarlierMessages}
									data-load-earlier-messages
									class="rounded-full border border-border/70 px-3 py-1 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50">
									{loadingEarlierMessages
										? 'Loading earlier messages…'
										: remainingEarlierMessages > 0
											? `Load earlier messages (${remainingEarlierMessages} earlier)`
											: 'Load earlier messages'}
								</button>
							{/if}
							{#if hasEarlierActivity}
								<button type="button" onclick={loadEarlierActivity} disabled={loadingEarlierActivity}
									data-load-earlier-activity
									class="rounded-full border border-border/70 px-3 py-1 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50">
									{loadingEarlierActivity ? 'Loading earlier activity…' : 'Load earlier activity'}
								</button>
							{/if}
						</div>
					{/if}
					<div class="flex flex-wrap items-center gap-2 text-[11px] text-muted-foreground">
						<span class="rounded-full border border-border bg-secondary/40 px-2 py-1">{activeThreadForkSource ? 'Forked thread' : forkSourceTask ? 'Forked Agent session' : startsFreshConversation() ? 'Fresh Agent session' : 'Continues Agent session'}</span>
						{#if activeThreadForkSource}<button type="button" data-fork-source-thread-link onclick={() => void selectThread(activeThreadForkSource.id)} class="rounded-full border border-primary/30 bg-primary/5 px-2 py-1 text-primary hover:bg-primary/10">Forked from {activeThreadForkSource.title}</button>{/if}
						{#if activeThreadHandoffSource}<button type="button" data-handoff-source-thread-link onclick={() => void selectThread(activeThreadHandoffSource.id)} class="rounded-full border border-primary/30 bg-primary/5 px-2 py-1 text-primary hover:bg-primary/10">Handed off from {activeThreadHandoffSource.title}</button>{/if}
						{#if forkSourceTask}<a href="/tasks/{forkSourceTask.id}" data-fork-source-link class="rounded-full border border-primary/30 bg-primary/5 px-2 py-1 text-primary hover:bg-primary/10">Forked from {forkSourceTask.title}</a>{/if}
						{#if task.conversation_id}<a href="/conversations/{task.conversation_id}" class="rounded-full border border-primary/30 bg-primary/5 px-2 py-1 text-primary hover:bg-primary/10">Linked conversation</a>{/if}
						{#if task.depends_on && task.depends_on.length > 0}<span>Continues its dependency</span>{/if}
					</div>

					<!-- Dependencies -->
					{#if task.blocked_by && task.blocked_by.length > 0}
						<div class="rounded-lg border border-amber-500/30 bg-amber-500/5 p-3 text-sm">
							<div class="text-xs font-medium text-amber-500 mb-1">Blocked by</div>
							<div class="space-y-1">
								{#each task.blocked_by as blockerId}
									<a href="/tasks/{blockerId}" class="block text-xs text-amber-400 hover:underline">
										{taskLabel(blockerId)}
									</a>
								{/each}
							</div>
						</div>
					{/if}
					{#if task.depends_on && task.depends_on.length > 0}
						<div class="rounded-lg border border-border/50 p-3 text-sm">
							<div class="text-xs font-medium text-muted-foreground mb-1">Dependencies</div>
							<div class="space-y-1">
								{#each task.depends_on as depId}
									<a href="/tasks/{depId}" class="block text-xs text-muted-foreground hover:underline">
										{#if task.blocked_by?.includes(depId)}⏳{:else}✅{/if} {taskLabel(depId)}
									</a>
								{/each}
							</div>
						</div>
					{/if}

					<!-- One chronological transcript: prompts, agent replies, and native activity. -->
					{#if transcriptItems.length > 0}
						<div class="space-y-0.5" data-task-transcript>
							{#each transcriptItems as item (item.key)}
							{#if item.kind === 'message'}
									{@const isSystem = item.role === 'system'}
									{@const isAssistant = item.role === 'assistant'}
									<AiMessage
										role={item.role}
										downloadAgentId={item.agentId}
										sender={isSystem ? 'system' : isAssistant ? 'agent' : 'you'}
										timestampLabel={timeAgo(item.timestamp)}
										content={item.content}
										avatar={isSystem ? 'S' : isAssistant ? 'A' : 'Y'}
										transcriptTimestamp={item.timestamp}
										openLinksInNewWindow={isAssistant}
										selectionActions={isAssistant}
										onselectionaction={handleSelectionAction}
										visualizations={item.visualizations}
										visualizationUrl={item.visualizationUrl}
										visualizationFollowUpTarget="this Task"
										onvisualizationfollowup={sendVisualizationFollowUp}
									>
										<ImageAttachmentPreviews attachments={item.attachments} message />
									</AiMessage>
								{:else if item.kind === 'failure'}
									<section data-attempt-error data-transcript-timestamp={item.timestamp} aria-label="Turn failed" class="py-1">
										<div class="flex items-start gap-2 text-xs">
											<details class="min-w-0 flex-1">
												<summary class="min-h-8 cursor-pointer content-center font-medium text-destructive">{authenticationRequired ? (authenticatedAttemptId === item.attempt.id ? 'Signed in' : 'Sign-in required') : 'Turn failed'}</summary>
												<p class="max-h-40 overflow-auto whitespace-pre-wrap px-2 py-1 text-muted-foreground [overflow-wrap:anywhere]">{item.attempt.error_message}</p>
											</details>
											{#if authenticationRequired && activeAgentId}
												{#if authenticatedAttemptId === item.attempt.id}
													{#if !platformManaged}<button type="button" onclick={() => updateStatus('in_progress', false, scopedThreadId())} disabled={statusUpdating} class="min-h-8 px-2 text-primary underline">Retry task</button>{/if}
												{:else}
													<button type="button" onclick={() => signInAgentId = activeAgentId} class="min-h-8 px-2 text-primary underline">Sign in</button>
												{/if}
											{/if}
											<button type="button" onclick={dismissAttemptError} disabled={dismissingAttemptError} aria-label="Dismiss attempt error" class="flex h-8 w-8 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-accent"><X size={14} /></button>
										</div>
										{#if dismissalError}<p role="alert" class="text-xs text-destructive">{dismissalError}</p>{/if}
									</section>
								{:else}
									<div data-transcript-kind="activity" data-transcript-timestamp={item.timestamp}>
										<ActivityEventRow event={item.event} />
									</div>
								{/if}
							{/each}
						</div>
					{/if}

					{#if planSteps.length > 0}
					<section class="rounded-lg border border-border/60 bg-card/30 p-3" hidden={showDetailsSidebar}>
							<div class="mb-2 text-xs font-medium uppercase tracking-wide text-muted-foreground">
								Steps ({completedStepCount()} complete{deferredStepCount() ? `, ${deferredStepCount()} deferred` : ''})
							</div>
							<div class="space-y-2">
								{#each planSteps as subtask}
									{@const deferred = isDeferredPlanItem(subtask)}
									<div class="flex items-start gap-2 text-sm">
										<span class="mt-0.5 {subtask.status === 'completed' ? 'text-emerald-400' : subtask.status === 'in_progress' ? 'text-blue-400' : 'text-muted-foreground'}">{subtask.status === 'completed' ? '✓' : subtask.status === 'in_progress' ? '●' : deferred ? '↳' : '○'}</span>
										<span class={subtask.status === 'completed' ? 'text-muted-foreground line-through' : deferred ? 'text-muted-foreground italic' : ''}>{subtask.title}</span>
										{#if deferred}<span class="ai-status-pill bg-muted text-muted-foreground">Deferred</span>{/if}
									</div>
								{/each}
							</div>
						</section>
					{/if}

					{#if latestResult}
						{@const resultHtml = renderContent(latestResult, { openLinksInNewWindow: true, renderStructuredAgentMarkup: true, downloadAgentId: latestResultAttempt?.session_id })}
						<section class="rounded-lg border border-emerald-500/30 bg-emerald-500/5 p-4">
							<div class="mb-2 flex items-center gap-2 text-xs font-medium uppercase tracking-wide text-emerald-400">
								<span class="h-2 w-2 rounded-full bg-emerald-400"></span>
								Result
								<ReadAloud content={latestResult} />
							</div>
							<div use:mermaidDiagrams={resultHtml} data-task-result-content class="prose prose-invert prose-sm min-w-0 max-w-full overflow-x-auto">{@html resultHtml}</div>
						</section>
					{/if}

					{#if transcriptItems.length === 0 && !latestResult && !activeAttempt && !waitingForDelegation}
						<div class="flex h-full items-center justify-center text-sm text-muted-foreground">
							<div class="space-y-1 text-center">
								<div class="text-3xl">&#x1f4cb;</div>
								<div>No activity yet</div>
							</div>
						</div>
					{/if}

					{#if pendingElicitation?.kind === 'tool_install'}
						{@const request = pendingElicitation}
						<section class="ai-card mx-auto w-full max-w-lg overflow-hidden" data-tool-install-elicitation aria-live="polite">
							<div class="flex items-center gap-2 border-b border-border bg-[hsl(var(--inset))] px-4 py-3">
								<span class="h-2 w-2 shrink-0 animate-pulse rounded-full bg-orange-400"></span>
								<span class="truncate text-xs font-semibold text-foreground">{request.toolType === 'plugin' ? 'Plugin' : 'Connector'} installation requested</span>
							</div>
							<div class="space-y-3 p-4">
								<div>
									<h3 class="text-sm font-semibold text-foreground">Install {request.toolName}?</h3>
									<p class="mt-2 whitespace-pre-wrap text-sm leading-relaxed text-foreground">{request.message}</p>
								</div>
								<p class="text-xs leading-relaxed text-muted-foreground">
									Accepting lets Codex install this {request.toolType}. It may ask you to sign in or authorize connected services.
								</p>
								<div class="flex flex-wrap items-center gap-2 pt-1">
									<button type="button" onclick={() => respondToElicitation(request, 'decline')} disabled={elicitationSending}
										class="rounded-lg border border-border px-3 py-2 text-xs font-medium text-muted-foreground hover:bg-accent disabled:opacity-50">Not now</button>
									<button type="button" onclick={() => respondToElicitation(request, 'accept')} disabled={elicitationSending}
										class="ml-auto rounded-lg bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground hover:bg-primary/90 disabled:opacity-50">
										{elicitationSending ? 'Installing…' : `Install ${request.toolType}`}
									</button>
								</div>
							</div>
						</section>
					{/if}

					{#if pendingElicitation?.kind === 'url'}
						{@const question = pendingElicitation}
						<section class="ai-card mx-auto w-full max-w-lg space-y-3 p-4" data-url-elicitation>
							<p class="whitespace-pre-wrap text-sm">{question.message}</p>
							<div class="flex flex-wrap gap-2">
								<button type="button" onclick={() => void openExternal(question.url).catch(cause => actionError = String(cause))} class="rounded bg-primary px-3 py-2 text-sm text-primary-foreground">Open sign-in page</button>
								<button type="button" onclick={() => respondToElicitation(question, 'accept')} disabled={elicitationSending} class="rounded border border-border px-3 py-2 text-sm">I've completed sign-in</button>
								<button type="button" onclick={() => respondToElicitation(question, 'cancel')} disabled={elicitationSending} class="rounded border border-border px-3 py-2 text-sm">Cancel request</button>
							</div>
						</section>
					{/if}
					{#if pendingElicitation?.kind === 'unsupported'}
						{@const question = pendingElicitation}
						<section class="ai-card mx-auto w-full max-w-lg overflow-hidden" data-unsupported-elicitation aria-live="polite">
							<div class="flex items-center gap-2 border-b border-border bg-[hsl(var(--inset))] px-4 py-3">
								<span class="h-2 w-2 shrink-0 animate-pulse rounded-full bg-orange-400"></span>
								<span class="truncate text-xs font-semibold text-foreground">Agent action required</span>
							</div>
							<div class="space-y-3 p-4">
								<div class="whitespace-pre-wrap text-sm font-medium leading-relaxed text-foreground">{question.message}</div>
								<p class="text-xs leading-relaxed text-muted-foreground">
									This request uses a prompt format XpressClaw cannot display safely. Decline or cancel it, or reply below to restart the agent with different guidance.
								</p>
								<div class="flex flex-wrap items-center gap-2 pt-1">
									<button type="button" onclick={() => respondToElicitation(question, 'cancel')} disabled={elicitationSending}
										class="rounded-lg border border-border px-3 py-2 text-xs font-medium text-muted-foreground hover:bg-accent disabled:opacity-50">Cancel request</button>
									<button type="button" onclick={() => respondToElicitation(question, 'decline')} disabled={elicitationSending}
										class="ml-auto rounded-lg bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground hover:bg-primary/90 disabled:opacity-50">
										{elicitationSending ? 'Responding…' : 'Decline request'}
									</button>
								</div>
							</div>
						</section>
					{/if}

					{#if pendingElicitation?.kind === 'form'}
						{@const question = pendingElicitation}
						{@const questionPage = elicitationPage[question.id] ?? 0}
						{@const isReviewPage = questionPage >= question.fields.length}
						<section class="ai-card mx-auto w-full max-w-lg overflow-hidden" data-approval-card style:animation="ai-fade-up 350ms cubic-bezier(0.23,1,0.32,1) both">
							<div class="flex items-center justify-between gap-3 border-b border-border bg-[hsl(var(--inset))] px-4 py-3">
								<div class="flex min-w-0 items-center gap-2">
									<span class="h-2 w-2 shrink-0 animate-pulse rounded-full bg-orange-400"></span>
									<span class="truncate text-xs font-semibold text-foreground">Agent question</span>
								</div>
								<span class="flex shrink-0 items-center gap-1" aria-label={isReviewPage ? 'Review answers' : `Question ${questionPage + 1} of ${question.fields.length}`}>
									{#each question.fields as _, index}
										<span class="rounded-full transition-all {index === questionPage ? 'h-2 w-2 border-2 border-foreground' : index < questionPage || isReviewPage ? 'h-1.5 w-1.5 bg-muted-foreground' : 'h-1.5 w-1.5 border border-muted-foreground'}"></span>
									{/each}
								</span>
							</div>

							<div class="space-y-4 p-4">
								{#if isReviewPage}
									<div>
										<h3 class="text-sm font-semibold text-foreground">Review your answers</h3>
										<p class="mt-1 text-xs text-muted-foreground">These answers go directly back to the active agent turn.</p>
									</div>
									<div class="space-y-2">
										{#each question.fields as field}
											<div class="rounded-lg bg-[hsl(var(--inset))] px-3 py-2.5 shadow-[var(--shadow-hairline)]">
												<div class="text-xs text-muted-foreground">{field.property.title || field.question}</div>
												<div class="mt-1 whitespace-pre-wrap text-sm font-medium text-foreground">{displayElicitationAnswer(question, field)}</div>
											</div>
										{/each}
									</div>
									<div class="flex flex-wrap items-center gap-2 pt-1">
										<button type="button" onclick={() => elicitationPage = { ...elicitationPage, [question.id]: Math.max(0, question.fields.length - 1) }}
											class="rounded-lg border border-border px-3 py-2 text-xs font-medium hover:bg-accent">Back</button>
										<button type="button" onclick={() => respondToElicitation(question, 'decline')} disabled={elicitationSending}
											class="rounded-lg px-3 py-2 text-xs font-medium text-muted-foreground hover:bg-accent disabled:opacity-50">Skip</button>
										<button type="button" onclick={() => respondToElicitation(question, 'accept')} disabled={elicitationSending}
											class="ml-auto rounded-lg bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground hover:bg-primary/90 disabled:opacity-50">
											{elicitationSending ? 'Sending…' : 'Send answers'}
										</button>
									</div>
								{:else}
									{@const field = question.fields[questionPage]}
									{@const fieldOptions = optionsFor(field)}
									<div>
									{#if field.property.title}
										<div class="mb-1 text-xs font-semibold uppercase tracking-wide text-[hsl(var(--warning))]">{field.property.title}</div>
										{/if}
										<div class="whitespace-pre-wrap text-sm font-medium leading-relaxed text-foreground">{field.question}</div>
									</div>

									{#if fieldOptions.length > 0}
										<div class="grid gap-2">
										{#each fieldOptions as option}
											{@const selected = optionSelected(question.id, field, option.value)}
											<button type="button" onclick={() => toggleElicitationOption(question.id, field, option.value)}
												class="-mx-1.5 flex w-[calc(100%+0.75rem)] items-start gap-3 rounded-lg px-2 py-2 text-left transition-colors {selected ? 'bg-accent text-foreground' : 'text-muted-foreground hover:bg-[hsl(var(--hover))] hover:text-foreground'}">
												<span class="mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center {field.property.type === 'array' ? 'rounded-[5px]' : 'rounded-full'} {selected ? 'bg-foreground text-background' : 'shadow-[inset_0_0_0_1.5px_hsl(var(--border-strong))]'}">
													{#if selected}<span class="text-[10px] leading-none">✓</span>{/if}
												</span>
												<span class="min-w-0">
													<span class="block text-sm font-medium">{option.title}</span>
													{#if option.description}<span class="mt-0.5 block text-xs leading-relaxed text-muted-foreground">{option.description}</span>{/if}
												</span>
											</button>
										{/each}
									</div>
								{:else if field.property.type === 'boolean'}
									<label class="flex items-center gap-3 rounded-lg bg-[hsl(var(--inset))] px-3 py-3 text-sm shadow-[var(--shadow-hairline)]">
											<input type="checkbox" checked={Boolean(answersFor(question.id)[field.key] ?? field.property.default ?? false)}
												onchange={(event) => setElicitationAnswer(question.id, field.key, event.currentTarget.checked)} />
											<span>{field.property.title || 'Yes'}</span>
										</label>
									{:else if field.property.type === 'number' || field.property.type === 'integer'}
										<input type="number" value={String(answersFor(question.id)[field.key] ?? field.property.default ?? '')}
											oninput={(event) => setElicitationAnswer(question.id, field.key, event.currentTarget.value === '' ? undefined : Number(event.currentTarget.value))}
											class="w-full rounded-lg border border-input bg-background px-3 py-2.5 text-sm focus:outline-none focus:ring-2 focus:ring-ring" />
									{:else}
										<textarea rows="3" value={String(answersFor(question.id)[field.key] ?? field.property.default ?? '')}
											oninput={(event) => setElicitationAnswer(question.id, field.key, event.currentTarget.value)}
											placeholder="Type your answer..."
											class="w-full resize-y rounded-lg border border-input bg-background px-3 py-2.5 text-sm focus:outline-none focus:ring-2 focus:ring-ring"></textarea>
									{/if}

									{#if field.customKey}
										<div>
											<label for="elicitation-custom-{question.id}-{questionPage}" class="mb-1.5 block text-xs font-medium text-muted-foreground">Other answer</label>
											<textarea id="elicitation-custom-{question.id}-{questionPage}" rows="2"
												value={String(answersFor(question.id)[field.customKey] ?? '')}
												oninput={(event) => field.customKey && setElicitationAnswer(question.id, field.customKey, event.currentTarget.value)}
												placeholder={field.customProperty?.description || 'Type a different answer...'}
												class="w-full resize-y rounded-lg border border-input bg-background px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-ring"></textarea>
										</div>
									{/if}

									<div class="flex flex-wrap items-center gap-2 pt-1">
										{#if questionPage > 0}
											<button type="button" onclick={() => elicitationPage = { ...elicitationPage, [question.id]: questionPage - 1 }}
												class="rounded-lg border border-border px-3 py-2 text-xs font-medium hover:bg-accent">Back</button>
										{/if}
										<button type="button" onclick={() => respondToElicitation(question, 'decline')} disabled={elicitationSending}
											class="rounded-lg px-3 py-2 text-xs font-medium text-muted-foreground hover:bg-accent disabled:opacity-50">Skip</button>
										<button type="button" onclick={() => elicitationPage = { ...elicitationPage, [question.id]: questionPage + 1 }}
											class="ml-auto rounded-lg bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground hover:bg-primary/90">
											{questionPage < question.fields.length - 1 ? 'Next' : 'Review'}
										</button>
									</div>
								{/if}
							</div>
						</section>
					{/if}

					<!-- Live indicator -->
					{#if workingAttempt}
						<div class="space-y-2 py-2 pl-10">
							<AgentLoading
								label={workingAttempt.status === 'preparing' ? 'Preparing the agent' : 'The agent is responding'}
								phase={workingAttempt.status === 'preparing' ? 'preparing' : 'active'}
								startedAt={workingAttempt.status === 'preparing'
									? workingAttempt.started_at
									: workingAttempt.response_started_at ?? workingAttempt.started_at}
							/>
							{#if queuedAttempt}
								<AgentLoading
									label="New guidance is queued for the next safe break"
									phase="queued"
									startedAt={queuedAttempt.response_queued_at ?? queuedAttempt.created_at}
								/>
							{/if}
						</div>
					{:else if waitingForDelegation}
						<div role="status" class="space-y-1 py-2 text-sm text-amber-600 dark:text-amber-400" data-delegation-wait>
							{#if failedDelegates.length > 0}
								<details>
									<summary class="cursor-pointer text-destructive">{failedDelegates.length === 1 ? '1 delegated task needs attention' : `${failedDelegates.length} delegated tasks need attention`}</summary>
									{#each failedDelegates as item}<p><a class="underline" href="/tasks/{item.task_id}">{delegatedAgentName(item)}: {item.title}</a> — {item.activity_status.replaceAll('_', ' ')}</p>{/each}
								</details>
							{:else if blockingDelegates.length === 1}
								<p>Waiting for {delegatedAgentName(blockingDelegates[0])}: <a class="underline" href="/tasks/{blockingDelegates[0].task_id}">{blockingDelegates[0].title}</a>.</p>
							{:else}
								<p>Waiting for {blockingDelegates.length} required delegated tasks.</p>
							{/if}
							{#if queuedAttempt}<p class="text-xs text-muted-foreground">Queued work will run when its prerequisites are resolved.</p>
							{:else if failedDelegates.length === 0}<p class="text-xs text-muted-foreground">Coordination messages and scheduled checks can run while delegated work continues.</p>{/if}
						</div>
					{:else if taskActivityStatus === 'waiting_for_dependencies'}
						<div role="status" class="space-y-1 py-2 text-sm text-amber-600 dark:text-amber-400" data-dependency-wait>
							<p>Waiting for prerequisite tasks to complete.</p>
							{#each task.blocked_by ?? [] as blockerId}
								<p><a class="underline" href="/tasks/{blockerId}">{taskLabel(blockerId)}</a></p>
							{/each}
							{#if queuedAttempt}<p class="text-xs text-muted-foreground">Your message is saved and will run when these prerequisites are complete.</p>{/if}
						</div>
					{:else if queuedAttempt}
						<div class="py-2 pl-10" data-queue-wait={queueBlocker?.kind}>
							<AgentLoading label={queueBlocker?.message ?? 'The agent is queued to respond'} phase="queued" startedAt={queuedAttempt.response_queued_at ?? queuedAttempt.created_at} />
							{#if queueBlocker?.task_id && queueBlocker.task_id !== task.id}
								<a class="mt-1 inline-block text-xs text-muted-foreground underline hover:text-foreground" href="/tasks/{queueBlocker.task_id}">Open the blocking task</a>
							{/if}
						</div>
					{:else if task.status === 'waiting_for_input'}
						<div class="flex items-center gap-2 text-xs text-orange-400">
							<span class="h-2 w-2 rounded-full bg-orange-400 animate-pulse"></span>
							Waiting for your response...
						</div>
					{:else if taskActivityStatus === 'awaiting_parent_review'}
						<p role="status" class="py-2 text-sm text-violet-500" data-parent-review-wait>
							The worker response is finished. Waiting for the parent Agent to review and accept the result.
						</p>
					{:else if taskActivityStatus === 'awaiting_review'}
						<div class="flex items-center gap-2 text-xs text-violet-400">
							<span class="h-2 w-2 rounded-full bg-violet-400"></span>
							The implementation is awaiting review; no worker is running.
						</div>
					{:else if taskActivityStatus === 'waiting_for_subtasks'}
						<div class="flex items-center gap-2 text-xs text-amber-400">
							<span class="h-2 w-2 rounded-full bg-amber-400"></span>
							This task is waiting on explicitly delegated subtasks.
						</div>
					{:else if taskActivityStatus === 'idle'}
						<div class="flex items-center gap-2 text-xs text-muted-foreground">
							<span class="h-2 w-2 rounded-full bg-muted-foreground"></span>
							No worker or required subtask is currently running.
						</div>
					{/if}
				</div>
				{#if showJumpToLatest}
					<div class="relative z-20 h-0">
						<button
							type="button"
							onclick={jumpToLatest}
							class="absolute bottom-3 left-1/2 flex -translate-x-1/2 items-center gap-1.5 rounded-full border border-border/80 bg-card/95 px-3 py-1.5 text-xs font-medium text-foreground shadow-lg backdrop-blur hover:bg-accent"
						>
							<svg class="h-3.5 w-3.5" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24" aria-hidden="true"><path stroke-linecap="round" stroke-linejoin="round" d="m6 9 6 6 6-6" /></svg>
							Jump to latest
						</button>
					</div>
				{/if}

				{#if platformManaged}
					<p class="shrink-0 border-t border-border px-3 py-4 text-sm text-muted-foreground sm:px-6">This task is managed in Xpress AI. Continue or cancel it there.</p>
				{:else}
					<!-- Message input -->
					<div class="shrink-0 border-t border-border bg-background px-3 pb-4 pt-3 sm:px-6 sm:pb-5 sm:pt-4">
						{#if (activeThread?.status ?? task.status) === 'waiting_for_input'}
							<div class="text-xs text-orange-400 mb-2">The agent needs additional input</div>
						{:else if !activeAgentId}
							<div class="text-xs text-muted-foreground mb-2">Assign an agent before sending a message</div>
						{/if}
						<div bind:this={composerEl} data-dictation-composer class="ai-card relative transition-all focus-within:ring-1 focus-within:ring-primary/35">
							{#if slashMenuOpen}
								<div class="ai-raised absolute bottom-full left-0 right-0 z-40 mb-2 max-h-72 overflow-y-auto p-1.5 sm:right-auto sm:w-96">
									{#if filteredCommands.length > 0}
										{#each filteredCommands as command, index}
											<button
												type="button"
												onpointerenter={() => (selectedCommandIndex = index)}
												onclick={() => chooseCommand(command)}
												class="block w-full rounded-lg px-3 py-2 text-left transition-colors {index === selectedCommandIndex ? 'bg-accent' : 'hover:bg-accent/60'}"
											>
												<span class="block font-mono text-xs text-foreground">{command.name.startsWith('/') ? command.name : `/${command.name}`}</span>
												<span class="mt-0.5 block text-[11px] leading-snug text-muted-foreground">{command.description}</span>
											</button>
										{/each}
									{:else}
										<div class="px-3 py-3 text-xs text-muted-foreground">No matching commands</div>
									{/if}
								</div>
							{/if}

							{#if modelMenuOpen && activeAgentId}
								<div class="ai-raised absolute bottom-full left-0 right-0 z-30 mb-2 max-h-[65vh] overflow-y-auto p-2 sm:right-auto sm:w-80" data-model-picker aria-busy={configUpdating}>
									{#if configUpdating}<div class="px-2 py-1 text-xs text-muted-foreground" role="status">Updating model settings…</div>{/if}
									{#if configNotice}<div class="px-2 py-1 text-xs text-muted-foreground" role="status">{configNotice}</div>{/if}
									{#if controlSnapshot?.has_preferences}<button type="button" disabled={configUpdating} onclick={() => setConfigOption(null, false)} class="px-2 py-1 text-xs text-muted-foreground hover:text-foreground">Clear task preferences</button>{/if}
									{#if !controlSnapshot}<div class="px-2 py-1 text-xs text-muted-foreground">Loading model controls…</div>{/if}
									{#each Object.entries(controlSnapshot?.pending ?? {}) as [id, value]}<div class="px-2 py-1 text-xs text-muted-foreground">Pending: {id} = {String(value)}</div>{/each}
									{#if modelControlsPending}<div class="px-2 py-1 text-xs text-muted-foreground">Reasoning choices will refresh when the selected model connects.</div>{/if}
									{#if modelOption}
										<input type="search" bind:value={modelSearch} aria-label="Search models" placeholder="Search models…" class="mb-2 w-full rounded-lg border border-border bg-transparent px-2 py-1.5 text-xs outline-none focus:border-primary" />
										<div class="px-2 pb-1 pt-1 text-[10px] font-medium uppercase tracking-[0.14em] text-muted-foreground/60">Model</div>
										<div class="space-y-0.5">
											{#each filteredModels as choice}
												<button type="button" disabled={configUpdating} onclick={() => setConfigOption(modelOption!, choice.value)}
													class="flex w-full items-start gap-2 rounded-lg px-2 py-2 text-left transition-colors {String(selectedValue(modelOption!)) === choice.value ? 'bg-accent' : 'hover:bg-accent/60'}">
													<span class="mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded-full border {String(selectedValue(modelOption!)) === choice.value ? 'border-primary' : 'border-muted-foreground/35'}">
														{#if String(selectedValue(modelOption!)) === choice.value}<span class="h-2 w-2 rounded-full bg-primary"></span>{/if}
													</span>
													<span class="min-w-0"><span class="block text-xs text-foreground">{choice.name}</span>{#if choice.description}<span class="mt-0.5 block text-[11px] leading-snug text-muted-foreground">{choice.description}</span>{/if}</span>
												</button>
											{/each}
											{#if filteredModels.length === 0}<div class="px-2 py-2 text-xs text-muted-foreground">No matching models</div>{/if}
										</div>
									{/if}

									{#if reasoningOption}
										<div class="mx-2 my-2 border-t border-border/60"></div>
										<div class="px-2 pb-1 text-[10px] font-medium uppercase tracking-[0.14em] text-muted-foreground/60">Reasoning effort</div>
										<div class="flex flex-wrap gap-1 px-2 pb-1">
											{#each selectChoices(reasoningOption) as choice}
												<button type="button" disabled={configUpdating} onclick={() => setConfigOption(reasoningOption!, choice.value)} title={choice.description || choice.name}
													class="rounded-md px-2 py-1 text-[11px] transition-colors {String(selectedValue(reasoningOption!)) === choice.value ? 'bg-accent text-foreground' : 'text-muted-foreground hover:bg-accent/60 hover:text-foreground'}">
													{choice.name}
												</button>
											{/each}
										</div>
									{/if}

									{#each modelConfigOptions as option}
										<div class="mx-2 my-2 border-t border-border/60"></div>
										{#if option.type === 'boolean'}
											<button type="button" onclick={() => setConfigOption(option, !Boolean(selectedValue(option)))} class="flex w-full items-center justify-between rounded-lg px-2 py-2 text-left hover:bg-accent/60">
												<span><span class="block text-xs text-foreground">{option.name}</span>{#if option.description}<span class="mt-0.5 block text-[11px] text-muted-foreground">{option.description}</span>{/if}</span>
												<span class="relative h-4 w-7 rounded-full transition-colors {Boolean(selectedValue(option)) ? 'bg-primary' : 'bg-muted'}"><span class="absolute top-0.5 h-3 w-3 rounded-full bg-white transition-transform {Boolean(selectedValue(option)) ? 'translate-x-3.5' : 'translate-x-0.5'}"></span></span>
											</button>
										{:else}
											<div class="px-2 pb-1 text-[10px] font-medium uppercase tracking-[0.14em] text-muted-foreground/60">{option.name}</div>
											<div class="flex flex-wrap gap-1 px-2">
												{#each selectChoices(option) as choice}
													<button type="button" onclick={() => setConfigOption(option, choice.value)} class="rounded-md px-2 py-1 text-[11px] {String(selectedValue(option)) === choice.value ? 'bg-accent text-foreground' : 'text-muted-foreground hover:bg-accent/60'}">{choice.name}</button>
												{/each}
											</div>
										{/if}
									{/each}
								</div>
							{/if}

							<DictationError bind:message={dictationError} />
							<ImageAttachmentPreviews attachments={messageImagePreviews} onremove={(index) => (messageAttachments = messageAttachments.filter((_, itemIndex) => itemIndex !== index))} />

							<!-- Read-only while sending: disabling a focused box makes the browser drop its focus. -->
							<textarea
								bind:this={composerInput}
								id="task-message-input-{taskId}"
								data-dictation-input
								bind:value={messageInput}
								oninput={handleMessageInput}
								onfocus={() => (messageInputFocused = true)}
								onblur={() => setTimeout(() => (messageInputFocused = document.activeElement === composerInput), 150)}
								onkeydown={handleMessageKeydown}
								onpaste={handleMessagePaste}
								oncompositionstart={() => (composing = true)}
								oncompositionend={() => setTimeout(() => (composing = false), 0)}
								placeholder={messagePlaceholder}
								rows={2}
								class="max-h-32 w-full resize-none rounded-xl bg-transparent px-4 pb-1 pt-3 text-sm text-foreground placeholder:text-muted-foreground focus:outline-none"
								readonly={messageSending}
								disabled={interrupting || !activeAgentId || composerBlockedByElicitation}
							></textarea>
							{#if messageAttachmentError}<div class="px-4 pb-1 text-xs text-destructive">{messageAttachmentError}</div>{/if}

							<div data-dictation-row class="flex min-h-9 items-center gap-2 px-3 pb-2">
								<input bind:this={messageImageInput} type="file" multiple onchange={handleMessageImageInput} class="hidden" />
								<button type="button" onclick={() => messageImageInput?.click()}
									disabled={messageSending || interrupting || !activeAgentId || composerBlockedByElicitation || messageAttachments.length >= MAX_IMAGE_ATTACHMENTS}
									aria-label="Attach files" title="Attach files (you can also paste images)"
									class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-muted-foreground transition-colors hover:bg-accent hover:text-foreground disabled:opacity-30">
									<svg class="h-4 w-4" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" /></svg>
								</button>
								{#if activeAgentId}
									<div class="flex min-w-0 flex-1 items-center gap-3 overflow-x-auto scrollbar-hide">
										{#each otherConfigOptions as option}
											{#if option.type === 'boolean'}
												<button type="button" onclick={() => setConfigOption(option, !Boolean(selectedValue(option)))} title={option.description || option.name}
													class="shrink-0 text-xs transition-colors {Boolean(selectedValue(option)) ? 'text-foreground' : 'text-muted-foreground/60'} hover:text-foreground">
													{option.name}
												</button>
											{:else}
												<label class="relative shrink-0" title={option.description || option.name}>
													<span class="sr-only">{option.name}</span>
													<select value={String(selectedValue(option))} onchange={(event) => setConfigOption(option, event.currentTarget.value)}
												class="composer-value-select max-w-36 cursor-pointer appearance-none bg-transparent py-1 pl-0 pr-4 text-xs text-muted-foreground outline-none transition-colors hover:text-foreground">
														{#each selectChoices(option) as choice}<option value={choice.value}>{choice.name}</option>{/each}
													</select>
													<svg class="pointer-events-none absolute right-0 top-1/2 h-3 w-3 -translate-y-1/2 text-muted-foreground/50" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d="m6 9 6 6 6-6" /></svg>
												</label>
											{/if}
										{/each}

										{#if activeAgentId}
											<button type="button" onclick={toggleModelMenu} aria-expanded={modelMenuOpen} title="Model and reasoning effort"
												class="flex shrink-0 items-center gap-1 py-1 text-xs text-muted-foreground transition-colors hover:text-foreground">
												<span>{modelOption ? selectedChoiceName(modelOption) : 'Model settings'}{Object.keys(controlSnapshot?.pending ?? {}).length ? ' (pending)' : ''}</span>
												<svg class="h-3 w-3 text-muted-foreground/50" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d="m6 9 6 6 6-6" /></svg>
											</button>
										{/if}
									</div>
								{:else}
									<div class="flex-1"></div>
								{/if}
								{#key dictationScope}<DictationButton bind:error={dictationError} disabled={messageSending || interrupting || !activeAgentId || composerBlockedByElicitation} live={taskDictationLive(dictationScope)} ontranscript={(text) => appendTaskTranscript(dictationScope, text)} />{/key}
								{#if runningAttempt}
									<button
										type="button"
										onclick={interruptAgent}
										aria-label={!composerBlockedByElicitation && (messageInput.trim() || messageAttachments.length > 0) ? 'Interrupt and send now' : 'Interrupt agent now'}
										title={!composerBlockedByElicitation && (messageInput.trim() || messageAttachments.length > 0) ? 'Interrupt the current work and send this message now' : 'Interrupt the current work now'}
										disabled={messageSending || interrupting}
									class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-muted-foreground shadow-[var(--shadow-control)] transition-colors hover:bg-destructive/10 hover:text-destructive disabled:cursor-not-allowed disabled:opacity-30"
									>
										{#if interrupting}
											<svg class="h-4 w-4 animate-spin" fill="none" viewBox="0 0 24 24" aria-hidden="true"><circle class="opacity-25" cx="12" cy="12" r="9" stroke="currentColor" stroke-width="3"/><path class="opacity-75" fill="currentColor" d="M21 12a9 9 0 0 0-9-9v3a6 6 0 0 1 6 6z"/></svg>
										{:else}
											<svg class="h-3.5 w-3.5" fill="currentColor" viewBox="0 0 24 24" aria-hidden="true"><rect x="5" y="5" width="14" height="14" rx="1.5"/></svg>
										{/if}
									</button>
								{/if}
								<button
									onclick={() => sendTaskMessage()}
									aria-label="Send message"
									disabled={(!messageInput.trim() && messageAttachments.length === 0) || messageSending || interrupting || configUpdating || !activeAgentId || composerBlockedByElicitation}
								class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-primary text-primary-foreground transition-[background-color,transform] hover:bg-primary/90 enabled:active:scale-95 disabled:cursor-not-allowed disabled:opacity-30"
							>
								<svg class="h-4 w-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"><path stroke-linecap="round" stroke-linejoin="round" d="M12 19V5M5 12l7-7 7 7" /></svg>
								</button>
							</div>
						</div>
					</div>
				{/if}
			</div>

			<aside id={viewId + '-details'} data-task-details-sidebar aria-label="Task details" hidden={!showDetailsSidebar} class="w-72 shrink-0 space-y-4 overflow-y-auto border-l border-border p-4">
				{@render taskDetails(task)}
			</aside>
		</div>
	{/if}
</div>

<style>
	[data-task-transcript-scroll] { overflow-anchor: none; }
	/* Short and phone-width panes fold the breadcrumbs into the title line. */
	:global([data-short-pane]) .task-header,
	:global([data-narrow-pane]) .task-header { padding: 6px 12px; }
	:global([data-short-pane]) .task-breadcrumbs,
	:global([data-narrow-pane]) .task-breadcrumbs,
	:global([data-short-pane]) .task-header-schedule,
	:global([data-short-pane]) .task-header-metadata { display: none; }
	:global([data-short-pane]) .task-compact-project,
	:global([data-narrow-pane]) .task-compact-project { display: flex; }
	:global([data-short-pane]) .task-title-row,
	:global([data-narrow-pane]) .task-title-row { flex-direction: row; align-items: center; justify-content: space-between; gap: 8px; }
	:global([data-short-pane]) .task-title-row h1,
	:global([data-narrow-pane]) .task-title-row h1 { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 16px; }
	:global([data-narrow-pane]) .task-header-metadata { flex-wrap: nowrap; overflow: hidden; white-space: nowrap; margin-top: 2px; }
	.task-action {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 34px;
		height: 34px;
		flex-shrink: 0;
		border-radius: 7px;
	}
	.task-action:hover { background: hsl(var(--accent)); }
	.task-action:focus-visible { outline: 2px solid hsl(var(--ring)); outline-offset: 2px; }
	.task-action:disabled { opacity: .45; cursor: wait; }
	.task-action[data-fork-session]:disabled:not([aria-busy='true']) { cursor: not-allowed; }
	.task-settings-menu :global([role='menuitem']) { min-height: 40px; }
	.task-sheet {
		width: min(560px, calc(100vw - 24px));
		max-height: calc(var(--planning-viewport-height, 100dvh) - 32px);
		margin: auto;
		padding: 0;
		border: 1px solid hsl(var(--border));
		border-radius: 16px;
		background: hsl(var(--background));
		color: hsl(var(--foreground));
		box-shadow: 0 22px 80px #0003;
	}
	.task-sheet[open] { display: flex; flex-direction: column; }
	.task-sheet::backdrop { background: #0006; }
	.task-sheet-header { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 12px 20px; border-bottom: 1px solid hsl(var(--border)); flex-shrink: 0; }
	.task-sheet-header h2 { font-size: 16px; font-weight: 600; }
	.task-sheet-content { min-height: 0; padding: 16px 20px; overflow-y: auto; overscroll-behavior: contain; }
	@media (max-width: 639px), (pointer: coarse) {
		.task-action { width: 44px; height: 44px; }
		.task-sheet button { min-height: 44px; }
		.task-settings-menu :global([role='menuitem']) { min-height: 44px; }
		.task-sheet :global(input), .task-sheet :global(textarea), .task-sheet :global(select) { font-size: 16px; }
	}
	@media (max-width: 639px) {
		.task-sheet { position: fixed; inset: auto 0; top: calc(var(--planning-viewport-top, 0px) + var(--planning-viewport-height, 100dvh)); transform: translateY(-100%); width: 100%; max-width: none; max-height: calc(var(--planning-viewport-height, 100dvh) - 12px); margin: 0; border-radius: 16px 16px 0 0; }
		.task-sheet-content { padding-bottom: max(20px, env(safe-area-inset-bottom)); }
	}
</style>
