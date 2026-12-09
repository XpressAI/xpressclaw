<script lang="ts">
	import { showMessage } from '$lib/userDialogs';
	import type { Snippet } from 'svelte';
	import { onMount } from 'svelte';
	import { beforeNavigate, goto } from '$app/navigation';
	import { page } from '$app/stores';
	import { agents, conversations as conversationsApi, projects as projectsApi, request, schedules as schedulesApi, tasks as tasksApi, workflows as workflowsApi } from '$lib/api';
	import type { Agent, Conversation, Project, Schedule, Task, Workflow } from '$lib/api';
	import { isLiveStreamConnected, isTransientRefreshError, subscribeLiveStreamStatus, subscribeLiveUpdates, type UiDomain } from '$lib/liveUpdates';
	import { PROJECT_CONTEXT_MENU_ITEMS, type ContextMenuItem } from '$lib/contextMenu';
	import { openWorkspaceWindow, WORKSPACE_WINDOW_PARAM } from '$lib/openWorkspaceWindow';
	import { PROJECT_MUTATION_EVENT, sortProjectsByRecency, type ProjectMutation } from '$lib/projectEvents';
	import { serverTimestampMs } from '$lib/serverTime';
	import { planningViewport } from '$lib/taskPlanning';
	import { revealActiveTab } from '$lib/tabStrip';
	import { workspaceViewport, type WorkspaceViewport } from '$lib/workspaceViewport';
	import { measureWorkspaceLayout, MIN_PANE_WIDTH, PANE_DIVIDER_WIDTH, regionStyle, visiblePaneStart, type WorkspaceLayout } from '$lib/workspaceLayout';
	import { agentRuntimeSummary, agentRuntimeTitle, timeAgo } from '$lib/utils';
	import {
		createWorkspaceTab,
		describeWorkspacePath,
		projectPath,
		sameWorkspaceTab,
		statusPriority,
		validWorkspacePane,
		workspaceId,
		workspacePath,
		WORKSPACE_OPEN_SPLIT_EVENT,
		TASK_FILE_SPLIT_MIN_PANE_WIDTH,
		type WorkspacePaneState,
		type WorkspaceOpenSplitDetail,
		type ProjectSection,
		type WorkspaceTab,
		type WorkspaceTabKind,
	} from '$lib/workspace';
	import { DragDropProvider } from '@dnd-kit/svelte';
	import type { DragEndEvent, DragMoveEvent } from '@dnd-kit/dom';
	import { isSortable } from '@dnd-kit/svelte/sortable';
	import { tabDragSensors } from '$lib/tabDrag';
	import ContextMenu from '../ContextMenu.svelte';
	import SortableTab from './SortableTab.svelte';
	import TabStripDropZone from './TabStripDropZone.svelte';
	import SidebarSettings from './SidebarSettings.svelte';
	import SidebarTasks from './SidebarTasks.svelte';
	import SidebarAutomations from './SidebarAutomations.svelte';
	import SidebarProjects from './SidebarProjects.svelte';
	import DesktopTitlebar from '../DesktopTitlebar.svelte';
	import WorkspaceStatusBar from './WorkspaceStatusBar.svelte';
	import WorkspacePane from './WorkspacePane.svelte';
	import WorkspaceCanvas from '$lib/components/canvas/WorkspaceCanvas.svelte';
	import type { WorkspaceViewMode } from '$lib/canvas';

	let { children, desktopTitlebar = false }: { children: Snippet; desktopTitlebar?: boolean } = $props();
	type WorkspaceContextMenu =
		| { kind: 'project'; agent: Agent; x: number; y: number }
		| { kind: 'tab'; paneId: string; tab: WorkspaceTab; x: number; y: number };

	const WORKSPACE_WINDOW_SESSION_KEY = 'xpressclaw.workspace.window-id';
	const requestedWorkspaceWindowId = validWorkspaceWindowId($page.url.searchParams.get(WORKSPACE_WINDOW_PARAM));
	const workspaceWindowId = resolveWorkspaceWindowId(requestedWorkspaceWindowId);
	const WORKSPACE_STORAGE_KEY = workspaceWindowId
		? `xpressclaw.workspace.v1.${workspaceWindowId}`
		: 'xpressclaw.workspace.v1';
	const CANVAS_STORAGE_KEY = workspaceWindowId
		? `xpressclaw.canvas.v1.${workspaceWindowId}`
		: 'xpressclaw.canvas.v1';
	const VIEW_MODE_STORAGE_KEY = workspaceWindowId
		? `xpressclaw.workspace.mode.${workspaceWindowId}`
		: 'xpressclaw.workspace.mode';
	const MAX_PANES = 4;
	const MAX_TABS = 10;
	let recencyClock = Date.now();
	const initialRoute = currentRoute();
	const initialDescription = describeWorkspacePath(initialRoute);
	const initialTab: WorkspaceTab = { id: 'initial-tab', status: null, lastActiveAt: nextTabRecency(), ...initialDescription };

	let panes = $state<WorkspacePaneState[]>([
		{ id: 'initial-pane', tabs: [initialTab], activeTabId: initialTab.id, width: 1 },
	]);
	let focusedPaneId = $state('initial-pane');
	let workspaceMode = $state<WorkspaceViewMode>('tabs');
	let canvasMounted = $state(false);
	let canvasRef = $state<{ openRoute: (route: string, preferredParentId?: string | null) => boolean }>();
	let workspaceReady = $state(false);
	let lastSyncedPath = '';
	let workspaceEl = $state<HTMLDivElement>();
	let viewport = $state<WorkspaceViewport>({ width: 0, segments: [] });
	let layout = $state<WorkspaceLayout>({ x: 0, y: 0, width: 0, capacity: 1, regions: [], axis: 'horizontal' });
	let paneWindowAnchor = $state(0);
	let layoutFrame = 0;
	let foldable = $derived(viewport.segments.length > 1);
	let paneStart = $derived(visiblePaneStart(paneWindowAnchor, Math.max(0, panes.findIndex(pane => pane.id === focusedPaneId)), panes.length, layout.capacity));
	let paneEnd = $derived(Math.min(panes.length, paneStart + layout.capacity));
	let showPaneTabs = $derived(layout.capacity > 1 || foldable || viewport.width >= 1024);
	let showGlobalTabs = $derived(!showPaneTabs || paneEnd - paneStart < panes.length);
	let focusedRegion = $derived(layout.regions[Math.max(0, panes.findIndex(pane => pane.id === focusedPaneId) - paneStart)]);
	let compactTabStrip = $state<HTMLDivElement>();
	let sidebarCollapsed = $state(false);
	let mobileMenuOpen = $state(false);
	let mobileMenuDialog = $state<HTMLDialogElement>();
	const navigationId = $props.id();
	let agentList = $state<Agent[]>([]);
	let projectList = $state<Project[]>([]);
	let conversationList = $state<Conversation[]>([]);
	let taskList = $state<Task[]>([]);
	let sidebarTaskList = $state<Task[]>([]);
	let tabTaskLookup = $state<Record<string, Task>>({});
	let tasksLoaded = $state(false);
	let tabTaskRetryNonce = $state(0);
	const inflightTabTaskIds = new Set<string>();
	const missingTabTaskIds = new Set<string>();
	let attentionSnapshot = $state<Task[]>([]);
	let showAllAttention = $state(false);
	let workflowList = $state<Workflow[]>([]);
	let scheduleList = $state<Schedule[]>([]);
	let workflowsLoaded = false;
	let workflowsDirty = false;
	let schedulesLoaded = false;
	let schedulesDirty = false;
	const nextDomainGen: Record<UiDomain, number> = {
		projects: 0,
		agents: 0,
		conversations: 0,
		tasks: 0,
		sessions: 0,
		schedules: 0,
		workflows: 0,
	};
	const appliedDomainGen: Record<UiDomain, number> = {
		projects: 0,
		agents: 0,
		conversations: 0,
		tasks: 0,
		sessions: 0,
		schedules: 0,
		workflows: 0,
	};
	let contextMenu = $state<WorkspaceContextMenu | null>(null);
	let projectMutationVersion = 0;
	const projectMutations = new Map<string, { version: number; mutation: ProjectMutation }>();

	let dockerAvailable = $state(true);
	let dockerInstalled = $state(true);
	let dockerCanStart = $state(false);
	let dockerStarting = $state(false);
	let dockerCheckInFlight = false;
	let serverConnected = $state(true);
	let connectionCheckInFlight = false;
	let firstConnectionFailureAt: number | null = null;
	const DISCONNECT_GRACE_MS = 12_000;
	const HEALTH_TIMEOUT_MS = 8000;

	let focusedPane = $derived(panes.find((pane) => pane.id === focusedPaneId) ?? panes[0]);
	let focusedTab = $derived(focusedPane?.tabs.find((tab) => tab.id === focusedPane.activeTabId) ?? focusedPane?.tabs[0] ?? null);
	let focusedTabId = $derived(focusedTab?.id);
	let openTabs = $derived(panes.flatMap((pane) => pane.tabs.map((tab, index) => ({
		paneId: pane.id,
		tab,
		index,
		isLast: index === pane.tabs.length - 1,
	}))));
	let hasWorkflowTab = $derived(openTabs.some(({ tab }) => tab.kind === 'workflow'));
	let sidebarCategory = $derived(tabCategory(focusedTab?.kind));
	let sidebarTitle = $derived(sidebarCategory === 'tasks'
		? 'Tasks'
		: sidebarCategory === 'automations'
			? 'Automations'
			: sidebarCategory === 'settings' ? 'Settings' : 'Projects');
	let focusedTaskId = $derived(focusedTab?.kind === 'task' ? focusedTab.resourceId : null);
	let focusedWorkflowId = $derived(focusedTab?.kind === 'workflow' ? focusedTab.resourceId : null);
	let attentionTasks = $derived([...attentionSnapshot]
		.sort((left, right) => statusPriority(right.activity_status ?? right.status) - statusPriority(left.activity_status ?? left.status)
			|| (serverTimestampMs(right.updated_at) ?? 0) - (serverTimestampMs(left.updated_at) ?? 0)));
	function lookupKnownTask(id: string | null | undefined): Task | null {
		if (!id) return null;
		return taskList.find((candidate) => candidate.id === id)
			?? sidebarTaskList.find((candidate) => candidate.id === id)
			?? tabTaskLookup[id]
			?? null;
	}
	let focusedAgent = $derived((() => {
		if (!focusedTab) return null;
		if (focusedTab.kind === 'agent') return agentList.find((agent) => agent.id === focusedTab.resourceId) ?? null;
		if (focusedTab.kind === 'task') {
			const task = lookupKnownTask(focusedTab.resourceId);
			return agentList.find((agent) => agent.id === task?.agent_id) ?? null;
		}
		return null;
	})());
	let focusedConversation = $derived(focusedTab?.kind === 'conversation'
		? conversationList.find((conversation) => conversation.id === focusedTab.resourceId) ?? null
		: null);
	let activeProjectId = $derived((() => {
		if (!focusedTab) return null;
		if (focusedTab.kind === 'project') return focusedTab.resourceId;
		if (focusedConversation) return focusedConversation.project_id;
		if (focusedAgent) return focusedAgent.project_id;
		if (focusedTab.kind === 'task') {
			const task = lookupKnownTask(focusedTab.resourceId);
			const conversation = conversationList.find((candidate) => candidate.id === task?.conversation_id);
			return task?.project_id ?? conversation?.project_id ?? agentList.find((agent) => agent.id === task?.agent_id)?.project_id ?? null;
		}
		return null;
	})());
	let focusedProject = $derived(projectList.find((project) => project.id === activeProjectId) ?? null);
	let canvasTasks = $derived(
		[...new Map([...taskList, ...sidebarTaskList, ...Object.values(tabTaskLookup)].map((task) => [task.id, task])).values()]
	);

	function setWorkspaceMode(mode: WorkspaceViewMode) {
		workspaceMode = mode;
		if (mode === 'canvas') canvasMounted = true;
		try {
			workspaceStateStorage().setItem(VIEW_MODE_STORAGE_KEY, mode);
		} catch {}
		if (mode === 'tabs' && currentRoute() === '/canvas') {
			const nextTab = activeTabFor(focusedPane ?? panes[0]);
			const target = nextTab?.path && nextTab.path !== '/canvas' ? nextTab.path : '/';
			lastSyncedPath = target;
			void goto(target, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function openRouteInTabs(route: string) {
		setWorkspaceMode('tabs');
		openPath(route, true);
	}

	const utilityTabs: { kind: WorkspaceTabKind; label: string; href: string; icon: string }[] = [
		{ kind: 'projects', label: 'Projects', href: '/projects', icon: 'M3.75 6.75v10.5A2.25 2.25 0 006 19.5h12a2.25 2.25 0 002.25-2.25V8.25A2.25 2.25 0 0018 6h-5.25L10.5 3.75H6A2.25 2.25 0 003.75 6z' },
		{ kind: 'tasks', label: 'Tasks', href: '/tasks', icon: 'M9 5H7a2 2 0 00-2 2v12a2 2 0 002 2h10a2 2 0 002-2V7a2 2 0 00-2-2h-2M9 5a2 2 0 002 2h2a2 2 0 002-2M9 5a2 2 0 012-2h2a2 2 0 012 2m-6 9l2 2 4-4' },
		{ kind: 'automations', label: 'Automations', href: '/automations', icon: 'M3.75 6.75h16.5M3.75 12h16.5m-16.5 5.25h16.5' },
		{ kind: 'settings', label: 'Settings', href: '/settings', icon: 'M9.594 3.94c.09-.542.56-.94 1.11-.94h2.593c.55 0 1.02.398 1.11.94l.213 1.281c.063.374.313.686.645.87.074.04.147.083.22.127.324.196.72.257 1.075.124l1.217-.456a1.125 1.125 0 011.37.49l1.296 2.247a1.125 1.125 0 01-.26 1.431l-1.003.827c-.293.24-.438.613-.431.992a6.759 6.759 0 010 .255c-.007.378.138.75.43.99l1.005.828c.424.35.534.954.26 1.43l-1.298 2.247a1.125 1.125 0 01-1.369.491l-1.217-.456c-.355-.133-.75-.072-1.076.124a6.57 6.57 0 01-.22.128c-.331.183-.581.495-.644.869l-.213 1.28c-.09.543-.56.941-1.11.941h-2.594c-.55 0-1.02-.398-1.11-.94l-.213-1.281c-.062-.374-.312-.686-.644-.87a6.52 6.52 0 01-.22-.127c-.325-.196-.72-.257-1.076-.124l-1.217.456a1.125 1.125 0 01-1.369-.49l-1.297-2.247a1.125 1.125 0 01.26-1.431l1.004-.827c.292-.24.437-.613.43-.992a6.932 6.932 0 010-.255c.007-.378-.138-.75-.43-.99l-1.004-.828a1.125 1.125 0 01-.26-1.43l1.297-2.247a1.125 1.125 0 011.37-.491l1.216.456c.356.133.751.072 1.076-.124.072-.044.146-.087.22-.128.332-.183.582-.495.644-.869l.214-1.281z M15 12a3 3 0 11-6 0 3 3 0 016 0z' },
	];

	beforeNavigate((navigation) => {
		if (!workspaceReady || navigation.willUnload || !navigation.to?.url) return;
		const route = routeFromUrl(navigation.to.url);
		if (workspaceMode === 'canvas' && (navigation.type === 'link' || navigation.type === 'goto')) {
			if (route === '/canvas') {
				lastSyncedPath = route;
				return;
			}
			if (workspacePath(route)) {
				if (canvasRef?.openRoute(route)) {
					navigation.cancel();
					closeMobileMenu();
					return;
				}
				setWorkspaceMode('tabs');
			}
		}
		if (navigation.type !== 'link') return;
		if (route === '/canvas') {
			setWorkspaceMode('canvas');
			lastSyncedPath = route;
			return;
		}
		if (!workspacePath(route) || route === lastSyncedPath) return;
		lastSyncedPath = route;
		openPath(route, false);
	});

	$effect(() => {
		const route = currentRoute();
		if (!workspaceReady || !workspacePath(route) || route === lastSyncedPath) return;
		if (route === '/canvas') {
			setWorkspaceMode('canvas');
			lastSyncedPath = route;
			return;
		}
		if (workspaceMode === 'canvas') {
			if (canvasRef?.openRoute(route)) {
				lastSyncedPath = route;
				return;
			}
			setWorkspaceMode('tabs');
		}
		lastSyncedPath = route;
		openPath(route, false);
	});

	$effect(() => { paneWindowAnchor = paneStart; });

	function measureLayout() {
		layoutFrame = 0;
		if (!workspaceEl) return;
		const next = measureWorkspaceLayout(workspaceEl.getBoundingClientRect(), viewport.segments);
		if (JSON.stringify(next) !== JSON.stringify(layout)) layout = next;
	}

	function scheduleLayout() {
		if (!layoutFrame) layoutFrame = requestAnimationFrame(measureLayout);
	}

	function updateViewport(next: WorkspaceViewport) {
		viewport = next;
		scheduleLayout();
	}

	$effect(() => {
		if (!workspaceEl) return;
		const observer = new ResizeObserver(scheduleLayout);
		observer.observe(workspaceEl);
		scheduleLayout();
		return () => { observer.disconnect(); cancelAnimationFrame(layoutFrame); layoutFrame = 0; };
	});

	$effect(() => {
		focusedPaneId;
		focusedTabId;
		if (!compactTabStrip) return;
		const frame = window.requestAnimationFrame(() => {
			if (compactTabStrip) revealActiveTab(compactTabStrip);
		});
		return () => window.cancelAnimationFrame(frame);
	});

	$effect(() => {
		if (mobileMenuOpen && mobileMenuDialog && !mobileMenuDialog.open) mobileMenuDialog.showModal();
	});

	function keepNavigationFocus(event: KeyboardEvent) {
		if (event.key !== 'Tab' || event.defaultPrevented || !mobileMenuDialog) return;
		const controls = Array.from(mobileMenuDialog.querySelectorAll<HTMLElement>('a[href], button, [tabindex]'))
			.filter((element) => element.tabIndex >= 0 && !element.matches(':disabled') && element.getClientRects().length > 0);
		const first = controls[0];
		const last = controls.at(-1);
		if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last?.focus(); }
		else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first?.focus(); }
	}

	function closeMobileMenu() {
		contextMenu = null;
		mobileMenuDialog?.close();
		mobileMenuOpen = false;
	}

	function validWorkspaceWindowId(value: string | null): string | null {
		return value && /^workspace-\d+-\d+$/.test(value) ? value : null;
	}

	function resolveWorkspaceWindowId(requestedId: string | null): string | null {
		try {
			if (requestedId) sessionStorage.setItem(WORKSPACE_WINDOW_SESSION_KEY, requestedId);
			return requestedId ?? validWorkspaceWindowId(sessionStorage.getItem(WORKSPACE_WINDOW_SESSION_KEY));
		} catch {
			return null;
		}
	}

	function routeFromUrl(url: URL): string {
		const search = new URLSearchParams(url.search);
		search.delete(WORKSPACE_WINDOW_PARAM);
		const query = search.toString();
		return `${url.pathname}${query ? `?${query}` : ''}${url.hash}`;
	}

	function currentRoute(): string {
		return routeFromUrl($page.url);
	}

	function workspaceStateStorage(): Storage {
		return workspaceWindowId ? sessionStorage : localStorage;
	}

	function activeTabFor(pane: WorkspacePaneState): WorkspaceTab {
		return pane.tabs.find((tab) => tab.id === pane.activeTabId) ?? pane.tabs[0];
	}

	function nextTabRecency(): number {
		recencyClock = Math.max(Date.now(), recencyClock + 1);
		return recencyClock;
	}

	function tabKey(paneId: string, tabId: string): string {
		return `${paneId}:${tabId}`;
	}

	function enforceTabLimit(nextPanes: WorkspacePaneState[]): WorkspacePaneState[] {
		const openCount = nextPanes.reduce((count, pane) => count + pane.tabs.length, 0);
		if (openCount <= MAX_TABS) return nextPanes;

		const activeKeys = new Set(nextPanes.map((pane) => tabKey(pane.id, activeTabFor(pane).id)));
		let order = 0;
		const evictionCandidates = nextPanes
			.flatMap((pane) => pane.tabs.map((tab) => ({ paneId: pane.id, tab, order: order++ })))
			.filter((item) => !activeKeys.has(tabKey(item.paneId, item.tab.id)))
			.sort((left, right) => left.tab.lastActiveAt - right.tab.lastActiveAt || left.order - right.order);
		const evicted = new Set(
			evictionCandidates
				.slice(0, openCount - MAX_TABS)
				.map((item) => tabKey(item.paneId, item.tab.id)),
		);

		return nextPanes.map((pane) => ({
			...pane,
			tabs: pane.tabs.filter((tab) => !evicted.has(tabKey(pane.id, tab.id))),
		}));
	}

	function persistWorkspace() {
		if (!workspaceReady) return;
		try {
			workspaceStateStorage().setItem(WORKSPACE_STORAGE_KEY, JSON.stringify({ panes, focusedPaneId }));
			localStorage.setItem('xpressclaw.sidebar.collapsed', String(sidebarCollapsed));
		} catch {}
	}

	function projectStatus(agent: Agent): string {
		const statuses = [agent.status, ...taskList.filter((task) => task.agent_id === agent.id && !['completed', 'cancelled'].includes(task.status)).map((task) => task.status)];
		return statuses.reduce((highest, status) => statusPriority(status) > statusPriority(highest) ? status : highest, agent.status);
	}

	function decorateTab(tab: WorkspaceTab): WorkspaceTab {
		const description = describeWorkspacePath(tab.path);
		if (description.kind === 'task') {
			const task = lookupKnownTask(description.resourceId);
			return { ...tab, ...description, title: task?.title ?? tab.title ?? 'Task', status: task?.status ?? tab.status };
		}
		if (description.kind === 'project') {
			const project = projectList.find((candidate) => candidate.id === description.resourceId);
			return { ...tab, ...description, title: project?.name || tab.title || 'Project', status: null };
		}
		if (description.kind === 'agent') {
			const agent = agentList.find((candidate) => candidate.id === description.resourceId);
			return { ...tab, ...description, title: agent?.title || agent?.name || tab.title || 'Agent', status: agent ? projectStatus(agent) : tab.status };
		}
		if (description.kind === 'conversation') {
			const conversation = conversationList.find((candidate) => candidate.id === description.resourceId);
			return { ...tab, ...description, title: conversation?.title || tab.title || 'Conversation', status: null };
		}
		if (description.kind === 'workflow') {
			const workflow = workflowList.find((candidate) => candidate.id === description.resourceId);
			return { ...tab, ...description, title: workflow?.name ?? tab.title ?? 'Workflow', status: null };
		}
		return { ...tab, ...description, status: null };
	}

	function refreshTabMetadata() {
		panes = panes.map((pane) => ({ ...pane, tabs: pane.tabs.map(decorateTab) }));
		persistWorkspace();
	}

	function openPath(route: string, navigate = true) {
		if (!workspacePath(route)) return;
		let paneIndex = Math.max(0, panes.findIndex((pane) => pane.id === focusedPaneId));
		let tabIndex = panes[paneIndex]?.tabs.findIndex((tab) => sameWorkspaceTab(tab, route)) ?? -1;

		if (tabIndex < 0) {
			const existingPaneIndex = panes.findIndex((pane) => pane.tabs.some((tab) => sameWorkspaceTab(tab, route)));
			if (existingPaneIndex >= 0) {
				paneIndex = existingPaneIndex;
				tabIndex = panes[paneIndex].tabs.findIndex((tab) => sameWorkspaceTab(tab, route));
			}
		}

		if (tabIndex >= 0) {
			const pane = panes[paneIndex];
			const existing = pane.tabs[tabIndex];
			const updated = decorateTab({ ...existing, ...describeWorkspacePath(route), lastActiveAt: nextTabRecency() });
			panes = panes.map((candidate, index) => index === paneIndex ? {
				...candidate,
				tabs: candidate.tabs.map((tab) => tab.id === existing.id ? updated : tab),
				activeTabId: existing.id,
			} : candidate);
			focusedPaneId = pane.id;
		} else {
			const tab = decorateTab({ ...createWorkspaceTab(route), lastActiveAt: nextTabRecency() });
			const pane = panes[paneIndex];
			panes = panes.map((candidate, index) => index === paneIndex
				? { ...candidate, tabs: [...candidate.tabs, tab], activeTabId: tab.id }
				: candidate);
			focusedPaneId = pane.id;
		}
		panes = enforceTabLimit(panes);

		persistWorkspace();
		if (navigate && currentRoute() !== route) {
			lastSyncedPath = route;
			goto(route, { keepFocus: true, noScroll: true });
		}
	}

	function activateTab(paneId: string, tab: WorkspaceTab) {
		const activatedAt = nextTabRecency();
		panes = panes.map((pane) => pane.id === paneId ? {
			...pane,
			activeTabId: tab.id,
			tabs: pane.tabs.map((candidate) => candidate.id === tab.id ? { ...candidate, lastActiveAt: activatedAt } : candidate),
		} : pane);
		focusedPaneId = paneId;
		persistWorkspace();
		if (currentRoute() !== tab.path) {
			lastSyncedPath = tab.path;
			goto(tab.path, { keepFocus: true, noScroll: true });
		}
	}

	function focusPane(paneId: string) {
		if (focusedPaneId === paneId) return;
		focusedPaneId = paneId;
		const pane = panes.find((candidate) => candidate.id === paneId);
		const tab = pane ? activeTabFor(pane) : null;
		if (tab) {
			const activatedAt = nextTabRecency();
			panes = panes.map((candidate) => candidate.id === paneId ? {
				...candidate,
				tabs: candidate.tabs.map((paneTab) => paneTab.id === tab.id ? { ...paneTab, lastActiveAt: activatedAt } : paneTab),
			} : candidate);
		}
		persistWorkspace();
		if (tab && currentRoute() !== tab.path) {
			lastSyncedPath = tab.path;
			goto(tab.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function closeTab(paneId: string, tab: WorkspaceTab) {
		const paneIndex = panes.findIndex((pane) => pane.id === paneId);
		if (paneIndex < 0) return;
		const pane = panes[paneIndex];
		const tabIndex = pane.tabs.findIndex((candidate) => candidate.id === tab.id);
		const wasActive = pane.activeTabId === tab.id;
		const remaining = pane.tabs.filter((candidate) => candidate.id !== tab.id);

		if (remaining.length === 0 && panes.length > 1) {
			panes = panes.filter((candidate) => candidate.id !== paneId);
			const nextPane = panes[Math.min(paneIndex, panes.length - 1)];
			focusedPaneId = nextPane.id;
		} else if (remaining.length === 0) {
			const home = { ...createWorkspaceTab('/'), lastActiveAt: nextTabRecency() };
			panes = [{ ...pane, tabs: [home], activeTabId: home.id }];
			focusedPaneId = pane.id;
		} else {
			const nextActive = wasActive ? remaining[Math.min(tabIndex, remaining.length - 1)].id : pane.activeTabId;
			panes = panes.map((candidate) => candidate.id === paneId ? { ...candidate, tabs: remaining, activeTabId: nextActive } : candidate);
		}

		const nextFocusedPane = panes.find((candidate) => candidate.id === focusedPaneId) ?? panes[0];
		const nextTab = activeTabFor(nextFocusedPane);
		if (wasActive) {
			const activatedAt = nextTabRecency();
			panes = panes.map((candidate) => candidate.id === nextFocusedPane.id ? {
				...candidate,
				tabs: candidate.tabs.map((paneTab) => paneTab.id === nextTab.id ? { ...paneTab, lastActiveAt: activatedAt } : paneTab),
			} : candidate);
		}
		persistWorkspace();
		if (currentRoute() !== nextTab.path) {
			lastSyncedPath = nextTab.path;
			goto(nextTab.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function closeOtherTabs(paneId: string, tab: WorkspaceTab) {
		const pane = panes.find((candidate) => candidate.id === paneId);
		const target = pane?.tabs.find((candidate) => candidate.id === tab.id);
		if (!pane || !target || pane.tabs.length <= 1) return;

		const activatedTarget = { ...target, lastActiveAt: nextTabRecency() };
		panes = panes.map((candidate) => candidate.id === paneId
			? { ...candidate, tabs: [activatedTarget], activeTabId: activatedTarget.id }
			: candidate);
		focusedPaneId = paneId;
		persistWorkspace();
		if (currentRoute() !== activatedTarget.path) {
			lastSyncedPath = activatedTarget.path;
			goto(activatedTarget.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function closeAllTabs(paneId: string) {
		const paneIndex = panes.findIndex((pane) => pane.id === paneId);
		if (paneIndex < 0) return;

		if (panes.length > 1) {
			panes = panes.filter((pane) => pane.id !== paneId);
			focusedPaneId = panes[Math.min(paneIndex, panes.length - 1)].id;
		} else {
			const pane = panes[0];
			const home = { ...createWorkspaceTab('/'), lastActiveAt: nextTabRecency() };
			panes = [{ ...pane, tabs: [home], activeTabId: home.id }];
			focusedPaneId = pane.id;
		}

		const nextPane = panes.find((pane) => pane.id === focusedPaneId) ?? panes[0];
		const nextTab = activeTabFor(nextPane);
		const activatedAt = nextTabRecency();
		panes = panes.map((pane) => pane.id === nextPane.id ? {
			...pane,
			tabs: pane.tabs.map((tab) => tab.id === nextTab.id ? { ...tab, lastActiveAt: activatedAt } : tab),
		} : pane);
		persistWorkspace();
		if (currentRoute() !== nextTab.path) {
			lastSyncedPath = nextTab.path;
			goto(nextTab.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function moveTab(fromPaneId: string, tabId: string, toPaneId: string, insertIndex: number) {
		const fromPaneIndex = panes.findIndex((pane) => pane.id === fromPaneId);
		const toPaneIndex = panes.findIndex((pane) => pane.id === toPaneId);
		if (fromPaneIndex < 0 || toPaneIndex < 0) return;
		const sourcePane = panes[fromPaneIndex];
		const fromTabIndex = sourcePane.tabs.findIndex((candidate) => candidate.id === tabId);
		if (fromTabIndex < 0) return;
		const tab = sourcePane.tabs[fromTabIndex];

		if (fromPaneId === toPaneId) {
			const targetIndex = Math.min(
				Math.max(insertIndex > fromTabIndex ? insertIndex - 1 : insertIndex, 0),
				sourcePane.tabs.length - 1,
			);
			if (targetIndex === fromTabIndex) return;
			const reordered = sourcePane.tabs.filter((candidate) => candidate.id !== tabId);
			reordered.splice(targetIndex, 0, tab);
			panes = panes.map((pane, index) => index === fromPaneIndex ? { ...pane, tabs: reordered } : pane);
			persistWorkspace();
			return;
		}

		const moved = { ...tab, lastActiveAt: nextTabRecency() };
		const remaining = sourcePane.tabs.filter((candidate) => candidate.id !== tabId);
		const nextPanes: WorkspacePaneState[] = [];
		panes.forEach((pane, index) => {
			if (index === fromPaneIndex) {
				// An emptied pane is dropped, matching closeTab; persisted panes always hold a tab.
				if (remaining.length === 0) return;
				nextPanes.push({
					...pane,
					tabs: remaining,
					activeTabId: pane.activeTabId === tabId
						? remaining[Math.min(fromTabIndex, remaining.length - 1)].id
						: pane.activeTabId,
				});
				return;
			}
			if (index === toPaneIndex) {
				const tabs = [...pane.tabs];
				tabs.splice(Math.min(Math.max(insertIndex, 0), tabs.length), 0, moved);
				nextPanes.push({ ...pane, tabs, activeTabId: moved.id });
				return;
			}
			nextPanes.push(pane);
		});

		panes = enforceTabLimit(nextPanes);
		focusedPaneId = toPaneId;
		persistWorkspace();
		if (currentRoute() !== moved.path) {
			lastSyncedPath = moved.path;
			goto(moved.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function moveTabToNewSplit(paneId: string, tab: WorkspaceTab) {
		if (!canCreatePane()) return;
		const paneIndex = panes.findIndex((pane) => pane.id === paneId);
		if (paneIndex < 0) return;
		const source = panes[paneIndex];
		const tabIndex = source.tabs.findIndex((candidate) => candidate.id === tab.id);
		if (tabIndex < 0) return;
		const remaining = source.tabs.filter((candidate) => candidate.id !== tab.id);
		if (remaining.length === 0 && panes.length === 1) return;

		const moved = { ...tab, lastActiveAt: nextTabRecency() };
		const nextPane: WorkspacePaneState = { id: workspaceId('pane'), tabs: [moved], activeTabId: moved.id, width: 1 };
		panes = enforceTabLimit([
			...panes.slice(0, paneIndex),
			...(remaining.length > 0 ? [{
				...source,
				tabs: remaining,
				activeTabId: source.activeTabId === tab.id
					? remaining[Math.min(tabIndex, remaining.length - 1)].id
					: source.activeTabId,
			}] : []),
			nextPane,
			...panes.slice(paneIndex + 1),
		].map((candidate) => ({ ...candidate, width: 1 })));
		focusedPaneId = nextPane.id;
		persistWorkspace();
		if (currentRoute() !== moved.path) {
			lastSyncedPath = moved.path;
			goto(moved.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	// dnd-kit reports the settled position on its source, so a single drag-end
	// handler covers reordering inside a pane and moving between panes. The
	// group is the pane id, which is what makes cross-pane drops fall out for
	// free rather than needing their own drop targets.
	// Tabs reorder live while dragging, which is also what keeps dnd-kit's own
	// indices in step: it reads them back from the rendered order. Drag end then
	// only has to settle focus and persistence.
	// Where the dragged tab would land. Only an indicator is drawn from this;
	// the pane list is untouched until the drop, so nothing else in the
	// workspace can observe, persist or navigate from a drag in flight.
	let dropPreview = $state<{ paneId: string; index: number } | null>(null);

	function tabGroups(): Record<string, string[]> {
		const groups: Record<string, string[]> = {};
		for (const pane of panes) groups[pane.id] = pane.tabs.map((tab) => tab.id);
		return groups;
	}

	function applyTabGroups(next: Record<string, string[]>) {
		const byId = new Map(panes.flatMap((pane) => pane.tabs).map((tab) => [tab.id, tab]));
		panes = panes.map((pane) => {
			const ids = next[pane.id];
			if (!ids) return pane;
			const tabs = ids
				.map((id) => byId.get(id))
				.filter((tab): tab is WorkspaceTab => Boolean(tab));
			return { ...pane, tabs };
		});
	}

	/**
	 * Where a release actually landed, measured from the pointer.
	 *
	 * The resolved drop target cannot be trusted for this: it is recomputed on a
	 * collision pass that does not always run for the last stretch of a drag, so
	 * a release over one pane's strip can still report the tab the drag started
	 * from. Reading the pointer against live rectangles is what the user saw.
	 */
	function releaseTarget(
		point: { x: number; y: number } | undefined,
		tabId: string,
	): { paneId: string; index: number } | null {
		if (!point) return null;
		// Both strips are always rendered and one is hidden by a breakpoint, and
		// the compact strip carries the last pane's id, so they can collide.
		// Matching on measured geometry picks whichever one the pointer is
		// actually over, because a hidden strip has no area.
		for (const strip of document.querySelectorAll<HTMLElement>('[data-workspace-tab-strip]')) {
			const bounds = strip.getBoundingClientRect();
			if (bounds.width === 0 || !containsPoint(bounds, point)) continue;
			// The dragged tab is not its own neighbour, in any of the three forms
			// it can take: the copy tracking the cursor, the placeholder standing
			// in for it, and the original still in place when no preview has run.
			const neighbours = [...strip.querySelectorAll<HTMLElement>('[data-workspace-tab]')]
				.filter((tab) => !tab.hasAttribute('data-dnd-dragging')
					&& !tab.hasAttribute('data-dnd-placeholder')
					&& tab.dataset.workspaceTabId !== tabId);
			// The compact strip holds every pane's tabs, so its own pane id only
			// describes its trailing space. A drop onto a tab belongs to whichever
			// pane owns that tab.
			const hovered = neighbours.find((tab) => containsPoint(tab.getBoundingClientRect(), point));
			const paneId = (hovered ? paneIdForTab(hovered.dataset.workspaceTabId) : undefined)
				?? strip.dataset.workspacePaneId;
			if (!paneId) continue;
			// Count only that pane's neighbours the pointer has passed the middle
			// of, so a shared strip does not mix indices across panes.
			const index = neighbours.filter((tab) => {
				if (paneIdForTab(tab.dataset.workspaceTabId) !== paneId) return false;
				const rect = tab.getBoundingClientRect();
				return point.x >= rect.left + rect.width / 2;
			}).length;
			return { paneId, index };
		}
		return null;
	}

	function paneIdForTab(tabId: string | undefined): string | undefined {
		if (!tabId) return undefined;
		return panes.find((pane) => pane.tabs.some((tab) => tab.id === tabId))?.id;
	}

	function containsPoint(bounds: DOMRect, point: { x: number; y: number }): boolean {
		return point.x >= bounds.left && point.x < bounds.right
			&& point.y >= bounds.top && point.y < bounds.bottom;
	}

	/** Move `tabId` to the end of `paneId`, or null when it is already there. */
	function movedToPane(paneId: string, tabId: string, index: number): Record<string, string[]> | null {
		const groups = tabGroups();
		if (!groups[paneId]) return null;
		const next: Record<string, string[]> = {};
		for (const [candidate, ids] of Object.entries(groups)) {
			next[candidate] = ids.filter((id) => id !== tabId);
		}
		const destination = next[paneId];
		const at = Math.min(Math.max(index, 0), destination.length);
		next[paneId] = [...destination.slice(0, at), tabId, ...destination.slice(at)];
		const unchanged = Object.entries(groups).every(([candidate, ids]) =>
			ids.length === next[candidate].length
			&& ids.every((id, position) => id === next[candidate][position]));
		return unchanged ? null : next;
	}

	function dragPoint(event: DragMoveEvent | DragEndEvent): { x: number; y: number } {
		// dragmove is dispatched before dnd-kit commits its new position. A whole
		// burst of pointer moves can be coalesced into this one event in WebKit.
		if ('to' in event && event.to) return event.to;
		const current = event.operation.position.current;
		if ('by' in event && event.by) {
			return { x: current.x + event.by.x, y: current.y + event.by.y };
		}
		// A pointer can be released before its last scheduled dragmove runs.
		// Keyboard drops have no pointer coordinates and use the committed position.
		if (event.nativeEvent instanceof MouseEvent) {
			return { x: event.nativeEvent.clientX, y: event.nativeEvent.clientY };
		}
		return current;
	}

	function handleTabDragMove(event: DragMoveEvent) {
		const { source } = event.operation;
		if (!isSortable(source)) return;
		dropPreview = releaseTarget(dragPoint(event), String(source.id));
	}

	function handleTabDragEnd(event: DragEndEvent) {
		const { source } = event.operation;
		dropPreview = null;
		if (!isSortable(source)) return;
		const tabId = String(source.id);
		const release = releaseTarget(dragPoint(event), tabId);
		// Nothing moved while the drag was in flight, so abandoning it is simply
		// declining to move anything now.
		if (event.canceled || !release) return;

		const from = panes.find((pane) => pane.tabs.some((tab) => tab.id === tabId));
		const fromIndex = from?.tabs.findIndex((tab) => tab.id === tabId) ?? 0;
		const positioned = movedToPane(release.paneId, tabId, release.index);
		if (!positioned) return;
		applyTabGroups(positioned);

		const toPane = panes.find((pane) => pane.tabs.some((tab) => tab.id === tabId));
		if (!toPane) return;

		// A reorder inside one pane leaves focus and the active tab alone; only a
		// move between panes activates the tab and follows it, matching moveTab.
		if (from?.id === toPane.id) {
			persistWorkspace();
			return;
		}

		const moved = { ...toPane.tabs.find((tab) => tab.id === tabId)!, lastActiveAt: nextTabRecency() };
		panes = enforceTabLimit(panes
			.filter((pane) => pane.tabs.length > 0)
			.map((pane) => pane.id === toPane.id
				? { ...pane, tabs: pane.tabs.map((tab) => tab.id === tabId ? moved : tab), activeTabId: tabId }
				// The pane that lost the tab keeps the neighbour at that slot, or
				// the one before it, rather than jumping to its first tab.
				: pane.activeTabId === tabId
					? { ...pane, activeTabId: pane.tabs[Math.min(fromIndex, pane.tabs.length - 1)]?.id ?? pane.activeTabId }
					: pane));
		focusedPaneId = toPane.id;
		persistWorkspace();
		if (currentRoute() !== moved.path) {
			lastSyncedPath = moved.path;
			goto(moved.path, { replaceState: true, keepFocus: true, noScroll: true });
		}
	}

	function showProjectContextMenu(event: MouseEvent, agent: Agent) {
		event.preventDefault();
		event.stopPropagation();
		contextMenu = { kind: 'project', agent, x: event.clientX, y: event.clientY };
	}

	function showTabContextMenu(event: MouseEvent, paneId: string, tab: WorkspaceTab) {
		event.preventDefault();
		event.stopPropagation();
		contextMenu = { kind: 'tab', paneId, tab, x: event.clientX, y: event.clientY };
	}

	function contextMenuItems(target: WorkspaceContextMenu): ContextMenuItem[] {
		if (target.kind === 'project') return PROJECT_CONTEXT_MENU_ITEMS;
		const pane = panes.find((candidate) => candidate.id === target.paneId);
		const tabIndex = pane?.tabs.findIndex((candidate) => candidate.id === target.tab.id) ?? -1;
		return [
			{ id: 'move-tab-left', label: 'Move Left', disabled: tabIndex <= 0 },
			{ id: 'move-tab-right', label: 'Move Right', disabled: !pane || tabIndex < 0 || tabIndex >= pane.tabs.length - 1 },
			{
				id: 'move-tab-to-split',
				label: 'Move to New Split',
				disabled: !canCreatePane() || (panes.length === 1 && (pane?.tabs.length ?? 0) <= 1),
			},
			{ id: 'close-tab', label: 'Close Tab', separatorBefore: true },
			{ id: 'close-other-tabs', label: 'Close Other Tabs', disabled: !pane || pane.tabs.length <= 1 },
			{ id: 'close-all-tabs', label: 'Close All Tabs' },
			{ id: 'open-new-window', label: 'Open in New Window', separatorBefore: true },
		];
	}

	function launchWorkspaceWindow(path: string, title: string) {
		void openWorkspaceWindow(path, title).catch((error) => {
			console.error('failed to open workspace window', error);
			void showMessage(error instanceof Error ? error.message : 'Could not open the window.');
		});
	}

	function selectContextMenuItem(target: WorkspaceContextMenu, action: string) {
		if (target.kind === 'tab') {
			const pane = panes.find((candidate) => candidate.id === target.paneId);
			const tabIndex = pane?.tabs.findIndex((candidate) => candidate.id === target.tab.id) ?? -1;
			if (action === 'move-tab-left' && tabIndex > 0) moveTab(target.paneId, target.tab.id, target.paneId, tabIndex - 1);
			else if (action === 'move-tab-right' && tabIndex >= 0) moveTab(target.paneId, target.tab.id, target.paneId, tabIndex + 2);
			else if (action === 'move-tab-to-split') moveTabToNewSplit(target.paneId, target.tab);
			else if (action === 'close-tab') closeTab(target.paneId, target.tab);
			else if (action === 'close-other-tabs') closeOtherTabs(target.paneId, target.tab);
			else if (action === 'close-all-tabs') closeAllTabs(target.paneId);
			else if (action === 'open-new-window') launchWorkspaceWindow(target.tab.path, target.tab.title);
			return;
		}

		closeMobileMenu();
		if (action === 'open-new-window') {
			launchWorkspaceWindow(projectPath(target.agent.id), target.agent.title || target.agent.name);
			return;
		}

		const sections: Record<string, ProjectSection> = {
			'open-tasks': 'tasks',
			'open-schedules': 'schedules',
			'open-runner': 'runner',
			'open-workspace': 'workspace',
		};
		const section = sections[action];
		if (section) openPath(projectPath(target.agent.id, section));
	}

	function splitPane(paneId: string) {
		if (!canCreatePane()) return;
		const paneIndex = panes.findIndex((pane) => pane.id === paneId);
		if (paneIndex < 0) return;
		const pane = panes[paneIndex];
		const source = activeTabFor(pane);
		const clone = { ...source, id: workspaceId('tab'), lastActiveAt: nextTabRecency() };
		const nextPane: WorkspacePaneState = { id: workspaceId('pane'), tabs: [clone], activeTabId: clone.id, width: 1 };
		panes = [
			...panes.slice(0, paneIndex),
			pane,
			nextPane,
			...panes.slice(paneIndex + 1),
		].map((candidate) => ({ ...candidate, width: 1 }));
		focusedPaneId = nextPane.id;
		panes = enforceTabLimit(panes);
		persistWorkspace();
	}

	function canCreatePane(minimumPaneWidth = MIN_PANE_WIDTH): boolean {
		if (panes.length >= MAX_PANES) return false;
		if (layout.regions.length) {
			return panes.length < layout.regions.length && (minimumPaneWidth === MIN_PANE_WIDTH
				|| layout.regions.every(region => region.width >= minimumPaneWidth));
		}
		return (layout.width - panes.length * PANE_DIVIDER_WIDTH) / (panes.length + 1) >= minimumPaneWidth;
	}

	function openPathInSplit(route: string, minimumPaneWidth = TASK_FILE_SPLIT_MIN_PANE_WIDTH) {
		if (!workspacePath(route)) return;
		if (!canCreatePane(minimumPaneWidth)) {
			openPath(route);
			return;
		}
		const paneIndex = Math.max(0, panes.findIndex((pane) => pane.id === focusedPaneId));
		const tab = decorateTab({ ...createWorkspaceTab(route), lastActiveAt: nextTabRecency() });
		const nextPane: WorkspacePaneState = { id: workspaceId('pane'), tabs: [tab], activeTabId: tab.id, width: 1 };
		panes = [
			...panes.slice(0, paneIndex + 1),
			nextPane,
			...panes.slice(paneIndex + 1),
		].map((candidate) => ({ ...candidate, width: 1 }));
		focusedPaneId = nextPane.id;
		panes = enforceTabLimit(panes);
		persistWorkspace();
		if (currentRoute() !== route) {
			lastSyncedPath = route;
			goto(route, { keepFocus: true, noScroll: true });
		}
	}

	function handleOpenSplit(event: Event) {
		const path = (event as CustomEvent<WorkspaceOpenSplitDetail>).detail.path;
		if (workspaceMode === 'canvas') {
			const source = event.target instanceof Element ? event.target.closest<HTMLElement>('[data-canvas-node]') : null;
			if (canvasRef?.openRoute(path, source?.dataset.canvasNode)) return;
		}
		openPathInSplit(path);
	}

	function startResize(index: number, event: PointerEvent) {
		if (!workspaceEl || index < 0 || index >= panes.length - 1) return;
		event.preventDefault();
		const wrappers = workspaceEl.querySelectorAll<HTMLElement>('[data-workspace-pane]');
		const leftElement = wrappers[index];
		const rightElement = wrappers[index + 1];
		if (!leftElement || !rightElement) return;
		const startX = event.clientX;
		const leftPixels = leftElement.getBoundingClientRect().width;
		const rightPixels = rightElement.getBoundingClientRect().width;
		const totalPixels = leftPixels + rightPixels;
		const combinedWeight = panes[index].width + panes[index + 1].width;
		document.body.style.cursor = 'col-resize';
		document.body.style.userSelect = 'none';

		const move = (moveEvent: PointerEvent) => {
			const nextLeftPixels = Math.min(totalPixels - 280, Math.max(280, leftPixels + moveEvent.clientX - startX));
			const leftWeight = combinedWeight * nextLeftPixels / totalPixels;
			panes = panes.map((pane, paneIndex) => {
				if (paneIndex === index) return { ...pane, width: leftWeight };
				if (paneIndex === index + 1) return { ...pane, width: combinedWeight - leftWeight };
				return pane;
			});
		};
		const stop = () => {
			document.removeEventListener('pointermove', move);
			document.removeEventListener('pointerup', stop);
			document.body.style.cursor = '';
			document.body.style.userSelect = '';
			persistWorkspace();
		};
		document.addEventListener('pointermove', move);
		document.addEventListener('pointerup', stop);
	}

	function tabCategory(kind: WorkspaceTabKind | undefined): 'projects' | 'tasks' | 'automations' | 'settings' {
		if (kind === 'home' || kind === 'dashboard' || kind === 'projects' || kind === 'project' || kind === 'agents' || kind === 'agent' || kind === 'conversation') return 'projects';
		if (kind === 'tasks' || kind === 'task') return 'tasks';
		if (kind === 'automations' || kind === 'schedules' || kind === 'workflows' || kind === 'workflow' || kind === 'workflow-new') return 'automations';
		return 'settings';
	}

	function statusDot(status: string): string {
		if (status === 'failed' || status === 'error' || status === 'blocked') return 'bg-red-500';
		if (status === 'waiting_for_input') return 'bg-orange-500 animate-pulse';
		if (status === 'running' || status === 'in_progress' || status === 'preparing' || status === 'review') return 'bg-blue-500 animate-pulse';
		if (status === 'queued' || status === 'pending') return 'bg-amber-400';
		return 'bg-emerald-500';
	}

	function taskAgent(task: Task): Agent | null {
		return agentList.find((agent) => agent.id === task.agent_id) ?? null;
	}

	$effect(() => {
		if (!workspaceReady) return;
		const wantWorkflows = (sidebarCategory === 'automations' || hasWorkflowTab) && (!workflowsLoaded || workflowsDirty);
		const wantSchedules = sidebarCategory === 'automations' && (!schedulesLoaded || schedulesDirty);
		if (!wantWorkflows && !wantSchedules) return;
		const domains = new Set<UiDomain>();
		if (wantWorkflows) domains.add('workflows');
		if (wantSchedules) domains.add('schedules');
		void loadWorkspaceSummary(domains);
	});

	async function resolveUnknownOpenTaskTabs(taskIds: string[]) {
		const pendingIds = taskIds.filter(
			(id) => !inflightTabTaskIds.has(id) && !missingTabTaskIds.has(id)
		);
		if (pendingIds.length === 0) return;
		const startGen = nextDomainGen.tasks;
		for (const id of pendingIds) inflightTabTaskIds.add(id);
		try {
			const results = await Promise.all(
				pendingIds.map(async (id) => {
					try {
						const item = await tasksApi.get(id);
						return { id, item, transient: false };
					} catch (err) {
						return { id, item: null, transient: isTransientRefreshError(err) };
					}
				})
			);
			let changed = false;
			const nextLookup: Record<string, Task> = { ...tabTaskLookup };
			for (const { id, item, transient } of results) {
				if (item) {
					if (appliedDomainGen.tasks <= startGen || !lookupKnownTask(id)) {
						nextLookup[id] = item;
						changed = true;
					}
				} else if (!transient) {
					missingTabTaskIds.add(id);
				}
			}
			if (changed) {
				tabTaskLookup = nextLookup;
				refreshTabMetadata();
			}
		} finally {
			for (const id of pendingIds) inflightTabTaskIds.delete(id);
		}
	}

	$effect(() => {
		if (!workspaceReady || !tasksLoaded) return;
		void tabTaskRetryNonce;
		const unknownTaskIds = [
			...new Set(
				openTabs
					.filter(
						({ tab }) =>
							tab.kind === 'task' &&
							Boolean(tab.resourceId) &&
							!lookupKnownTask(tab.resourceId)
					)
					.map(({ tab }) => tab.resourceId!)
			),
		];
		if (unknownTaskIds.length > 0) {
			void resolveUnknownOpenTaskTabs(unknownTaskIds);
		}
	});

	async function loadWorkspaceSummary(domains?: ReadonlySet<UiDomain>, rethrowTransient = false) {
		const startingProjectMutationVersion = projectMutationVersion;
		const fetchAll = !domains;
		const wantProjects = fetchAll || domains.has('projects');
		const wantConversations = fetchAll || domains.has('conversations');
		// /api/agents derives agent.status from logical_sessions, which bumps the sessions domain.
		const wantAgents = fetchAll || domains.has('agents') || domains.has('sessions');
		const wantTasks = fetchAll || domains.has('tasks');
		const automationsVisible = sidebarCategory === 'automations';
		const workflowsVisible = automationsVisible || hasWorkflowTab;
		const wantWorkflows = (fetchAll || domains.has('workflows')) && workflowsVisible;
		const wantSchedules = (fetchAll || domains.has('schedules')) && automationsVisible;

		if ((fetchAll || domains.has('workflows')) && !workflowsVisible) workflowsDirty = true;
		if ((fetchAll || domains.has('schedules')) && !automationsVisible) schedulesDirty = true;

		const projectsGen = wantProjects ? ++nextDomainGen.projects : 0;
		const conversationsGen = wantConversations ? ++nextDomainGen.conversations : 0;
		const agentsGen = wantAgents ? ++nextDomainGen.agents : 0;
		const tasksGen = wantTasks ? ++nextDomainGen.tasks : 0;
		const workflowsGen = wantWorkflows ? ++nextDomainGen.workflows : 0;
		const schedulesGen = wantSchedules ? ++nextDomainGen.schedules : 0;

		let transientError: unknown = null;
		let projectsSucceeded = true;
		let conversationsSucceeded = true;
		let agentsSucceeded = true;
		let tasksSucceeded = true;
		let workflowsSucceeded = true;
		let schedulesSucceeded = true;
		const guard = <T, F>(promise: Promise<T>, fallback: F, onError?: () => void): Promise<T | F> =>
			promise.catch((err) => {
				onError?.();
				if (isTransientRefreshError(err)) transientError ??= err;
				return fallback;
			});

		try {
			const [
				nextProjects,
				nextConversations,
				nextAgents,
				taskResult,
				sidebarTaskResult,
				nextWorkflows,
				nextSchedules,
				attentionResult,
			] = await Promise.all([
				wantProjects
					? guard(projectsApi.list(), projectList, () => { projectsSucceeded = false; })
					: Promise.resolve(projectList),
				wantConversations
					? guard(conversationsApi.list(undefined, 200), conversationList, () => { conversationsSucceeded = false; })
					: Promise.resolve(conversationList),
				wantAgents
					? guard(agents.list(), agentList, () => { agentsSucceeded = false; })
					: Promise.resolve(agentList),
				wantTasks
					? guard(
						tasksApi.list(undefined, undefined, { excludeStatuses: ['completed', 'cancelled'] }),
						{ tasks: taskList },
						() => { tasksSucceeded = false; }
					)
					: Promise.resolve({ tasks: taskList }),
				wantTasks ? guard(tasksApi.recentByAgent(), null) : Promise.resolve(null),
				wantWorkflows
					? guard(workflowsApi.list(), workflowList, () => { workflowsSucceeded = false; })
					: Promise.resolve(workflowList),
				wantSchedules
					? guard(schedulesApi.list(), scheduleList, () => { schedulesSucceeded = false; })
					: Promise.resolve(scheduleList),
				wantTasks ? guard(tasksApi.attention(), null) : Promise.resolve(null),
			]);
			if (wantProjects && projectsSucceeded && projectsGen >= appliedDomainGen.projects) {
				appliedDomainGen.projects = projectsGen;
				projectList = [...projectMutations.values()]
					.filter(({ version }) => version > startingProjectMutationVersion)
					.reduce((list, { mutation }) => applyProjectMutation(list, mutation), nextProjects);
			}
			if (wantConversations && conversationsSucceeded && conversationsGen >= appliedDomainGen.conversations) {
				appliedDomainGen.conversations = conversationsGen;
				conversationList = nextConversations;
			}
			if (wantAgents && agentsSucceeded && agentsGen >= appliedDomainGen.agents) {
				appliedDomainGen.agents = agentsGen;
				agentList = nextAgents;
			}
			if (wantTasks && tasksSucceeded && tasksGen >= appliedDomainGen.tasks) {
				appliedDomainGen.tasks = tasksGen;
				missingTabTaskIds.clear();
				taskList = taskResult.tasks;
				if (attentionResult?.tasks) attentionSnapshot = attentionResult.tasks;
				sidebarTaskList = [...new Map([...(sidebarTaskResult?.tasks ?? taskResult.tasks), ...attentionSnapshot].map(task => [task.id, task])).values()];
				const knownIds = new Set([...taskList.map(t => t.id), ...sidebarTaskList.map(t => t.id)]);
				const openTaskIds = [...new Set(
					panes
						.flatMap((pane) => pane.tabs)
						.filter((tab) => tab.kind === 'task' && tab.resourceId && !knownIds.has(tab.resourceId))
						.map((tab) => tab.resourceId!)
				)];
				if (openTaskIds.length > 0) {
					const resolved = await Promise.all(
						openTaskIds.map(async (id) => {
							try {
								const item = await tasksApi.get(id);
								return { id, item, transient: false };
							} catch (err) {
								if (isTransientRefreshError(err)) transientError ??= err;
								return { id, item: null, transient: isTransientRefreshError(err) };
							}
						})
					);
					if (tasksGen === appliedDomainGen.tasks) {
						const nextLookup: Record<string, Task> = { ...tabTaskLookup };
						for (const { id, item, transient } of resolved) {
							if (item) {
								nextLookup[id] = item;
							} else if (!transient) {
								delete nextLookup[id];
								missingTabTaskIds.add(id);
							}
						}
						tabTaskLookup = nextLookup;
					}
				}
				tasksLoaded = true;
			} else if (wantTasks && !tasksLoaded) {
				tasksLoaded = true;
			}
			if (wantWorkflows && workflowsSucceeded && workflowsGen >= appliedDomainGen.workflows) {
				appliedDomainGen.workflows = workflowsGen;
				workflowList = nextWorkflows;
				workflowsLoaded = true;
				workflowsDirty = false;
			}
			if (wantSchedules && schedulesSucceeded && schedulesGen >= appliedDomainGen.schedules) {
				appliedDomainGen.schedules = schedulesGen;
				scheduleList = nextSchedules;
				schedulesLoaded = true;
				schedulesDirty = false;
			}
			refreshTabMetadata();
		} catch (err) {
			if (isTransientRefreshError(err)) transientError ??= err;
		}
		if (rethrowTransient && transientError !== null) {
			throw transientError;
		}
	}

	function handleProjectMutation(event: Event) {
		const mutation = (event as CustomEvent<ProjectMutation>).detail;
		if (!mutation || (mutation.kind !== 'updated' && mutation.kind !== 'deleted')) return;
		projectMutationVersion += 1;
		const projectId = mutation.kind === 'updated' ? mutation.project.id : mutation.projectId;
		projectMutations.set(projectId, { version: projectMutationVersion, mutation });
		if (mutation.kind === 'updated') {
			projectList = applyProjectMutation(projectList, mutation);
			refreshTabMetadata();
			return;
		}
		const focusedProjectWasDeleted = focusedTab?.kind === 'project' && focusedTab.resourceId === mutation.projectId;
		projectList = projectList.filter((project) => project.id !== mutation.projectId);
		panes = panes.map((pane) => {
			const tabs = pane.tabs.filter((tab) => !(tab.kind === 'project' && tab.resourceId === mutation.projectId));
			if (tabs.length > 0) {
				return {
					...pane,
					tabs,
					activeTabId: tabs.some((tab) => tab.id === pane.activeTabId) ? pane.activeTabId : tabs[0].id,
				};
			}
			const fallback = { ...createWorkspaceTab('/projects'), lastActiveAt: nextTabRecency() };
			return { ...pane, tabs: [fallback], activeTabId: fallback.id };
		});
		persistWorkspace();
		if (focusedProjectWasDeleted && workspaceMode === 'tabs') {
			const nextPane = panes.find((pane) => pane.id === focusedPaneId) ?? panes[0];
			const nextTab = activeTabFor(nextPane);
			if (currentRoute() !== nextTab.path) {
				lastSyncedPath = nextTab.path;
				void goto(nextTab.path, { replaceState: true, keepFocus: true, noScroll: true });
			}
		}
	}

	function applyProjectMutation(list: Project[], mutation: ProjectMutation): Project[] {
		if (mutation.kind === 'deleted') {
			return list.filter((project) => project.id !== mutation.projectId);
		}
		if (list.some((project) => project.id === mutation.project.id)) {
			return sortProjectsByRecency(
				list.map((project) => project.id === mutation.project.id ? mutation.project : project),
			);
		}
		return mutation.authoritative ? sortProjectsByRecency([...list, mutation.project]) : list;
	}

	async function checkDocker() {
		if (dockerCheckInFlight) return;
		dockerCheckInFlight = true;
		try {
			const response = await fetch('/api/setup/check-docker');
			const data = await response.json();
			dockerAvailable = data.available;
			dockerInstalled = data.installed;
			dockerCanStart = data.can_start;
		} catch {} finally {
			dockerCheckInFlight = false;
		}
	}

	async function startDocker() {
		dockerStarting = true;
		try {
			await request<void>('/api/setup/start-docker', { method: 'POST', body: '{}' });
			for (let attempt = 0; attempt < 30; attempt += 1) {
				await new Promise((resolve) => setTimeout(resolve, 2000));
				await checkDocker();
				if (dockerAvailable) break;
			}
		} catch {}
		dockerStarting = false;
	}

	async function checkConnection() {
		if (connectionCheckInFlight) return;
		connectionCheckInFlight = true;
		const attemptStartedAt = Date.now();
		let connected = false;
		try {
			const response = await fetch('/api/health', { signal: AbortSignal.timeout(HEALTH_TIMEOUT_MS) });
			connected = response.ok;
		} catch {}
		connectionCheckInFlight = false;

		if (connected) {
			const recovered = !serverConnected;
			firstConnectionFailureAt = null;
			serverConnected = true;
			if (recovered) void loadWorkspaceSummary();
			return;
		}

		firstConnectionFailureAt ??= attemptStartedAt;
		if (Date.now() - firstConnectionFailureAt >= DISCONNECT_GRACE_MS) serverConnected = false;
	}

	onMount(() => {
		let restored = false;
		try {
			if (requestedWorkspaceWindowId) {
				window.history.replaceState(window.history.state, '', currentRoute());
			}
			const saved = JSON.parse(workspaceStateStorage().getItem(WORKSPACE_STORAGE_KEY) ?? 'null') as { panes?: unknown[]; focusedPaneId?: string } | null;
			const savedPanes = saved?.panes?.filter(validWorkspacePane).slice(0, MAX_PANES) ?? [];
			if (savedPanes.length > 0) {
				let fallbackRecency = Date.now() - savedPanes.reduce((count, pane) => count + pane.tabs.length, 0);
				const restoredPanes = savedPanes.map((pane) => {
					const tabs = pane.tabs.map((tab) => ({
						...tab,
						status: null,
						lastActiveAt: Number.isFinite(tab.lastActiveAt) ? tab.lastActiveAt : fallbackRecency++,
						...describeWorkspacePath(tab.path),
					}));
					return {
						...pane,
						tabs,
						activeTabId: tabs.some((tab) => tab.id === pane.activeTabId) ? pane.activeTabId : tabs[0].id,
					};
				});
				recencyClock = Math.max(recencyClock, ...restoredPanes.flatMap((pane) => pane.tabs.map((tab) => tab.lastActiveAt)));
				panes = enforceTabLimit(restoredPanes);
				focusedPaneId = panes.some((pane) => pane.id === saved?.focusedPaneId) ? saved!.focusedPaneId! : panes[0].id;
				restored = true;
			}
			sidebarCollapsed = localStorage.getItem('xpressclaw.sidebar.collapsed') === 'true';
			const savedMode = workspaceStateStorage().getItem(VIEW_MODE_STORAGE_KEY);
			if (savedMode === 'canvas' || currentRoute() === '/canvas') {
				workspaceMode = 'canvas';
				canvasMounted = true;
			}
		} catch {}

		workspaceReady = true;
		persistWorkspace();
		const route = currentRoute();
		if (route === '/canvas') {
			lastSyncedPath = route;
		} else if (restored && route === '/') {
			const restoredTab = activeTabFor(panes.find((pane) => pane.id === focusedPaneId) ?? panes[0]);
			lastSyncedPath = restoredTab.path;
			if (restoredTab.path !== route) goto(restoredTab.path, { replaceState: true, noScroll: true });
		} else {
			lastSyncedPath = route;
			openPath(route, false);
		}

		void loadWorkspaceSummary();
		void checkDocker();
		const desktopViewport = window.matchMedia('(min-width: 1024px)');
		const closeMobileOnDesktop = () => { if (desktopViewport.matches && !foldable) closeMobileMenu(); };
		desktopViewport.addEventListener('change', closeMobileOnDesktop);
		const handleOnline = () => {
			tabTaskRetryNonce += 1;
			void checkConnection();
		};
		window.addEventListener('online', handleOnline);
		window.addEventListener(PROJECT_MUTATION_EVENT, handleProjectMutation);
		window.addEventListener(WORKSPACE_OPEN_SPLIT_EVENT, handleOpenSplit);
		const unsubscribeLiveUpdates = subscribeLiveUpdates(
			['projects', 'conversations', 'agents', 'sessions', 'tasks', 'workflows', 'schedules'],
			(_revisions, ctx) => loadWorkspaceSummary(ctx.changedDomains, true),
			{ fallbackIntervalMs: 3000, priority: 'high' }
		);
		const unsubscribeStreamStatus = subscribeLiveStreamStatus((connected) => {
			if (connected) {
				tabTaskRetryNonce += 1;
				const recovered = !serverConnected;
				firstConnectionFailureAt = null;
				serverConnected = true;
				if (recovered) void loadWorkspaceSummary();
			}
		});
		const interval = setInterval(() => {
			if (document.hidden) return;
			if (!isLiveStreamConnected()) void checkConnection();
			if (!dockerAvailable) void checkDocker();
		}, 3000);
		return () => {
			clearInterval(interval);
			unsubscribeLiveUpdates();
			unsubscribeStreamStatus();
			desktopViewport.removeEventListener('change', closeMobileOnDesktop);
			window.removeEventListener('online', handleOnline);
			window.removeEventListener(PROJECT_MUTATION_EVENT, handleProjectMutation);
			window.removeEventListener(WORKSPACE_OPEN_SPLIT_EVENT, handleOpenSplit);
		};
	});
</script>

<div use:workspaceViewport={updateViewport} data-workspace-shell class:inline-titlebar={desktopTitlebar && viewport.width >= 1024 && !foldable && workspacePath($page.url.pathname)} data-foldable={foldable || undefined} class="workspace-shell flex h-[100dvh] min-w-0 flex-col overflow-hidden pt-[env(safe-area-inset-top)] lg:pb-[env(safe-area-inset-bottom)] pl-[env(safe-area-inset-left)] pr-[env(safe-area-inset-right)]">
	{#if desktopTitlebar}
		<div class="workspace-titlebar z-50 flex shrink-0 items-center border-b border-border bg-[hsl(var(--field))]"><DesktopTitlebar /></div>
	{/if}
	<div class="flex min-h-0 flex-1 min-w-0 overflow-hidden">
	<aside data-workspace-sidebar class="hidden shrink-0 flex-col border-r border-border/60 transition-[width] duration-200 lg:flex {sidebarCollapsed ? 'w-14' : 'w-64'}" style="background: hsl(var(--sidebar))">
		<div class="flex h-11 shrink-0 items-center {sidebarCollapsed ? 'justify-center' : 'gap-2 px-3'}">
			<a href="/dashboard" class="flex min-w-0 items-center gap-2 rounded-md outline-none transition hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/50" aria-label="Open Control center" title="Control center">
				<img src="/icon-32.png" alt="" class="h-5 w-5 rounded" />
				{#if !sidebarCollapsed}<span class="min-w-0 flex-1 truncate text-xs font-semibold text-muted-foreground">xpressclaw</span>{/if}
			</a>
			{#if !sidebarCollapsed}<span class="min-w-0 flex-1"></span>{/if}
			<button type="button" onclick={() => { sidebarCollapsed = !sidebarCollapsed; persistWorkspace(); }} class="flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-accent/50 hover:text-foreground" title={sidebarCollapsed ? 'Expand sidebar' : 'Collapse sidebar'} aria-label={sidebarCollapsed ? 'Expand sidebar' : 'Collapse sidebar'}>
				<svg class="h-3.5 w-3.5 {sidebarCollapsed ? 'rotate-180' : ''}" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d="M15.75 19.5 8.25 12l7.5-7.5" /></svg>
			</button>
		</div>

		{#if sidebarCollapsed}
			<div class="flex min-h-0 flex-1 flex-col items-center gap-1 overflow-y-auto px-1.5 py-2">
				<a href="/" class="mb-1 flex h-9 w-9 items-center justify-center rounded-lg bg-primary text-lg text-primary-foreground" title="New work">+</a>
				<button
					type="button"
					onclick={() => setWorkspaceMode(workspaceMode === 'canvas' ? 'tabs' : 'canvas')}
					data-workspace-mode-compact
					aria-label={workspaceMode === 'canvas' ? 'Switch to Tabs view' : 'Switch to Canvas view'}
					title={workspaceMode === 'canvas' ? 'Canvas view (click for Tabs)' : 'Tabs view (click for Canvas)'}
					class="mb-2 flex h-8 w-9 items-center justify-center rounded-lg border text-xs transition-colors {workspaceMode === 'canvas' ? 'border-primary/40 bg-primary/15 text-primary' : 'border-border/70 text-muted-foreground hover:bg-accent hover:text-foreground'}"
				>
					<svg class="h-4 w-4" fill="none" stroke="currentColor" stroke-width="1.8" viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="7" height="6" rx="1.5" /><rect x="14" y="4" width="7" height="6" rx="1.5" /><rect x="14" y="14" width="7" height="6" rx="1.5" /><path stroke-linecap="round" d="M10 7h4M10 7c2 0 2 10 4 10" /></svg>
				</button>
				{#if sidebarCategory === 'tasks'}
					<SidebarTasks {projectList} {conversationList} {agentList} taskList={sidebarTaskList} activeTaskId={focusedTaskId} compact />
				{:else if sidebarCategory === 'automations'}
					<SidebarAutomations {workflowList} {scheduleList} activeWorkflowId={focusedWorkflowId} compact />
				{:else if sidebarCategory === 'settings'}
					<SidebarSettings activeKind={focusedTab?.kind ?? 'settings'} compact />
				{:else}
					<SidebarProjects {projectList} {conversationList} {agentList} taskList={sidebarTaskList} {activeProjectId} activeConversationId={focusedConversation?.id ?? null} activeAgentId={focusedAgent?.id ?? null} compact onagentcontext={showProjectContextMenu} />
				{/if}
			</div>
		{:else}
			<div class="min-h-0 flex-1 overflow-y-auto px-2 pb-3">
				<a href="/" class="mb-2 flex items-center justify-center gap-2 rounded-lg bg-primary px-3 py-2 text-xs font-medium text-primary-foreground hover:bg-primary/90">
					<span class="text-base leading-none">+</span><span>New work</span>
				</a>

				<div data-workspace-mode-toggle role="group" aria-label="Workspace view mode" class="mb-3 grid grid-cols-2 rounded-lg border border-border/70 bg-[hsl(var(--field))] p-0.5 text-[11px]">
					<button
						type="button"
						onclick={() => setWorkspaceMode('tabs')}
						aria-pressed={workspaceMode === 'tabs'}
						class="rounded-md px-2 py-1 font-medium transition-all {workspaceMode === 'tabs' ? 'bg-card text-foreground shadow-[var(--shadow-control)]' : 'text-muted-foreground hover:text-foreground'}"
					>
						Tabs
					</button>
					<button
						type="button"
						onclick={() => setWorkspaceMode('canvas')}
						aria-pressed={workspaceMode === 'canvas'}
						class="rounded-md px-2 py-1 font-medium transition-all {workspaceMode === 'canvas' ? 'bg-card text-foreground shadow-[var(--shadow-control)]' : 'text-muted-foreground hover:text-foreground'}"
					>
						Canvas
					</button>
				</div>

				{#if sidebarCategory === 'tasks'}
					<SidebarTasks {projectList} {conversationList} {agentList} taskList={sidebarTaskList} activeTaskId={focusedTaskId} />
				{:else if sidebarCategory === 'automations'}
					<SidebarAutomations {workflowList} {scheduleList} activeWorkflowId={focusedWorkflowId} />
				{:else if sidebarCategory === 'settings'}
					<SidebarSettings activeKind={focusedTab?.kind ?? 'settings'} />
				{:else}
					{#if attentionTasks.length > 0}
						<div class="mb-4">
							<div class="mb-1.5 flex items-center justify-between px-2 text-[10px] font-semibold uppercase tracking-[0.14em] text-orange-400">
								<span>Needs you</span><span>{attentionTasks.length}</span>
							</div>
							<div class="space-y-0.5">
								{#each (showAllAttention ? attentionTasks : attentionTasks.slice(0, 5)) as task (task.id)}
									{@const agent = taskAgent(task)}
									<a href="/tasks/{task.id}" class="group flex items-start gap-2 rounded-lg px-2 py-2 text-left hover:bg-accent/50">
										<span class="mt-1.5 h-2 w-2 shrink-0 rounded-full {(task.activity_status ?? task.status) === 'blocked' ? 'bg-red-500' : 'bg-orange-500 animate-pulse'}"></span>
										<span class="min-w-0 flex-1"><span class="block truncate text-xs text-foreground">{task.title}</span><span class="mt-0.5 block truncate text-[10px] text-muted-foreground">{agent?.title || agent?.name || 'Unassigned'} · {timeAgo(task.updated_at)}</span></span>
									</a>
								{/each}
								{#if attentionTasks.length > 5}<button type="button" onclick={() => showAllAttention = !showAllAttention} class="px-2 py-1 text-xs text-primary">{showAllAttention ? 'Show fewer tasks' : `Show all ${attentionTasks.length} tasks`}</button>{/if}
							</div>
						</div>
					{/if}

					<SidebarProjects {projectList} {conversationList} {agentList} taskList={sidebarTaskList} {activeProjectId} activeConversationId={focusedConversation?.id ?? null} activeAgentId={focusedAgent?.id ?? null} onagentcontext={showProjectContextMenu} />
				{/if}
			</div>
		{/if}

		<div class="shrink-0 border-t border-border/60 p-1.5">
			<div class="{sidebarCollapsed ? 'flex flex-col items-center gap-1' : 'grid grid-cols-4 gap-1'}">
				{#each utilityTabs as item}
					<a href={item.href} class="flex flex-col items-center gap-1 rounded-lg px-1 py-2 text-[9px] {tabCategory(focusedTab?.kind) === tabCategory(item.kind) ? 'text-primary' : 'text-muted-foreground hover:bg-accent/40 hover:text-foreground'}" title={item.label}>
						<svg class="h-4 w-4" fill="none" stroke="currentColor" stroke-width="1.5" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d={item.icon} /></svg>
						{#if !sidebarCollapsed}<span>{item.label}</span>{/if}
					</a>
				{/each}
			</div>
		</div>
	</aside>

	<main class="flex min-w-0 flex-1 flex-col overflow-hidden">
		<div class="workspace-mobile-header flex h-12 shrink-0 items-center gap-3 border-b border-border bg-background/95 px-3 backdrop-blur lg:hidden">
			<button type="button" onclick={() => (mobileMenuOpen = true)} aria-label="Open agent switcher" title="Browse workspace" aria-haspopup="dialog" aria-expanded={mobileMenuOpen} aria-controls={navigationId} class="flex h-11 w-11 shrink-0 items-center justify-center rounded-lg text-muted-foreground hover:bg-accent hover:text-foreground">
				<svg class="h-5 w-5" fill="none" stroke="currentColor" stroke-width="1.8" viewBox="0 0 24 24"><path stroke-linecap="round" d="M4 6h16M4 12h16M4 18h16" /></svg>
			</button>
			<a href="/dashboard" aria-label="Open Control center" title="Control center" class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"><img src="/icon-32.png" alt="" class="h-5 w-5 rounded" /></a>
			<div class="min-w-0 flex-1">
				<div class="truncate text-sm font-semibold">{workspaceMode === 'canvas' ? 'Canvas' : (focusedTab?.title || focusedProject?.name || 'xpressclaw')}</div>
				{#if focusedAgent && workspaceMode === 'tabs'}
					<div class="flex min-w-0 items-center gap-1.5 text-[10px] text-muted-foreground" title={agentRuntimeTitle(focusedAgent)}><span class="h-1.5 w-1.5 shrink-0 rounded-full {statusDot(projectStatus(focusedAgent))}"></span><span class="truncate">{agentRuntimeSummary(focusedAgent)}</span></div>
				{:else if focusedProject && workspaceMode === 'tabs'}
					<div class="truncate text-[10px] text-muted-foreground">{focusedProject.conversation_count} conversations · {focusedProject.agent_ids.length} Agents</div>
				{/if}
			</div>
			<button
				type="button"
				onclick={() => setWorkspaceMode(workspaceMode === 'canvas' ? 'tabs' : 'canvas')}
				aria-label={workspaceMode === 'canvas' ? 'Switch to Tabs view' : 'Switch to Canvas view'}
				title={workspaceMode === 'canvas' ? 'Switch to Tabs view' : 'Switch to Canvas view'}
				class="flex h-10 shrink-0 items-center justify-center rounded-lg border px-2.5 text-xs font-medium {workspaceMode === 'canvas' ? 'border-primary/40 bg-primary/15 text-primary' : 'border-border text-muted-foreground hover:bg-accent'}"
			>
				{workspaceMode === 'canvas' ? 'Tabs' : 'Canvas'}
			</button>
			<a href="/" aria-label="New work" class="flex h-11 w-11 shrink-0 items-center justify-center rounded-lg bg-primary text-lg text-primary-foreground">+</a>
		</div>

		{#if workspacePath($page.url.pathname)}
			{#if canvasMounted}
				<div style:display={workspaceMode === 'canvas' ? 'flex' : 'none'} class="min-h-0 flex-1 overflow-hidden">
					<WorkspaceCanvas
						bind:this={canvasRef}
						visible={workspaceMode === 'canvas'}
						storageKey={CANVAS_STORAGE_KEY}
						storage={workspaceStateStorage()}
						projects={projectList}
						agents={agentList}
						conversations={conversationList}
						tasks={canvasTasks}
						onOpenInTabs={openRouteInTabs}
					/>
				</div>
			{/if}

			<!-- The compact strip gets its own provider: it renders the same tab ids
			     as the pane strips, and ids only have to be unique within a provider. -->
			<DragDropProvider sensors={tabDragSensors} onDragMove={handleTabDragMove} onDragEnd={handleTabDragEnd}>
				<TabStripDropZone
					paneId={panes[panes.length - 1]?.id ?? ''}
					bind:element={compactTabStrip}
					role="group"
					aria-label="Open tabs"
					style={`display:${workspaceMode === 'tabs' && showGlobalTabs ? 'flex' : 'none'};${layout.regions[0] ? `max-width:${layout.regions[0].width}px;margin-left:${layout.regions[0].x}px` : ''}`}
					class="workspace-mobile-tabs mr-[var(--desktop-titlebar-width,0px)] h-9 shrink-0 items-stretch overflow-x-auto border-b border-border bg-[hsl(var(--field))] scrollbar-hide"
				>
					{#each openTabs as item (item.tab.id)}
						<SortableTab
							tab={item.tab}
							index={item.index}
							group={item.paneId}
							isActive={item.paneId === focusedPaneId && item.tab.id === focusedPane?.activeTabId}
							dropBefore={dropPreview?.paneId === item.paneId && dropPreview.index === item.index}
							widthClass="max-w-52"
							closeClass="text-muted-foreground/60"
							onactivate={() => activateTab(item.paneId, item.tab)}
							onclose={() => closeTab(item.paneId, item.tab)}
							oncontext={(event) => showTabContextMenu(event, item.paneId, item.tab)}
						/>
						{#if item.isLast && dropPreview?.paneId === item.paneId && dropPreview.index === item.index + 1}
							<span data-tab-drop-indicator class="w-0.5 shrink-0 self-stretch bg-primary" aria-hidden="true"></span>
						{/if}
					{/each}
				</TabStripDropZone>
			</DragDropProvider>

			<div bind:this={workspaceEl} data-workspace-layout={layout.regions.length ? layout.axis : 'flow'} style:display={workspaceMode === 'tabs' ? 'flex' : 'none'} class="relative min-h-0 flex-1 overflow-hidden">
				<!-- One provider spans every pane so a tab can be dragged across them. -->
				<DragDropProvider sensors={tabDragSensors} onDragMove={handleTabDragMove} onDragEnd={handleTabDragEnd}>
				{#each panes as pane, index (pane.id)}
					{@const region = layout.regions[index - paneStart]}
					<div data-workspace-pane data-pane-id={pane.id} class="min-w-0 flex-col overflow-hidden"
						style:--pane-titlebar-width={!showGlobalTabs && index === paneEnd - 1 ? 'var(--desktop-titlebar-width)' : undefined}
						style={`display:${index >= paneStart && index < paneEnd ? 'flex' : 'none'};${region ? regionStyle(region) : `flex:${pane.width} 1 0%;min-width:${paneEnd - paneStart > 1 ? 280 : 0}px`}`}>
						<WorkspacePane
							{pane}
							visible={workspaceMode === 'tabs' && index >= paneStart && index < paneEnd}
							focused={pane.id === focusedPaneId}
							compact={paneEnd - paneStart > 1}
							showTabs={showPaneTabs}
							splitDirection={layout.axis === 'vertical' ? 'below' : 'right'}
							onbrowse={foldable ? () => mobileMenuOpen = true : undefined}
							canSplit={canCreatePane()}
							dropIndex={dropPreview?.paneId === pane.id ? dropPreview.index : null}
							onfocus={() => focusPane(pane.id)}
							onactivate={(tab) => activateTab(pane.id, tab)}
							onclose={(tab) => closeTab(pane.id, tab)}
							oncontext={(event, tab) => showTabContextMenu(event, pane.id, tab)}
							onsplit={() => splitPane(pane.id)}
						/>
					</div>
					{#if !layout.regions.length && index >= paneStart && index < paneEnd - 1}
						<button type="button" onpointerdown={(event) => startResize(index, event)} class="relative z-20 w-1 shrink-0 cursor-col-resize touch-none border-x border-border/60 bg-card/50 hover:bg-primary/30" aria-label="Resize panes"></button>
					{/if}
				{/each}
				</DragDropProvider>
				{#each layout.regions.slice(paneEnd - paneStart) as region}
					<div data-empty-workspace-segment style={regionStyle(region)} class="grid place-items-center rounded-lg border border-dashed border-border p-4">
						<button type="button" disabled={!canCreatePane()} onclick={() => openPathInSplit('/', MIN_PANE_WIDTH)} class="rounded-lg border border-border bg-card px-4 py-3 text-sm hover:bg-accent disabled:opacity-40">Open another pane</button>
					</div>
				{/each}
			</div>
		{:else}
			<div class="min-h-0 flex-1 overflow-auto">{@render children()}</div>
		{/if}

		<nav aria-label="Workspace navigation" class="workspace-bottom-navigation grid shrink-0 h-[calc(4rem+env(safe-area-inset-bottom))] grid-cols-5 border-t border-border bg-background/95 pb-[env(safe-area-inset-bottom)] pl-[env(safe-area-inset-left)] pr-[env(safe-area-inset-right)] backdrop-blur lg:hidden">
			<button type="button" onclick={() => mobileMenuOpen = true} aria-label="Browse workspace" aria-haspopup="dialog" aria-expanded={mobileMenuOpen} aria-controls={navigationId} class="flex flex-col items-center justify-center gap-1 text-[10px] text-muted-foreground hover:text-foreground">
				<svg class="h-5 w-5" fill="none" stroke="currentColor" stroke-width="1.5" viewBox="0 0 24 24" aria-hidden="true"><path stroke-linecap="round" d="M4 6h16M4 12h16M4 18h16" /></svg><span>Browse</span>
			</button>
			{#each utilityTabs as item}
				<a href={item.href} class="flex flex-col items-center justify-center gap-1 text-[10px] {tabCategory(focusedTab?.kind) === tabCategory(item.kind) ? 'text-primary' : 'text-muted-foreground'}"><svg class="h-5 w-5" fill="none" stroke="currentColor" stroke-width="1.5" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d={item.icon} /></svg><span>{item.label}</span></a>
			{/each}
		</nav>
	</main>
	</div>
	<WorkspaceStatusBar
		{agentList}
		taskList={sidebarTaskList}
		attentionCount={attentionTasks.length}
		{serverConnected}
		{dockerAvailable}
		onnavigate={(path) => openPath(path)}
	/>
</div>

{#if mobileMenuOpen}
	<dialog bind:this={mobileMenuDialog} id={navigationId} use:planningViewport class="workspace-navigation" aria-label="Browse workspace" onkeydown={keepNavigationFocus} onclose={() => { mobileMenuOpen = false; contextMenu = null; }}>
		<button type="button" class="absolute inset-0" tabindex="-1" aria-label="Close agent switcher" onclick={closeMobileMenu}></button>
		<aside class="navigation-sheet flex min-h-0 flex-col overflow-hidden rounded-2xl border border-border p-3 shadow-2xl" style={`background:hsl(var(--sidebar));${focusedRegion ? `left:${layout.x + focusedRegion.x + 12}px;top:${layout.y + focusedRegion.y + focusedRegion.height - 12}px;width:${focusedRegion.width - 24}px;height:min(46rem,${focusedRegion.height - 24}px)` : ''}`}>
			<div class="mb-3 flex h-9 shrink-0 items-center gap-2"><a href="/dashboard" onclick={closeMobileMenu} class="flex min-w-0 items-center gap-2 rounded-md focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/50" aria-label="Open Control center"><img src="/icon-32.png" alt="" class="h-6 w-6 rounded" /><span class="text-sm font-semibold">xpressclaw</span></a><span class="min-w-0 flex-1 truncate text-right text-xs text-muted-foreground">{sidebarTitle}</span><button type="button" onclick={closeMobileMenu} aria-label="Close" class="flex h-11 w-11 shrink-0 items-center justify-center rounded-lg text-xl text-muted-foreground hover:bg-accent">×</button></div>
			<a href="/" onclick={closeMobileMenu} class="mb-3 flex shrink-0 items-center justify-center gap-2 rounded-lg bg-primary px-3 py-2 text-sm font-medium text-primary-foreground">+ New work</a>
			{#if sidebarCategory === 'tasks'}
				<div data-mobile-sidebar-scroll class="workspace-scroll-y flex-1">
					<SidebarTasks {projectList} {conversationList} {agentList} taskList={sidebarTaskList} activeTaskId={focusedTaskId} showHeading={false} onnavigate={closeMobileMenu} />
				</div>
			{:else if sidebarCategory === 'automations'}
				<div data-mobile-sidebar-scroll class="workspace-scroll-y flex-1">
					<SidebarAutomations {workflowList} {scheduleList} activeWorkflowId={focusedWorkflowId} showHeading={false} onnavigate={closeMobileMenu} />
				</div>
			{:else if sidebarCategory === 'settings'}
				<div data-mobile-sidebar-scroll class="workspace-scroll-y flex-1">
					<SidebarSettings activeKind={focusedTab?.kind ?? 'settings'} showHeading={false} onnavigate={closeMobileMenu} />
				</div>
			{:else}
				<div data-mobile-sidebar-scroll class="workspace-scroll-y flex-1">
				{#if attentionTasks.length > 0}
					<div class="mb-4 shrink-0"><div class="mb-1 px-2 text-[10px] font-semibold uppercase tracking-[0.14em] text-orange-400">Needs you</div>{#each (showAllAttention ? attentionTasks : attentionTasks.slice(0, 5)) as task (task.id)}<a href="/tasks/{task.id}" onclick={closeMobileMenu} class="flex items-center gap-2 rounded-lg px-2 py-2 hover:bg-accent"><span class="h-2 w-2 rounded-full {(task.activity_status ?? task.status) === 'blocked' ? 'bg-red-500' : 'bg-orange-500'}"></span><span class="min-w-0 flex-1 truncate text-sm">{task.title}</span></a>{/each}{#if attentionTasks.length > 5}<button type="button" onclick={() => showAllAttention = !showAllAttention} class="px-2 py-1 text-xs text-primary">{showAllAttention ? 'Show fewer tasks' : `Show all ${attentionTasks.length} tasks`}</button>{/if}</div>
				{/if}
					<SidebarProjects {projectList} {conversationList} {agentList} taskList={sidebarTaskList} {activeProjectId} activeConversationId={focusedConversation?.id ?? null} activeAgentId={focusedAgent?.id ?? null} onagentcontext={showProjectContextMenu} onnavigate={closeMobileMenu} />
				</div>
			{/if}
			<button type="button" onclick={closeMobileMenu} class="mt-3 min-h-11 shrink-0 rounded-lg border border-border text-sm font-medium hover:bg-accent" aria-label="Close navigation">Done</button>
		</aside>
		{@render workspaceContextMenu()}
	</dialog>
{/if}

{#if !mobileMenuOpen}{@render workspaceContextMenu()}{/if}

{#snippet workspaceContextMenu()}
{#if contextMenu}
	<ContextMenu
		x={contextMenu.x}
		y={contextMenu.y}
		label={contextMenu.kind === 'project' ? `${contextMenu.agent.title || contextMenu.agent.name} actions` : `${contextMenu.tab.title} tab actions`}
		items={contextMenuItems(contextMenu)}
		onselect={(action) => selectContextMenuItem(contextMenu!, action)}
		onclose={() => (contextMenu = null)}
	/>
{/if}

{/snippet}

{#if !serverConnected}
	<div data-connection-status role="status" aria-live="polite" class="pointer-events-none fixed inset-x-0 top-[calc(3.5rem+env(safe-area-inset-top))] z-[200] flex justify-center px-3">
		<div class="flex max-w-md items-center gap-3 rounded-xl border border-amber-500/30 bg-card/95 px-4 py-3 shadow-xl backdrop-blur">
			<svg class="h-5 w-5 shrink-0 animate-pulse text-amber-500" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" d="M8.288 15.038a5.25 5.25 0 017.424 0M5.106 11.856c3.807-3.808 9.98-3.808 13.788 0M1.924 8.674c5.565-5.565 14.587-5.565 20.152 0M12 20.25h.008v.008H12v-.008z" /></svg>
			<div>
				<div class="text-sm font-semibold">Connection interrupted</div>
				<p class="text-xs text-muted-foreground">Retrying in the background. Your draft is saved and you can keep typing.</p>
			</div>
		</div>
	</div>
{/if}

{#if !dockerAvailable}
	<div class="fixed inset-0 z-[100] flex items-center justify-center bg-black/60 backdrop-blur-sm"><div class="mx-4 w-full max-w-sm space-y-4 rounded-xl border border-border bg-card p-6 shadow-2xl"><div class="flex items-center gap-3"><div class="flex h-10 w-10 items-center justify-center rounded-full bg-amber-500/10"><svg class="h-5 w-5 text-amber-500" fill="none" viewBox="0 0 24 24" stroke="currentColor" stroke-width="2"><path stroke-linecap="round" stroke-linejoin="round" d="M12 9v3.75m-9.303 3.376c-.866 1.5.217 3.374 1.948 3.374h14.71c1.73 0 2.813-1.874 1.948-3.374L13.949 3.378c-.866-1.5-3.032-1.5-3.898 0L2.697 16.126zM12 15.75h.007v.008H12v-.008z" /></svg></div><div><h3 class="text-sm font-semibold">Container runtime is not running</h3><p class="text-xs text-muted-foreground">{dockerInstalled ? 'Start Docker or Podman to run queued work.' : 'Install Docker or Podman to run ACP workers.'}</p></div></div><div class="flex justify-end gap-2"><button type="button" onclick={() => (dockerAvailable = true)} class="rounded-lg border border-border px-3 py-1.5 text-xs hover:bg-secondary">Dismiss</button>{#if dockerCanStart}<button type="button" onclick={startDocker} disabled={dockerStarting} class="rounded-lg bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-50">{dockerStarting ? 'Starting…' : 'Start runtime'}</button>{/if}</div></div></div>
{/if}

<style>
	/* The window owns the controls. The topmost tab strip or Canvas toolbar leaves room for them. */
	.workspace-shell.inline-titlebar {
		position: relative;
		--desktop-titlebar-width: 8rem;
	}
	.inline-titlebar .workspace-titlebar {
		position: absolute;
		top: env(safe-area-inset-top, 0px);
		right: env(safe-area-inset-right, 0px);
		width: var(--desktop-titlebar-width);
		height: 2.25rem;
	}
	.workspace-shell[data-foldable] {
		position: fixed;
		inset-inline: 0;
		top: var(--workspace-viewport-top, 0px);
		height: var(--workspace-viewport-height, 100dvh);
	}
	.workspace-shell[data-foldable] .workspace-mobile-header,
	.workspace-shell[data-foldable] .workspace-bottom-navigation,
	.workspace-shell[data-foldable] :global([data-workspace-sidebar]) { display: none; }
	@media (max-width: 1023px) {
		.workspace-shell {
			position: fixed;
			inset-inline: 0;
			top: var(--workspace-viewport-top, 0px);
			height: var(--workspace-viewport-height, 100dvh);
		}
		.workspace-shell:global([data-keyboard-open]) .workspace-bottom-navigation,
		.workspace-shell:global([data-keyboard-open]) .workspace-mobile-header,
		.workspace-shell:global([data-keyboard-open]) :global(.workspace-mobile-tabs) { display: none !important; }
	}
	.workspace-navigation { position: fixed; inset: 0; width: 100%; max-width: none; height: 100dvh; max-height: none; margin: 0; padding: 0; border: 0; background: transparent; color: hsl(var(--foreground)); }
	.workspace-navigation::backdrop { background: #0008; }
	.navigation-sheet { position: absolute; top: calc(var(--planning-viewport-top, 0px) + var(--planning-viewport-height, 100dvh) - 12px); transform: translateY(-100%); left: max(12px, env(safe-area-inset-left)); width: min(calc(100% - 24px), 26rem); height: min(46rem, calc(var(--planning-viewport-height, 100dvh) - 24px)); padding-bottom: max(12px, env(safe-area-inset-bottom)); }
	.navigation-sheet :global(a), .navigation-sheet :global(button) { min-height: 44px; }
</style>
