import type {
  CapKind,
  DecisionSummaryView,
  LimitReachedView,
  Measure,
  RunView,
} from "../../protocol/generated";
import { drawnAgainst } from "./usageWords";

export function runDecision(run: RunView, canApprove: boolean) {
  const open = run.decisions.filter((d) => d.open);
  return (canApprove ? open.find((d) => d.can_resolve !== false) : undefined) ?? open[0];
}
export function reviewLabel(d: DecisionSummaryView, canApprove: boolean) {
  if (!canApprove || d.can_resolve === false) return "View decision";
  if (d.kind === "cap") return "Review limit";
  if (d.kind === "failure") return "Review failure";
  return d.kind === "gate" || d.kind === "reopen" ? "Review changes" : "Review decision";
}
/**
 * What a list says of a decision about the checks that failed before its step, which never started.
 * `null` for any other decision, the failure of a step among them.
 */
export function checksFailed(decision: DecisionSummaryView): string | null {
  return decision.about_the_checks ? `Checks failed before ${decision.node}` : null;
}
/**
 * The limit that `decision` asks about, or the one the run stopped at when nothing asks. `null` when
 * no limit holds the run.
 */
export function limitReached(
  run: RunView,
  decision?: DecisionSummaryView,
): LimitReachedView | null {
  return (decision ?? run).limit_reached ?? null;
}

const MEASURES = ["cost", "tokens"] as const satisfies readonly Measure[];

/** The limit in dollars or in tokens the run is closest to. `null` when it has none. */
export function closestLimit({ usage: { meter } }: RunView): Measure | null {
  if (!meter) return null;
  const limited = MEASURES.find((measure) => meter.limit[measure] != null);
  return drawnAgainst(meter) ?? limited ?? null;
}

/**
 * The limit somebody who raises one means: the one that was reached, with its step, else the one
 * the run is closest to. `null` when nothing stopped the run and it has no limit of its own.
 */
export function limitToRaise(
  run: RunView,
): { readonly cap: CapKind; readonly node: string } | null {
  const open = run.decisions.filter((decision) => decision.open);
  for (const limit of [limitReached(run), ...open.map((held) => limitReached(run, held))]) {
    if (limit?.room.kind === "grant") return { cap: limit.room.cap, node: limit.room.node ?? "" };
  }
  const cap = closestLimit(run);
  return cap && { cap, node: "" };
}

export function statusOf(run: RunView, d?: DecisionSummaryView, canApprove = false) {
  if (run.status === "waiting")
    return d && canApprove && d.can_resolve !== false ? "Needs you" : "Waiting for an approver";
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
export function stepState(run: RunView, path: string): string {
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
  if (step.status === "stopped") return "Stopped";
  return step.status.replaceAll("_", " ");
}
