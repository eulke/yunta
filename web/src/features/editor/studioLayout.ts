import dagre from "@dagrejs/dagre";
import type { Edge, Node } from "@xyflow/react";
import type {
  WasmDiagnostic,
  WasmGraphEdge,
  WasmGraphNode,
  WasmWorkflowGraph,
} from "../../lib/domainWasm";
import type { Marked } from "../../lib/marks";
import type { AgentProfileIcon, Config, RunView, VisitsSign } from "../../protocol/generated";
import { stepStands } from "../runs/runView";

export const NODE_WIDTH = 236;
export const NODE_BASE_HEIGHT = 86;
export const STANDBY_GROUP_ID = "__standby_lane__";
const STANDBY_PAD_X = 24;
const STANDBY_PAD_TOP = 38;
const STANDBY_PAD_BOTTOM = 20;
const STANDBY_GAP_X = 28;
const STANDBY_OFFSET_Y = 72;

export interface WorkflowNodeData extends Record<string, unknown> {
  node: WasmGraphNode;
  isRole: boolean;
  profileIcon: AgentProfileIcon | null;
  faults: WasmDiagnostic[];
  /** How the step stands in the run laid over the graph, and its visits. */
  stands: Marked | undefined;
  visits: VisitsSign | null | undefined;
  selected: boolean;
}

/** The engine distinguishes role bindings from names that refer directly to project profiles. */
export function roleBindings(graph?: Pick<WasmWorkflowGraph, "role_bindings">) {
  const roles = graph?.role_bindings?.filter(({ source }) => source !== "agent_profile");
  return new Map(roles?.map((binding) => [binding.role, binding]));
}

export interface StandbyGroupData extends Record<string, unknown> {
  label: string;
  count: number;
}

export interface WorkflowEdgeData extends Record<string, unknown> {
  edge: WasmGraphEdge;
  visited: boolean;
}

export type StudioFlowNode =
  Node<WorkflowNodeData, "workflowNode"> | Node<StandbyGroupData, "standbyGroup">;

export type StudioFlowEdge = Edge<WorkflowEdgeData, "workflowEdge">;

function estimateNodeHeight(node: WasmGraphNode): number {
  const gateExtra = node.options.reduce(
    (sum, option) =>
      sum + Math.max(32, 18 * Math.ceil(Math.max(option.label.length, option.id.length) / 12) + 8),
    node.options.length ? 8 : 0,
  );
  const labelLines = Math.ceil(node.id.length / 14);
  return NODE_BASE_HEIGHT + gateExtra + 20 * Math.max(0, labelLines - 1);
}

export interface StudioLayoutInput {
  graph: WasmWorkflowGraph | undefined;
  profiles?: Config["agent_profiles"];
  diagnostics: readonly WasmDiagnostic[];
  selectedNodeId: string | null;
  overlayRun?: RunView | undefined;
}

export function buildStudioFlowElements(args: StudioLayoutInput): {
  nodes: StudioFlowNode[];
  edges: StudioFlowEdge[];
} {
  const { graph, profiles, diagnostics, selectedNodeId, overlayRun } = args;
  if (!graph || graph.nodes.length === 0) {
    return { nodes: [], edges: [] };
  }

  const faultsByNode = new Map<string, WasmDiagnostic[]>();
  for (const diag of diagnostics) {
    if (diag.node) {
      const list = faultsByNode.get(diag.node) ?? [];
      list.push(diag);
      faultsByNode.set(diag.node, list);
    }
  }

  const ofTheRun = new Map(
    overlayRun?.route.nodes.map(({ path, standing, sign, visits }) => [
      path,
      { stands: stepStands(overlayRun, path, standing), visits: sign, entered: visits > 0 },
    ]),
  );

  const roles = roleBindings(graph);
  const dataOf = (node: WasmGraphNode): WorkflowNodeData => {
    const inRun = ofTheRun.get(node.id);
    const binding = node.role ? roles.get(node.role) : undefined;
    const profile =
      binding?.source === "workflow" || binding?.problem
        ? null
        : (binding?.agent_profile ?? node.role);
    return {
      node,
      isRole: !!binding,
      profileIcon: profile ? (profiles?.[profile]?.icon ?? null) : null,
      faults: faultsByNode.get(node.id) ?? [],
      stands: inRun?.stands,
      visits: inRun?.visits,
      selected: node.id === selectedNodeId,
    };
  };
  const heightOf = (node: WasmGraphNode) =>
    estimateNodeHeight(node) + (ofTheRun.has(node.id) ? 28 : 0);
  const primaryNodes = graph.nodes.filter((n) => !n.standby);
  const standbyNodes = graph.nodes.filter((n) => n.standby);
  const primarySet = new Set(primaryNodes.map((n) => n.id));

  // Use @dagrejs/dagre for crisp left-to-right hierarchical primary layout.
  const g = new dagre.graphlib.Graph();
  g.setDefaultEdgeLabel(() => ({}));
  g.setGraph({ rankdir: "LR", nodesep: 44, ranksep: 78, marginx: 24, marginy: 24 });

  for (const n of primaryNodes) {
    g.setNode(n.id, { width: NODE_WIDTH, height: heightOf(n) });
  }
  for (const e of graph.edges) {
    // Exclude loop-back edges from dagre rank calculation so forward flow stays left-to-right.
    if (primarySet.has(e.from) && primarySet.has(e.to) && e.role !== "loop_back") {
      g.setEdge(e.from, e.to);
    }
  }
  dagre.layout(g);

  const flowNodes: StudioFlowNode[] = [];
  let maxBottomY = 0;

  for (const n of primaryNodes) {
    const pos = g.node(n.id);
    const height = heightOf(n);
    const x = pos ? Math.round(pos.x - NODE_WIDTH / 2) : 24;
    const y = pos ? Math.round(pos.y - height / 2) : 24;
    maxBottomY = Math.max(maxBottomY, y + height);
    flowNodes.push({
      id: n.id,
      ariaLabel: `${n.id}, ${n.kind}`,
      type: "workflowNode",
      position: { x, y },
      initialWidth: NODE_WIDTH,
      initialHeight: height,
      selected: n.id === selectedNodeId,
      data: dataOf(n),
    });
  }

  // Secondary standby lane group positioned cleanly below the primary graph.
  if (standbyNodes.length > 0) {
    const maxStandbyH = Math.max(...standbyNodes.map(heightOf), NODE_BASE_HEIGHT);
    const groupW =
      STANDBY_PAD_X * 2 +
      standbyNodes.length * NODE_WIDTH +
      Math.max(0, standbyNodes.length - 1) * STANDBY_GAP_X;
    const groupH = STANDBY_PAD_TOP + maxStandbyH + STANDBY_PAD_BOTTOM;
    const groupY = maxBottomY > 0 ? maxBottomY + STANDBY_OFFSET_Y : 24;

    flowNodes.push({
      id: STANDBY_GROUP_ID,
      type: "standbyGroup",
      position: { x: 24, y: groupY },
      style: { width: groupW, height: groupH },
      selectable: false,
      draggable: false,
      data: { label: "standby", count: standbyNodes.length },
    });

    standbyNodes.forEach((n, idx) => {
      flowNodes.push({
        id: n.id,
        ariaLabel: `${n.id}, ${n.kind}`,
        type: "workflowNode",
        parentId: STANDBY_GROUP_ID,
        initialWidth: NODE_WIDTH,
        initialHeight: heightOf(n),
        extent: "parent",
        position: {
          x: STANDBY_PAD_X + idx * (NODE_WIDTH + STANDBY_GAP_X),
          y: STANDBY_PAD_TOP,
        },
        selected: n.id === selectedNodeId,
        data: dataOf(n),
      });
    });
  }

  const nodeIdSet = new Set(graph.nodes.map((n) => n.id));
  const flowEdges: StudioFlowEdge[] = graph.edges
    .filter((e) => nodeIdSet.has(e.from) && nodeIdSet.has(e.to))
    .map((e) => {
      const visited = [e.from, e.to].every((id) => ofTheRun.get(id)?.entered === true);
      const isGateOpt = e.kind === "gate" && e.label.length > 0;
      return {
        id: e.id,
        source: e.from,
        target: e.to,
        ...(isGateOpt ? { sourceHandle: `opt:${e.label}` } : {}),
        type: "workflowEdge",
        animated: visited && ofTheRun.get(e.to)?.stands.mark === "running",
        data: {
          edge: e,
          visited,
        },
      };
    });

  return { nodes: flowNodes, edges: flowEdges };
}

/** A proposed after edge closes a cycle only through forward dependencies. */
export function dependencyCycle(
  edges: readonly WasmGraphEdge[],
  from: string,
  to: string,
): string[] | null {
  const outgoing = new Map<string, string[]>();
  for (const edge of edges) {
    if (edge.kind !== "read" && edge.kind !== "after") continue;
    const targets = outgoing.get(edge.from) ?? [];
    targets.push(edge.to);
    outgoing.set(edge.from, targets);
  }
  const queue = [to];
  const parent = new Map<string, string | null>([[to, null]]);
  for (const id of queue) {
    if (id === from) {
      const path = [];
      for (let at: string | null = from; at !== null; at = parent.get(at) ?? null) path.push(at);
      return [from, ...path.reverse()];
    }
    for (const next of outgoing.get(id) ?? []) {
      if (parent.has(next)) continue;
      parent.set(next, id);
      queue.push(next);
    }
  }
  return null;
}

/** Focus is a view over the full layout so hidden edges never change ranks or positions. */
export function focusConnections(
  flow: ReturnType<typeof buildStudioFlowElements>,
  selected: string | null,
) {
  if (!selected || !flow.nodes.some((n) => n.id === selected)) return flow;
  const visible = new Set([selected]);
  const edges = flow.edges.filter((edge) => {
    if (edge.source !== selected && edge.target !== selected) return false;
    visible.add(edge.source);
    visible.add(edge.target);
    return true;
  });
  const nodes = flow.nodes.map((n) =>
    n.type === "standbyGroup" || visible.has(n.id)
      ? n
      : { ...n, className: "studio-distant", style: { ...n.style, opacity: 0.72 } },
  );
  return { nodes, edges };
}
