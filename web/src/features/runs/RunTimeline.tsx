import dagre from "@dagrejs/dagre";
import { Link } from "@tanstack/react-router";
import { Circle, CircleAlert, CircleCheck, CircleDot, Diamond } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { rowAction } from "../../components/RunAction";
import type { Event, RunView, WorkflowGraphView } from "../../protocol/generated";
import { ModelFigure } from "../models/ModelFigure";
import { stepAgents } from "../models/relay";
import { focusStep, stepState } from "./runView";

function Diagram({
  graph,
  run,
  focus,
  select,
}: {
  graph: WorkflowGraphView;
  run: RunView;
  focus: string;
  select: (id: string) => void;
}) {
  const [related, setRelated] = useState(false);
  const [zoom, setZoom] = useState(1);
  const container = useRef<HTMLDivElement>(null);
  const layout = useMemo(() => {
    const g = new dagre.graphlib.Graph({ multigraph: true });
    g.setGraph({ rankdir: "LR", nodesep: 32, ranksep: 58, marginx: 16, marginy: 20 });
    for (const n of graph.nodes) g.setNode(n.id, { width: 160, height: 72 });
    for (const [i, edge] of graph.edges.entries())
      if (g.hasNode(edge.from) && g.hasNode(edge.to))
        g.setEdge(
          edge.from,
          edge.to,
          {
            width: edge.label === "after" ? 0 : Math.min(200, edge.label.length * 8 + 6),
            height: 18,
          },
          String(i),
        );
    dagre.layout(g);
    return g;
  }, [graph]);
  const neighbors = new Set([focus, ...(layout.neighbors(focus) ?? [])]);
  useEffect(() => {
    const el = container.current,
      node = layout.node(focus);
    if (!el || !node) return;
    const center = () => {
      el.scrollLeft = node.x * zoom - el.clientWidth / 2;
      el.scrollTop = node.y * zoom - el.clientHeight / 2;
    };
    center();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(center);
    observer.observe(el);
    return () => observer.disconnect();
  }, [layout, focus, zoom]);
  const width = layout.graph().width ?? 0,
    height = layout.graph().height ?? 0;
  return (
    <div className="space-y-2">
      <div className="flex gap-3 flex-wrap items-center text-label">
        <label>
          <input type="checkbox" checked={related} onChange={(e) => setRelated(e.target.checked)} />{" "}
          Focus connections
        </label>
        <button
          className={rowAction}
          type="button"
          onClick={() => setZoom((z) => Math.max(0.4, z - 0.2))}
          aria-label="Zoom out"
        >
          −
        </button>
        {Math.round(zoom * 100)}%
        <button
          className={rowAction}
          type="button"
          onClick={() => setZoom((z) => Math.min(2, z + 0.2))}
          aria-label="Zoom in"
        >
          +
        </button>
      </div>
      <div
        ref={container}
        className="overflow-auto max-h-96 rounded-md border border-border-subtle"
      >
        <div style={{ width: width * zoom, height: height * zoom }} className="overflow-hidden">
          <div
            className="relative origin-top-left"
            style={{ width, height, transform: `scale(${zoom})` }}
          >
            <svg width={width} height={height} aria-hidden="true" className="text-ink-muted">
              <defs>
                <marker
                  id="run-direction"
                  orient="auto"
                  markerWidth="6"
                  markerHeight="6"
                  refX="6"
                  refY="3"
                >
                  <path d="M0 0 L6 3 L0 6Z" fill="currentColor" />
                </marker>
              </defs>
              {layout.edges().map((e) => {
                const edge = graph.edges[Number(e.name)],
                  pos = layout.edge(e);
                if (!edge) return null;
                const highlight = focus === e.v || focus === e.w;
                return (
                  <g
                    key={e.name}
                    opacity={!related || highlight ? 1 : 0.18}
                    className={highlight ? "text-tone-accent-fg" : ""}
                  >
                    <polyline
                      points={pos.points
                        .map((p: { x: number; y: number }) => `${p.x},${p.y}`)
                        .join(" ")}
                      fill="none"
                      stroke="currentColor"
                      strokeWidth="1.5"
                      markerEnd="url(#run-direction)"
                      strokeDasharray={edge.kind === "after" ? "" : "5 4"}
                    />
                    {edge.label && edge.label !== "after" && (
                      <text
                        x={pos.x}
                        y={pos.y - 4}
                        textAnchor="middle"
                        fontSize="12"
                        fill="currentColor"
                      >
                        {edge.label}
                      </text>
                    )}
                  </g>
                );
              })}
            </svg>
            {graph.nodes.map((n) => {
              const pos = layout.node(n.id);
              return (
                <button
                  key={n.id}
                  type="button"
                  onClick={() => select(n.id)}
                  aria-pressed={focus === n.id}
                  className={`absolute h-[72px] w-40 rounded-md border bg-surface-base px-2 text-label ${focus === n.id ? "border-tone-accent-solid text-tone-accent-fg" : "border-border-default"} ${related && !neighbors.has(n.id) ? "opacity-40" : ""}`}
                  style={{ left: pos.x - 80, top: pos.y - 36 }}
                >
                  <span className="block truncate font-semibold" title={n.id}>
                    {n.id}
                  </span>
                  <span className="text-caption">{stepState(run, n.id)}</span>
                </button>
              );
            })}
          </div>
        </div>
      </div>
      <p className="text-label">
        {focus} ·{" "}
        {graph.edges
          .filter((e) => e.from === focus || e.to === focus)
          .map((e) => `${e.from} → ${e.to} (${e.label || e.kind})`)
          .join(" · ") || "No direct connections"}
      </p>
    </div>
  );
}
export function RunTimeline({
  run,
  graph,
  events,
  showEvents,
  current,
}: {
  run: RunView;
  graph?: WorkflowGraphView | undefined;
  events: Event[];
  showEvents: (step: string) => void;
  current?: string | undefined;
}) {
  const [selected, setSelected] = useState<string>();
  const [map, setMap] = useState(false);
  const primary = current ?? focusStep(run);
  const focus = selected ?? primary ?? run.route.nodes[0]?.path;
  const firstSeen = new Map<string, number>();
  for (const e of events)
    if (e.body.kind === "node_started" && !firstSeen.has(e.body.node))
      firstSeen.set(e.body.node, e.seq);
  const steps = [...run.route.nodes].sort(
    (a, b) => (firstSeen.get(a.path) ?? Infinity) - (firstSeen.get(b.path) ?? Infinity),
  );
  const pivot = steps.findIndex((n) => n.path === primary);
  const [showAll, setShowAll] = useState(false);
  const earlier = showAll || pivot < 4 ? 0 : pivot - 1;
  return (
    <section aria-label="Steps" className="space-y-3">
      <div className="flex items-center justify-between">
        <h2 className="font-semibold">Steps ({steps.length})</h2>
        {graph && graph.nodes.length > 1 ? (
          <button
            className={rowAction}
            type="button"
            aria-expanded={map}
            onClick={() => setMap(!map)}
          >
            {map ? "Hide map" : "Show map"}
          </button>
        ) : null}
      </div>
      {map && graph && focus ? (
        <Diagram
          graph={graph}
          run={run}
          focus={focus}
          select={(p) => {
            setSelected(p);
            setShowAll(true);
          }}
        />
      ) : null}
      {earlier > 0 ? (
        <button type="button" className={rowAction} onClick={() => setShowAll(true)}>
          Show {earlier} earlier steps
        </button>
      ) : null}
      <ol className="divide-y divide-border-subtle">
        {steps.slice(earlier).map((n) => {
          const status = stepState(run, n.path);
          const decisions = run.decisions.filter((d) => d.node === n.path);
          const decision = decisions.find((d) => d.open);
          const ok = status === "finished",
            failed = status.toLowerCase().includes("failed");
          const Icon = failed
            ? CircleAlert
            : decision
              ? Diamond
              : ok
                ? CircleCheck
                : n.visits
                  ? CircleDot
                  : Circle;
          const visits = events.flatMap((e) =>
            e.body.kind === "node_started" && e.body.node === n.path
              ? [{ visit: e.body.visit, seq: e.seq }]
              : [],
          );
          const previous = decisions.filter((d) => !d.open);
          return (
            <li
              key={n.path}
              className={`py-3 px-2 ${n.path === focus ? "rounded-md bg-surface-subtle" : ""}`}
            >
              <div className="flex items-center flex-wrap gap-x-3">
                <Icon
                  aria-hidden="true"
                  className={`size-4 ${failed ? "text-tone-danger-fg" : ok ? "text-tone-success-fg" : decision ? "text-tone-warning-fg" : "text-ink-muted"}`}
                />
                <div className="flex-1 basis-36">
                  <p className="font-medium text-body">{n.path}</p>
                  <p className="text-caption text-ink-muted">
                    {status}
                    {n.visits > 0 ? ` · Visit ${n.visits}` : ""}
                    {n.excluded_reason ? ` · ${n.excluded_reason}` : ""}
                  </p>
                  {stepAgents(run.sessions, n).map(({ role, figure }) => (
                    <p key={role} className="mt-0.5 text-caption text-ink-muted">
                      {role ? <span className="mr-1.5 text-ink-body">{role} </span> : null}
                      <ModelFigure of={figure} />
                    </p>
                  ))}
                </div>
                {decision && run.decisions.some((d) => d.open && d.id !== decision.id) ? (
                  <Link
                    className={rowAction}
                    to="/runs/$runId/decisions/$decisionId"
                    params={{ runId: run.id, decisionId: decision.id }}
                  >
                    View decision
                  </Link>
                ) : null}
                {n.visits > 0 ? (
                  <button type="button" className={rowAction} onClick={() => showEvents(n.path)}>
                    Events
                  </button>
                ) : null}
              </div>
              {visits.length > 1 || previous.length > 0 || n.visits > 1 ? (
                <details className="ml-7 text-label">
                  <summary className="py-2 cursor-pointer">Attempts and decisions</summary>
                  {visits.map((v) => (
                    <p key={v.seq}>
                      Visit {v.visit} · event #{v.seq}
                    </p>
                  ))}
                  {previous.map((d) => {
                    const event = events.find(
                      (e) => e.body.kind === "decision_opened" && e.body.decision === d.id,
                    );
                    const visit = event ? visits.findLast((v) => v.seq <= event.seq) : undefined;
                    const resolved = events.find(
                      (e) => e.body.kind === "decision_resolved" && e.body.decision === d.id,
                    );
                    return (
                      <Link
                        key={d.id}
                        className={rowAction}
                        to="/runs/$runId/decisions/$decisionId"
                        params={{ runId: run.id, decisionId: d.id }}
                      >
                        {visit ? `Visit ${visit.visit} · ` : ""}
                        {d.resolved_option ?? "View decision"}
                        {resolved ? ` · event #${resolved.seq}` : ""}
                      </Link>
                    );
                  })}
                </details>
              ) : null}
            </li>
          );
        })}
      </ol>
    </section>
  );
}
