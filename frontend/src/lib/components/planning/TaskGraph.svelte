<script lang="ts">
  import { tick } from "svelte";
  import type { Task } from "$lib/api";
  import { dateLabel, lanes, taskLabel, taskLane } from "$lib/taskPlanning";
  import {
    buildTaskGraph,
    computeTaskTrace,
    type GraphEdge,
    type GraphNode,
  } from "$lib/taskGraph";

  let {
    taskList,
    status = "active",
    projectName,
    agentName,
    onactions,
    onshowall,
  }: {
    taskList: Task[];
    status?: string;
    projectName: (task: Task) => string;
    agentName: (task: Task) => string;
    onactions: (task: Task) => void;
    onshowall?: () => void;
  } = $props();

  let includeDelegation = $state(true);
  let connectedOnly = $state(false);
  let isolateChain = $state(false);
  let focusedId = $state<string | null>(null);
  let hoveredId = $state<string | null>(null);

  let viewport: HTMLDivElement | undefined = $state();
  let scale = $state(1);
  let panX = $state(0);
  let panY = $state(0);
  let panning = $state(false);
  let panStartX = 0;
  let panStartY = 0;
  let panOriginX = 0;
  let panOriginY = 0;
  let hasAutoFitted = false;

  const layout = $derived(buildTaskGraph(taskList, { includeDelegation }));

  // Clear stale focus if the focused node disappears after filter/live refresh.
  $effect(() => {
    const id = focusedId;
    if (id && !layout.nodes.some((n) => n.id === id)) {
      focusedId = null;
      isolateChain = false;
    }
  });

  const activeFocusId = $derived(focusedId ?? hoveredId);
  const activeTrace = $derived(computeTaskTrace(layout, activeFocusId));
  const lockedTrace = $derived(computeTaskTrace(layout, focusedId));
  const focusedNode = $derived(
    focusedId ? layout.nodes.find((n) => n.id === focusedId) ?? null : null,
  );

  // Auto-fit once when connected nodes first render (using a readable minimum scale).
  $effect(() => {
    const count = layout.nodes.length;
    const width = layout.width;
    const height = layout.height;
    if (count > 0 && width > 0 && height > 0 && !hasAutoFitted && viewport) {
      hasAutoFitted = true;
      void tick().then(() => fitToView(0.75));
    }
    if (count === 0) {
      hasAutoFitted = false;
    }
  });

  // When toggling Isolate chain, re-fit to the visible nodes so the isolated chain fills the viewport cleanly.
  $effect(() => {
    const isolated = isolateChain;
    const trace = lockedTrace;
    if (isolated && trace && viewport) {
      void tick().then(() => fitToView(0.5, true));
    }
  });

  function laneColor(laneId: string): string {
    return lanes.find((l) => l.id === laneId)?.color ?? "#64748b";
  }

  function priorityLabel(priority: number): string | null {
    if (priority >= 10) return "Urgent";
    if (priority >= 5) return "High";
    if (priority < 0) return "Low";
    return null;
  }

  function fitToView(minScale = 0.35, visibleOnly = false) {
    if (!viewport || layout.width <= 0 || layout.height <= 0) {
      scale = 1;
      panX = 0;
      panY = 0;
      return;
    }
    const rect = viewport.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;

    const targetNodes = visibleOnly
      ? layout.nodes.filter((n) => !isNodeHiddenByIsolation(n))
      : layout.nodes;
    if (!targetNodes.length) return;

    const minX = visibleOnly ? Math.min(...targetNodes.map((n) => n.x)) : 0;
    const minY = visibleOnly ? Math.min(...targetNodes.map((n) => n.y)) : 0;
    const maxX = visibleOnly
      ? Math.max(...targetNodes.map((n) => n.x + n.width))
      : layout.width;
    const maxY = visibleOnly
      ? Math.max(...targetNodes.map((n) => n.y + n.height))
      : layout.height;
    const boxW = Math.max(1, maxX - minX);
    const boxH = Math.max(1, maxY - minY);

    const pad = 24;
    const availW = Math.max(120, rect.width - pad * 2);
    const availH = Math.max(120, rect.height - pad * 2);
    const nextScale = Math.max(
      minScale,
      Math.min(1, availW / boxW, availH / boxH),
    );
    scale = Math.round(nextScale * 100) / 100;
    const scaledW = boxW * scale;
    const scaledH = boxH * scale;
    panX = Math.round(
      (scaledW <= availW ? (rect.width - scaledW) / 2 : pad) - minX * scale,
    );
    panY = Math.round(
      (scaledH <= availH ? (rect.height - scaledH) / 2 : pad) - minY * scale,
    );
  }

  function resetView() {
    scale = 1;
    panX = 16;
    panY = 16;
  }

  function zoomBy(factor: number) {
    if (!viewport) {
      scale = Math.max(0.35, Math.min(1.75, Math.round(scale * factor * 100) / 100));
      return;
    }
    const rect = viewport.getBoundingClientRect();
    const cx = rect.width / 2;
    const cy = rect.height / 2;
    const next = Math.max(0.35, Math.min(1.75, Math.round(scale * factor * 100) / 100));
    const ratio = next / scale;
    panX = Math.round(cx - (cx - panX) * ratio);
    panY = Math.round(cy - (cy - panY) * ratio);
    scale = next;
  }

  function onViewportPointerDown(event: PointerEvent) {
    if (event.button !== 0) return;
    const target = event.target as HTMLElement | null;
    if (target?.closest("[data-graph-node], button, a, input, select")) return;
    panning = true;
    panStartX = event.clientX;
    panStartY = event.clientY;
    panOriginX = panX;
    panOriginY = panY;
    viewport?.setPointerCapture(event.pointerId);
  }

  function onViewportPointerMove(event: PointerEvent) {
    if (!panning) return;
    panX = panOriginX + (event.clientX - panStartX);
    panY = panOriginY + (event.clientY - panStartY);
  }

  function onViewportPointerUp(event: PointerEvent) {
    if (!panning) return;
    const moved = Math.hypot(event.clientX - panStartX, event.clientY - panStartY);
    panning = false;
    if (viewport?.hasPointerCapture(event.pointerId)) {
      viewport.releasePointerCapture(event.pointerId);
    }
    if (moved < 5) {
      focusedId = null;
      isolateChain = false;
    }
  }

  function onViewportWheel(event: WheelEvent) {
    if (event.ctrlKey || event.metaKey) {
      event.preventDefault();
      zoomBy(event.deltaY < 0 ? 1.12 : 0.89);
      return;
    }
    // Pan smoothly inside the graph canvas when wheeling over it.
    event.preventDefault();
    panX -= event.deltaX;
    panY -= event.deltaY;
  }

  function toggleFocus(nodeId: string) {
    if (focusedId === nodeId) {
      focusedId = null;
      isolateChain = false;
    } else {
      focusedId = nodeId;
    }
  }

  function nodeRelation(node: GraphNode): "focus" | "upstream" | "downstream" | "dimmed" | "normal" {
    if (!activeTrace) return "normal";
    if (activeTrace.focusId === node.id) return "focus";
    if (activeTrace.upstreamNodes.has(node.id)) return "upstream";
    if (activeTrace.downstreamNodes.has(node.id)) return "downstream";
    return "dimmed";
  }

  function isNodeHiddenByIsolation(node: GraphNode): boolean {
    if (!isolateChain || !lockedTrace) return false;
    return (
      lockedTrace.focusId !== node.id &&
      !lockedTrace.upstreamNodes.has(node.id) &&
      !lockedTrace.downstreamNodes.has(node.id)
    );
  }

  function isEdgeHiddenByIsolation(edge: GraphEdge): boolean {
    if (!isolateChain || !lockedTrace) return false;
    return !lockedTrace.highlightedEdges.has(edge.id);
  }

  function edgeStroke(edge: GraphEdge): string {
    if (edge.kind === "delegation") return "#8b5cf6";
    if (edge.status === "blocking") return "#f59e0b";
    if (edge.status === "satisfied") return "#10b981";
    return "#94a3b8";
  }

  function edgeMarker(edge: GraphEdge): string {
    if (edge.kind === "delegation") return "url(#task-graph-arrow-delegation)";
    if (edge.status === "blocking") return "url(#task-graph-arrow-blocking)";
    if (edge.status === "satisfied") return "url(#task-graph-arrow-satisfied)";
    return "url(#task-graph-arrow-external)";
  }

  function edgeClass(edge: GraphEdge): string {
    if (!activeTrace) return "edge-normal";
    return activeTrace.highlightedEdges.has(edge.id) ? "edge-highlighted" : "edge-dimmed";
  }

  function focusNodeInViewport(nodeId: string) {
    focusedId = nodeId;
    const node = layout.nodes.find((n) => n.id === nodeId);
    if (!node || !viewport) return;
    const rect = viewport.getBoundingClientRect();
    panX = Math.round(rect.width / 2 - (node.x + node.width / 2) * scale);
    panY = Math.round(rect.height / 2 - (node.y + node.height / 2) * scale);
  }
</script>

<svelte:window
  onkeydown={(event) => {
    if (event.key === "Escape" && focusedId) {
      focusedId = null;
      isolateChain = false;
    }
  }}
/>

<div class="graph-view" data-task-graph>
  <div class="graph-toolbar">
    <div class="toolbar-group">
      <label class="toggle">
        <input type="checkbox" bind:checked={includeDelegation} />
        <span>Delegation links</span>
      </label>
      <label class="toggle">
        <input type="checkbox" bind:checked={connectedOnly} />
        <span>With dependencies only</span>
      </label>
      {#if layout.externalCount > 0 && status !== "all" && onshowall}
        <button type="button" class="pill-action" onclick={onshowall}>
          Show all lanes ({layout.externalCount} outside filter)
        </button>
      {/if}
    </div>
    <div class="toolbar-group zoom-controls" aria-label="Graph zoom controls">
      <button
        type="button"
        aria-label="Zoom out"
        onclick={() => zoomBy(0.85)}
        disabled={!layout.nodes.length}>−</button
      >
      <span class="zoom-readout" aria-live="polite">{Math.round(scale * 100)}%</span>
      <button
        type="button"
        aria-label="Zoom in"
        onclick={() => zoomBy(1.18)}
        disabled={!layout.nodes.length}>+</button
      >
      <button
        type="button"
        onclick={() => fitToView(0.35, isolateChain)}
        disabled={!layout.nodes.length}>Fit</button
      >
      <button
        type="button"
        onclick={resetView}
        disabled={!layout.nodes.length}>Reset</button
      >
    </div>
  </div>

  <div class="graph-legend" aria-label="Dependency graph legend">
    <span class="legend-item">
      <span class="swatch blocking"></span>Blocking dependency ({layout.blockingEdgeCount})
    </span>
    <span class="legend-item">
      <span class="swatch satisfied"></span>Completed dependency ({Math.max(
        0,
        layout.dependencyEdgeCount - layout.blockingEdgeCount - layout.edges.filter((e) => e.status === "external").length,
      )})
    </span>
    {#if layout.externalCount > 0}
      <span class="legend-item">
        <span class="swatch external"></span>Outside filter ({layout.externalCount})
      </span>
    {/if}
    {#if includeDelegation}
      <span class="legend-item">
        <span class="swatch delegation"></span>Delegated subtask ({layout.delegationEdgeCount})
      </span>
    {/if}
    <span class="legend-tip">Click any task node to trace upstream & downstream dependencies.</span>
  </div>

  {#if focusedNode && lockedTrace}
    <div class="trace-bar" data-graph-trace-bar role="region" aria-label="Focused task dependency trace">
      <div class="trace-summary">
        <strong>{focusedNode.label}</strong>
        <span class="trace-counts">
          {lockedTrace.upstreamNodes.size} upstream{lockedTrace.blockingUpstreamNodes.size
            ? ` (${lockedTrace.blockingUpstreamNodes.size} blocking)`
            : ""} · {lockedTrace.downstreamNodes.size} downstream
        </span>
      </div>
      <div class="trace-actions">
        <label class="toggle compact">
          <input type="checkbox" bind:checked={isolateChain} />
          <span>Isolate chain</span>
        </label>
        {#if focusedNode.task}
          <a class="trace-link" href={`/tasks/${focusedNode.task.id}`}>Open task</a>
          <button
            type="button"
            onclick={() => focusedNode.task && onactions(focusedNode.task)}
          >Actions</button>
        {:else}
          <a class="trace-link" href={`/tasks/${focusedNode.id}`}>Open task</a>
        {/if}
        <button
          type="button"
          onclick={() => {
            focusedId = null;
            isolateChain = false;
          }}>Clear trace</button
        >
      </div>
    </div>
  {/if}

  {#if layout.nodes.length === 0}
    <div class="graph-empty" data-graph-empty>
      <p>No dependency links in the current view.</p>
      <small>
        Tasks with <code>depends_on</code>{includeDelegation ? " or delegated subtasks" : ""} are
        graphed here from left (prerequisites) to right (dependents).
      </small>
      {#if status !== "all" && onshowall}
        <button type="button" onclick={onshowall}>Switch to All tasks</button>
      {/if}
    </div>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div
      bind:this={viewport}
      class="graph-viewport"
      class:panning
      data-graph-viewport
      role="region"
      aria-label="Task dependency graph canvas"
      onpointerdown={onViewportPointerDown}
      onpointermove={onViewportPointerMove}
      onpointerup={onViewportPointerUp}
      onpointercancel={onViewportPointerUp}
      onwheel={onViewportWheel}
    >
      <div
        class="graph-stage"
        style:width={`${layout.width}px`}
        style:height={`${layout.height}px`}
        style:transform={`translate(${panX}px, ${panY}px) scale(${scale})`}
      >
        <svg
          class="graph-edges"
          width={layout.width}
          height={layout.height}
          viewBox={`0 0 ${layout.width} ${layout.height}`}
          aria-hidden="true"
        >
          <defs>
            <marker
              id="task-graph-arrow-blocking"
              viewBox="0 0 10 10"
              refX="8.5"
              refY="5"
              markerWidth="6.5"
              markerHeight="6.5"
              orient="auto"
            >
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#f59e0b" />
            </marker>
            <marker
              id="task-graph-arrow-satisfied"
              viewBox="0 0 10 10"
              refX="8.5"
              refY="5"
              markerWidth="6.5"
              markerHeight="6.5"
              orient="auto"
            >
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#10b981" />
            </marker>
            <marker
              id="task-graph-arrow-external"
              viewBox="0 0 10 10"
              refX="8.5"
              refY="5"
              markerWidth="6.5"
              markerHeight="6.5"
              orient="auto"
            >
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#94a3b8" />
            </marker>
            <marker
              id="task-graph-arrow-delegation"
              viewBox="0 0 10 10"
              refX="8.5"
              refY="5"
              markerWidth="6.5"
              markerHeight="6.5"
              orient="auto"
            >
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#8b5cf6" />
            </marker>
          </defs>
          {#each layout.edges as edge (edge.id)}
            {#if !isEdgeHiddenByIsolation(edge)}
              <path
                d={edge.path}
                fill="none"
                stroke={edgeStroke(edge)}
                stroke-width={activeTrace?.highlightedEdges.has(edge.id) ? 2.6 : 1.8}
                stroke-dasharray={edge.kind === "delegation"
                  ? "6 4"
                  : edge.status === "external"
                    ? "4 4"
                    : undefined}
                marker-end={edgeMarker(edge)}
                class={edgeClass(edge)}
                data-graph-edge={edge.id}
                data-edge-kind={edge.kind}
                data-edge-status={edge.status}
              />
            {/if}
          {/each}
        </svg>

        {#each layout.nodes as node (node.id)}
          {#if !isNodeHiddenByIsolation(node)}
            {@const rel = nodeRelation(node)}
            {#if node.kind === "task" && node.task}
              {@const task = node.task}
              {@const prio = priorityLabel(task.priority)}
              <article
                class="graph-node task-node"
                class:rel-focus={rel === "focus"}
                class:rel-upstream={rel === "upstream"}
                class:rel-downstream={rel === "downstream"}
                class:rel-dimmed={rel === "dimmed"}
                data-graph-node={task.id}
                data-planning-card={task.id}
                data-graph-relation={rel}
                style:left={`${node.x}px`}
                style:top={`${node.y}px`}
                style:width={`${node.width}px`}
                style:height={`${node.height}px`}
                style:--lane-color={laneColor(node.lane)}
                onmouseenter={() => (hoveredId = task.id)}
                onmouseleave={() => {
                  if (hoveredId === task.id) hoveredId = null;
                }}
              >
                <div class="node-header">
                  <span class="node-context" title={`${projectName(task)} · ${agentName(task)}`}>
                    {projectName(task)} · {agentName(task)}
                  </span>
                  <button
                    type="button"
                    class="node-actions-btn"
                    aria-label={`Actions for ${task.title}`}
                    onclick={(e) => {
                      e.stopPropagation();
                      onactions(task);
                    }}>•••</button
                  >
                </div>
                <div class="node-title-row">
                  <button
                    type="button"
                    class="node-focus-hit"
                    aria-pressed={focusedId === task.id}
                    aria-label={`Trace dependencies for ${task.title}`}
                    onclick={() => toggleFocus(task.id)}
                  >
                    <span class="node-title">{task.title}</span>
                  </button>
                  <a
                    class="node-open"
                    href={`/tasks/${task.id}`}
                    aria-label={`Open ${task.title}`}
                    title="Open task details"
                    onclick={(e) => e.stopPropagation()}>↗</a
                  >
                </div>
                <div class="node-footer">
                  <span class="node-status" style:color={laneColor(node.lane)}>
                    {taskLabel(task)}
                  </span>
                  {#if prio}
                    <span class="node-chip">{prio}</span>
                  {/if}
                  {#if rel === "upstream"}
                    <span class="node-chip upstream">
                      {activeTrace?.blockingUpstreamNodes.has(task.id) ? "Blocking" : "Upstream"}
                    </span>
                  {:else if rel === "downstream"}
                    <span class="node-chip downstream">Downstream</span>
                  {/if}
                  <span class="node-deg" title={`${node.inDegree} incoming · ${node.outDegree} outgoing`}>
                    {#if node.inDegree > 0}←{node.inDegree}{/if}
                    {#if node.inDegree > 0 && node.outDegree > 0} · {/if}
                    {#if node.outDegree > 0}→{node.outDegree}{/if}
                  </span>
                </div>
                {#if task.start_after}
                  <div class="node-schedule">◇ {dateLabel(task.start_after)}</div>
                {/if}
              </article>
            {:else}
              <article
                class="graph-node external-node"
                class:rel-focus={rel === "focus"}
                class:rel-upstream={rel === "upstream"}
                class:rel-downstream={rel === "downstream"}
                class:rel-dimmed={rel === "dimmed"}
                data-graph-node={node.id}
                data-graph-external="true"
                data-graph-relation={rel}
                style:left={`${node.x}px`}
                style:top={`${node.y}px`}
                style:width={`${node.width}px`}
                style:height={`${node.height}px`}
                onmouseenter={() => (hoveredId = node.id)}
                onmouseleave={() => {
                  if (hoveredId === node.id) hoveredId = null;
                }}
              >
                <div class="node-header">
                  <span class="node-context">Outside current filter</span>
                </div>
                <div class="node-title-row">
                  <button
                    type="button"
                    class="node-focus-hit"
                    aria-pressed={focusedId === node.id}
                    aria-label={`Trace dependencies for ${node.label}`}
                    onclick={() => toggleFocus(node.id)}
                  >
                    <span class="node-title">{node.label}</span>
                  </button>
                  <a
                    class="node-open"
                    href={`/tasks/${node.id}`}
                    aria-label={`Open ${node.label}`}
                    title="Open task details"
                    onclick={(e) => e.stopPropagation()}>↗</a
                  >
                </div>
              </article>
            {/if}
          {/if}
        {/each}
      </div>
    </div>
  {/if}

  {#if !connectedOnly && layout.standaloneTasks.length > 0}
    <section class="standalone-section" data-graph-standalone aria-label="Tasks without dependencies">
      <header class="standalone-header">
        <h2>Independent tasks</h2>
        <span>{layout.standaloneTasks.length} without dependencies in this view</span>
      </header>
      <div class="standalone-grid">
        {#each layout.standaloneTasks as task (task.id)}
          <article class="standalone-card" data-planning-card={task.id}>
            <div class="node-header">
              <span class="node-context" title={`${projectName(task)} · ${agentName(task)}`}>
                {projectName(task)} · {agentName(task)}
              </span>
              <button
                type="button"
                class="node-actions-btn"
                aria-label={`Actions for ${task.title}`}
                onclick={() => onactions(task)}>•••</button
              >
            </div>
            <a class="standalone-title" href={`/tasks/${task.id}`}>{task.title}</a>
            <div class="node-footer">
              <span class="node-status" style:color={laneColor(taskLane(task))}>
                {taskLabel(task)}
              </span>
              {#if task.start_after}
                <span class="node-schedule-inline">◇ {dateLabel(task.start_after)}</span>
              {/if}
            </div>
          </article>
        {/each}
      </div>
    </section>
  {/if}

  {#if layout.nodes.length > 0 && focusedNode && lockedTrace}
    <div class="trace-jump-list" aria-label="Connected tasks in trace">
      {#if lockedTrace.directUpstreamNodes.size > 0}
        <div class="jump-group">
          <span>Direct prerequisites:</span>
          {#each [...lockedTrace.directUpstreamNodes] as id}
            {@const n = layout.nodes.find((candidate) => candidate.id === id)}
            {#if n}
              <button type="button" onclick={() => focusNodeInViewport(id)}>{n.label}</button>
            {/if}
          {/each}
        </div>
      {/if}
      {#if lockedTrace.directDownstreamNodes.size > 0}
        <div class="jump-group">
          <span>Direct dependents:</span>
          {#each [...lockedTrace.directDownstreamNodes] as id}
            {@const n = layout.nodes.find((candidate) => candidate.id === id)}
            {#if n}
              <button type="button" onclick={() => focusNodeInViewport(id)}>{n.label}</button>
            {/if}
          {/each}
        </div>
      {/if}
    </div>
  {/if}
</div>

<style>
  .graph-view {
    display: flex;
    flex-direction: column;
    gap: 10px;
    min-width: 0;
  }
  .graph-toolbar {
    display: flex;
    justify-content: space-between;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
  }
  .toolbar-group {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
  }
  .toggle {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 12px;
    color: hsl(var(--foreground));
    cursor: pointer;
    padding: 4px 10px;
    border-radius: 8px;
    border: 1px solid hsl(var(--border));
    background: hsl(var(--card));
    min-height: 34px;
    user-select: none;
  }
  .toggle.compact {
    min-height: 30px;
    padding: 2px 8px;
    font-size: 11px;
  }
  .toggle input {
    min-height: auto;
    margin: 0;
  }
  .pill-action,
  .zoom-controls button,
  .trace-actions button,
  .trace-link,
  .graph-empty button,
  .jump-group button {
    border: 1px solid hsl(var(--border));
    background: hsl(var(--card));
    color: hsl(var(--foreground));
    border-radius: 8px;
    padding: 5px 10px;
    min-height: 34px;
    font-size: 11px;
    font-weight: 500;
    cursor: pointer;
    text-decoration: none;
    display: inline-flex;
    align-items: center;
  }
  .pill-action {
    border-color: hsl(var(--primary) / 0.35);
    color: hsl(var(--primary));
    background: hsl(var(--primary) / 0.08);
  }
  .zoom-controls button:hover:not(:disabled),
  .trace-actions button:hover,
  .trace-link:hover,
  .pill-action:hover,
  .graph-empty button:hover,
  .jump-group button:hover {
    background: hsl(var(--accent));
  }
  .zoom-controls button:disabled {
    opacity: 0.45;
    cursor: not-allowed;
  }
  .zoom-readout {
    font-size: 11px;
    color: hsl(var(--muted-foreground));
    min-width: 40px;
    text-align: center;
    font-variant-numeric: tabular-nums;
  }
  .graph-legend {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px 16px;
    font-size: 11px;
    color: hsl(var(--muted-foreground));
  }
  .legend-item {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .swatch {
    display: inline-block;
    width: 18px;
    height: 0;
    border-top: 2px solid;
  }
  .swatch.blocking {
    border-color: #f59e0b;
  }
  .swatch.satisfied {
    border-color: #10b981;
  }
  .swatch.external {
    border-color: #94a3b8;
    border-top-style: dashed;
  }
  .swatch.delegation {
    border-color: #8b5cf6;
    border-top-style: dashed;
  }
  .legend-tip {
    margin-left: auto;
  }
  .trace-bar {
    display: flex;
    justify-content: space-between;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
    padding: 8px 12px;
    border-radius: 10px;
    border: 1px solid hsl(var(--primary) / 0.35);
    background: hsl(var(--primary) / 0.07);
    font-size: 12px;
  }
  .trace-summary {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    min-width: 0;
  }
  .trace-summary strong {
    font-weight: 650;
  }
  .trace-counts {
    font-size: 11px;
    color: hsl(var(--muted-foreground));
  }
  .trace-actions {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
  }
  .trace-actions button,
  .trace-link {
    min-height: 30px;
    padding: 4px 9px;
  }
  .graph-empty {
    border: 1px dashed hsl(var(--border));
    border-radius: 12px;
    background: hsl(var(--muted) / 0.3);
    padding: 36px 20px;
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
  }
  .graph-empty p {
    font-size: 13px;
    font-weight: 600;
  }
  .graph-empty small {
    font-size: 12px;
    color: hsl(var(--muted-foreground));
    max-width: 520px;
  }
  .graph-empty code {
    font-size: 11px;
    padding: 1px 4px;
    border-radius: 4px;
    background: hsl(var(--muted));
  }
  .graph-viewport {
    position: relative;
    width: 100%;
    height: max(360px, calc(var(--planner-height, 100dvh) - 340px));
    min-height: 320px;
    overflow: hidden;
    border: 1px solid hsl(var(--border));
    border-radius: 12px;
    background-color: hsl(var(--muted) / 0.32);
    background-image: radial-gradient(hsl(var(--border) / 0.7) 1px, transparent 1px);
    background-size: 20px 20px;
    cursor: grab;
    touch-action: none;
    user-select: none;
  }
  .graph-viewport.panning {
    cursor: grabbing;
  }
  .graph-stage {
    position: absolute;
    top: 0;
    left: 0;
    transform-origin: 0 0;
  }
  .graph-edges {
    position: absolute;
    inset: 0;
    overflow: visible;
    pointer-events: none;
  }
  .graph-edges path {
    transition: opacity 0.14s ease, stroke-width 0.14s ease;
  }
  .graph-edges path.edge-normal {
    opacity: 0.82;
  }
  .graph-edges path.edge-highlighted {
    opacity: 1;
  }
  .graph-edges path.edge-dimmed {
    opacity: 0.22;
  }
  .graph-node {
    position: absolute;
    box-sizing: border-box;
    border-radius: 11px;
    border: 1px solid hsl(var(--border));
    background: hsl(var(--card));
    padding: 9px 11px 8px 14px;
    box-shadow: 0 1px 3px #00000010;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    transition: opacity 0.14s ease, border-color 0.14s ease, box-shadow 0.14s ease;
    cursor: default;
  }
  .task-node::before {
    content: "";
    position: absolute;
    left: 0;
    top: 8px;
    bottom: 8px;
    width: 4px;
    border-radius: 0 4px 4px 0;
    background: var(--lane-color, #64748b);
  }
  .external-node {
    border-style: dashed;
    background: hsl(var(--muted) / 0.75);
    padding-left: 11px;
  }
  .graph-node.rel-focus {
    border-color: hsl(var(--primary));
    box-shadow: 0 0 0 2px hsl(var(--primary) / 0.3), 0 4px 14px #00000018;
    z-index: 3;
  }
  .graph-node.rel-upstream {
    border-color: #f59e0b;
    box-shadow: 0 0 0 1px #f59e0b55, 0 2px 8px #00000012;
    z-index: 2;
  }
  .graph-node.rel-downstream {
    border-color: #3b82f6;
    box-shadow: 0 0 0 1px #3b82f655, 0 2px 8px #00000012;
    z-index: 2;
  }
  .graph-node.rel-dimmed {
    opacity: 0.38;
  }
  .node-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    min-width: 0;
  }
  .node-context {
    font-size: 10px;
    color: hsl(var(--muted-foreground));
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .node-actions-btn {
    border: 0;
    background: transparent;
    color: hsl(var(--muted-foreground));
    min-width: 24px;
    min-height: 24px;
    padding: 0 4px;
    border-radius: 6px;
    font-weight: 700;
    font-size: 11px;
    cursor: pointer;
    flex-shrink: 0;
  }
  .node-actions-btn:hover {
    background: hsl(var(--accent));
    color: hsl(var(--foreground));
  }
  .node-title-row {
    display: flex;
    align-items: flex-start;
    gap: 6px;
    min-width: 0;
    margin: 2px 0;
  }
  .node-focus-hit {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    padding: 0;
    text-align: left;
    color: hsl(var(--foreground));
    cursor: pointer;
  }
  .node-title {
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
    font-size: 12px;
    font-weight: 600;
    line-height: 1.35;
  }
  .node-focus-hit:hover .node-title {
    color: hsl(var(--primary));
  }
  .node-open {
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: 6px;
    font-size: 12px;
    color: hsl(var(--muted-foreground));
    text-decoration: none;
  }
  .node-open:hover {
    background: hsl(var(--accent));
    color: hsl(var(--foreground));
  }
  .node-footer {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    font-size: 10px;
  }
  .node-status {
    font-weight: 650;
  }
  .node-chip {
    padding: 1px 5px;
    border-radius: 999px;
    background: hsl(var(--muted));
    color: hsl(var(--muted-foreground));
    font-weight: 600;
  }
  .node-chip.upstream {
    background: #f59e0b22;
    color: #d97706;
  }
  .node-chip.downstream {
    background: #3b82f622;
    color: #2563eb;
  }
  .node-deg {
    margin-left: auto;
    color: hsl(var(--muted-foreground));
    font-variant-numeric: tabular-nums;
  }
  .node-schedule {
    font-size: 9.5px;
    color: hsl(var(--muted-foreground));
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .trace-jump-list {
    display: flex;
    flex-wrap: wrap;
    gap: 8px 16px;
    padding: 8px 12px;
    border: 1px solid hsl(var(--border));
    border-radius: 10px;
    background: hsl(var(--card));
    font-size: 11px;
  }
  .jump-group {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
    color: hsl(var(--muted-foreground));
  }
  .jump-group button {
    min-height: 26px;
    padding: 2px 8px;
    font-size: 11px;
  }
  .standalone-section {
    margin-top: 6px;
    border-top: 1px solid hsl(var(--border));
    padding-top: 12px;
  }
  .standalone-header {
    display: flex;
    align-items: baseline;
    gap: 10px;
    margin-bottom: 10px;
  }
  .standalone-header h2 {
    font-size: 12px;
    font-weight: 650;
  }
  .standalone-header span {
    font-size: 11px;
    color: hsl(var(--muted-foreground));
  }
  .standalone-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(230px, 1fr));
    gap: 8px;
  }
  .standalone-card {
    border: 1px solid hsl(var(--border));
    border-radius: 10px;
    background: hsl(var(--card));
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }
  .standalone-title {
    font-size: 12px;
    font-weight: 600;
    line-height: 1.35;
    overflow-wrap: anywhere;
  }
  .standalone-title:hover {
    text-decoration: underline;
  }
  .node-schedule-inline {
    margin-left: auto;
    font-size: 10px;
    color: hsl(var(--muted-foreground));
  }
  @container task-planner (max-width: 640px) {
    .legend-tip {
      display: none;
    }
    .graph-viewport {
      height: 360px;
      min-height: 280px;
    }
  }
</style>
