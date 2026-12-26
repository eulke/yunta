import type { DecisionSummaryView, Event, RouteStop, RunView } from "../../protocol/generated";
import { cliName, type Figure, labelOf, stepAgents } from "../models/relay";
export function runDecision(run: RunView, canApprove: boolean) {
  const open = run.decisions.filter((d) => d.open);
  return (canApprove ? open.find((d) => d.can_resolve !== false) : undefined) ?? open[0];
}
export function reviewLabel(d: DecisionSummaryView, canApprove: boolean) {
  if (!canApprove || d.can_resolve === false) return "View decision";
  if (d.kind === "failure") return "Review failure";
  return d.kind === "gate" || d.kind === "reopen" ? "Review changes" : "Review decision";
}
export function statusOf(run: RunView, d?: DecisionSummaryView, canApprove = false) {
  if (run.status === "waiting")
    return d && canApprove && d.can_resolve !== false ? "Needs you" : "Awaiting an approver";
  return run.outcome ? run.outcome.replaceAll("_", " ") : run.status;
}
/**
 * The agent a running run is at, or the next one on its way. The workflow a call runs may have its
 * own.
 */
export function nextAgent(run: RunView): RouteStop | undefined {
  if (run.status !== "running") return undefined;
  const agents = run.route.stops?.filter(({ kind }) => kind === "agent" || kind === "call") ?? [];
  return agents.find((stop) => stop.mark === "running") ?? agents.find((s) => s.mark === "ahead");
}
/**
 * Whom a person talks to at `stop`, known before anybody is there: its one runner. Which of several
 * reviewers answers is known once one of them is at work.
 */
export function onlyRunner({ runners = [] }: RouteStop): string | undefined {
  return runners.length === 1 ? runners[0] : undefined;
}
/** The model that person talks to, as `onlyRunner` says who it is. */
export function onlyModel(run: RunView, { label }: RouteStop): Figure | undefined {
  const step = run.route.nodes.find(({ path }) => path === label);
  const [agent, ...others] = step ? stepAgents(run.sessions, step) : [];
  return others.length === 0 ? agent?.figure : undefined;
}
/**
 * The stops as a run on its way shows them. Where the run is stands out, so a gate it has yet to
 * reach reads like every other stop ahead.
 */
export function runRail(run: RunView): RouteStop[] {
  return (run.route.stops ?? []).map((stop) =>
    stop.mark === "asks" || stop.mark === "answered" ? { ...stop, mark: "ahead" } : stop,
  );
}
export function focusStep(run: RunView, d?: DecisionSummaryView) {
  return (
    d?.node ??
    run.route.nodes.find((n) => n.status === "running" && run.status === "running")?.path ??
    (run.status === "stopped" ? run.failures?.at(-1)?.node : undefined) ??
    run.route.nodes.findLast((n) => n.visits > 0)?.path
  );
}
export function stepState(run: RunView, path: string) {
  const step = run.route.nodes.find((n) => n.path === path);
  const decision = run.decisions?.find(
    (d) => d.open && (d.node === path || step?.parked_by === d.id),
  );
  const failed = run.failures?.some((f) => f.node === path && f.visit === step?.visits);
  if (decision?.kind === "failure") return "Failed · review";
  if (decision || step?.parked_by) return "Awaiting review";
  if (failed && step?.status !== "finished") return "Last attempt failed";
  if (!step?.in_walk && !step?.visits) return "Optional";
  if (!step.visits && (run.status === "finished" || run.status === "closed")) return "Not visited";
  if (run.status === "stopped" && step.status === "running") return "Stopped";
  return step.status;
}
export function eventNode(event: Event, run: RunView) {
  const b = event.body;
  if ("node" in b && typeof b.node === "string") return b.node;
  if ("decision" in b) return run.decisions.find((d) => d.id === b.decision)?.node;
  if ("session" in b) return run.sessions.find((s) => s.id === b.session)?.node;
  return undefined;
}
/** What a CLI said of its model. It moved to another one only when it claims so. */
function modelSaid(
  said: Extract<Event["body"], { kind: "session_model_resolved" }>,
  run: RunView,
): string {
  const session = run.sessions.find(({ id }) => id === said.session);
  const cli = session ? cliName(session) : "The agent";
  return said.instead_of || said.because
    ? `${cli} moved to ${said.model_name} · ${labelOf(said)}`
    : `${cli} says it runs ${said.model_name}`;
}
export function eventTitle(event: Event, run: RunView) {
  const b = event.body;
  const node = eventNode(event, run);
  const verb =
    b.kind === "decision_resolved"
      ? `Decision recorded · ${b.option}`
      : b.kind === "node_routed"
        ? `${b.from} → ${b.to}`
        : b.kind === "run_finished"
          ? `Run finished · ${b.outcome.replaceAll("_", " ")}`
          : b.kind === "session_model_resolved"
            ? modelSaid(b, run)
            : b.kind.replaceAll("_", " ").replace(/^./, (c) => c.toUpperCase());
  return [verb, node, "visit" in b && b.visit ? `Visit ${b.visit}` : ""]
    .filter(Boolean)
    .join(" · ");
}
