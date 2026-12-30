import type {
  DecisionId,
  DecisionView,
  Digest,
  MethodResult,
  RunEventsParams,
  RunIdParams,
  RunView,
  VerifyReport,
} from "../../protocol/generated";
import { WORKFLOW_BUILDER } from "../workflowBuilder";

type Snapshot = Pick<RunView, "id" | "revision" | "workflow" | "status" | "decisions" | "receipt">;
type Reader = {
  events(params: RunEventsParams): Promise<MethodResult<"run.events">>;
  verify(params: RunIdParams): Promise<VerifyReport>;
};

export type DraftReview = {
  kind: "review";
  source: string;
  decision: RunIdParams & { decision_id: DecisionId; expected_revision: number };
};

export type WorkflowDraft =
  | { kind: "none" }
  | { kind: "stale" }
  | { kind: "invalid"; reason: "receipt" | "source" }
  | DraftReview
  | { kind: "verified"; source: string; digest: Digest };

function hasText(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

/** Use only the live menu that belongs to the preview. */
export function matchesReview(draft: WorkflowDraft, view: DecisionView): draft is DraftReview {
  return (
    draft.kind === "review" &&
    view.open &&
    view.kind === "gate" &&
    view.node === "review" &&
    view.run === draft.decision.run_id &&
    view.id === draft.decision.decision_id &&
    view.revision === draft.decision.expected_revision
  );
}

function verifiedDraft(run: Snapshot, report: VerifyReport, accepted?: DraftReview): WorkflowDraft {
  const { id: run_id, receipt } = run;
  if (
    report?.ok !== true ||
    !Array.isArray(report.reasons) ||
    report.reasons.length !== 0 ||
    report.run_id !== run_id ||
    report.receipt?.run !== run_id ||
    !Number.isSafeInteger(report.receipt.through) ||
    report.receipt.through <= 0 ||
    report.receipt.through >= run.revision ||
    !receipt ||
    report.receipt_digest !== receipt ||
    !/^sha256:[0-9a-f]{64}$/.test(receipt)
  ) {
    return { kind: "invalid", reason: "receipt" };
  }

  const source = report.receipt.workflow_outputs?.workflow;
  if (!hasText(source)) return { kind: "invalid", reason: "source" };
  if (
    accepted &&
    (accepted.decision.run_id !== run_id ||
      accepted.decision.expected_revision >= report.receipt.through ||
      accepted.source !== source ||
      !run.decisions.some(
        (d) =>
          d.id === accepted.decision.decision_id &&
          d.node === "review" &&
          d.kind === "gate" &&
          !d.open &&
          d.resolved_option === "accept",
      ))
  ) {
    return { kind: "stale" };
  }
  return { kind: "verified", source, digest: receipt };
}

/// A page fits a normal review with room for notes, without loading a long interview.
const PAGE_SIZE = 64;

/** Pass the review being accepted when a single action also saves its result. */
export async function workflowDraft(
  run: Snapshot,
  read: Reader,
  accepted?: DraftReview,
): Promise<WorkflowDraft> {
  const { id: run_id, revision, status } = run;
  if (!Number.isSafeInteger(revision) || revision <= 0) return { kind: "stale" };
  if (status === "finished") {
    return verifiedDraft(run, await read.verify({ run_id }), accepted);
  }
  if (status !== "waiting" || run.workflow !== WORKFLOW_BUILDER) return { kind: "none" };
  const review = run.decisions.find((d) => d.open && d.kind === "gate" && d.node === "review");
  if (!review) return { kind: "none" };
  const decision = { run_id, decision_id: review.id, expected_revision: revision };

  // run.events starts after the cursor. Read back from the revision so a long
  // interview does not have to load before the review.
  let opened = false;
  let end = revision;
  while (end > 0) {
    const limit = Math.min(PAGE_SIZE, end);
    const after = end - limit;
    const page = await read.events({ run_id, cursor: String(after), limit });
    if (
      (end === revision && page.next_cursor != null) ||
      page.items.length !== limit ||
      page.items.some((event, i) => event.run !== run_id || event.seq !== after + i + 1)
    ) {
      return { kind: "stale" };
    }
    for (const { body } of page.items.toReversed()) {
      if (body.kind === "decision_opened" && body.node === "review") {
        if (opened || body.decision !== review.id || body.decision_kind !== "gate")
          return { kind: "stale" };
        opened = true;
      }
      if (
        (body.kind === "decision_resolved" && body.decision === review.id) ||
        (body.kind === "node_routed" && body.to === "draft") ||
        ((body.kind === "node_started" || body.kind === "node_failed") && body.node === "draft")
      ) {
        return { kind: "stale" };
      }
      if (body.kind === "node_finished" && body.node === "draft") {
        if (!opened) return { kind: "stale" };
        const source = body.outputs?.source;
        return hasText(source)
          ? { kind: "review", source, decision }
          : { kind: "invalid", reason: "source" };
      }
    }
    end = after;
  }
  return { kind: "invalid", reason: "source" };
}
