import { Link } from "@tanstack/react-router";
import { ArrowRight, ChevronRight, FileDiff, Flag, FolderGit2, MessageSquare } from "lucide-react";
import { RunStages } from "../../components/RunStages";
import { useDecisionDraft } from "../../lib/drafts";
import { formatRelativeExpiry, shortRunId } from "../../lib/format";
import type { DecisionSummaryView, RunView } from "../../protocol/generated";
import { useDecision } from "../../protocol/queries";
import { caseTitle } from "./inbox";

export function destinationOf(run: RunView) {
  return [run.target?.workspace, run.target?.project_id ?? run.project].filter(Boolean).join(" / ");
}

export function ReviewLink({
  actorId,
  runId,
  decisionId,
  label,
}: {
  actorId: string | undefined;
  runId: string;
  decisionId: string;
  label: string;
}) {
  const {
    state: { anchor },
  } = useDecisionDraft(actorId, runId, decisionId);
  return (
    <Link
      className="inline-flex min-h-10 items-center justify-center gap-2 rounded-sm bg-ctrl-primary-bg px-3 text-label font-semibold text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
      to="/runs/$runId/decisions/$decisionId"
      params={{ runId, decisionId }}
      search={anchor ? { place: anchor.place, lines: anchor.lines } : {}}
    >
      {anchor ? "Resume private note" : label}
      <ArrowRight className="size-4" />
    </Link>
  );
}

export function RunSummary({
  actorId,
  run,
  decision,
}: {
  actorId: string | undefined;
  run: RunView;
  decision: DecisionSummaryView;
}) {
  const detail = useDecision({ run_id: run.id, decision_id: decision.id });
  const current = detail.data;
  const review =
    !detail.isError && current?.open && current.id === decision.id && current.run === run.id
      ? current
      : undefined;
  const files = Object.keys(review?.diff_files ?? {});
  const changed = Object.entries(review?.previous_round?.part_changes ?? {}).filter(
    ([, state]) => state === "changed" || state === "new",
  );
  const finding = (review?.findings ?? run.findings).find(
    (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
  );
  const title = caseTitle({ run, decision, key: decision.id });
  const summary = review?.plan?.summary || review?.question;
  const params = { runId: run.id, decisionId: decision.id };
  const changeText = [
    changed.length ? `${changed.length} updated ${changed.length === 1 ? "item" : "items"}` : null,
    files.length ? `${files.length} changed ${files.length === 1 ? "file" : "files"}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
  const notes = review?.notes?.length ?? decision.note_count;
  return (
    <article className="rounded-lg border border-border-default bg-surface-base p-4 shadow-sm sm:p-5 space-y-3.5 [overflow-wrap:anywhere]">
      <div className="flex flex-wrap items-center justify-between gap-2 text-label">
        <Link
          to="/runs/$runId"
          params={{ runId: run.id }}
          className="flex min-w-0 items-center gap-2 text-ink-muted hover:text-tone-accent-fg"
        >
          <FolderGit2 className="size-4 shrink-0" />
          <span>
            {destinationOf(run) || run.workflow} / {run.target?.work_item || shortRunId(run.id)}
          </span>
        </Link>
        <span className="rounded-sm bg-tone-warning-bg px-2 py-1 text-caption font-semibold text-tone-warning-fg">
          {decision.expires_at ? formatRelativeExpiry(decision.expires_at) : "Waiting"}
        </span>
      </div>
      <h3 className="text-[1.2rem] leading-snug font-semibold tracking-tight text-ink-primary">
        {title}
      </h3>
      <RunStages run={run} node={decision.node} />
      <p className="text-label leading-relaxed text-ink-muted line-clamp-3">
        {summary && summary !== title
          ? summary
          : `${run.workflow} · ${decision.node} · ${decision.kind.replaceAll("_", " ")}`}
      </p>
      {changeText || finding ? (
        <div className="divide-y divide-border-subtle rounded-md border border-border-subtle overflow-hidden">
          {changeText ? (
            <Link
              className="inbox-row"
              to="/runs/$runId/decisions/$decisionId"
              params={params}
              search={{ place: files[0] ? `file:${files[0]}` : "overview" }}
            >
              <FileDiff aria-hidden="true" />
              <span>
                <strong>What changed</strong>
                <small>{changeText}</small>
              </span>
              <ChevronRight aria-hidden="true" />
            </Link>
          ) : null}
          {finding ? (
            <Link
              className="inbox-row"
              to="/runs/$runId/decisions/$decisionId"
              params={params}
              search={{ place: "findings" }}
            >
              <Flag aria-hidden="true" className="text-tone-warning-fg" />
              <span>
                <strong>{finding.summary}</strong>
                <small>
                  Open · {finding.severity}
                  {finding.location ? ` · ${finding.location}` : ""}
                </small>
              </span>
              <ChevronRight aria-hidden="true" />
            </Link>
          ) : null}
        </div>
      ) : null}
      <div className="flex flex-wrap items-center justify-between gap-2">
        {notes ? (
          <Link
            to="/runs/$runId/decisions/$decisionId"
            params={params}
            search={{ place: "notes" }}
            className="inline-flex items-center gap-1.5 py-2 text-caption text-ink-muted hover:text-tone-accent-fg"
          >
            <MessageSquare className="size-4" />
            {notes} {notes === 1 ? "note" : "notes"}
          </Link>
        ) : (
          <span className="text-caption text-ink-muted">
            {decision.node} · {decision.kind.replaceAll("_", " ")}
          </span>
        )}
        <ReviewLink
          actorId={actorId}
          runId={run.id}
          decisionId={decision.id}
          label={changeText ? "Review changes" : "Review"}
        />
      </div>
    </article>
  );
}
