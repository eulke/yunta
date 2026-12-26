import { Link, useLocation, useNavigate } from "@tanstack/react-router";
import { AlertTriangle, ArrowLeft, ArrowRight } from "lucide-react";
import { useEffect, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { RouteRail } from "../../components/RouteRail";
import { RunAction, RunTabs, rowAction } from "../../components/RunAction";
import { RunTarget } from "../../components/RunTarget";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { Words } from "../../components/Words";
import { formatStopReason, formatTokens, shortRunId } from "../../lib/format";
import { runStatusTone } from "../../lib/ui-helpers";
import { hasMinimumRole } from "../../protocol/client";
import type { RunResumeParams } from "../../protocol/generated";
import {
  useMaintenanceState,
  useOptionalRealtimeConnectionState,
  usePolicyStatus,
  useRun,
  useRunEvents,
  useRunMutations,
  useRuns,
  useRunTopicSubscription,
  useWorkflowGraph,
  useWorkflows,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { formatDurationMs } from "../health/healthData";
import { baselineCents } from "../health/healthHistory";
import { ContinueWith } from "../models/ContinueWith";
import { ModelFigure } from "../models/ModelFigure";
import { modelWords } from "../models/model";
import { sameModelButton } from "../models/nextModel";
import { alone, figureOf } from "../models/relay";
import { RunActivity } from "./RunActivity";
import { RunConversation } from "./RunConversation";
import { CopyValue, RunReceipt } from "./RunReceipt";
import { RunTimeline } from "./RunTimeline";
import { focusStep, nextAgent, runDecision, runRail, statusOf } from "./runView";
import { useStartWarnings } from "./startWarnings";

export type RunDetailTab = "map" | "logs" | "receipt" | "events";

const tabs = [
  ["map", "Steps"],
  ["logs", "Live"],
  ["events", "Events"],
  ["receipt", "Receipt"],
] as const;
export function RunDetailPage({
  runId,
  tab: requested,
}: {
  runId: string;
  tab?: RunDetailTab | undefined;
}) {
  const navigate = useNavigate();
  const { runList: source, talk } = useLocation({ select: (l) => l.state });
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const policy = usePolicyStatus(workspaceReady);
  const showCost =
    policy.isSuccess &&
    policy.data?.policy?.metrics_allowed !== false &&
    !policy.data?.policy?.metrics_groups_deny?.includes("economics");
  const runQuery = useRun(runId, workspaceReady);
  const run = runQuery.data;
  const runProject = run?.project && run.project !== "default" ? run.project : null;
  const isSecondaryPackWorkflow = Boolean(run && runProject && run.workflow.includes("/"));
  const workflowsQuery = useWorkflows(
    workspaceReady && Boolean(run && !run.workflow.includes("/")),
    runProject,
  );
  const matchedWorkflow = workflowsQuery.data?.items?.find((w) => w.name === run?.workflow);
  const editorLinkTarget = (() => {
    if (!run || isSecondaryPackWorkflow) {
      return null;
    }
    if (run.workflow.includes("/")) {
      return { run: run.id };
    }
    if (matchedWorkflow) {
      if (matchedWorkflow.place.kind === "other_project") {
        return { run: run.id, place: `other:${matchedWorkflow.place.project}` };
      }
      if (matchedWorkflow.place.kind === "person") {
        return { run: run.id, place: "person" };
      }
      return { run: run.id, place: runProject ? `other:${runProject}` : "project" };
    }
    // On secondary projects, wait for the workflow summary so personal workflows are never forced into `other:<project>`.
    if (runProject) {
      return null;
    }
    return { run: run.id };
  })();

  // Who comes back to a place in a conversation comes back to it, whatever the run does by now.
  const [initial, setInitial] = useState<RunDetailTab | undefined>(talk && "logs");
  const [eventStep, setEventStep] = useState<string>();
  const hasDecision = run?.decisions.some((d) => d.open);
  const hasAgent =
    run?.status === "running" &&
    (run.sessions.some((s) => s.active && !s.parked) || nextAgent(run) !== undefined);
  const landing = hasAgent && !hasDecision ? "logs" : "map";
  const tab = requested ?? initial ?? landing;
  useEffect(() => {
    if (run && !initial) setInitial(landing);
  }, [run, initial, landing]);
  const connected = useOptionalRealtimeConnectionState() === "connected";
  const [resuming, setResuming] = useState(false);
  useRunTopicSubscription(workspaceReady ? runId : undefined, tab === "logs", run?.revision);
  const graphQuery = useWorkflowGraph(null, runId, workspaceReady && tab === "map");
  const eventsQuery = useRunEvents(runId, workspaceReady && (tab === "map" || tab === "events"));
  const events = eventsQuery.data?.items ?? [];
  const corrections = useRuns(
    true,
    workspaceReady && run?.status === "stopped",
    run?.target?.project_id ?? run?.project,
    run?.target?.workspace,
  );
  const mutations = useRunMutations();
  const startWarnings = useStartWarnings(runId);

  const access = useWorkspaceAccess(workspaceReady, { run });
  const canRun = access.canStart && hasMinimumRole(initQuery.data?.role, "runner");

  const [stopping, setStopping] = useState(false);
  const [closeOpen, setCloseOpen] = useState(false);
  const setTab = (next: RunDetailTab, step?: string) => {
    setEventStep(step);
    void navigate({
      to: "/runs/$runId",
      params: { runId },
      search: { tab: next },
      state: (state) => state,
      replace: true,
    });
  };

  if (maintenanceReason) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8 md:px-9">
        <MaintenanceNotice reason={maintenanceReason} />
      </main>
    );
  }

  if (!workspaceReady || runQuery.isLoading) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8 md:px-9">
        <LoadingSkeleton rows={4} label="Loading run" />
      </main>
    );
  }

  if (runQuery.isError || !run) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8 md:px-9">
        <ErrorBanner error={runQuery.error} onRetry={() => void runQuery.refetch()} />
      </main>
    );
  }

  const pending = run.decisions.filter((d) => d.open);
  const canApprove =
    access.canApproveActiveProject && hasMinimumRole(initQuery.data?.role, "approver");
  const openDecision = runDecision(run, canApprove);
  const current = focusStep(run, openDecision);
  const target = run.target?.project_id ?? run.project ?? "default";
  const failure = run.failures?.findLast((f) => f.node === current);
  const outcome = run.delivery.at(-1);
  const final = run.status === "finished" || run.status === "closed";
  const related = corrections.data?.items?.filter((r) => r.corrects === run.id) ?? [];
  const started = events.find((e) => e.body.kind === "run_created");
  const finished = events.find(
    (e) => e.body.kind === "run_finished" || e.body.kind === "run_closed",
  );
  const resolution = run.decisions.findLast(
    (d) => !d.open && d.kind === "failure",
  )?.resolved_option;
  const measured = run.sessions.flatMap((session) => {
    const totals = session.accounting;
    if (!totals) return [];
    return [{ session, totals, label: totals.task ?? totals.review_role ?? session.node }];
  });
  const live = measured.reduce((sum, s) => sum + s.totals.in_flight_weighted, 0);
  const roles = run.route.nodes
    .filter((node) => node.in_walk)
    .flatMap((node) => Object.values(node.review_roles ?? {}));
  const reserved = measured.reduce((sum, s) => sum + (s.totals.reserved_weighted ?? 0), 0);
  const remaining = Math.max(0, run.usage.cap - run.usage.weighted_tokens - live - reserved);
  const stopReasonText = formatStopReason(run.stop_reason);
  const stoppedOn = run.stopped_on;
  const withTheSameModel = sameModelButton(run);
  const resumed =
    mutations.resumeRun.data?.run.id === run.id ? mutations.resumeRun.data : undefined;
  const warnings = [...new Set([...startWarnings, ...(resumed?.warnings ?? [])])];
  const goOn = (model: Pick<RunResumeParams, "model"> = {}) =>
    mutations.resumeRun.mutate({ run_id: run.id, ...model });
  const prepareCorrection = () => void navigate({ to: "/new", search: { corrects: run.id } });
  return (
    <main className="mx-auto flex w-full min-w-0 max-w-5xl flex-1 flex-col px-4 py-4 md:px-9 md:py-7 text-ink-primary [overflow-wrap:anywhere]">
      <div className="flex items-center gap-x-2 flex-wrap text-label text-ink-muted">
        <Link
          className={rowAction}
          to="/work"
          search={source?.filters ?? {}}
          state={{ returnRow: source?.id }}
        >
          <ArrowLeft className="size-4" />
          Runs
        </Link>
        <span>/</span>
        <CopyValue value={run.id} label={shortRunId(run.id)} />
        <TonePill tone={runStatusTone(run.status)}>
          {run.status === "waiting" ? statusOf(run, openDecision, canApprove) : run.status}
        </TonePill>
      </div>
      <div className="mt-2 flex items-start justify-between flex-wrap gap-3">
        <div className="min-w-0 flex-1 basis-80">
          <h1 className="text-[1.4rem] md:text-[1.65rem] leading-tight font-semibold tracking-tight">
            {run.request?.trim() || run.workflow}
          </h1>
          <div className="mt-2 flex items-center flex-wrap gap-x-2 text-label text-ink-muted">
            <span>
              {run.target?.workspace ? (
                <>
                  <span>{run.target.workspace}</span> /{" "}
                </>
              ) : null}
              <span>{target}</span>
            </span>{" "}
            ·
            {editorLinkTarget ? (
              <Link
                to="/editor/$workflow"
                params={{ workflow: run.workflow }}
                search={editorLinkTarget}
                className="text-label text-ink-body hover:text-tone-accent-fg hover:underline"
              >
                {run.workflow}
              </Link>
            ) : (
              <span
                className="text-label text-ink-muted"
                title={
                  isSecondaryPackWorkflow
                    ? "Pack-provided workflows can only be opened in Studio from the default project."
                    : workflowsQuery.isFetched
                      ? "Workflow source is not available in this project."
                      : "Resolving workflow location…"
                }
              >
                {run.workflow}
              </span>
            )}
            <span>
              · {run.branch ?? "Base"}{" "}
              <span className="font-mono">{run.base_sha.slice(0, 10)}</span>
            </span>
          </div>
        </div>
        {openDecision ? (
          <RunAction
            run={run}
            decision={openDecision}
            canApprove={canApprove}
            primary
            actorId={initQuery.data?.actor_id}
          />
        ) : null}
      </div>
      <div className="mt-4">
        <RouteRail stops={runRail(run)} />
      </div>
      {openDecision || run.status === "stopped" ? (
        <section className="mt-4 rounded-lg bg-surface-subtle px-4 py-3 space-y-2">
          <h2 className="font-semibold text-body">
            {current}
            {current ? " · " : ""}
            {failure
              ? `Attempt ${failure.visit} failed${failure.exit_code != null ? ` · Exit ${failure.exit_code}` : ""}`
              : run.status === "stopped"
                ? "Stopped"
                : statusOf(run, openDecision, canApprove)}
          </h2>
          {stopReasonText ? (
            <p className="text-tone-danger-fg text-label">{stopReasonText}</p>
          ) : null}
          {openDecision?.kind === "failure" && (
            <p className="text-label">
              Review the failed step and its attempts before choosing how to recover.
            </p>
          )}
          {openDecision && (!canApprove || openDecision.can_resolve === false) ? (
            <p className="text-label">
              An authorized approver must decide. You can inspect the evidence.
            </p>
          ) : null}
          {failure ? (
            <details className="text-label">
              <summary className="cursor-pointer text-tone-accent-fg py-2">How to recover</summary>
              <p>
                Check {failure.node} in {run.workflow} at commit {run.base_sha}. Retry runs the same
                step on this commit. For a code change, stop, commit your fix and prepare a
                correction.
              </p>
              <p className="mt-2">Practice locally without a provider in a separate project.</p>
              <code>yunta practice --failure</code>
              <CopyValue value="yunta practice --failure" label="Copy practice command" />
            </details>
          ) : null}
          {pending.length > 1 ? (
            <p className="text-label">
              {pending.length} pending decisions · Open each step below to review.
            </p>
          ) : null}
          {run.status === "stopped" && (
            <>
              <p className="text-body">
                {resolution === "retry"
                  ? "Retry recorded. No new attempt starts until you resume. "
                  : ""}
                {stoppedOn?.model
                  ? `The ${stoppedOn.step} step was using ${stoppedOn.model.name}. `
                  : ""}
                {stoppedOn
                  ? `${withTheSameModel}, or go on with another model. Both keep this run’s base.`
                  : "Resume keeps this run’s base."}{" "}
                To test a new commit, prepare a correction.
              </p>
              {canRun && stoppedOn && !connected ? (
                <p role="status" className="text-label">
                  Reconnect before going on.
                </p>
              ) : null}
              {canRun && stoppedOn ? (
                <ContinueWith
                  stoppedOn={stoppedOn}
                  disabled={!connected || mutations.resumeRun.isPending}
                  onContinue={({ pick }) => goOn(pick ? { model: pick } : {})}
                >
                  <Button
                    disabled={!connected || mutations.resumeRun.isPending}
                    onClick={() => goOn()}
                  >
                    {withTheSameModel}
                  </Button>
                  <Button variant="ghost" onClick={prepareCorrection}>
                    Prepare correction
                  </Button>
                </ContinueWith>
              ) : canRun ? (
                <div className="flex flex-wrap gap-2">
                  <Button variant={failure ? "primary" : "secondary"} onClick={prepareCorrection}>
                    Prepare correction
                  </Button>
                  <Button
                    variant={failure ? "secondary" : "primary"}
                    onClick={() => setResuming(true)}
                  >
                    Resume
                  </Button>
                </div>
              ) : null}
            </>
          )}
        </section>
      ) : null}
      {final ? (
        <section className="py-3 space-y-1">
          <h2 className="font-semibold text-title2">
            {run.outcome === "delivered"
              ? "Delivered"
              : run.outcome === "no_changes"
                ? "Finished without changes"
                : run.status === "closed"
                  ? "Closed"
                  : "Finished"}
          </h2>
          <p className="text-label">
            Commit {outcome?.commit || run.head_commit}
            {outcome
              ? ` · ${outcome.passed_checks} checks passed · ${outcome.failed_checks} failed`
              : ""}
          </p>
          {run.receipt ? (
            <button className={rowAction} type="button" onClick={() => setTab("receipt")}>
              View receipt <ArrowRight className="size-4" />
            </button>
          ) : (
            <p className="text-label">No receipt recorded for this run.</p>
          )}
        </section>
      ) : null}
      {run.corrects ? (
        <p className="text-label">
          Correction for{" "}
          <Link className={rowAction} to="/runs/$runId" params={{ runId: run.corrects }}>
            {shortRunId(run.corrects)}
          </Link>
        </p>
      ) : null}
      {related.map((item) => (
        <Link className={rowAction} key={item.id} to="/runs/$runId" params={{ runId: item.id }}>
          Correction {shortRunId(item.id)} · {item.outcome ?? item.status}{" "}
          <ArrowRight className="size-4" />
        </Link>
      ))}
      {run.status === "stopped" && corrections.isError ? (
        <ErrorBanner error={corrections.error} onRetry={() => void corrections.refetch()} />
      ) : null}
      <div className="flex items-center gap-x-3 justify-between flex-wrap my-1">
        <details className="group min-w-0 open:basis-full">
          <summary className="text-label text-ink-muted cursor-pointer py-2.5">
            Repository and permissions
          </summary>
          <p className="text-label text-ink-body mb-1">
            {canRun ? "You can control this run." : "Read-only run controls."}{" "}
            {canApprove && openDecision?.can_resolve !== false
              ? "You can review eligible decisions."
              : "An authorized approver signs decisions."}
          </p>
          {run.target ? (
            <RunTarget target={run.target} branch={run.branch} project={run.project} compact />
          ) : (
            <p className="text-caption text-ink-muted">
              {target} · {run.workflow} · Base {run.base_sha}
            </p>
          )}
        </details>
        {!final && canRun ? (
          <div className="flex items-center gap-x-2 flex-wrap">
            {run.pull_request ? (
              <Button
                variant="ghost"
                disabled={mutations.syncRun.isPending}
                onClick={() => mutations.syncRun.mutate(run.id)}
              >
                Refresh PR status
              </Button>
            ) : null}
            {run.status !== "stopped" ? (
              <Button variant="ghost" onClick={() => setStopping(true)}>
                Stop
              </Button>
            ) : null}
            <Button
              variant="ghost"
              onClick={() => {
                mutations.closeRun.reset();
                setCloseOpen(true);
              }}
            >
              Close
            </Button>
          </div>
        ) : null}
      </div>
      {mutations.stopRun.isError && !stopping ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.stopRun.error} />
        </div>
      ) : null}
      {!resuming && mutations.resumeRun.isError ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.resumeRun.error} />
        </div>
      ) : null}
      {resumed?.picked || warnings.length > 0 ? (
        <div role="status" className="mt-4 mb-2 grid gap-1 text-label">
          {resumed?.picked && run.status !== "stopped" ? (
            <p className="text-tone-success-fg">Goes on with {modelWords(resumed.picked)}</p>
          ) : null}
          {warnings.map((warning) => (
            <p key={warning} className="text-tone-warning-fg">
              <Words of={warning} />
            </p>
          ))}
        </div>
      ) : null}
      {mutations.syncRun.isError ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.syncRun.error} />
        </div>
      ) : null}
      {!closeOpen && mutations.closeRun.isError ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.closeRun.error} />
        </div>
      ) : null}

      {run.worker_recovery ? (
        <div className="mt-4 flex items-center gap-2.5 rounded-md border border-tone-warning-border bg-tone-warning-bg px-4 py-2.5 text-label text-tone-warning-fg">
          <AlertTriangle className="h-4 w-4 shrink-0" />
          <span>
            Worker <span className="font-mono">{run.worker_recovery.lost_worker}</span> disconnected
            {run.worker_recovery.resumed_worker && run.worker_recovery.resumed_worker !== "pending"
              ? ` — recovered cleanly on ${run.worker_recovery.resumed_worker} from checkpoint ${run.worker_recovery.checkpoint_digest.slice(0, 12)}.`
              : ` — checkpoint ${run.worker_recovery.checkpoint_digest.slice(0, 12)} ready for resume.`}
          </span>
        </div>
      ) : null}

      <RunTabs name="Run views" tabs={tabs} active={tab} select={(key) => setTab(key)} />
      <div
        role="tabpanel"
        id="run-panel"
        aria-labelledby={`run-tab-${tab}`}
        className="flex min-w-0 flex-1 flex-col pt-4"
      >
        <div hidden={tab !== "logs"} className="flex flex-1 flex-col">
          <RunConversation
            run={run}
            connected={connected}
            canRun={canRun}
            shown={tab === "logs"}
            showEvents={() => setTab("events")}
          />
        </div>
        {tab === "map" ? (
          <div className="space-y-4">
            {graphQuery.isError ? (
              <ErrorBanner error={graphQuery.error} onRetry={() => void graphQuery.refetch()} />
            ) : null}
            <RunTimeline
              run={run}
              current={current}
              events={events}
              graph={graphQuery.data}
              showEvents={(step) => setTab("events", step)}
            />
            {run.tasks.length > 0 ? (
              <section className="rounded-md border border-border-subtle bg-surface-base">
                <div className="border-b border-border-subtle px-4 py-2.5">
                  <h2 className="text-label font-medium text-ink-primary">
                    Tasks ({run.tasks.length})
                  </h2>
                </div>
                <ul className="divide-y divide-border-subtle">
                  {run.tasks.map((task) => (
                    <li
                      key={task.id}
                      className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5"
                    >
                      <div className="flex items-center gap-2.5 min-w-0">
                        <span className="font-mono text-code text-ink-primary">{task.id}</span>
                        <span className="truncate text-body text-ink-body">{task.title}</span>
                      </div>
                      <TonePill
                        tone={
                          task.status === "passed"
                            ? "success"
                            : task.status === "failed"
                              ? "danger"
                              : task.status === "running"
                                ? "info"
                                : "neutral"
                        }
                      >
                        {task.status}
                      </TonePill>
                    </li>
                  ))}
                </ul>
              </section>
            ) : null}
            {run.failures?.length ? (
              <details>
                <summary className="text-body font-medium cursor-pointer py-2">
                  Failed attempts ({run.failures.length})
                </summary>
                {run.failures.map((f) => (
                  <p className="text-label" key={`${f.node}:${f.visit}:${f.at}`}>
                    {new Date(f.at).toLocaleString()} · {f.node} · Attempt {f.visit} ·{" "}
                    {f.kind.replaceAll("_", " ")}
                    {f.exit_code != null ? ` · Exit ${f.exit_code}` : ""}
                  </p>
                ))}
              </details>
            ) : null}
            <section className="space-y-2 border-t border-border-subtle pt-4">
              <h2 className="font-semibold">Time and usage</h2>
              <p className="text-label">
                {started && finished
                  ? `${formatDurationMs(finished.at - started.at)} · `
                  : started
                    ? `Started ${new Date(started.at).toLocaleString()} · `
                    : ""}
                {!showCost
                  ? "Cost estimate unavailable"
                  : run.usage.weighted_tokens > 0
                    ? `Estimated $${(baselineCents(run.usage.weighted_tokens) / 100).toFixed(4)} at $3 per million weighted tokens`
                    : "No weighted usage reported"}
              </p>
              <Link to="/health" className="text-tone-accent-fg underline text-label">
                Compare in Health
              </Link>
              <div className="flex flex-wrap items-center gap-3 text-caption text-ink-muted tabular-nums">
                <span>rev {run.revision}</span>

                <span>{formatTokens(run.usage.weighted_tokens)} weighted tokens</span>

                {live > 0 && <span>{formatTokens(live)} in progress</span>}
                {reserved > 0 && <span>{formatTokens(reserved)} reserved</span>}
                {measured.some(({ totals }) => totals.uncertain) && <span>Usage uncertain</span>}
                {run.usage.cap > 0 && <span>{formatTokens(remaining)} remaining</span>}
                {run.tasks.length > 0 && (
                  <span>
                    {run.tasks.filter((t) => t.status === "passed").length}/{run.tasks.length} tasks
                  </span>
                )}
                {roles.length > 0 && (
                  <span>
                    {roles.filter(Boolean).length}/{roles.length} review reports on this candidate
                  </span>
                )}
              </div>{" "}
              {measured.length > 0 && (
                <details className="mt-4 rounded-md border border-line-subtle px-4 py-3">
                  <summary className="cursor-pointer text-label text-ink-primary">
                    Token usage by session
                  </summary>
                  <p className="mt-2 text-caption text-ink-muted">
                    Completed turns include reasoning in output. A blank breakdown means the
                    provider did not report it. Live usage appears separately.
                  </p>
                  <div className="mt-3 overflow-x-auto">
                    <table className="w-full whitespace-nowrap text-right text-caption tabular-nums">
                      <thead className="text-ink-muted">
                        <tr>
                          {[
                            "Task or node",
                            "Model",
                            "Visit",
                            "Turns",
                            "Repairs",
                            "Weighted",
                            "Live",
                            "Reserved",
                            "New input",
                            "Cache read",
                            "Cache write",
                            "Output",
                            "Reasoning",
                            "Prompt bytes",
                            "Tools / errors",
                          ].map((label) => (
                            <th
                              key={label}
                              className="px-2 py-1.5 font-medium nth-[-n+2]:text-left"
                            >
                              {label}
                            </th>
                          ))}
                        </tr>
                      </thead>
                      <tbody>
                        {measured.map(({ session: s, totals: a, label }) => (
                          <tr key={s.id} className="border-t border-line-subtle">
                            <th className="px-2 py-2 text-left font-medium" title={s.id}>
                              {label}
                              {a.reviewed_commit === run.head_commit && a.reviewed_commit
                                ? " · reviewed"
                                : ""}
                              {a.uncertain ? " · uncertain" : ""}
                            </th>
                            <td className="px-2 text-left whitespace-nowrap">
                              <ModelFigure of={figureOf(alone(s))} />
                            </td>
                            {Object.entries({
                              visit: s.visit,
                              turns: a.turns,
                              repairs: a.repair_turns,
                              weighted: a.tokens.weighted_tokens,
                              live: a.in_flight_weighted,
                              reserved: a.reserved_weighted,
                              input: a.tokens.uncached_input,
                              read: a.tokens.cache_read,
                              write: a.tokens.cache_write,
                              output: a.tokens.output,
                              reasoning: a.reasoning,
                              bytes: a.prompt_bytes,
                            }).map(([key, n]) => (
                              <td
                                key={key}
                                title={
                                  key === "bytes"
                                    ? Object.entries(a.prompt_parts ?? {})
                                        .map(([part, n]) => `${part} ${n} bytes`)
                                        .join(", ")
                                    : undefined
                                }
                                className="px-2"
                              >
                                {n?.toLocaleString() ?? "—"}
                              </td>
                            ))}
                            <td className="px-2">
                              {a.tool_calls} / {a.tool_errors}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </details>
              )}
            </section>
          </div>
        ) : tab === "receipt" ? (
          <RunReceipt run={run} />
        ) : tab === "events" ? (
          eventsQuery.isLoading ? (
            <LoadingSkeleton rows={4} label="Loading events" />
          ) : eventsQuery.isError ? (
            <ErrorBanner error={eventsQuery.error} onRetry={() => void eventsQuery.refetch()} />
          ) : (
            <RunActivity events={events} run={run} initial={eventStep} />
          )
        ) : null}
      </div>
      <ConfirmModal
        open={resuming}
        onOpenChange={setResuming}
        title="Resume on this commit?"
        description="This continues the same run and can spend more tokens. A correction uses a new run on the latest commit."
        confirmLabel="Resume run"
        busy={mutations.resumeRun.isPending}
        disabled={!canRun || !connected || run.status !== "stopped"}
        revisionKey={run.revision}
        onConfirm={() =>
          mutations.resumeRun.mutate({ run_id: run.id }, { onSuccess: () => setResuming(false) })
        }
      >
        <p className="break-words">
          {target} · {run.workflow} · {run.base_sha} · revision {run.revision}
        </p>
        {!connected ? <p role="status">Reconnect before resuming.</p> : null}
        {mutations.resumeRun.isError ? <ErrorBanner error={mutations.resumeRun.error} /> : null}
      </ConfirmModal>
      <ConfirmModal
        open={stopping}
        onOpenChange={setStopping}
        title="Stop this run?"
        description="This interrupts active work. Any open decision stays pending."
        confirmLabel="Stop run"
        confirmTone="danger"
        busy={mutations.stopRun.isPending}
        disabled={!canRun || (run.status !== "running" && run.status !== "waiting")}
        revisionKey={run.revision}
        onConfirm={() =>
          mutations.stopRun.mutate({ run_id: run.id }, { onSuccess: () => setStopping(false) })
        }
      >
        <p className="text-body">
          {run.project} · {run.workflow} · {shortRunId(run.id)}
        </p>
        {mutations.stopRun.isError ? <ErrorBanner error={mutations.stopRun.error} /> : null}
      </ConfirmModal>
      <ConfirmModal
        open={closeOpen}
        onOpenChange={(open) => {
          setCloseOpen(open);
          if (!open) mutations.closeRun.reset();
        }}
        title={`Close run ${shortRunId(run.id)}`}
        description="Terminates live sessions and removes the run worktree and exclusively owned local branch."
        confirmLabel="Close run"
        confirmTone="danger"
        busy={mutations.closeRun.isPending}
        revisionKey={run.revision}
        onConfirm={() => {
          mutations.closeRun.mutate({ run_id: run.id }, { onSuccess: () => setCloseOpen(false) });
        }}
      >
        {mutations.closeRun.isError ? <ErrorBanner error={mutations.closeRun.error} /> : null}
        <p className="text-label [overflow-wrap:anywhere]">
          {target} · {run.workflow} · {run.branch ?? "No branch"} · revision {run.revision} ·{" "}
          {run.id}
        </p>
        <p>The recorded history stays available.</p>
      </ConfirmModal>
    </main>
  );
}
