import dagre from "@dagrejs/dagre";
import { type CSSProperties, useEffect, useMemo, useRef, useState } from "react";
import { useCardOnFocus } from "../../../components/count/CountCard";
import { Stands } from "../../../components/count/Sign";
import { VisitsWithin } from "../../../components/count/Visits";
import type { Marked } from "../../../lib/marks";
import type { RunView, VisitsSign, WorkflowGraphView } from "../../../protocol/generated";
import { stepStands } from "../runView";

/** A step of the map, in pixels: two lines of text and the longest name most workflows give. */
const STEP = { width: 160, height: 72 };
const ZOOM = { least: 0.4, most: 2, step: 0.2 };
/** How far the words of a way stand over its line, in pixels. */
const OVER_THE_LINE = 4;

/** The workflow drawn as steps and the ways between them. */
export function StepsMap({ graph, run }: { graph: WorkflowGraphView; run: RunView }) {
  const at = run.route.nodes.find(({ standing }) => standing.kind === "running")?.path;
  const last = run.route.nodes.findLast(({ visits }) => visits > 0)?.path;
  const [chosen, setChosen] = useState<string>();
  const [only, setOnly] = useState(false);
  const [zoom, setZoom] = useState(1);
  const pane = useRef<HTMLDivElement>(null);
  const layout = useMemo(() => layOut(graph), [graph]);
  const focus = chosen ?? at ?? last ?? graph.nodes[0]?.id ?? "";
  const near = new Set<string>([focus, ...neighbors(graph, focus)]);

  useEffect(() => {
    const { current } = pane;
    const node = layout.node(focus);
    if (!current || !node) return;
    current.scrollLeft = node.x * zoom - current.clientWidth / 2;
    current.scrollTop = node.y * zoom - current.clientHeight / 2;
  }, [layout, focus, zoom]);

  const steps = new Map(run.route.nodes.map((step) => [step.path, step]));
  const { width = 0, height = 0 } = layout.graph();
  const zoomBy = (step: number) => setZoom(Math.min(ZOOM.most, Math.max(ZOOM.least, zoom + step)));
  const ways = graph.edges.filter(({ from, to }) => from === focus || to === focus);
  return (
    <section aria-label="Map of the workflow">
      <div className="run-filters">
        <label>
          <input type="checkbox" checked={only} onChange={() => setOnly(!only)} />
          Only what it connects to
        </label>
        <button
          type="button"
          className="run-button run-small"
          aria-label="Zoom out"
          onClick={() => zoomBy(-ZOOM.step)}
        >
          −
        </button>
        <span>{Math.round(zoom * 100)}%</span>
        <button
          type="button"
          className="run-button run-small"
          aria-label="Zoom in"
          onClick={() => zoomBy(ZOOM.step)}
        >
          +
        </button>
      </div>
      <div ref={pane} className="run-map">
        <div style={{ width: width * zoom, height: height * zoom }}>
          <div style={{ width, height, transform: `scale(${zoom})` }}>
            <svg width={width} height={height} aria-hidden="true">
              <defs>
                <marker
                  id="run-map-way"
                  orient="auto"
                  markerWidth="6"
                  markerHeight="6"
                  refX="6"
                  refY="3"
                >
                  <path d="M0 0 L6 3 L0 6Z" fill="currentColor" />
                </marker>
              </defs>
              {layout.edges().map((way) => {
                const edge = graph.edges[Number(way.name)];
                const line = layout.edge(way);
                if (!edge) return null;
                return (
                  <g key={way.name} data-near={way.v === focus || way.w === focus} data-only={only}>
                    <polyline
                      points={line.points
                        .map(({ x, y }: { x: number; y: number }) => `${x},${y}`)
                        .join(" ")}
                      fill="none"
                      stroke="currentColor"
                      strokeWidth="1.5"
                      markerEnd="url(#run-map-way)"
                      strokeDasharray={edge.kind === "after" ? "" : "5 4"}
                    />
                    {saysMore(edge.label) ? (
                      <text
                        x={line.x}
                        y={line.y - OVER_THE_LINE}
                        textAnchor="middle"
                        fontSize="12"
                        fill="currentColor"
                      >
                        {edge.label}
                      </text>
                    ) : null}
                  </g>
                );
              })}
            </svg>
            {graph.nodes.map(({ id }) => {
              const { x, y } = layout.node(id);
              const step = steps.get(id);
              return (
                <OneStep
                  key={id}
                  id={id}
                  stands={stepStands(run, id, step?.standing ?? { kind: "ahead" })}
                  visits={step?.sign}
                  isChosen={id === focus}
                  isFar={only && !near.has(id)}
                  style={{ ...STEP, left: x - STEP.width / 2, top: y - STEP.height / 2 }}
                  onChoose={() => setChosen(id)}
                />
              );
            })}
          </div>
        </div>
      </div>
      <p className="run-quiet">
        {focus}
        {": "}
        {ways.length > 0
          ? ways
              .map(({ from, to, label, kind }) => `${from} → ${to} (${label || kind})`)
              .join(" · ")
          : "no direct connections"}
      </p>
    </section>
  );
}

function OneStep({
  id,
  stands,
  visits,
  isChosen,
  isFar,
  style,
  onChoose,
}: {
  id: string;
  stands: Marked;
  visits: VisitsSign | null | undefined;
  isChosen: boolean;
  isFar: boolean;
  style: CSSProperties;
  onChoose: () => void;
}) {
  const { held, control } = useCardOnFocus();
  return (
    <button
      type="button"
      aria-pressed={isChosen}
      data-far={isFar}
      style={style}
      onClick={onChoose}
      {...control}
    >
      <span className="run-map-name">
        <b title={id}>{id}</b>
        <VisitsWithin sign={visits} held={held} />
      </span>
      <small>
        <Stands of={stands} />
      </small>
    </button>
  );
}

/** Whether the words of a way say more than its arrow does. */
function saysMore(label: string): boolean {
  return label !== "" && label !== "after";
}

function neighbors({ edges }: WorkflowGraphView, step: string): string[] {
  return edges.flatMap(({ from, to }) => (from === step ? [to] : to === step ? [from] : []));
}

function layOut({ nodes, edges }: WorkflowGraphView) {
  const layout = new dagre.graphlib.Graph({ multigraph: true });
  layout.setGraph({ rankdir: "LR", nodesep: 32, ranksep: 58, marginx: 16, marginy: 20 });
  for (const { id } of nodes) layout.setNode(id, { ...STEP });
  for (const [at, { from, to, label }] of edges.entries()) {
    if (!layout.hasNode(from) || !layout.hasNode(to)) continue;
    // Room for the words of the way, at some eight pixels a letter.
    const width = saysMore(label) ? Math.min(200, label.length * 8 + 6) : 0;
    layout.setEdge(from, to, { width, height: 18 }, String(at));
  }
  dagre.layout(layout);
  return layout;
}
