import { Link } from "@tanstack/react-router";
import {
  ArrowRight,
  CircleAlert,
  CircleCheck,
  Clock,
  GitBranch,
  Play,
  SquarePause,
} from "lucide-react";
import { lazy, Suspense, useState } from "react";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { useDecisionDraft } from "../../lib/drafts";
import { formatRelativeExpiry, formatStopReason, shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole } from "../../protocol/client";
import type { RunView } from "../../protocol/generated";
import {
  useMaintenanceState,
  useOptionalRealtimeConnectionState,
  useRuns,
} from "../../protocol/queries";
import { GettingStarted } from "./GettingStarted";
import { caseTitle, type InboxCase, inboxFor } from "./inbox";

const StartRunDialog = lazy(async () => ({
  default: (await import("../work/StartRunDialog")).StartRunDialog,
}));
const CaseDialog = lazy(async () => ({ default: (await import("./CaseDialog")).CaseDialog }));
const actionClass =
  "inline-flex min-h-10 items-center gap-2 rounded-sm px-3 text-label font-medium text-tone-accent-fg hover:bg-ctrl-highlight focus-visible:outline-2";

function ReviewLink({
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
  const { state } = useDecisionDraft(actorId, runId, decisionId);
  const anchor = state.anchor;
  return (
    <Link
      className={actionClass}
      to="/runs/$runId/decisions/$decisionId"
      params={{ runId, decisionId }}
      search={anchor ? { place: anchor.place, lines: anchor.lines } : {}}
    >
      {anchor ? "Resume private note" : label}
      <ArrowRight className="size-4" />
    </Link>
  );
}

function CaseList({
  actorId,
  title,
  items,
  review,
  readOnly = false,
}: {
  actorId: string | undefined;
  title: string;
  items: InboxCase[];
  review?: (item: InboxCase) => void;
  readOnly?: boolean;
}) {
  if (!items.length) return null;
  return (
    <section className="mt-8" aria-label={title}>
      <h2 className="text-title3 text-ink-primary">
        {title} <span className="ml-1 text-ink-muted tabular-nums">{items.length}</span>
      </h2>
      {readOnly ? (
        <p className="text-label text-ink-muted">
          You can inspect these cases. A project operator needs to act.
        </p>
      ) : null}
      <ul className="mt-3 divide-y divide-border-subtle border-y border-border-default">
        {items.map((item) => {
          const { run, decision } = item;
          const failed = !decision || decision.kind === "failure";
          const urgent = run.findings.filter(
            (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
          ).length;
          return (
            <li key={item.key} className="flex flex-wrap items-center gap-x-4 gap-y-1 py-4">
              <div className="flex min-w-0 flex-1 basis-56 items-start gap-3">
                {failed ? (
                  <CircleAlert className="mt-1 size-4 shrink-0 text-tone-danger-fg" />
                ) : (
                  <Clock className="mt-1 size-4 shrink-0 text-tone-warning-fg" />
                )}
                <div className="min-w-0 space-y-1.5 [overflow-wrap:anywhere]">
                  <p className="flex flex-wrap gap-x-2 text-caption text-ink-muted">
                    <span>{run.project}</span>
                    <span>{run.workflow}</span>
                    <Link
                      to="/runs/$runId"
                      params={{ runId: run.id }}
                      className="font-mono hover:underline"
                    >
                      {shortRunId(run.id)}
                    </Link>
                    {run.branch ? (
                      <span className="inline-flex items-center gap-1">
                        <GitBranch className="size-3" />
                        {run.branch}
                      </span>
                    ) : null}
                  </p>
                  <h3 className="text-body font-semibold text-ink-primary">{caseTitle(item)}</h3>
                  <p className="flex flex-wrap gap-x-3 text-label text-ink-muted">
                    <span>
                      {decision
                        ? decision.kind === "failure"
                          ? "Review the cause and available recovery options"
                          : `${decision.node} · ${decision.kind.replaceAll("_", " ")}`
                        : "Check the cause before resuming"}
                    </span>
                    {decision?.expires_at ? (
                      <span className="text-tone-warning-fg">
                        {formatRelativeExpiry(decision.expires_at)}
                      </span>
                    ) : null}
                    {urgent ? (
                      <span className="text-tone-danger-fg">{urgent} major or blocking</span>
                    ) : null}
                    {decision?.note_count ? (
                      <span>
                        {decision.note_count} {decision.note_count === 1 ? "note" : "notes"}
                      </span>
                    ) : null}
                  </p>
                </div>
              </div>
              {decision?.kind === "failure" && review ? (
                <button
                  className={actionClass}
                  type="button"
                  aria-haspopup="dialog"
                  onClick={() => review(item)}
                >
                  Review options <ArrowRight className="size-4" />
                </button>
              ) : decision ? (
                <ReviewLink
                  actorId={actorId}
                  runId={run.id}
                  decisionId={decision.id}
                  label={readOnly ? "Inspect" : failed ? "Review options" : "Review"}
                />
              ) : (
                <Link className={actionClass} to="/runs/$runId" params={{ runId: run.id }}>
                  Inspect run <ArrowRight className="size-4" />
                </Link>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function RunList({
  title,
  runs,
  receipts = false,
}: {
  title: string;
  runs: RunView[];
  receipts?: boolean;
}) {
  if (!runs.length) return null;
  return (
    <section aria-label={title} className="mt-8">
      <h2 className="text-label font-medium text-ink-muted">
        {title} · {runs.length}
      </h2>
      <ul className="mt-2 divide-y divide-border-subtle border-y border-border-subtle">
        {runs.map((run) => (
          <li key={run.id}>
            <Link
              to="/runs/$runId"
              params={{ runId: run.id }}
              search={receipts ? { tab: "receipt" } : {}}
              className="flex min-h-12 items-center gap-3 rounded-sm py-3 text-label hover:bg-ctrl-highlight"
            >
              {receipts ? (
                <CircleCheck className="size-4 shrink-0 text-tone-success-fg" />
              ) : run.status === "stopped" ? (
                <SquarePause className="size-4 shrink-0 text-ink-muted" />
              ) : (
                <Clock className="size-4 shrink-0 text-ink-muted" />
              )}
              <div className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                <p className="text-ink-primary">{run.request?.trim() || run.workflow}</p>
                <p className="text-caption text-ink-muted">
                  {run.project} · {shortRunId(run.id)} ·{" "}
                  {formatStopReason(run.stop_reason) ??
                    run.outcome?.replaceAll("_", " ") ??
                    run.status}
                </p>
              </div>
              <span className="text-tone-accent-fg">{receipts ? "View receipt" : "Open"}</span>
              <ArrowRight className="size-4 shrink-0" />
            </Link>
          </li>
        ))}
      </ul>
    </section>
  );
}

export function InboxPage() {
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const { activeProject } = useActiveProject();
  const runs = useRuns(true, workspaceReady, activeProject);
  const connection = useOptionalRealtimeConnectionState();
  const [reviewing, setReviewing] = useState<InboxCase | null>(null);
  const [start, setStart] = useState(false);
  const [guide, setGuide] = useState(false);
  const role = initQuery.data?.role;
  const mayRun = hasMinimumRole(role, "runner") && workspaceReady;
  const data = runs.data?.items ?? [];
  const { actionable, observing, paused, running, receipts } = inboxFor(data, role);
  const ready = !maintenanceReason && !!runs.data;
  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-6 md:px-9 md:py-9">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-title1 text-ink-primary">Inbox</h1>
          {ready && !runs.isError ? (
            <p role="status" className="mt-1 text-body text-ink-muted">
              {actionable.length
                ? `${actionable.length} ${actionable.length === 1 ? "case needs" : "cases need"} your attention`
                : "Nothing needs your action"}
              {paused.length ? ` · ${paused.length} stopped` : ""}
            </p>
          ) : null}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {data.length ? (
            <Button variant="ghost" onClick={() => setGuide(!guide)} aria-expanded={guide}>
              Getting started
            </Button>
          ) : null}
          {mayRun ? (
            <Button onClick={() => setStart(true)}>
              <Play className="size-4" />
              Start run
            </Button>
          ) : null}
        </div>
      </div>
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : runs.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading Inbox" />
      ) : null}
      {runs.isError ? <ErrorBanner error={runs.error} onRetry={() => void runs.refetch()} /> : null}
      {ready ? (
        <>
          {!data.length || guide ? (
            <GettingStarted canRun={mayRun} start={() => setStart(true)} />
          ) : null}
          <CaseList
            actorId={initQuery.data?.actor_id}
            title="Needs you"
            items={actionable}
            review={setReviewing}
          />
          <CaseList
            actorId={initQuery.data?.actor_id}
            title="Waiting for an operator"
            items={observing}
            readOnly
          />
          <RunList title="In progress" runs={running} />
          <RunList title="Paused or stopped" runs={paused} />
          <RunList title="Recent receipts" runs={receipts.slice(0, 5)} receipts />
          <Link to="/work" className={`mt-5 ${actionClass}`}>
            All runs <ArrowRight className="size-4" />
          </Link>
        </>
      ) : null}
      {start ? (
        <Suspense fallback={<LoadingSkeleton rows={1} label="Opening run setup" />}>
          <StartRunDialog open onOpenChange={setStart} />
        </Suspense>
      ) : null}
      {reviewing ? (
        <Suspense fallback={<p role="status">Loading recovery options…</p>}>
          <CaseDialog
            item={reviewing}
            cases={actionable.filter((c) => c.decision?.kind === "failure")}
            choose={setReviewing}
            close={() => setReviewing(null)}
            live={workspaceReady && connection === "connected" && !runs.isError}
          />
        </Suspense>
      ) : null}
    </main>
  );
}
