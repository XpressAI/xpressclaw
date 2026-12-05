import type { Task } from "$lib/api";
import { taskLane } from "$lib/taskPlanning";

export type GraphEdgeKind = "dependency" | "delegation";
export type GraphEdgeStatus = "blocking" | "satisfied" | "external" | "delegation";

export interface GraphNode {
  id: string;
  kind: "task" | "external";
  task: Task | null;
  label: string;
  lane: string;
  x: number;
  y: number;
  width: number;
  height: number;
  rank: number;
  componentIndex: number;
  inDegree: number;
  outDegree: number;
  blockingInCount: number;
}

export interface GraphEdge {
  id: string;
  from: string;
  to: string;
  kind: GraphEdgeKind;
  status: GraphEdgeStatus;
  path: string;
}

export interface TaskGraphLayout {
  nodes: GraphNode[];
  edges: GraphEdge[];
  standaloneTasks: Task[];
  externalCount: number;
  dependencyEdgeCount: number;
  delegationEdgeCount: number;
  blockingEdgeCount: number;
  width: number;
  height: number;
}

export interface TaskGraphTrace {
  focusId: string;
  upstreamNodes: Set<string>;
  downstreamNodes: Set<string>;
  directUpstreamNodes: Set<string>;
  directDownstreamNodes: Set<string>;
  blockingUpstreamNodes: Set<string>;
  highlightedEdges: Set<string>;
  upstreamEdgeIds: Set<string>;
  downstreamEdgeIds: Set<string>;
}

export interface TaskGraphOptions {
  includeDelegation: boolean;
}

export const NODE_WIDTH = 252;
export const TASK_NODE_HEIGHT = 114;
export const EXTERNAL_NODE_HEIGHT = 76;
const COL_GAP = 88;
const ROW_GAP = 22;
const COMPONENT_GAP = 42;
const PADDING = 32;

interface RawNode {
  id: string;
  kind: "task" | "external";
  task: Task | null;
  label: string;
  lane: string;
  width: number;
  height: number;
  order: number;
}

interface RawEdge {
  id: string;
  from: string;
  to: string;
  kind: GraphEdgeKind;
  status: GraphEdgeStatus;
}

export function buildTaskGraph(
  taskList: Task[],
  options: TaskGraphOptions,
): TaskGraphLayout {
  const taskById = new Map<string, Task>();
  const orderById = new Map<string, number>();
  taskList.forEach((task, idx) => {
    taskById.set(task.id, task);
    orderById.set(task.id, idx);
  });

  const externalLabels = new Map<string, string>();
  const rawEdges: RawEdge[] = [];
  const pairSeen = new Set<string>();

  // 1. Collect explicit depends_on edges (prerequisite -> dependent).
  for (const task of taskList) {
    for (const depId of task.depends_on ?? []) {
      if (!depId || depId === task.id) continue;
      const pairKey = `${depId}=>${task.id}`;
      if (pairSeen.has(pairKey)) continue;
      pairSeen.add(pairKey);

      const sourceTask = taskById.get(depId) ?? null;
      if (!sourceTask && !externalLabels.has(depId)) {
        externalLabels.set(depId, `Task ${depId.slice(0, 8)}`);
      }
      const status: GraphEdgeStatus = !sourceTask
        ? "external"
        : sourceTask.status === "completed"
          ? "satisfied"
          : "blocking";
      rawEdges.push({
        id: `dep:${depId}->${task.id}`,
        from: depId,
        to: task.id,
        kind: "dependency",
        status,
      });
    }
  }

  // 2. Optionally collect parent_task_id delegation edges (parent -> subtask).
  if (options.includeDelegation) {
    for (const task of taskList) {
      const parentId = task.parent_task_id;
      if (!parentId || parentId === task.id) continue;
      const pairKey = `${parentId}=>${task.id}`;
      if (pairSeen.has(pairKey)) continue;
      pairSeen.add(pairKey);

      const parentTask = taskById.get(parentId) ?? null;
      if (!parentTask && !externalLabels.has(parentId)) {
        externalLabels.set(
          parentId,
          task.parent_title?.trim() || `Parent ${parentId.slice(0, 8)}`,
        );
      }
      rawEdges.push({
        id: `del:${parentId}->${task.id}`,
        from: parentId,
        to: task.id,
        kind: "delegation",
        status: "delegation",
      });
    }
  }

  // Build adjacency and identify connected vs standalone tasks.
  const outgoing = new Map<string, RawEdge[]>();
  const incoming = new Map<string, RawEdge[]>();
  const undirected = new Map<string, Set<string>>();

  const touch = (id: string) => {
    if (!outgoing.has(id)) outgoing.set(id, []);
    if (!incoming.has(id)) incoming.set(id, []);
    if (!undirected.has(id)) undirected.set(id, new Set());
  };

  for (const edge of rawEdges) {
    touch(edge.from);
    touch(edge.to);
    outgoing.get(edge.from)!.push(edge);
    incoming.get(edge.to)!.push(edge);
    undirected.get(edge.from)!.add(edge.to);
    undirected.get(edge.to)!.add(edge.from);
  }

  const connectedIds = new Set(undirected.keys());
  const standaloneTasks = taskList.filter((task) => !connectedIds.has(task.id));

  const rawNodes = new Map<string, RawNode>();
  let externalOrder = taskList.length;
  for (const id of connectedIds) {
    const task = taskById.get(id) ?? null;
    if (task) {
      rawNodes.set(id, {
        id,
        kind: "task",
        task,
        label: task.title,
        lane: taskLane(task),
        width: NODE_WIDTH,
        height: TASK_NODE_HEIGHT,
        order: orderById.get(id) ?? 0,
      });
    } else {
      rawNodes.set(id, {
        id,
        kind: "external",
        task: null,
        label: externalLabels.get(id) ?? `Task ${id.slice(0, 8)}`,
        lane: "external",
        width: NODE_WIDTH,
        height: EXTERNAL_NODE_HEIGHT,
        order: externalOrder++,
      });
    }
  }

  // Partition connected nodes into connected components.
  const visited = new Set<string>();
  const components: string[][] = [];
  const orderedConnected = [...connectedIds].sort(
    (a, b) => (rawNodes.get(a)?.order ?? 0) - (rawNodes.get(b)?.order ?? 0),
  );

  for (const seed of orderedConnected) {
    if (visited.has(seed)) continue;
    const comp: string[] = [];
    const queue = [seed];
    visited.add(seed);
    while (queue.length > 0) {
      const curr = queue.shift()!;
      comp.push(curr);
      for (const neighbor of undirected.get(curr) ?? []) {
        if (!visited.has(neighbor)) {
          visited.add(neighbor);
          queue.push(neighbor);
        }
      }
    }
    components.push(comp);
  }

  // Sort components: components with active blocking edges first, then larger ones, then original order.
  components.sort((a, b) => {
    const blockingA = a.some((id) =>
      (incoming.get(id) ?? []).some((e) => e.status === "blocking"),
    );
    const blockingB = b.some((id) =>
      (incoming.get(id) ?? []).some((e) => e.status === "blocking"),
    );
    if (blockingA !== blockingB) return blockingA ? -1 : 1;
    if (a.length !== b.length) return b.length - a.length;
    const minA = Math.min(...a.map((id) => rawNodes.get(id)?.order ?? 0));
    const minB = Math.min(...b.map((id) => rawNodes.get(id)?.order ?? 0));
    return minA - minB;
  });

  // Lay out each component left-to-right by topological rank with barycenter crossing minimization.
  const placedNodes = new Map<string, GraphNode>();
  let cursorY = PADDING;
  let maxCanvasX = 0;

  components.forEach((comp, componentIndex) => {
    const compSet = new Set(comp);
    const inDeg = new Map<string, number>();
    const rank = new Map<string, number>();

    for (const id of comp) {
      const deg = (incoming.get(id) ?? []).filter((e) => compSet.has(e.from)).length;
      inDeg.set(id, deg);
      rank.set(id, 0);
    }

    // Kahn's topological longest-path ranking (cycle-safe).
    const ready = comp
      .filter((id) => (inDeg.get(id) ?? 0) === 0)
      .sort((a, b) => (rawNodes.get(a)?.order ?? 0) - (rawNodes.get(b)?.order ?? 0));
    const processed = new Set<string>();

    while (ready.length > 0) {
      const u = ready.shift()!;
      processed.add(u);
      const uRank = rank.get(u) ?? 0;
      for (const edge of outgoing.get(u) ?? []) {
        if (!compSet.has(edge.to)) continue;
        const nextRank = uRank + 1;
        if (nextRank > (rank.get(edge.to) ?? 0)) {
          rank.set(edge.to, nextRank);
        }
        const rem = (inDeg.get(edge.to) ?? 1) - 1;
        inDeg.set(edge.to, rem);
        if (rem === 0) {
          ready.push(edge.to);
        }
      }
    }

    // Defensive cycle fallback: place any remaining cyclic nodes cleanly after acyclic ranks.
    if (processed.size < comp.length) {
      let fallbackRank =
        Math.max(0, ...[...processed].map((id) => rank.get(id) ?? 0)) +
        (processed.size > 0 ? 1 : 0);
      const remaining = comp
        .filter((id) => !processed.has(id))
        .sort((a, b) => (rawNodes.get(a)?.order ?? 0) - (rawNodes.get(b)?.order ?? 0));
      for (const id of remaining) {
        rank.set(id, fallbackRank++);
      }
    }

    const maxRank = Math.max(0, ...comp.map((id) => rank.get(id) ?? 0));
    const columns: string[][] = Array.from({ length: maxRank + 1 }, () => []);
    for (const id of comp) {
      columns[rank.get(id) ?? 0].push(id);
    }
    for (const col of columns) {
      col.sort((a, b) => (rawNodes.get(a)?.order ?? 0) - (rawNodes.get(b)?.order ?? 0));
    }

    // Barycenter sweeps to minimize edge crossings.
    const rowPos = new Map<string, number>();
    const syncRowPos = () => {
      for (const col of columns) {
        col.forEach((id, idx) => rowPos.set(id, idx));
      }
    };
    syncRowPos();

    const sortColumnByNeighbors = (
      colIndex: number,
      getNeighbors: (id: string) => string[],
    ) => {
      const col = columns[colIndex];
      const score = new Map<string, number>();
      for (const id of col) {
        const neighbors = getNeighbors(id);
        if (neighbors.length === 0) {
          score.set(id, rowPos.get(id) ?? 0);
        } else {
          const sum = neighbors.reduce((acc, n) => acc + (rowPos.get(n) ?? 0), 0);
          score.set(id, sum / neighbors.length);
        }
      }
      col.sort((a, b) => {
        const diff = (score.get(a) ?? 0) - (score.get(b) ?? 0);
        if (Math.abs(diff) > 1e-6) return diff;
        return (rawNodes.get(a)?.order ?? 0) - (rawNodes.get(b)?.order ?? 0);
      });
      syncRowPos();
    };

    for (let sweep = 0; sweep < 2; sweep++) {
      for (let c = 1; c < columns.length; c++) {
        sortColumnByNeighbors(c, (id) =>
          (incoming.get(id) ?? []).map((e) => e.from).filter((n) => compSet.has(n)),
        );
      }
      for (let c = columns.length - 2; c >= 0; c--) {
        sortColumnByNeighbors(c, (id) =>
          (outgoing.get(id) ?? []).map((e) => e.to).filter((n) => compSet.has(n)),
        );
      }
    }

    // Compute per-column heights and vertically center shorter columns within the component band.
    const colHeights = columns.map((col) => {
      if (col.length === 0) return 0;
      const sum = col.reduce((acc, id) => acc + (rawNodes.get(id)?.height ?? TASK_NODE_HEIGHT), 0);
      return sum + Math.max(0, col.length - 1) * ROW_GAP;
    });
    const bandHeight = Math.max(TASK_NODE_HEIGHT, ...colHeights);

    columns.forEach((col, colIndex) => {
      const x = PADDING + colIndex * (NODE_WIDTH + COL_GAP);
      const colH = colHeights[colIndex];
      let y = cursorY + Math.round((bandHeight - colH) / 2);

      for (const id of col) {
        const raw = rawNodes.get(id)!;
        const inEdges = incoming.get(id) ?? [];
        const outEdges = outgoing.get(id) ?? [];
        const blockingInCount = inEdges.filter((e) => e.status === "blocking").length;
        placedNodes.set(id, {
          id: raw.id,
          kind: raw.kind,
          task: raw.task,
          label: raw.label,
          lane: raw.lane,
          x,
          y,
          width: raw.width,
          height: raw.height,
          rank: colIndex,
          componentIndex,
          inDegree: inEdges.length,
          outDegree: outEdges.length,
          blockingInCount,
        });
        y += raw.height + ROW_GAP;
        maxCanvasX = Math.max(maxCanvasX, x + raw.width);
      }
    });

    cursorY += bandHeight + COMPONENT_GAP;
  });

  const nodes = [...placedNodes.values()];

  // Compute routed cubic Bezier SVG paths for each edge.
  const edges: GraphEdge[] = rawEdges
    .map((edge) => {
      const fromNode = placedNodes.get(edge.from);
      const toNode = placedNodes.get(edge.to);
      if (!fromNode || !toNode) return null;
      return {
        ...edge,
        path: buildEdgePath(fromNode, toNode, nodes),
      };
    })
    .filter((edge): edge is GraphEdge => edge !== null);

  const width = nodes.length > 0 ? maxCanvasX + PADDING : 0;
  const height = nodes.length > 0 ? cursorY - COMPONENT_GAP + PADDING : 0;

  return {
    nodes,
    edges,
    standaloneTasks,
    externalCount: nodes.filter((n) => n.kind === "external").length,
    dependencyEdgeCount: edges.filter((e) => e.kind === "dependency").length,
    delegationEdgeCount: edges.filter((e) => e.kind === "delegation").length,
    blockingEdgeCount: edges.filter((e) => e.status === "blocking").length,
    width,
    height,
  };
}

function buildEdgePath(from: GraphNode, to: GraphNode, allNodes: GraphNode[]): string {
  const x1 = from.x + from.width;
  const y1 = from.y + from.height / 2;
  const x2 = to.x;
  const y2 = to.y + to.height / 2;

  // Back-edge or same-column edge (defensive fallback for cycles).
  if (x2 <= x1 + 8) {
    const topY = Math.min(from.y, to.y) - 28;
    return `M ${x1} ${y1} C ${x1 + 48} ${topY}, ${x2 - 48} ${topY}, ${x2} ${y2}`;
  }

  const dx = Math.max(40, Math.min(140, (x2 - x1) * 0.45));

  // Multi-column skip edge: if the direct Bezier intersects any intervening node,
  // route around all intervening node bounds through a clear horizontal channel.
  if (to.rank - from.rank > 1) {
    const intervening = allNodes.filter(
      (n) =>
        n.componentIndex === from.componentIndex &&
        n.rank > from.rank &&
        n.rank < to.rank,
    );
    if (
      intervening.length > 0 &&
      cubicIntersectsNodes(x1, y1, x1 + dx, y1, x2 - dx, y2, x2, y2, intervening, to.rank - from.rank)
    ) {
      const laneY = pickClearHorizontalLane(y1, y2, intervening);
      const minInterveningX = Math.min(...intervening.map((n) => n.x));
      const maxInterveningRight = Math.max(...intervening.map((n) => n.x + n.width));
      const gutterMargin = 10;
      const entryX = Math.max(x1 + 12, minInterveningX - gutterMargin);
      const exitX = Math.min(x2 - 12, maxInterveningRight + gutterMargin);
      const entryDx = (entryX - x1) * 0.5;
      const exitDx = (x2 - exitX) * 0.5;
      return [
        `M ${x1} ${y1}`,
        `C ${x1 + entryDx} ${y1}, ${entryX - entryDx} ${laneY}, ${entryX} ${laneY}`,
        `L ${exitX} ${laneY}`,
        `C ${exitX + exitDx} ${laneY}, ${x2 - exitDx} ${y2}, ${x2} ${y2}`,
      ].join(" ");
    }
  }

  return `M ${x1} ${y1} C ${x1 + dx} ${y1}, ${x2 - dx} ${y2}, ${x2} ${y2}`;
}

function cubicIntersectsNodes(
  x0: number,
  y0: number,
  cx1: number,
  cy1: number,
  cx2: number,
  cy2: number,
  x3: number,
  y3: number,
  nodes: GraphNode[],
  rankSpan: number,
): boolean {
  const pad = 8;
  const steps = Math.max(24, rankSpan * 16);
  for (let i = 1; i < steps; i++) {
    const t = i / steps;
    const u = 1 - t;
    const u2 = u * u;
    const t2 = t * t;
    const bx = u2 * u * x0 + 3 * u2 * t * cx1 + 3 * u * t2 * cx2 + t2 * t * x3;
    const by = u2 * u * y0 + 3 * u2 * t * cy1 + 3 * u * t2 * cy2 + t2 * t * y3;
    for (const n of nodes) {
      if (
        bx >= n.x - pad &&
        bx <= n.x + n.width + pad &&
        by >= n.y - pad &&
        by <= n.y + n.height + pad
      ) {
        return true;
      }
    }
  }
  return false;
}

function pickClearHorizontalLane(
  y1: number,
  y2: number,
  intervening: GraphNode[],
): number {
  const outerClearance = 18;
  const minGap = 16;
  const sorted = intervening
    .map((n) => ({ start: n.y, end: n.y + n.height }))
    .sort((a, b) => a.start - b.start);

  const bands: { start: number; end: number }[] = [];
  for (const seg of sorted) {
    const prev = bands[bands.length - 1];
    if (!prev || seg.start > prev.end) {
      bands.push({ ...seg });
    } else if (seg.end > prev.end) {
      prev.end = seg.end;
    }
  }

  const candidates: number[] = [
    bands[0].start - outerClearance,
    bands[bands.length - 1].end + outerClearance,
  ];
  for (let i = 0; i < bands.length - 1; i++) {
    if (bands[i + 1].start - bands[i].end >= minGap) {
      candidates.push((bands[i].end + bands[i + 1].start) / 2);
    }
  }

  let best = candidates[0];
  let bestCost = Math.abs(best - y1) + Math.abs(best - y2);
  for (let i = 1; i < candidates.length; i++) {
    const candidate = candidates[i];
    const cost = Math.abs(candidate - y1) + Math.abs(candidate - y2);
    if (cost < bestCost - 1e-6) {
      best = candidate;
      bestCost = cost;
    }
  }
  return best;
}

/**
 * Compute full transitive upstream (prerequisites/ancestors) and downstream
 * (dependents/descendants) sets for a focused node so users can trace entire chains.
 */
export function computeTaskTrace(
  layout: TaskGraphLayout,
  focusId: string | null,
): TaskGraphTrace | null {
  if (!focusId || !layout.nodes.some((node) => node.id === focusId)) return null;

  const incoming = new Map<string, GraphEdge[]>();
  const outgoing = new Map<string, GraphEdge[]>();
  for (const edge of layout.edges) {
    if (!incoming.has(edge.to)) incoming.set(edge.to, []);
    if (!outgoing.has(edge.from)) outgoing.set(edge.from, []);
    incoming.get(edge.to)!.push(edge);
    outgoing.get(edge.from)!.push(edge);
  }

  const upstreamNodes = new Set<string>();
  const upstreamEdgeIds = new Set<string>();
  const directUpstreamNodes = new Set<string>();
  const blockingUpstreamNodes = new Set<string>();

  const upQueue = [focusId];
  const upVisited = new Set<string>([focusId]);
  while (upQueue.length > 0) {
    const curr = upQueue.shift()!;
    for (const edge of incoming.get(curr) ?? []) {
      upstreamEdgeIds.add(edge.id);
      if (curr === focusId) directUpstreamNodes.add(edge.from);
      if (edge.from !== focusId && edge.status === "blocking") {
        blockingUpstreamNodes.add(edge.from);
      }
      if (!upVisited.has(edge.from)) {
        upVisited.add(edge.from);
        upstreamNodes.add(edge.from);
        upQueue.push(edge.from);
      }
    }
  }

  const downstreamNodes = new Set<string>();
  const downstreamEdgeIds = new Set<string>();
  const directDownstreamNodes = new Set<string>();

  const downQueue = [focusId];
  const downVisited = new Set<string>([focusId]);
  while (downQueue.length > 0) {
    const curr = downQueue.shift()!;
    for (const edge of outgoing.get(curr) ?? []) {
      downstreamEdgeIds.add(edge.id);
      if (curr === focusId) directDownstreamNodes.add(edge.to);
      if (!downVisited.has(edge.to)) {
        downVisited.add(edge.to);
        downstreamNodes.add(edge.to);
        downQueue.push(edge.to);
      }
    }
  }

  const highlightedEdges = new Set<string>([...upstreamEdgeIds, ...downstreamEdgeIds]);
  return {
    focusId,
    upstreamNodes,
    downstreamNodes,
    directUpstreamNodes,
    directDownstreamNodes,
    blockingUpstreamNodes,
    highlightedEdges,
    upstreamEdgeIds,
    downstreamEdgeIds,
  };
}
