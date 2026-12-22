import { Link, useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  Archive,
  Check,
  CheckCircle2,
  Copy,
  Download,
  OctagonX,
  Play,
  RefreshCw,
  Send,
  Square,
} from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { RunTarget } from "../../components/RunTarget";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { formatRelativeAge, formatStopReason, formatTokens, shortRunId } from "../../lib/format";
import { runStatusTone } from "../../lib/ui-helpers";
import { hasMinimumRole } from "../../protocol/client";
import type { GraphNodeView } from "../../protocol/generated";
import {
  useMaintenanceState,
  useRun,
  useRunEvents,
  useRunMutations,
  useRunReceipt,
  useRunTopicSubscription,
  useRunVerify,
  useVoiceMessages,
  useWorkflowGraph,
  useWorkflows,
  useWorkspaceAccess,
} from "../../protocol/queries";

export type RunDetailTab = "map" | "logs" | "receipt" | "events";

const StartRunDialog = lazy(async () => ({
  default: (await import("../work/StartRunDialog")).StartRunDialog,
}));

function nodeStatusColor(status: string | null | undefined): string {
  switch (status) {
    case "done":
    case "finished":
      return "var(--s-tone-success-border)";
    case "running":
      return "var(--s-tone-info-border)";
    case "waiting":
      return "var(--s-tone-warning-border)";
    case "stopped":
    case "failed":
      return "var(--s-tone-danger-border)";
    default:
      return "var(--s-border-default)";
  }
}

export function RunDetailPage({ runId, tab }: { runId: string; tab: RunDetailTab }) {
  const navigate = useNavigate();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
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

  useRunTopicSubscription(workspaceReady ? runId : undefined, tab === "logs", run?.revision);

  const graphQuery = useWorkflowGraph(null, runId, workspaceReady);
  const eventsQuery = useRunEvents(runId, workspaceReady && tab === "events");
  const receiptQuery = useRunReceipt(runId, workspaceReady && tab === "receipt");
  const verifyQuery = useRunVerify(runId, workspaceReady && tab === "receipt");
  const voiceMessages = useVoiceMessages(runId);
  const mutations = useRunMutations();

  const access = useWorkspaceAccess(workspaceReady, { run });
  const canRun = access.canStart && hasMinimumRole(initQuery.data?.role, "runner");
  const [copiedId, setCopiedId] = useState(false);
  const [correcting, setCorrecting] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [closeOpen, setCloseOpen] = useState(false);
  const [autoTail, setAutoTail] = useState(true);
  const [steerText, setSteerText] = useState("");
  const logEndRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (tab === "logs" && autoTail && voiceMessages.length > 0) {
      logEndRef.current?.scrollIntoView({ block: "end" });
    }
  }, [tab, autoTail, voiceMessages]);

  const setTab = (next: RunDetailTab) => {
    void navigate({
      to: "/runs/$runId",
      params: { runId },
      search: { tab: next },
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
  const openDecision = (canApprove && pending.find((d) => d.can_resolve !== false)) || pending[0];
  const measured = run.sessions.flatMap((s) =>
    s.accounting ? [{ session: s, totals: s.accounting }] : [],
  );
  const live = measured.reduce((sum, s) => sum + s.totals.in_flight_weighted, 0);
  const roles = run.route.nodes
    .filter((node) => node.in_walk)
    .flatMap((node) => Object.values(node.review_roles ?? {}));
  const reserved = measured.reduce((sum, s) => sum + (s.totals.reserved_weighted ?? 0), 0);
  const remaining = Math.max(0, run.usage.cap - run.usage.weighted_tokens - live - reserved);
  const activeSession = run.sessions.find((s) => s.active);
  const stopReasonText = formatStopReason(run.stop_reason);

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0 space-y-1.5">
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to="/work"
              className="text-caption text-ink-muted hover:text-ink-primary hover:underline"
            >
              Work
            </Link>
            <span className="text-caption text-ink-muted">/</span>
            <TonePill tone={runStatusTone(run.status)}>
              {run.status === "waiting" ? "needs you" : run.status}
            </TonePill>
            <button
              type="button"
              onClick={() => {
                void navigator.clipboard?.writeText(run.id);
                setCopiedId(true);
                setTimeout(() => setCopiedId(false), 1500);
              }}
              title={`Copy full run ID: ${run.id}`}
              className="inline-flex items-center gap-1 rounded-xs bg-surface-subtle px-1.5 py-0.5 font-mono text-code text-ink-primary hover:bg-ctrl-highlight cursor-pointer"
            >
              <span>{shortRunId(run.id)}</span>
              {copiedId ? (
                <Check className="h-3 w-3 text-tone-success-fg" />
              ) : (
                <Copy className="h-3 w-3 text-ink-muted" />
              )}
            </button>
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
          </div>

          <h1 className="text-title1 text-ink-primary">
            {run.request?.trim() || `Run ${shortRunId(run.id)}`}
          </h1>

          <RunTarget target={run.target} branch={run.branch} project={run.project} />

          <div className="flex flex-wrap items-center gap-3 text-caption text-ink-muted tabular-nums">
            <span className="font-mono">ID: {run.id}</span>
            <span>·</span>
            <span>rev {run.revision}</span>
            <span>·</span>
            <span>{formatTokens(run.usage.weighted_tokens)} weighted tokens</span>
            <span>·</span>
            {live > 0 && <span>{formatTokens(live)} in progress</span>}
            {reserved > 0 && <span>{formatTokens(reserved)} reserved</span>}
            {measured.some(({ totals }) => totals.uncertain) && <span>Usage uncertain</span>}
            {run.usage.cap > 0 && <span>{formatTokens(remaining)} remaining</span>}
            <span>
              {run.tasks.filter((t) => t.status === "passed").length}/{run.tasks.length} tasks
            </span>
            {roles.length > 0 && (
              <span>
                {roles.filter(Boolean).length}/{roles.length} review reports on this candidate
              </span>
            )}
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {openDecision ? (
            <Link
              to="/runs/$runId/decisions/$decisionId"
              params={{ runId: run.id, decisionId: openDecision.id }}
              className="inline-flex items-center gap-1.5 rounded-sm bg-ctrl-primary-bg px-3 py-1.5 text-label font-medium text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
            >
              {pending.length > 1
                ? `Review ${pending.length} pending decisions`
                : "Open waiting decision"}
            </Link>
          ) : null}
          {canRun && (run.status === "running" || run.status === "waiting") ? (
            <Button
              variant="secondary"
              size="sm"
              disabled={mutations.stopRun.isPending}
              onClick={() => setStopping(true)}
            >
              <Square className="h-3.5 w-3.5" />
              Stop
            </Button>
          ) : null}
          {canRun && run.status === "stopped" ? (
            <Button size="sm" variant="secondary" onClick={() => setCorrecting(true)}>
              Prepare correction
            </Button>
          ) : null}
          {canRun && run.status === "stopped" ? (
            <Button
              variant="primary"
              size="sm"
              disabled={mutations.resumeRun.isPending}
              onClick={() => mutations.resumeRun.mutate({ run_id: run.id })}
            >
              <Play className="h-3.5 w-3.5" />
              Resume
            </Button>
          ) : null}
          {canRun &&
          (run.status === "running" || run.status === "waiting" || run.status === "stopped") ? (
            <>
              <Button
                variant="secondary"
                size="sm"
                disabled={mutations.syncRun.isPending}
                onClick={() => mutations.syncRun.mutate(run.id)}
              >
                <RefreshCw className="h-3.5 w-3.5" />
                Sync
              </Button>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => {
                  mutations.closeRun.reset();
                  setCloseOpen(true);
                }}
              >
                <Archive className="h-3.5 w-3.5 text-tone-danger-fg" />
                Close
              </Button>
            </>
          ) : null}
        </div>
      </div>

      {measured.length > 0 && (
        <details className="mt-4 rounded-md border border-line-subtle px-4 py-3">
          <summary className="cursor-pointer text-label text-ink-primary">
            Token usage by session
          </summary>
          <p className="mt-2 text-caption text-ink-muted">
            Completed turns include reasoning in output. A blank breakdown means the provider did
            not report it. Live usage appears separately.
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
                    <th key={label} className="px-2 py-1.5 font-medium first:text-left">
                      {label}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {measured.map(({ session: s, totals: a }) => (
                  <tr key={s.id} className="border-t border-line-subtle">
                    <th className="px-2 py-2 text-left font-medium" title={s.id}>
                      {a.task ?? a.review_role ?? s.node}
                      {a.reviewed_commit === run.head_commit && a.reviewed_commit
                        ? " · reviewed"
                        : ""}
                      {a.uncertain ? " · uncertain" : ""}
                    </th>
                    <td className="px-2">
                      {s.model}
                      {a.requested_effort ? ` · ${a.requested_effort}` : ""}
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

      {mutations.stopRun.isError && !stopping ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.stopRun.error} />
        </div>
      ) : null}
      {mutations.resumeRun.isError ? (
        <div className="mt-4">
          <ErrorBanner error={mutations.resumeRun.error} />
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

      {stopReasonText ? (
        <div className="mt-4 rounded-md border border-tone-danger-border bg-tone-danger-bg px-4 py-2.5 text-label text-tone-danger-fg">
          {stopReasonText}
        </div>
      ) : null}

      {run.corrects ? (
        <p className="px-4 py-3 text-label">
          Correction for{" "}
          <Link
            className="text-tone-accent-fg underline"
            to="/runs/$runId"
            params={{ runId: run.corrects }}
          >
            {shortRunId(run.corrects)}
          </Link>
        </p>
      ) : null}
      {run.failures?.length ? (
        <details
          open={run.status === "stopped" || pending.some((item) => item.kind === "failure")}
          className="px-4 py-3 text-label [overflow-wrap:anywhere]"
        >
          <summary className="cursor-pointer font-semibold">
            Failed attempts ({run.failures.length})
          </summary>
          <ol className="mt-2 space-y-2">
            {run.failures.map((failure) => (
              <li key={`${failure.node}:${failure.visit}:${failure.at}`}>
                {new Date(failure.at).toLocaleString()} · {failure.node} · Attempt {failure.visit} ·{" "}
                {failure.kind.replaceAll("_", " ")}
                {failure.exit_code != null ? ` · Exit ${failure.exit_code}` : ""}
              </li>
            ))}
          </ol>
          {run.status === "stopped" ? (
            <p className="mt-2 text-ink-muted">
              Resume keeps this run’s base. To test a new commit, prepare a correction.
            </p>
          ) : null}
        </details>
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

      {/* Tabs */}
      <div
        role="tablist"
        aria-label="Run views"
        className="mt-6 flex items-center gap-1 border-b border-border-subtle"
      >
        {(
          [
            ["map", "Route & Tasks"],
            ["logs", "Live Voice"],
            ["receipt", "Receipt"],
            ["events", "Event Log"],
          ] as const
        ).map(([key, label]) => (
          <button
            key={key}
            role="tab"
            type="button"
            aria-selected={tab === key}
            onClick={() => setTab(key)}
            className={`border-b-2 px-3.5 py-2 text-label font-medium transition-colors cursor-pointer ${
              tab === key
                ? "border-tone-accent-solid text-ink-primary"
                : "border-transparent text-ink-muted hover:text-ink-primary"
            }`}
          >
            {label}
          </button>
        ))}
      </div>

      <div className="mt-5">
        {tab === "map" ? (
          <div className="space-y-6">
            {graphQuery.isError ? (
              <ErrorBanner error={graphQuery.error} onRetry={() => void graphQuery.refetch()} />
            ) : graphQuery.data && graphQuery.data.nodes.length > 0 ? (
              <section className="rounded-md border border-border-subtle bg-surface-base p-4">
                <h2 className="text-label font-medium text-ink-muted">Workflow route</h2>
                <RunDagSvg
                  nodes={graphQuery.data.nodes.map((gn) => {
                    const live = run.route.nodes.find((rn) => rn.path === gn.id);
                    return live ? { ...gn, status: live.status } : gn;
                  })}
                  edges={graphQuery.data.edges}
                  onSelectNode={(node) => {
                    // On loop-back nodes, always pick the latest open decision round first,
                    // falling back to the latest resolved round for that node.
                    const dec =
                      run.decisions.findLast((d) => d.open && d.node === node.id) ??
                      run.decisions.findLast((d) => d.node === node.id);
                    if (dec) {
                      void navigate({
                        to: "/runs/$runId/decisions/$decisionId",
                        params: { runId: run.id, decisionId: dec.id },
                      });
                    }
                  }}
                />
              </section>
            ) : null}

            <section className="rounded-md border border-border-subtle bg-surface-base">
              <div className="border-b border-border-subtle px-4 py-2.5">
                <h2 className="text-label font-medium text-ink-primary">
                  Nodes ({run.route.nodes.length})
                </h2>
              </div>
              <ul className="divide-y divide-border-subtle">
                {run.route.nodes.map((node) => {
                  const matchingDec =
                    pending.findLast((d) => d.node === node.path) ??
                    run.decisions.findLast((d) => d.node === node.path);
                  return (
                    <li
                      key={node.path}
                      className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5"
                    >
                      <div className="flex items-center gap-2.5">
                        <span className="font-mono text-code text-ink-primary">{node.path}</span>
                        <TonePill
                          tone={
                            node.status === "done" || node.status === "finished"
                              ? "success"
                              : node.status === "waiting"
                                ? "warning"
                                : node.status === "running"
                                  ? "info"
                                  : node.status === "failed" || node.status === "stopped"
                                    ? "danger"
                                    : "neutral"
                          }
                        >
                          {node.excluded_reason ?? node.status}
                        </TonePill>
                        {node.visits > 0 ? (
                          <span className="text-caption text-ink-muted tabular-nums">
                            {node.visits} {node.visits === 1 ? "visit" : "visits"}
                          </span>
                        ) : null}
                      </div>
                      {matchingDec ? (
                        <Link
                          to="/runs/$runId/decisions/$decisionId"
                          params={{ runId: run.id, decisionId: matchingDec.id }}
                          className="text-label text-tone-accent-fg hover:underline"
                        >
                          {matchingDec.open ? "Open decision →" : "View decision →"}
                        </Link>
                      ) : null}
                    </li>
                  );
                })}
              </ul>
            </section>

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
          </div>
        ) : tab === "logs" ? (
          <div className="space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="text-label text-ink-muted">
                {activeSession
                  ? `Active session ${activeSession.id} on ${activeSession.node} (${activeSession.runner})`
                  : "No live session currently open."}
              </div>
              <label className="flex items-center gap-2 text-caption text-ink-body cursor-pointer">
                <input
                  type="checkbox"
                  checked={autoTail}
                  onChange={(e) => setAutoTail(e.target.checked)}
                  className="h-3.5 w-3.5 accent-ctrl-primary-bg"
                />
                <span>Auto-tail</span>
              </label>
            </div>

            <div className="h-[460px] overflow-y-auto rounded-md border border-border-subtle bg-surface-base p-3.5 font-mono text-code space-y-1.5">
              {voiceMessages.length === 0 ? (
                <p className="text-ink-muted">
                  Waiting for live voice stream frames on{" "}
                  <span className="text-ink-primary">run:{shortRunId(run.id)}/voice</span>…
                </p>
              ) : (
                voiceMessages.map((msg) => (
                  <div key={`${msg.session_id}:${msg.seq}`} className="flex items-start gap-2.5">
                    <span className="shrink-0 text-caption text-ink-muted tabular-nums">
                      #{msg.seq}
                    </span>
                    <span className="shrink-0 text-caption text-tone-info-fg">[{msg.kind}]</span>
                    <span className="min-w-0 whitespace-pre-wrap break-words text-ink-body">
                      {msg.text}
                    </span>
                  </div>
                ))
              )}
              <div ref={logEndRef} />
            </div>

            {canRun && activeSession ? (
              <form
                className="flex flex-wrap items-center gap-2"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (!steerText.trim()) return;
                  mutations.steerSession.mutate(
                    {
                      run_id: run.id,
                      session_id: activeSession.id,
                      message: steerText.trim(),
                    },
                    { onSuccess: () => setSteerText("") },
                  );
                }}
              >
                <input
                  type="text"
                  value={steerText}
                  onChange={(e) => setSteerText(e.target.value)}
                  placeholder="Send steering guidance to the active session…"
                  aria-label="Steer active session"
                  className="min-w-[220px] flex-1 rounded-sm border border-border-default bg-surface-base px-3 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
                />
                <Button
                  type="submit"
                  variant="primary"
                  size="sm"
                  disabled={!steerText.trim() || mutations.steerSession.isPending}
                >
                  <Send className="h-3.5 w-3.5" />
                  Send message
                </Button>
                <Button
                  variant="danger"
                  size="sm"
                  disabled={mutations.interruptSession.isPending}
                  onClick={() =>
                    mutations.interruptSession.mutate({
                      run_id: run.id,
                      session_id: activeSession.id,
                    })
                  }
                >
                  <OctagonX className="h-3.5 w-3.5" />
                  Interrupt
                </Button>
              </form>
            ) : null}
            {mutations.steerSession.isError ? (
              <ErrorBanner error={mutations.steerSession.error} />
            ) : null}
            {mutations.interruptSession.isError ? (
              <ErrorBanner error={mutations.interruptSession.error} />
            ) : null}
          </div>
        ) : tab === "receipt" ? (
          <div className="space-y-4">
            {receiptQuery.isLoading ? (
              <LoadingSkeleton rows={3} label="Loading receipt" />
            ) : receiptQuery.isError ? (
              <EmptyState
                title="No receipt yet"
                description="Receipts are written once a run completes delivery or verification."
              />
            ) : receiptQuery.data ? (
              <>
                {verifyQuery.isError ? (
                  <ErrorBanner
                    error={verifyQuery.error}
                    onRetry={() => void verifyQuery.refetch()}
                  />
                ) : null}
                <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border-subtle bg-surface-base p-4">
                  <div className="flex items-center gap-2.5">
                    <CheckCircle2
                      className={`h-5 w-5 ${verifyQuery.data?.ok ? "text-tone-success-fg" : "text-tone-warning-fg"}`}
                    />
                    <div>
                      <p className="text-label text-ink-primary">
                        {verifyQuery.data?.ok ? "Verified receipt" : "Receipt recorded"}
                      </p>
                      <p className="font-mono text-caption text-ink-muted">
                        log digest: {receiptQuery.data.log_digest}
                      </p>
                    </div>
                  </div>
                  <div className="flex items-center gap-2">
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => {
                        void navigator.clipboard?.writeText(
                          JSON.stringify(receiptQuery.data, null, 2),
                        );
                      }}
                    >
                      <Copy className="h-3.5 w-3.5" />
                      Copy JSON
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => {
                        const blob = new Blob([JSON.stringify(receiptQuery.data, null, 2)], {
                          type: "application/json",
                        });
                        const url = URL.createObjectURL(blob);
                        const a = document.createElement("a");
                        a.href = url;
                        a.download = `yunta-receipt-${shortRunId(run.id)}.json`;
                        a.click();
                        URL.revokeObjectURL(url);
                      }}
                    >
                      <Download className="h-3.5 w-3.5" />
                      Download
                    </Button>
                  </div>
                </div>

                <pre className="overflow-x-auto rounded-md border border-border-subtle bg-surface-base p-4 font-mono text-code text-ink-body">
                  {JSON.stringify(receiptQuery.data, null, 2)}
                </pre>
              </>
            ) : null}
          </div>
        ) : (
          <div className="space-y-2">
            {eventsQuery.isLoading ? (
              <LoadingSkeleton rows={4} label="Loading events" />
            ) : eventsQuery.isError ? (
              <ErrorBanner error={eventsQuery.error} />
            ) : (
              <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
                {(eventsQuery.data?.items ?? []).map((ev) => (
                  <li key={ev.seq} className="px-4 py-2.5">
                    <details>
                      <summary className="flex flex-wrap items-center justify-between gap-2 cursor-pointer list-none">
                        <div className="flex items-center gap-2.5">
                          <span className="font-mono text-caption text-ink-muted tabular-nums">
                            #{ev.seq}
                          </span>
                          <span className="font-mono text-code text-ink-primary">
                            {ev.body.kind}
                          </span>
                          <span className="text-caption text-ink-muted">
                            by {ev.actor.id} ({ev.actor.via})
                          </span>
                        </div>
                        <span className="text-caption text-ink-muted">
                          {formatRelativeAge(ev.at)}
                        </span>
                      </summary>
                      <pre className="mt-2 overflow-x-auto rounded-sm bg-surface-subtle p-2.5 font-mono text-caption text-ink-body">
                        {JSON.stringify(ev.body, null, 2)}
                      </pre>
                    </details>
                  </li>
                ))}
              </ul>
            )}
          </div>
        )}
      </div>

      {correcting ? (
        <Suspense fallback={<p role="status">Loading setup…</p>}>
          <StartRunDialog open correction={run} onOpenChange={setCorrecting} />
        </Suspense>
      ) : null}
      <ConfirmModal
        open={stopping}
        onOpenChange={setStopping}
        title="Stop this run?"
        description="This interrupts active work. Check the project and run before stopping."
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
        <p className="font-mono text-code text-ink-muted">{run.id}</p>
      </ConfirmModal>
    </main>
  );
}

function RunDagSvg({
  nodes,
  edges,
  onSelectNode,
}: {
  nodes: readonly GraphNodeView[];
  edges: ReadonlyArray<{ from: string; to: string; label?: string | null }>;
  onSelectNode: (node: GraphNodeView) => void;
}) {
  const colWidth = 176;
  const nodeWidth = 148;
  const nodeHeight = 50;
  const padding = 16;
  const width = Math.max(360, padding * 2 + nodes.length * colWidth);
  const height = nodeHeight + padding * 2 + 24;

  const pos = new Map<string, { x: number; y: number }>();
  nodes.forEach((n, idx) => {
    pos.set(n.id, { x: padding + idx * colWidth, y: padding + 12 });
  });

  return (
    <div className="mt-2 overflow-x-auto">
      <div className="relative" style={{ width, height }}>
        <svg
          width={width}
          height={height}
          viewBox={`0 0 ${width} ${height}`}
          aria-hidden="true"
          className="pointer-events-none block"
        >
          {edges.map((edge) => {
            const from = pos.get(edge.from);
            const to = pos.get(edge.to);
            if (!from || !to) return null;
            const x1 = from.x + nodeWidth;
            const y1 = from.y + nodeHeight / 2;
            const x2 = to.x;
            const y2 = to.y + nodeHeight / 2;
            const isBack = x2 <= x1;
            const path = isBack
              ? `M ${from.x + nodeWidth / 2} ${from.y + nodeHeight} C ${from.x + nodeWidth / 2} ${height - 4}, ${to.x + nodeWidth / 2} ${height - 4}, ${to.x + nodeWidth / 2} ${to.y + nodeHeight}`
              : `M ${x1} ${y1} C ${(x1 + x2) / 2} ${y1}, ${(x1 + x2) / 2} ${y2}, ${x2} ${y2}`;
            return (
              <path
                key={`${edge.from}->${edge.to}:${edge.label ?? ""}`}
                d={path}
                fill="none"
                stroke="var(--s-border-strong)"
                strokeWidth={1.5}
                strokeDasharray={isBack ? "4 3" : undefined}
              />
            );
          })}
        </svg>

        {nodes.map((node) => {
          const p = pos.get(node.id);
          if (!p) return null;
          return (
            <button
              key={node.id}
              type="button"
              onClick={() => onSelectNode(node)}
              style={{
                left: p.x,
                top: p.y,
                width: nodeWidth,
                height: nodeHeight,
                borderColor: nodeStatusColor(node.status),
              }}
              className="absolute flex flex-col justify-center rounded-md border-2 bg-surface-subtle px-2.5 text-left hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:outline-border-focus cursor-pointer"
            >
              <span className="truncate font-mono text-caption font-semibold text-ink-primary">
                {node.id}
              </span>
              <span className="truncate text-caption text-ink-muted">
                {node.status ?? node.kind}
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
