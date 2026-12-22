import type { DecisionSummaryView, Event, RunView } from "../../protocol/generated";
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
          : b.kind.replaceAll("_", " ").replace(/^./, (c) => c.toUpperCase());
  return [verb, node, "visit" in b && b.visit ? `Visit ${b.visit}` : ""]
    .filter(Boolean)
    .join(" · ");
}
