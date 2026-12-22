import { Link, useSearch } from "@tanstack/react-router";
import {
  Activity,
  ArrowRight,
  BookOpen,
  Boxes,
  ChevronRight,
  CircleAlert,
  CircleCheck,
  Clock,
  GitBranch,
  GraduationCap,
  Layers,
  SquarePause,
  Workflow,
} from "lucide-react";
import { lazy, Suspense, useState } from "react";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { StudioMenu } from "../../components/StudioMenu";
import { Button } from "../../components/ui";
import { hasMinimumRole } from "../../protocol/client";
import { destinationOf, ReviewLink, RunSummary } from "./RunSummary";
import "./InboxPage.css";
import { formatRelativeExpiry, formatStopReason, shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import type { RunView, WorkItem } from "../../protocol/generated";
import { useMaintenanceState, useOptionalRealtimeConnectionState } from "../../protocol/queries";
import { GettingStarted } from "./GettingStarted";
import { caseTitle, type InboxCase } from "./inbox";

import { useInbox } from "./useInbox";

const WorkItemList = lazy(async () => ({
  default: (await import("../work/WorkItems")).WorkItemList,
}));
const StartRunDialog = lazy(async () => ({
  default: (await import("../work/StartRunDialog")).StartRunDialog,
}));
const CaseDialog = lazy(async () => ({ default: (await import("./CaseDialog")).CaseDialog }));
const actionClass =
  "inline-flex min-h-10 items-center gap-2 rounded-sm px-3 text-label font-medium text-tone-accent-fg hover:bg-ctrl-highlight focus-visible:outline-2";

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
  const lead = readOnly
    ? undefined
    : items.find((item) => item.decision && item.decision.kind !== "failure");
  return (
    <section aria-label={title} className="min-w-0 space-y-3">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-title3 text-ink-primary">{readOnly ? title : "Needs review"}</h2>
        {!readOnly && (
          <Link
            to="/work"
            search={{ tab: "runs", status: "all" }}
            className="inline-flex items-center gap-1 py-1 text-caption text-tone-accent-fg hover:underline"
          >
            All runs <ChevronRight className="size-3.5" />
          </Link>
        )}
      </div>
      {readOnly ? (
        <p className="text-label text-ink-muted">
          You can inspect these cases. A project operator needs to act.
        </p>
      ) : null}
      <ul className="space-y-3">
        {items.map((item) => {
          const { run, decision } = item;
          if (item === lead && decision)
            return (
              <li key={item.key}>
                <RunSummary actorId={actorId} run={run} decision={decision} />
              </li>
            );
          const failed = !decision || decision.kind === "failure";
          const urgent = run.findings.filter(
            (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
          ).length;
          return (
            <li
              key={item.key}
              className="flex flex-wrap items-center gap-x-4 gap-y-1 rounded-lg border border-border-subtle bg-surface-base p-4"
            >
              <div className="flex min-w-0 flex-1 basis-56 items-start gap-3">
                {failed ? (
                  <CircleAlert className="mt-1 size-4 shrink-0 text-tone-danger-fg" />
                ) : (
                  <Clock className="mt-1 size-4 shrink-0 text-tone-warning-fg" />
                )}
                <div className="min-w-0 space-y-1.5 [overflow-wrap:anywhere]">
                  <p className="flex flex-wrap gap-x-2 text-caption text-ink-muted">
                    <span>{destinationOf(run)}</span>
                    {run.target?.work_item ? <span>Work item {run.target.work_item}</span> : null}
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
                  Review failure <ArrowRight className="size-4" />
                </button>
              ) : decision ? (
                <ReviewLink
                  actorId={actorId}
                  runId={run.id}
                  decisionId={decision.id}
                  label={readOnly ? "Inspect" : failed ? "Review failure" : "Review"}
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
    <section aria-label={title} className="min-w-0">
      <h2 className="text-title3 text-ink-primary">
        {title} · {runs.length}
      </h2>
      <ul className="mt-3 divide-y divide-border-subtle rounded-lg overflow-hidden border border-border-subtle">
        {runs.map((run) => (
          <li key={run.id}>
            <Link
              to="/runs/$runId"
              params={{ runId: run.id }}
              search={receipts ? { tab: "receipt" } : {}}
              className="flex min-h-16 items-center gap-3 px-4 py-3 text-label hover:bg-ctrl-highlight"
            >
              {receipts ? (
                <CircleCheck className="size-4 shrink-0 text-tone-success-fg" />
              ) : run.status === "stopped" ? (
                <SquarePause className="size-4 shrink-0 text-ink-muted" />
              ) : (
                <Clock className="size-4 shrink-0 text-ink-muted" />
              )}
              <div className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                <p className="text-ink-primary font-medium line-clamp-2">
                  {run.request?.trim() || run.workflow}
                </p>
                <p className="text-caption text-ink-muted">
                  {destinationOf(run)} · {shortRunId(run.id)} ·{" "}
                  {formatStopReason(run.stop_reason) ??
                    run.outcome?.replaceAll("_", " ") ??
                    run.status}
                </p>
              </div>
              {receipts ? (
                <span className="sr-only">View receipt</span>
              ) : run.status === "running" ? (
                <span className="rounded-sm bg-tone-accent-bg px-2 py-1 text-caption font-medium text-tone-accent-fg">
                  Running
                </span>
              ) : null}
              <ChevronRight className="size-4 shrink-0" />
            </Link>
          </li>
        ))}
      </ul>
    </section>
  );
}

export function InboxPage() {
  const { initQuery } = useMaintenanceState();
  const { activeWorkspace, activeProject } = useActiveProject();
  return (
    <ScopedInbox key={JSON.stringify([initQuery.data?.actor_id, activeWorkspace, activeProject])} />
  );
}

function ScopedInbox() {
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const {
    access,
    unavailable,
    runs,
    data,
    mayRun,
    count,
    requests,
    requestQuery,
    actionable,
    observing,
    paused,
    running,
    receipts,
  } = useInbox(workspaceReady, true);
  const connection = useOptionalRealtimeConnectionState();
  const [reviewing, setReviewing] = useState<InboxCase | null>(null);
  const [start, setStart] = useState(false);
  const [response, setResponse] = useState<WorkItem | null>(null);
  const guide = useSearch({ strict: false }).guide === "start";
  const ready = workspaceReady && !unavailable && !!runs.data;
  const hasWork = data.length > 0 || requests.length > 0;
  const firstVisit =
    ready &&
    !hasWork &&
    !requestQuery?.isLoading &&
    !requestQuery?.isError &&
    !runs.isError &&
    !access.activeWorkspace;
  const showGuide = firstVisit || guide;
  const { activeWorkspace } = access;
  const role =
    access.canApproveActiveProject && hasMinimumRole(access.role, "approver")
      ? "Approver"
      : mayRun
        ? "Runner"
        : "Read only";
  return (
    <main className="mx-auto w-full max-w-[1082px] px-4 py-6 md:p-8">
      <div className={showGuide ? "sr-only" : "mb-5 flex items-center justify-between gap-3"}>
        <div>
          <h1 className="text-[1.625rem] sm:text-[2.125rem] text-ink-primary tracking-[-0.045em] leading-tight font-semibold">
            Inbox
          </h1>
          {ready && !runs.isError && !requestQuery?.isError && !requestQuery?.isLoading ? (
            <p role="status" className="mt-1 text-label text-ink-muted">
              {count
                ? `${count} ${count === 1 ? "case needs" : "cases need"} your attention`
                : "Nothing needs your action"}
              {paused.length ? ` · ${paused.length} stopped` : ""}
            </p>
          ) : null}
        </div>
        {ready && (
          <span
            title={initQuery.data?.actor_id}
            className="inline-flex shrink-0 items-center gap-1.5 rounded-sm border border-border-default px-3 py-2 text-caption font-semibold text-ink-primary"
          >
            <span
              className={`size-1.5 rounded-full ${connection === "connected" ? "bg-tone-success-solid" : "bg-tone-warning-solid"}`}
            />
            {role}
          </span>
        )}
      </div>
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : runs.isLoading || access.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading Inbox" />
      ) : null}
      {requestQuery?.isError ? (
        <ErrorBanner error={requestQuery.error} onRetry={() => void requestQuery.refetch()} />
      ) : null}
      {runs.isError && !unavailable ? (
        <ErrorBanner error={runs.error} onRetry={() => void runs.refetch()} />
      ) : null}
      {ready ? (
        <>
          {access.activeWorkspace && !mayRun ? (
            <p className="mt-4 text-label text-ink-muted">
              Read-only access to {access.activeWorkspace} / {access.activeProject}.{" "}
              <Link className="text-tone-accent-fg underline" to="/workspace">
                Check project access
              </Link>
            </p>
          ) : null}
          {showGuide && (
            <GettingStarted firstVisit={firstVisit} canRun={mayRun} start={() => setStart(true)} />
          )}
          {!showGuide && (
            <div className="space-y-5">
              <Link
                to="/inbox"
                search={{ guide: "start" }}
                className="inline-flex items-center gap-2 text-caption text-tone-accent-fg hover:underline lg:hidden"
              >
                <GraduationCap className="size-4" />
                New to Yunta? Try your first run
                <ArrowRight className="size-3.5" />
              </Link>
              <div className="grid items-start gap-6 lg:grid-cols-[minmax(0,1.8fr)_minmax(0,1fr)]">
                <div className="min-w-0 space-y-5">
                  {!actionable.length &&
                    !requests.length &&
                    !observing.length &&
                    !runs.isError &&
                    !requestQuery?.isError &&
                    !requestQuery?.isLoading && (
                      <div className="flex items-start gap-3 rounded-lg border border-border-subtle p-5">
                        <CircleCheck className="size-5 text-tone-success-fg" />
                        <div>
                          <h2 className="font-semibold text-ink-primary">You're caught up</h2>
                          <p className="mt-1 text-label text-ink-muted">
                            New requests and decisions for this project appear here.
                          </p>
                          <Link
                            className="mt-3 inline-flex items-center gap-1 text-label text-tone-accent-fg hover:underline"
                            to="/work"
                            search={{ tab: "runs", status: "all" }}
                          >
                            All runs
                            <ArrowRight className="size-4" />
                          </Link>
                        </div>
                      </div>
                    )}
                  <CaseList
                    actorId={initQuery.data?.actor_id}
                    title="Needs you"
                    items={actionable}
                    review={setReviewing}
                  />
                  {response ? (
                    <p role="status" className="mt-4 flex flex-wrap items-center gap-2 text-label">
                      {response.run_id ? (
                        <>
                          Request started{" "}
                          <Link
                            to="/runs/$runId"
                            params={{ runId: response.run_id }}
                            className={actionClass}
                          >
                            Run {shortRunId(response.run_id)} →
                          </Link>
                        </>
                      ) : response.status === "declined" ? (
                        "Request declined"
                      ) : (
                        `Project selected · ${response.project}`
                      )}
                      <Button variant="ghost" size="sm" onClick={() => setResponse(null)}>
                        Dismiss
                      </Button>
                    </p>
                  ) : null}
                  {requests.length ? (
                    <section className="space-y-3" aria-label="Team requests">
                      <h2 className="text-title3 text-ink-primary">
                        Team requests{" "}
                        <span className="text-ink-muted tabular-nums">{requests.length}</span>
                      </h2>
                      <Suspense fallback={<LoadingSkeleton rows={1} label="Loading requests" />}>
                        <WorkItemList
                          onRespond={setResponse}
                          items={requests}
                          canSubmitWork={mayRun}
                          activeWorkspace={access.activeWorkspace}
                        />
                      </Suspense>
                    </section>
                  ) : null}
                  <CaseList
                    actorId={initQuery.data?.actor_id}
                    title="Waiting for an operator"
                    items={observing}
                    readOnly
                  />
                  <RunList title="In progress" runs={running} />
                  <RunList title="Paused or stopped" runs={paused} />
                </div>
                <aside className="min-w-0 space-y-5" aria-label="Workspace shortcuts">
                  <section>
                    <h2 className="text-title3 text-ink-primary">Workspace</h2>
                    <div className="mt-3 divide-y divide-border-subtle overflow-hidden rounded-lg border border-border-subtle">
                      <Link className="inbox-row" to="/health">
                        <Activity />
                        <span>
                          <strong>Health</strong>
                          <small>Delivery, rework, time and cost</small>
                        </span>
                        <ChevronRight />
                      </Link>
                      <Link className="inbox-row" to="/editor">
                        <Workflow />
                        <span>
                          <strong>Workflows</strong>
                          <small>Browse workflows and inspect YAML</small>
                        </span>
                        <ChevronRight />
                      </Link>
                      <StudioMenu shortcut />
                      <Link className="inbox-row" to="/work" search={{ tab: "queue" }}>
                        <Boxes />
                        <span>
                          <strong>Delivery</strong>
                          <small>Merge queue and initiatives</small>
                        </span>
                        <ChevronRight />
                      </Link>
                      <Link className="inbox-row" to="/knowledge">
                        <BookOpen />
                        <span>
                          <strong>Knowledge</strong>
                          <small>Check available sources</small>
                        </span>
                        <ChevronRight />
                      </Link>
                      {activeWorkspace && (
                        <Link className="inbox-row" to="/workspace">
                          <Layers />
                          <span>
                            <strong>{access.workspace?.name ?? activeWorkspace}</strong>
                            <small>Projects and access</small>
                          </span>
                          <ChevronRight />
                        </Link>
                      )}
                    </div>
                  </section>
                  <RunList title="Recent history" runs={receipts.slice(0, 5)} receipts />
                  <div className="space-y-1.5 text-label text-ink-muted">
                    <h2 className="font-semibold text-ink-primary">New to Yunta?</h2>
                    <p>Practice locally or connect a project.</p>
                    <Link
                      to="/inbox"
                      search={{ guide: "start" }}
                      className="inline-flex items-center gap-1 py-1 text-tone-accent-fg hover:underline"
                    >
                      Getting started <ChevronRight className="size-4" />
                    </Link>
                  </div>
                </aside>
              </div>
            </div>
          )}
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
            live={ready && connection === "connected" && !runs.isError}
          />
        </Suspense>
      ) : null}
    </main>
  );
}
