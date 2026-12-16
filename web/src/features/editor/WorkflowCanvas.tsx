import "@xyflow/react/dist/style.css";
import {
  Background,
  BackgroundVariant,
  BaseEdge,
  type Connection,
  Controls,
  EdgeLabelRenderer,
  type EdgeProps,
  getBezierPath,
  getSmoothStepPath,
  Handle,
  MarkerType,
  MiniMap,
  type NodeProps,
  Position,
  ReactFlow,
  type ReactFlowInstance,
  useNodesInitialized,
  useReactFlow,
} from "@xyflow/react";
import {
  AlertCircle,
  Bot,
  CheckSquare,
  GitPullRequest,
  Layers,
  Terminal,
  Workflow,
} from "lucide-react";
import { memo, useEffect, useMemo, useRef } from "react";
import { useTheme } from "../../lib/theme";
import type { SurcoThemeTokens } from "../../tokens/surco";
import {
  NODE_WIDTH,
  type StandbyGroupData,
  type StudioFlowEdge,
  type StudioFlowNode,
  type WorkflowEdgeData,
  type WorkflowNodeData,
} from "./studioLayout";

function kindAccentColor(kind: string, standby: boolean, tokens: SurcoThemeTokens): string {
  if (standby) return tokens.dataviz.series[3];
  switch (kind) {
    case "agent":
      return tokens.dataviz.series[0];
    case "tasks":
      return tokens.dataviz.series[1];
    case "gate":
      return tokens.dataviz.series[2];
    case "command":
      return tokens.dataviz.series[5];
    case "pull_request":
      return tokens.dataviz.series[4];
    case "call":
      return tokens.dataviz.series[6];
    default:
      return tokens.ink.muted;
  }
}

function KindGlyph({ kind }: { kind: string }) {
  switch (kind) {
    case "agent":
      return <Bot className="h-3.5 w-3.5" />;
    case "tasks":
      return <Layers className="h-3.5 w-3.5" />;
    case "gate":
      return <CheckSquare className="h-3.5 w-3.5" />;
    case "command":
      return <Terminal className="h-3.5 w-3.5" />;
    case "pull_request":
      return <GitPullRequest className="h-3.5 w-3.5" />;
    default:
      return <Workflow className="h-3.5 w-3.5" />;
  }
}

const WorkflowNodeCard = memo(function WorkflowNodeCard({
  data,
}: NodeProps & { data: WorkflowNodeData }) {
  const { tokens } = useTheme();
  const { node, faults, runStatus, runVisits, selected } = data;
  const accent = kindAccentColor(node.kind, node.standby, tokens);
  const hasFaults = faults.length > 0;

  const borderColor = hasFaults
    ? tokens.tones.danger.border
    : selected
      ? tokens.borders.focus
      : tokens.borders.default;

  const runStatusColor =
    runStatus === "done" || runStatus === "delivered"
      ? tokens.tones.success.fg
      : runStatus === "running"
        ? tokens.tones.info.fg
        : runStatus === "waiting"
          ? tokens.tones.warning.fg
          : runStatus === "failed"
            ? tokens.tones.danger.fg
            : tokens.ink.muted;

  return (
    <div
      style={{
        width: NODE_WIDTH,
        backgroundColor: tokens.surfaces.raised,
        borderColor,
        borderStyle: node.standby ? "dashed" : "solid",
        borderWidth: hasFaults || selected ? "1.5px" : "1px",
        boxShadow: selected ? `0 0 0 2px ${tokens.borders.focus}44` : tokens.shadows.sm,
      }}
      className="relative rounded-md text-left transition-shadow"
    >
      <Handle
        type="target"
        position={Position.Left}
        style={{
          width: 10,
          height: 10,
          backgroundColor: tokens.surfaces.base,
          border: `1.5px solid ${tokens.borders.strong}`,
        }}
      />

      {hasFaults ? (
        <span
          role="img"
          title={faults.map((f) => f.message).join("; ")}
          style={{
            backgroundColor: tokens.tones.danger.solid,
            color: tokens.ink.inverse,
          }}
          className="absolute -right-2 -top-2 inline-flex h-5 w-5 items-center justify-center rounded-full text-caption font-bold"
          aria-label={`${faults.length} check issues on ${node.id}`}
        >
          <AlertCircle className="h-3.5 w-3.5" />
        </span>
      ) : null}

      {/* Header */}
      <div className="flex items-center justify-between gap-2 px-3 py-2">
        <div className="flex items-center gap-2 min-w-0">
          <span
            style={{ backgroundColor: `${accent}24`, color: accent }}
            className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-sm"
          >
            <KindGlyph kind={node.kind} />
          </span>
          <span className="truncate font-mono text-code font-semibold text-ink-primary">
            {node.id}
          </span>
        </div>
        <span className="shrink-0 text-caption text-ink-muted">{node.kind}</span>
      </div>

      {/* Body summary */}
      <div className="border-t border-border-subtle px-3 py-1.5 text-caption text-ink-muted space-y-0.5">
        {node.runner ? (
          <p className="truncate font-mono text-ink-body">runner: {node.runner}</p>
        ) : node.detail ? (
          <p className="truncate text-ink-body">{node.detail}</p>
        ) : null}
        {node.reads.length > 0 || node.writes.length > 0 ? (
          <p className="truncate font-mono">
            {node.reads.length > 0 ? `in:${node.reads.length}` : ""}
            {node.reads.length > 0 && node.writes.length > 0 ? " · " : ""}
            {node.writes.length > 0 ? `out:${node.writes.join(",")}` : ""}
          </p>
        ) : (
          <p className="truncate">line {node.start_line}</p>
        )}
      </div>

      {/* Always keep an unnamed default source handle so `after: [node]` edges attach even on gate nodes with options */}
      <Handle
        type="source"
        position={Position.Right}
        style={{
          width: 10,
          height: 10,
          ...(node.options.length > 0 ? { top: 20 } : {}),
          backgroundColor: tokens.surfaces.base,
          border: `1.5px solid ${tokens.borders.strong}`,
        }}
      />

      {/* Named gate option ports */}
      {node.options.length > 0 ? (
        <div className="border-t border-border-subtle py-1">
          {node.options.map((opt) => (
            <div
              key={opt.id}
              className="relative flex items-center justify-between px-3 py-0.5 text-caption"
            >
              <span className="truncate text-ink-muted">{opt.label}</span>
              <span className="font-mono text-ink-primary">{opt.id}</span>
              <Handle
                type="source"
                id={`opt:${opt.id}`}
                position={Position.Right}
                style={{
                  width: 9,
                  height: 9,
                  right: -5,
                  backgroundColor: opt.to ? tokens.tones.accent.solid : tokens.surfaces.base,
                  border: `1.5px solid ${opt.to ? tokens.tones.accent.solid : tokens.borders.strong}`,
                }}
              />
            </div>
          ))}
        </div>
      ) : null}

      {/* Optional live run overlay footer */}
      {runStatus ? (
        <div className="flex items-center justify-between border-t border-border-subtle px-3 py-1 text-caption font-mono">
          <span style={{ color: runStatusColor }}>{runStatus}</span>
          {typeof runVisits === "number" ? (
            <span className="text-ink-muted">×{runVisits}</span>
          ) : null}
        </div>
      ) : null}
    </div>
  );
});

const StandbyGroupNode = memo(function StandbyGroupNode({
  data,
}: NodeProps & { data: StandbyGroupData }) {
  const { tokens } = useTheme();
  return (
    <div
      style={{
        width: "100%",
        height: "100%",
        borderColor: tokens.borders.default,
        backgroundColor: `${tokens.surfaces.subtle}88`,
      }}
      className="rounded-lg border border-dashed p-2.5"
    >
      <span className="font-mono text-caption text-ink-muted">
        {data.label} ({data.count})
      </span>
    </div>
  );
});

const WorkflowEdge = memo(function WorkflowEdge({
  id,
  sourceX,
  sourceY,
  targetX,
  targetY,
  sourcePosition,
  targetPosition,
  data,
  selected,
}: EdgeProps & { data?: WorkflowEdgeData }) {
  const { tokens } = useTheme();
  const style = data?.edge.style ?? "open";
  const role = data?.edge.role ?? "forward";
  const label = data?.edge.label ?? "";
  const visited = Boolean(data?.visited);

  let edgePath: string;
  let labelX: number;
  let labelY: number;

  if (role === "loop_back") {
    // Route loop-back edges smoothly below the nodes with clear vertical separation.
    const dropY = Math.max(sourceY, targetY) + 64;
    const midX = (sourceX + targetX) / 2;
    edgePath = `M ${sourceX} ${sourceY} C ${sourceX + 48} ${sourceY}, ${sourceX + 48} ${dropY}, ${midX} ${dropY} C ${targetX - 48} ${dropY}, ${targetX - 48} ${targetY}, ${targetX} ${targetY}`;
    labelX = midX;
    labelY = dropY;
  } else if (style === "arrow") {
    [edgePath, labelX, labelY] = getSmoothStepPath({
      sourceX,
      sourceY,
      sourcePosition,
      targetX,
      targetY,
      targetPosition,
      borderRadius: 8,
    });
  } else {
    [edgePath, labelX, labelY] = getBezierPath({
      sourceX,
      sourceY,
      sourcePosition,
      targetX,
      targetY,
      targetPosition,
    });
  }

  const stroke = selected
    ? tokens.borders.focus
    : visited
      ? tokens.tones.info.fg
      : style === "thick"
        ? role === "loop_back"
          ? tokens.tones.warning.fg
          : tokens.tones.accent.fg
        : style === "dotted"
          ? tokens.tones.warning.fg
          : tokens.ink.muted;

  const strokeWidth = selected ? 2.5 : style === "thick" ? 2.5 : 1.5;
  const strokeDasharray = style === "dotted" || role === "loop_back" ? "5 4" : undefined;

  return (
    <>
      <BaseEdge
        id={id}
        path={edgePath}
        style={{
          stroke,
          strokeWidth,
          ...(strokeDasharray ? { strokeDasharray } : {}),
          opacity: style === "open" && !selected && !visited ? 0.72 : 1,
        }}
      />
      {label ? (
        <EdgeLabelRenderer>
          <div
            style={{
              position: "absolute",
              transform: `translate(-50%, -50%) translate(${labelX}px,${labelY}px)`,
              backgroundColor: tokens.surfaces.base,
              borderColor: selected ? tokens.borders.focus : tokens.borders.default,
              color: tokens.ink.body,
              pointerEvents: "all",
              zIndex: 1001,
            }}
            className="rounded-full border px-2 py-0.5 font-mono text-caption leading-[1.2]"
          >
            {label}
          </div>
        </EdgeLabelRenderer>
      ) : null}
    </>
  );
});

const NODE_TYPES = {
  workflowNode: WorkflowNodeCard,
  standbyGroup: StandbyGroupNode,
};

const EDGE_TYPES = {
  workflowEdge: WorkflowEdge,
};

export interface CanvasFocusRequest {
  id: string;
  nonce: number;
}

export interface WorkflowCanvasProps {
  nodes: StudioFlowNode[];
  edges: StudioFlowEdge[];
  focusRequest: CanvasFocusRequest | null;
  readOnly?: boolean;
  onSelectNode: (nodeId: string | null) => void;
  onConnectNodes: (from: string, to: string, sourceHandle?: string | null) => void;
}

/**
 * Fits the workflow graph once measured nodes and container dimensions settle,
 * without interfering with subsequent manual pan/zoom.
 */
function CanvasViewportSync({
  containerRef,
  layoutSignature,
  focusRequest,
  reducedMotion,
}: {
  containerRef: React.RefObject<HTMLDivElement | null>;
  layoutSignature: string;
  focusRequest: CanvasFocusRequest | null;
  reducedMotion: boolean;
}) {
  const { fitView } = useReactFlow<StudioFlowNode, StudioFlowEdge>();
  const nodesInitialized = useNodesInitialized();
  const fittedSigRef = useRef<string | null>(null);
  const lastFocusNonceRef = useRef<number>(-1);

  useEffect(() => {
    if (!nodesInitialized || !layoutSignature) return;
    if (fittedSigRef.current === layoutSignature) return;
    const isInitialFit = fittedSigRef.current === null;
    fittedSigRef.current = layoutSignature;
    // Only auto-fit whole graph on initial mount or when no explicit node focus is pending.
    if (!isInitialFit && focusRequest && focusRequest.nonce !== lastFocusNonceRef.current) {
      return;
    }
    const raf = requestAnimationFrame(() => {
      void fitView({ padding: 0.22, duration: 0, maxZoom: 1.05 });
    });
    return () => cancelAnimationFrame(raf);
  }, [nodesInitialized, layoutSignature, focusRequest, fitView]);

  // Refit once when the canvas container's initial measured width settles (e.g. beside inspector).
  useEffect(() => {
    const el = containerRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let lastWidth = Math.round(el.getBoundingClientRect().width);
    const observer = new ResizeObserver((entries) => {
      const nextWidth = Math.round(entries[0]?.contentRect.width ?? 0);
      if (nextWidth > 0 && Math.abs(nextWidth - lastWidth) >= 24 && nodesInitialized) {
        lastWidth = nextWidth;
        void fitView({ padding: 0.22, duration: 0, maxZoom: 1.05 });
      }
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [containerRef, nodesInitialized, fitView]);

  // Pan smoothly once per explicit focus request (never hijack later clicks or edits).
  useEffect(() => {
    if (!focusRequest || focusRequest.nonce === lastFocusNonceRef.current) return;
    if (!nodesInitialized) return;
    lastFocusNonceRef.current = focusRequest.nonce;
    void fitView({
      nodes: [{ id: focusRequest.id }],
      duration: reducedMotion ? 0 : 220,
      padding: 0.45,
      maxZoom: 1.15,
    });
  }, [focusRequest, nodesInitialized, fitView, reducedMotion]);

  return null;
}

export function WorkflowCanvas({
  nodes,
  edges,
  focusRequest,
  readOnly = false,
  onSelectNode,
  onConnectNodes,
}: WorkflowCanvasProps) {
  const { tokens, resolvedTheme, reducedMotion } = useTheme();
  const containerRef = useRef<HTMLDivElement>(null);
  const instanceRef = useRef<ReactFlowInstance<StudioFlowNode, StudioFlowEdge> | null>(null);

  const layoutSignature = useMemo(
    () =>
      nodes.map((n) => `${n.id}:${Math.round(n.position.x)},${Math.round(n.position.y)}`).join("|"),
    [nodes],
  );

  const styledEdges = useMemo<StudioFlowEdge[]>(
    () =>
      edges.map((e) => ({
        ...e,
        animated: reducedMotion ? false : Boolean(e.animated),
        markerEnd: {
          type: e.data?.edge.style === "open" ? MarkerType.Arrow : MarkerType.ArrowClosed,
          color:
            e.data?.edge.style === "thick"
              ? e.data.edge.role === "loop_back"
                ? tokens.tones.warning.fg
                : tokens.tones.accent.fg
              : e.data?.edge.style === "dotted"
                ? tokens.tones.warning.fg
                : tokens.ink.muted,
          width: 16,
          height: 16,
        },
      })),
    [edges, tokens, reducedMotion],
  );

  const handleConnect = (conn: Connection) => {
    if (readOnly || !conn.source || !conn.target || conn.source === conn.target) {
      return;
    }
    onConnectNodes(conn.source, conn.target, conn.sourceHandle);
  };

  return (
    <div ref={containerRef} className="relative h-full w-full min-h-[360px] bg-surface-canvas">
      <ReactFlow
        nodes={nodes}
        edges={styledEdges}
        nodeTypes={NODE_TYPES}
        edgeTypes={EDGE_TYPES}
        fitView
        fitViewOptions={{ padding: 0.22, maxZoom: 1.05 }}
        minZoom={0.25}
        maxZoom={1.75}
        nodesConnectable={!readOnly}
        nodesDraggable={false}
        elementsSelectable
        onInit={(inst) => {
          instanceRef.current = inst;
        }}
        onNodeClick={(_, node) => {
          if (node.type === "workflowNode") {
            onSelectNode(node.id);
          }
        }}
        onPaneClick={() => onSelectNode(null)}
        onConnect={handleConnect}
        proOptions={{ hideAttribution: true }}
      >
        <CanvasViewportSync
          containerRef={containerRef}
          layoutSignature={layoutSignature}
          focusRequest={focusRequest}
          reducedMotion={reducedMotion}
        />
        <Background
          variant={BackgroundVariant.Dots}
          gap={20}
          size={1}
          color={tokens.borders.default}
        />
        <Controls
          showInteractive={!readOnly}
          style={{
            backgroundColor: tokens.surfaces.raised,
            borderColor: tokens.borders.default,
          }}
        />
        <MiniMap
          pannable
          zoomable
          style={{
            backgroundColor: tokens.surfaces.subtle,
            border: `1px solid ${tokens.borders.subtle}`,
          }}
          maskColor={
            resolvedTheme === "dark" ? "rgba(255, 255, 255, 0.06)" : "rgba(15, 23, 42, 0.08)"
          }
          nodeColor={(n) => {
            if (n.type !== "workflowNode") return tokens.borders.default;
            const d = n.data as WorkflowNodeData;
            return kindAccentColor(d.node.kind, d.node.standby, tokens);
          }}
        />
      </ReactFlow>

      {/* Edge semantics legend (top-left, clear of bottom-left zoom controls) */}
      <div className="pointer-events-none absolute top-3 left-3 hidden sm:flex items-center gap-3 rounded-sm border border-border-subtle bg-surface-base/90 px-2.5 py-1 text-caption text-ink-muted">
        <span className="inline-flex items-center gap-1.5">
          <span className="inline-block h-[2px] w-4 bg-ink-primary" />
          reads
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span className="inline-block h-px w-4 bg-border-strong" />
          after
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span className="inline-block h-[2.5px] w-4 bg-tone-accent-fg" />
          gate branch
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span className="inline-block h-0.5 w-4 border-t-2 border-dashed border-tone-warning-fg" />
          loop / failure
        </span>
      </div>
    </div>
  );
}
