// What a list, a card and a map say of a run and of its steps, from the view that every screen
// reads. `crates/render/src/views.rs` and `mark.rs` are the twins that the other screens read.

import { type Answerer, answererOf, type Marked, marked, markedAs, wordOf } from "../../lib/marks";
import type {
  CapKind,
  DecisionSummaryView,
  LimitReachedView,
  Measure,
  NodeRouteView,
  RunView,
  StepStanding,
  TaskState,
  VisitState,
} from "../../protocol/generated";
import { capital } from "../models/words";
import { drawnAgainst } from "./usageWords";

/** The open decision a list names for the run: of the ones its reader may answer, the first to
 *  expire, and one that somebody else must answer when there is no other. */
export function namedDecision(run: RunView): DecisionSummaryView | undefined {
  const others = ({ can_resolve }: DecisionSummaryView) => Number(can_resolve === false);
  const expires = ({ expires_at }: DecisionSummaryView) => expires_at ?? Number.MAX_SAFE_INTEGER;
  const open = run.decisions.filter((held) => held.open);
  return open.sort((a, b) => others(a) - others(b) || expires(a) - expires(b))[0];
}

/** Where a run goes in a list of them, for whoever reads it. Not its status, which does not say who
 *  must answer. */
export type RunGroup = "needs_you" | "waiting_for_approver" | "running" | "stopped" | "over";

/** In the order a list has them. */
const RUN_GROUPS: readonly RunGroup[] = [
  "needs_you",
  "waiting_for_approver",
  "running",
  "stopped",
  "over",
];

/** One that works while the reader has something to answer needs them all the same. */
export function runGroup(run: RunView): RunGroup {
  const asked = namedDecision(run);
  const isWaiting = run.status === "waiting";
  // by hand: a group of a list, which takes more than one state
  switch (run.status) {
    case "stopped":
      return "stopped";
    case "finished":
    case "closed":
      return "over";
    case "running":
    case "waiting":
      if (asked ? answererOf(asked.can_resolve) === "reader" : isWaiting) return "needs_you";
      return isWaiting ? "waiting_for_approver" : "running";
  }
}

export function runGroupSays(group: RunGroup): string {
  return group === "over" ? "Finished and closed" : capital(wordOf("Standing", group));
}

/** The groups that have some run, in the order a list has them. */
export function groupedRuns(
  runs: readonly RunView[],
): { readonly group: RunGroup; readonly runs: readonly RunView[] }[] {
  const groups = RUN_GROUPS.map((group) => ({
    group,
    runs: runs.filter((run) => runGroup(run) === group),
  }));
  return groups.filter(({ runs }) => runs.length > 0);
}

/** How a run stands in a list: as the decision it is named by while it waits for one, and as it
 *  ended once it is over. */
export function runStands(run: RunView): Marked {
  const group = runGroup(run);
  if (group === "over" && run.outcome) return marked("RunOutcome", run.outcome);
  if (group !== "needs_you" && group !== "waiting_for_approver") {
    return marked("RunStatus", run.status);
  }
  const asked = namedDecision(run);
  if (!asked) return markedAs("needs_you");
  return marked("DecisionKind", asked.kind, answererOf(asked.can_resolve));
}

/** The steps of the run. One that it may enter later, such as a repair, is none of them until it
 *  does. */
export function stepsOf(run: RunView): NodeRouteView[] {
  return run.route.nodes.filter(({ in_walk, visits }) => in_walk || visits > 0);
}

/** How the step at `node` stands, in the word its reader needs: one that waits says who must
 *  answer. The decisions of a step inside a workflow that another step calls are of both. */
export function stepStands(run: RunView, node: string, standing: StepStanding): Marked {
  const isOfIt = (held: DecisionSummaryView) =>
    held.node === node || held.node.startsWith(`${node}/`);
  const answerer = whoAnswers(run, isOfIt) ?? whoAnswers(run, isWaitedBy(standing));
  return marked("StepStanding", standing, answerer);
}

/** How the visit to the step at `node` that a row tells stands. It waits for one decision, while its
 *  step may wait for others too. */
export function visitStands(run: RunView, node: string, state: VisitState): Marked {
  const isOfIt = (held: DecisionSummaryView) => held.node === node && isWaitedBy(state)(held);
  const answerer = whoAnswersIt(run, isOfIt) ?? whoAnswersIt(run, isWaitedBy(state));
  return marked("VisitState", state, answerer);
}

/** How a task of the run stands, in the same way. */
export function taskStands(run: RunView, state: TaskState): Marked {
  return marked("TaskState", state, whoAnswersIt(run, isWaitedBy(state)));
}

/** Whether what is in `state` waits for a decision, by the kind of it. A step can wait for one that
 *  is somewhere else, such as a gate that its agent asks to answer again, and a task names no step.
 *  Only one step at a time has agents that wait, so the kind is enough. */
function isWaitedBy(state: StepStanding | VisitState | TaskState) {
  return (held: DecisionSummaryView) => state.kind === "waiting" && held.kind === state.on;
}

/** The reader, when one of the open decisions that `isIt` takes is theirs. */
function whoAnswers(run: RunView, isIt: IsIt): Answerer | undefined {
  const answerers = answerersOf(run, isIt);
  return answerers.find((answerer) => answerer === "reader") ?? answerers[0];
}

/** Who answers the one decision that something waits for, which is one of the open ones that `isIt`
 *  takes. Nobody knows who when they are for different people. */
function whoAnswersIt(run: RunView, isIt: IsIt): Answerer | undefined {
  const [first, ...others] = answerersOf(run, isIt);
  return others.every((answerer) => answerer === first) ? first : "unknown";
}

type IsIt = (held: DecisionSummaryView) => boolean;

function answerersOf(run: RunView, isIt: IsIt): Answerer[] {
  const open = run.decisions.filter((held) => held.open && isIt(held));
  return open.map((held) => answererOf(held.can_resolve));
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

/** The step a list names for the run: what it asks about, works on, or stopped at. */
export function focusStep(run: RunView, asked?: DecisionSummaryView): string | undefined {
  const working = () =>
    run.status === "running" && run.route.nodes.find((n) => n.standing.kind === "running")?.path;
  const stopped = () => run.status === "stopped" && run.failures?.at(-1)?.node;
  return (
    asked?.node ||
    working() ||
    stopped() ||
    run.route.nodes.findLast(({ visits }) => visits > 0)?.path
  );
}
