import { Link, useSearch } from "@tanstack/react-router";
import {
  Activity,
  ArrowRight,
  BookOpen,
  Boxes,
  ChevronRight,
  CircleCheck,
  GitBranch,
  GraduationCap,
  Layers,
  Workflow,
} from "lucide-react";
import { Fragment, lazy, Suspense, useState } from "react";
import { Sign } from "../../components/count/Sign";
import { Part } from "../../components/count/Total";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { UsageBar, UsageMeter } from "../../components/UsageMeter";
import { Button } from "../../components/ui";
import { hasMinimumRole } from "../../protocol/client";
import { destinationOf, ReviewLink, RunSummary } from "./RunSummary";
import "./InboxPage.css";
import { exceptionsOf } from "../../lib/breakdown";
import { formatRelativeExpiry, formatStopReason, shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { useNow } from "../../lib/useNow";
import { counted } from "../../lib/words";
import type { LimitReachedView, RunView, WorkItem } from "../../protocol/generated";
import { useMaintenanceState, useOptionalRealtimeConnectionState } from "../../protocol/queries";
import { capital } from "../models/words";
import { startsAgain } from "../runs/limitWords";
import { limitReached, runStands } from "../runs/runView";
import { CaseTitle } from "./CaseTitle";
import { GettingStarted } from "./GettingStarted";
import { caseStands, type InboxCase } from "./inbox";
import { useInbox } from "./useInbox";

const WorkItemList = lazy(async () => ({
  default: (await import("../work/WorkItems")).WorkItemList,
}));
const actionClass =
  "inline-flex min-h-10 items-center gap-2 rounded-sm px-3 text-label font-medium text-tone-accent-fg hover:bg-ctrl-highlight focus-visible:outline-2";

function CaseList({
  title,
  items,
  readOnly = false,
}: {
  title: string;
  items: InboxCase[];
  readOnly?: boolean;
}) {
  if (!items.length) return null;
  const lead = readOnly
    ? undefined
    : items.find((item) => item.decision && item.decision.kind !== "failure");
  return (
    <section aria-label={title} className="min-w-0 space-y-3">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-title3 text-ink-primary">{title}</h2>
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
                <RunSummary run={run} decision={decision} />
              </li>
            );
          return <CaseCard key={item.key} item={item} readOnly={readOnly} />;
        })}
      </ul>
    </section>
  );
}

function CaseCard({ item, readOnly }: { item: InboxCase; readOnly: boolean }) {
  const { run, decision } = item;
  const limit = limitReached(run, decision);
  const { mark } = caseStands(item);
  const urgent = run.findings.filter(
    (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
  ).length;
  return (
    <li className="flex flex-wrap items-center gap-x-4 gap-y-3 rounded-lg border border-border-subtle bg-surface-base p-4">
      <div className="flex min-w-0 flex-1 basis-56 items-start gap-3">
        <span className="mt-1 [&>svg]:size-4">
          <Sign of={mark} />
        </span>
        <div className="min-w-0 flex-1 space-y-1.5 [overflow-wrap:anywhere]">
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
          <h3 className="text-body font-semibold text-ink-primary">
            <CaseTitle item={item} />
          </h3>
          <p className="flex flex-wrap gap-x-3 text-label text-ink-muted">
            <span>{limit ? <LimitSays limit={limit} /> : whatToDo(item)}</span>
            {decision?.expires_at ? (
              <span className="text-tone-warning-fg">
                {formatRelativeExpiry(decision.expires_at)}
              </span>
            ) : null}
            {urgent ? (
              <span className="text-tone-danger-fg">{urgent} major or blocking</span>
            ) : null}
            {decision?.note_count ? (
              <span>{counted(decision.note_count, "note", "notes")}</span>
            ) : null}
          </p>
          {limit?.meter ? (
            <div className="max-w-[260px] py-1">
              <UsageBar of={limit.meter} />
            </div>
          ) : null}
        </div>
      </div>
      {decision ? (
        <ReviewLink
          runId={run.id}
          decisionId={decision.id}
          label={readOnly ? "Inspect" : reviews(item)}
        />
      ) : (
        <Link className={actionClass} to="/runs/$runId" params={{ runId: run.id }}>
          Inspect run <ArrowRight className="size-4" />
        </Link>
      )}
    </li>
  );
}

function LimitSays({ limit }: { limit: LimitReachedView }) {
  const again = startsAgain(limit, useNow());
  return again ? `${limit.says}. ${again}` : limit.says;
}

function reviews({ decision }: InboxCase): string {
  if (decision?.kind === "cap") return "Review limit";
  return decision?.kind === "failure" ? "Review failure" : "Review";
}

function whatToDo({ decision }: InboxCase): string {
  if (!decision) return "Check the cause before resuming";
  if (decision.kind === "failure") return "Review the cause and available recovery options";
  if (decision.kind === "cap") return "Choose how the run goes on";
  return `${decision.node} · ${decision.kind.replaceAll("_", " ")}`;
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
      <ul className="@container mt-3 divide-y divide-border-subtle rounded-lg overflow-hidden border border-border-subtle">
        {runs.map((run) => {
          const stands = runStands(run);
          return (
            <li key={run.id}>
              <Link
                to="/runs/$runId"
                params={{ runId: run.id }}
                search={receipts ? { record: "receipt" } : {}}
                className="grid min-h-16 grid-cols-[16px_minmax(0,1fr)_auto_16px] items-center gap-x-3 px-4 py-3 text-label hover:bg-ctrl-highlight @[480px]:grid-cols-[16px_minmax(0,1fr)_136px_auto_16px]"
              >
                <span className="[&>svg]:size-4">
                  <Sign of={stands.mark} />
                </span>
                <div className="min-w-0 [overflow-wrap:anywhere]">
                  <p className="text-ink-primary font-medium line-clamp-2">
                    {run.request?.trim() || run.workflow}
                  </p>
                  <p className="text-caption text-ink-muted">
                    {destinationOf(run)} · {shortRunId(run.id)} ·{" "}
                    {formatStopReason(run.stop_reason) ?? stands.word}
                  </p>
                </div>
                {run.usage.meter ? (
                  <div className="order-1 col-start-2 col-span-3 mt-2 @[480px]:order-none @[480px]:col-start-3 @[480px]:col-span-1 @[480px]:mt-0">
                    <UsageMeter of={run.usage.meter} />
                  </div>
                ) : null}
                <span className="col-start-3 @[480px]:col-start-4">
                  {receipts ? (
                    <span className="sr-only">View receipt</span>
                  ) : stands.mark === "running" ? (
                    <span className="rounded-sm bg-tone-accent-bg px-2 py-1 text-caption font-medium text-tone-accent-fg">
                      {capital(stands.word)}
                    </span>
                  ) : null}
                </span>
                <ChevronRight className="size-4 shrink-0" />
              </Link>
            </li>
          );
        })}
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
    needs,
    count,
    requests,
    requestQuery,
    actionable,
    observing,
    paused,
    running,
    receipts,
  } = useInbox(workspaceReady, true);
  // What the total does not say by itself: that some failed, or that a limit stopped them.
  const beside = exceptionsOf(needs).filter(({ mark }) => mark !== "needs_you");
  const connection = useOptionalRealtimeConnectionState();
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
            <p role="status" className="mt-1 flex flex-wrap gap-x-5 text-label text-ink-muted">
              <span>
                {count
                  ? counted(count, "case needs your attention", "cases need your attention")
                  : "Nothing needs your action"}
                {beside.map((part) => (
                  <Fragment key={part.mark}>
                    {" · "}
                    <Part of={part} />
                  </Fragment>
                ))}
              </span>
              {/* None of the cases, so it has its words and no sign. */}
              {paused.length > 0 ? (
                <span>{counted(paused.length, "run", "runs")} stopped by a person</span>
              ) : null}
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
          {showGuide && <GettingStarted firstVisit={firstVisit} canRun={mayRun} />}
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
                  <CaseList title="Needs you" items={actionable} />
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
                  <CaseList title="Waiting for an operator" items={observing} readOnly />
                  <RunList title="In progress" runs={running} />
                  <RunList title="Stopped by a person" runs={paused} />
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
                          <small>Browse workflows and open Studio</small>
                        </span>
                        <ChevronRight />
                      </Link>
                      <Link className="inbox-row" to="/work" search={{ tab: "queue" }}>
                        <Boxes />
                        <span>
                          <strong>Delivery</strong>
                          <small>Work items, merge queue and initiatives</small>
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
    </main>
  );
}
