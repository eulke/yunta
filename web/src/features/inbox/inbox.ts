import { decodeUlidTimestampMs, formatStopReason } from "../../lib/format";
import { hasMinimumRole } from "../../protocol/client";
import type { DecisionSummaryView, Role, RunView } from "../../protocol/generated";

export type InboxCase = {
  run: RunView;
  decision?: DecisionSummaryView;
  key: string;
};

export function failureDetail(run: RunView, node: string) {
  const failure = run.failures?.findLast((f) => f.node === node);
  if (!failure) return `${node} · Step failed · Details unavailable`;
  const label =
    failure.kind === "command" ? "Command failed" : `${failure.kind.replaceAll("_", " ")} failure`;
  const exit = failure.exit_code == null ? "" : ` · Exit ${failure.exit_code}`;
  return `${node} · ${label} · Attempt ${failure.visit}${exit}`;
}

export function recoveryEffect(option: string, stopped = false) {
  if (stopped && option === "retry")
    return "Retry records your choice. The run stays stopped until you resume on this commit.";
  switch (option) {
    case "retry":
      return "Retry checks this run again with the same base. To include a new commit, stop and start a correction.";
    case "stop":
      return "Stop ends this attempt. Commit the fix and start a correction to check the new base.";
    default:
      return "This records your choice and continues the workflow.";
  }
}

/** What a retry of `step` with the model called `words` does. */
export function continueEffect(step: string, words: string, stopped = false) {
  return stopped
    ? `Records your choice of ${words}. The run stays stopped until you resume on this commit.`
    : `Runs the ${step} step again with ${words}, on the same base. This run uses it from this step on.`;
}

/** The first line of a failure's question, which says what happened, and the text under it. */
export function failureWords(question: string): { heading: string; text: string } {
  const [heading = "", ...text] = question.split("\n");
  return { heading, text: text.join("\n") };
}

export function caseTitle({ run, decision }: InboxCase) {
  if (!decision) return formatStopReason(run.stop_reason) ?? "Run stopped";
  if (decision.kind === "failure") return failureDetail(run, decision.node);
  return run.request?.trim() || `Review ${decision.node}`;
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
    const pending = run.decisions.filter((d) => d.open);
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
