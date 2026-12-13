import dagre from "@dagrejs/dagre";
import type { Edge, Node } from "@xyflow/react";
import type {
  WasmDiagnostic,
  WasmGraphEdge,
  WasmGraphNode,
  WasmWorkflowGraph,
} from "../../lib/domainWasm";
import type { RunView } from "../../protocol/generated";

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
  faults: WasmDiagnostic[];
  runStatus: string | undefined;
  runVisits: number | undefined;
  selected: boolean;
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
  const gateExtra = node.options.length > 0 ? node.options.length * 24 + 8 : 0;
  return NODE_BASE_HEIGHT + gateExtra;
}

export function buildStudioFlowElements(args: {
  graph: WasmWorkflowGraph | undefined;
  diagnostics: readonly WasmDiagnostic[];
  selectedNodeId: string | null;
  overlayRun?: RunView | undefined;
}): { nodes: StudioFlowNode[]; edges: StudioFlowEdge[] } {
  const { graph, diagnostics, selectedNodeId, overlayRun } = args;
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

  const runNodeMap = new Map<string, { status: string; visits: number }>();
  if (overlayRun) {
    for (const rn of overlayRun.route.nodes) {
      runNodeMap.set(rn.path, { status: rn.status, visits: rn.visits });
    }
  }

  const primaryNodes = graph.nodes.filter((n) => !n.standby);
  const standbyNodes = graph.nodes.filter((n) => n.standby);
  const primarySet = new Set(primaryNodes.map((n) => n.id));

  // Use @dagrejs/dagre for crisp left-to-right hierarchical primary layout.
  const g = new dagre.graphlib.Graph();
  g.setDefaultEdgeLabel(() => ({}));
  g.setGraph({ rankdir: "LR", nodesep: 44, ranksep: 78, marginx: 24, marginy: 24 });

  for (const n of primaryNodes) {
    g.setNode(n.id, { width: NODE_WIDTH, height: estimateNodeHeight(n) });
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
    const height = estimateNodeHeight(n);
    const x = pos ? Math.round(pos.x - NODE_WIDTH / 2) : 24;
    const y = pos ? Math.round(pos.y - height / 2) : 24;
    maxBottomY = Math.max(maxBottomY, y + height);
    const runInfo = runNodeMap.get(n.id);
    flowNodes.push({
      id: n.id,
      type: "workflowNode",
      position: { x, y },
      selected: n.id === selectedNodeId,
      data: {
        node: n,
        faults: faultsByNode.get(n.id) ?? [],
        runStatus: runInfo?.status,
        runVisits: runInfo?.visits,
        selected: n.id === selectedNodeId,
      },
    });
  }

  // Secondary standby lane group positioned cleanly below the primary graph.
  if (standbyNodes.length > 0) {
    const maxStandbyH = Math.max(...standbyNodes.map(estimateNodeHeight), NODE_BASE_HEIGHT);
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
      const runInfo = runNodeMap.get(n.id);
      flowNodes.push({
        id: n.id,
        type: "workflowNode",
        parentId: STANDBY_GROUP_ID,
        extent: "parent",
        position: {
          x: STANDBY_PAD_X + idx * (NODE_WIDTH + STANDBY_GAP_X),
          y: STANDBY_PAD_TOP,
        },
        selected: n.id === selectedNodeId,
        data: {
          node: n,
          faults: faultsByNode.get(n.id) ?? [],
          runStatus: runInfo?.status,
          runVisits: runInfo?.visits,
          selected: n.id === selectedNodeId,
        },
      });
    });
  }

  const nodeIdSet = new Set(graph.nodes.map((n) => n.id));
  const flowEdges: StudioFlowEdge[] = graph.edges
    .filter((e) => nodeIdSet.has(e.from) && nodeIdSet.has(e.to))
    .map((e) => {
      const fromInfo = runNodeMap.get(e.from);
      const toInfo = runNodeMap.get(e.to);
      const visited = Boolean(fromInfo && toInfo && fromInfo.visits > 0 && toInfo.visits > 0);
      const isGateOpt = e.kind === "gate" && e.label.length > 0;
      return {
        id: e.id,
        source: e.from,
        target: e.to,
        ...(isGateOpt ? { sourceHandle: `opt:${e.label}` } : {}),
        type: "workflowEdge",
        animated: visited && toInfo?.status === "running",
        data: {
          edge: e,
          visited,
        },
      };
    });

  return { nodes: flowNodes, edges: flowEdges };
}
