import type {
  DecisionSummaryView,
  NodeRouteView,
  RunView,
  SeatView,
  SessionView,
} from "../../protocol/generated";
import { type InUse, sessionInUse } from "../models/ModelInUse";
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
    return d && canApprove && d.can_resolve !== false ? "Needs you" : "Waiting for an approver";
  return run.outcome ? run.outcome.replaceAll("_", " ") : run.status;
}
/** A session of a step, or the seat it takes, and the model it runs on. */
export interface StepAgent {
  /** Which reviewer it is. `null` when the step has one session. */
  role: string | null;
  model: InUse;
}
/**
 * What runs the step `node`: the last session of each of its seats in this visit, and what a seat
 * that has none yet starts with. A run whose steps say no seats has its sessions alone.
 */
export function agentsOf(run: RunView, { path, visits, seats = [] }: NodeRouteView): StepAgent[] {
  const ran = run.sessions.filter(({ node, visit }) => node === path && visit === visits);
  const last = ran.at(-1);
  if (seats.length === 0) return last ? [{ role: null, model: sessionInUse(last) }] : [];
  const alone = seats.length === 1;
  const isIn = (seat: SeatView, { runner, accounting }: SessionView) =>
    alone || (accounting?.review_role ?? runner) === seat.role;
  return seats.map((seat) => {
    const session = ran.findLast((each) => isIn(seat, each));
    return {
      role: alone ? null : seat.role,
      model: session
        ? sessionInUse(session)
        : { cli: seat.cli ?? null, words: seat.model, tookOver: null },
    };
  });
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
  if (step.status === "stopped") return "Stopped";
  return step.status;
}
