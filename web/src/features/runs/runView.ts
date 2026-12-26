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
/**
 * What a list says of a decision about the checks that failed before its step, which never started.
 * `null` for any other decision, the failure of a step among them.
 */
export function checksFailed(decision: DecisionSummaryView): string | null {
  return decision.about_the_checks ? `Checks failed before ${decision.node}` : null;
}
export function statusOf(run: RunView, d?: DecisionSummaryView, canApprove = false) {
  if (run.status === "waiting")
    return d && canApprove && d.can_resolve !== false ? "Needs you" : "Waiting for an approver";
  return run.outcome ? run.outcome.replaceAll("_", " ") : run.status;
}
/** Who works in a step, and the model it runs on. */
export interface StepAgent {
  /** The reviewer or the task it is. `null` where every session of the step runs the same. */
  role: string | null;
  model: InUse;
}
/**
 * What runs the step in this visit of it, or what it starts with until a session opens.
 * Reviewers are told apart always, and tasks once their models differ.
 */
export function agentsOf(run: RunView, { path, visits, seats = [] }: NodeRouteView): StepAgent[] {
  const ran = run.sessions.filter(({ node, visit }) => node === path && visit === visits);
  if (seats.length > 1) {
    return seats.map((seat) => {
      // One that had to start again works in the last of its sessions.
      const session = ran.findLast((one) => sitsAs(one) === seat.role);
      return { role: seat.role, model: session ? sessionInUse(session) : startsWith(seat) };
    });
  }
  if (ran.length === 0) return seats.map((seat) => ({ role: null, model: startsWith(seat) }));
  const used = ran.map(sessionInUse);
  const [one] = used;
  if (one && new Set(used.map((model) => JSON.stringify(model))).size === 1) {
    return [{ role: null, model: one }];
  }
  return ran.map((session) => ({
    role: session.accounting?.task ?? session.runner,
    model: sessionInUse(session),
  }));
}
/** The seat a session takes: the one it reviews as, which a fallback's runner is not. */
function sitsAs({ runner, accounting }: SessionView): string {
  return accounting?.review_role ?? runner;
}
function startsWith({ cli, model }: SeatView): InUse {
  return { cli: cli ?? null, words: model, tookOver: null };
}
export function focusStep(run: RunView, d?: DecisionSummaryView) {
  return (
    d?.node ??
    run.route.nodes.find((n) => n.status === "running" && run.status === "running")?.path ??
    (run.status === "stopped" ? run.failures?.at(-1)?.node : undefined) ??
    run.route.nodes.findLast((n) => n.visits > 0)?.path
  );
}
/** How a step stands. */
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
