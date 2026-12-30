import type {
  WasmFailureRoute,
  WasmGateOption,
  WasmGraphNode,
  WasmWorkflowGraph,
} from "../../lib/domainWasm";
import { counted } from "../../lib/words";

export type DraftPath = {
  steps: WasmGraphNode[];
  loop?: { from: number; to: number; option: WasmGateOption };
};

/** A single lane with at most one return. Studio draws every other topology. */
export function draftPath(graph: WasmWorkflowGraph): DraftPath | null {
  const steps = graph.nodes;
  const positions = new Map(steps.map((step, i) => [step.id, i]));
  const linked = new Set<number>();
  const path: DraftPath = { steps };
  for (const edge of graph.edges) {
    const from = positions.get(edge.from);
    const to = positions.get(edge.to);
    if (from === undefined || to === undefined) return null;
    if (edge.kind === "after" || edge.kind === "read") {
      if (to !== from + 1) return null;
      linked.add(to);
    } else if (edge.role === "loop_back" && from > to && !path.loop) {
      const option = steps[from]?.options.find((o) => o.id === edge.label && o.to === edge.to);
      if (!option) return null;
      path.loop = { from, to, option };
    } else return null;
  }
  if (linked.size !== steps.length - 1) return null;
  for (const step of steps) {
    if (step.standby || step.invariant || step.properties?.some(([k, v]) => k === "when" && v)) {
      return null;
    }
    if (step.kind === "gate" && !step.options.some((o) => !o.to)) return null;
  }
  return path;
}

export function times(max: number) {
  return counted(max, "time", "times");
}

export function failureRule(route: WasmFailureRoute) {
  const limit = route.max === undefined ? "" : ` up to ${times(route.max)}`;
  const action =
    route.action === "ask"
      ? "ask for help"
      : route.action === "to"
        ? `go to ${route.target}`
        : route.action;
  const kind = route.pattern === "*" ? "" : ` ${route.pattern}`;
  return `On${kind} failure, ${action}${limit}.`;
}

export function defaultsAsk(graph: WasmWorkflowGraph) {
  const raw = graph.properties?.find(([key]) => key === "defaults")?.[1];
  if (!raw) return false;
  const defaults: unknown = JSON.parse(raw);
  if (!defaults || typeof defaults !== "object" || !("on_failure" in defaults)) return false;
  const routes = defaults.on_failure;
  return (
    !!routes &&
    typeof routes === "object" &&
    "*" in routes &&
    routes["*"] === "ask" &&
    Object.keys(routes).length === 1
  );
}

export function stepTitle(node: WasmGraphNode) {
  return node.id.replace(/[-_]/g, " ").replace(/^./, (first) => first.toUpperCase());
}

export type Trial = { at: number; repeats: number } | { stop: string };
type Choice = { id: string; label: string; next: Trial | null };

/** Follow declared choices only. A condition or failure needs the actual run. */
export function tryCase(
  path: DraftPath | null,
  trial: Trial,
  asks: boolean,
): { question: string; choices: Choice[] } {
  if ("stop" in trial) return { question: trial.stop, choices: [] };
  const node = path?.steps[trial.at];
  if (!path || !node) {
    return {
      question:
        "This draft needs the engine to choose a path. Inspect its connections in Map or Steps.",
      choices: [],
    };
  }
  const next: Trial =
    trial.at + 1 < path.steps.length
      ? { ...trial, at: trial.at + 1 }
      : { stop: "End of this path." };
  if (node.kind !== "gate") {
    const failure =
      node.on_failure.map(failureRule).join(" ") ||
      (asks ? "On failure, ask for help." : "The run determines how to handle this failure.");
    return {
      question: stepTitle(node),
      choices: [
        { id: "continue", label: node.kind === "command" ? "If it passes" : "Continue", next },
        { id: "failure", label: "If it fails", next: { stop: failure } },
      ],
    };
  }
  return {
    question: node.detail || stepTitle(node),
    choices: node.options.map((option) => {
      const { id, label, to, max } = option;
      if (option.requires || option.fits) {
        return {
          id,
          label,
          next: { stop: "This choice depends on run data. See Steps for its conditions." },
        };
      }
      if (!to || !path.loop)
        return { id, label, next: "stop" in next ? { stop: `${label}. ${next.stop}` } : next };
      const left = max === undefined ? undefined : max - trial.repeats;
      return {
        id,
        label: left === undefined ? label : `${label} · ${left} left`,
        next: left === 0 ? null : { at: path.loop.to, repeats: trial.repeats + 1 },
      };
    }),
  };
}
