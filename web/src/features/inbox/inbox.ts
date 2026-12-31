import {
  type Breakdown,
  breakdownOf,
  type CountCard,
  partSays,
  sentenceOf,
  totalOf,
} from "../../lib/breakdown";
import { decodeUlidTimestampMs, formatStopReason } from "../../lib/format";
import { answererOf, type Marked, marked, markedAs } from "../../lib/marks";
import { counted } from "../../lib/words";
import { hasMinimumRole } from "../../protocol/client";
import type {
  DecisionSummaryView,
  NodeFailureView,
  Role,
  RunView,
  WorkItem,
} from "../../protocol/generated";
import { capital } from "../models/words";
import { checksFailed, limitReached } from "../runs/runView";

export type InboxCase = {
  run: RunView;
  decision?: DecisionSummaryView;
  key: string;
};

/** The step that failed and is what a case asks about. `null` for any other case. */
export interface FailedStep {
  readonly node: string;
  readonly failure: NodeFailureView | undefined;
}

export function failedStepOf({ run, decision }: InboxCase): FailedStep | null {
  if (decision?.kind !== "failure" || checksFailed(decision)) return null;
  const failure = run.failures?.findLast(({ node }) => node === decision.node);
  return { node: decision.node, failure };
}

/** How the step failed, beside its name: `Command failed · Exit 7`. */
export function howItFailed({ failure }: FailedStep): string {
  if (!failure) return "Step failed · Details unavailable";
  const { kind, exit_code: exit } = failure;
  const how =
    kind === "command" ? "Command failed" : `${capital(kind.replaceAll("_", " "))} failure`;
  return exit == null ? how : `${how} · Exit ${exit}`;
}

export function caseTitle(item: InboxCase): string {
  const { run, decision } = item;
  const limit = limitReached(run, decision);
  if (limit) return limit.title;
  if (!decision) return formatStopReason(run.stop_reason) ?? "Run stopped";
  const failed = failedStepOf(item);
  if (failed) return `${failed.node} · ${howItFailed(failed)}`;
  return checksFailed(decision) ?? (run.request?.trim() || `Review ${decision.node}`);
}

/** The title said aloud, where no count beside the step says how many times it was visited. */
export function caseSays(item: InboxCase): string {
  const visits = failedStepOf(item)?.failure?.sign;
  const title = caseTitle(item);
  if (!visits) return title;
  const sentence = sentenceOf(visits);
  return `${title} · ${sentence.charAt(0).toLowerCase()}${sentence.slice(1)}`;
}

/** How a case stands: as its decision does, and as a run that stopped when it has none. */
export function caseStands({ decision }: InboxCase): Marked {
  if (!decision) return marked("RunStatus", "stopped");
  return marked("DecisionKind", decision.kind, answererOf(decision.can_resolve));
}

/** What needs the reader, by how each one stands. The request of a team waits for an answer. */
export function needsYou(cases: readonly InboxCase[], requests: readonly WorkItem[]): Breakdown {
  return breakdownOf([...cases.map(caseStands), ...requests.map(() => markedAs("needs_you"))]);
}

/** `7 cases need you`, and what they are: `3 failed`, `4 wait for your answer`. */
export function casesCard(needs: Breakdown): CountCard {
  return {
    title: counted(totalOf(needs), "case needs you", "cases need you"),
    parts: needs.map((part) => ({
      mark: part.mark,
      // The title over it says who is needed, so the questions say what for.
      said:
        part.mark === "needs_you"
          ? counted(part.count, "waits for your answer", "wait for your answer")
          : partSays(part),
    })),
  };
}

function compareCases(a: InboxCase, b: InboxCase) {
  const deadline = (a.decision?.expires_at ?? Infinity) - (b.decision?.expires_at ?? Infinity);
  const started = (item: InboxCase) => decodeUlidTimestampMs(item.decision?.id ?? item.run.id) ?? 0;
  return deadline || started(a) - started(b) || a.key.localeCompare(b.key);
}

export function inboxFor(
  runs: readonly RunView[],
  role: Role | undefined,
  access?: { canStart: boolean; canApproveActiveProject: boolean },
) {
  const canRun = hasMinimumRole(role, "runner") && (access?.canStart ?? true);
  const canApprove = hasMinimumRole(role, "approver") && (access?.canApproveActiveProject ?? true);
  const actionable: InboxCase[] = [],
    observing: InboxCase[] = [],
    paused: RunView[] = [],
    running: RunView[] = [],
    receipts: RunView[] = [];
  const latest = new Map<string, RunView>();
  for (const run of runs)
    if ((latest.get(run.id)?.revision ?? -1) <= run.revision) latest.set(run.id, run);
  for (const run of latest.values()) {
    if (run.status === "closed" || run.status === "finished") {
      if (run.receipt) receipts.push(run);
      continue;
    }
    if (run.status === "stopped") {
      if (!run.stop_reason || run.stop_reason.kind === "person") {
        paused.push(run);
        continue;
      }
      const canResume = run.stop_reason.kind === "cap" ? canApprove : canRun;
      (canResume ? actionable : observing).push({ key: `${run.id}:stop:${run.revision}`, run });
      continue;
    }
    const pending = run.decisions.filter((d) => d.open && d.kind !== "pull_request");
    for (const decision of pending) {
      const item = { run, decision, key: `${run.id}:${decision.id}` };
      (canApprove && decision.can_resolve !== false ? actionable : observing).push(item);
    }
    if (!pending.length) running.push(run);
  }
  return {
    actionable: actionable.sort(compareCases),
    observing: observing.sort(compareCases),
    paused,
    running,
    receipts,
  };
}
