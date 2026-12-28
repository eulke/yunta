import { Link, useLocation, useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  Archive,
  ArrowRight,
  ArrowUpRight,
  MoreHorizontal,
  Play,
  Plus,
  RefreshCw,
  Search,
  ShieldAlert,
  Square,
  Trash2,
  Zap,
} from "lucide-react";
import { ContextMenu, DropdownMenu } from "radix-ui";
import { useEffect, useMemo, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { Sign } from "../../components/count/Sign";
import { Filled, Part } from "../../components/count/Total";
import { Visits } from "../../components/count/Visits";
import { deliveryTabs } from "../../components/Navigation";
import { RunAction, RunTabs, rowAction } from "../../components/RunAction";
import { RunTarget } from "../../components/RunTarget";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { UsageMeter } from "../../components/UsageMeter";
import { Button } from "../../components/ui";
import { breakdownOf, failedOf, TASKS, totalOf } from "../../lib/breakdown";
import {
  decodeUlidTimestampMs,
  formatBytes,
  formatRelativeAge,
  formatStopReason,
  shortRunId,
} from "../../lib/format";
import { answererOf, markWord, wordOf } from "../../lib/marks";
import { useActiveProject } from "../../lib/project";
import { counted, grouped } from "../../lib/words";
import { hasMinimumRole } from "../../protocol/client";
import type { RunPruneResult, RunView } from "../../protocol/generated";
import {
  useMaintenanceState,
  useOptionalRealtimeConnectionState,
  usePolicyStatus,
  useRunMutations,
  useRuns,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { capital } from "../models/words";
import { tasksOf } from "../runs/recordWords";
import {
  checksFailed,
  focusStep,
  groupedRuns,
  limitReached,
  namedDecision,
  type RunGroup,
  reviewLabel,
  runGroup,
  runGroupSays,
  runStands,
} from "../runs/runView";
import { InitiativesTab } from "./InitiativesTab";
import { MergeQueueTab } from "./MergeQueueTab";
import { RaiseLimitDialog } from "./RaiseLimitDialog";
import { WorkItems } from "./WorkItems";

export type WorkTab = "runs" | (typeof deliveryTabs)[number][0];
export type RunStatusFilter = "active" | "waiting" | "running" | "stopped" | "finished" | "all";

/** The groups of the runs that wait for a person. */
const WAITING: readonly RunGroup[] = ["needs_you", "waiting_for_approver"];

export interface WorkSearchParams {
  tab?: WorkTab;
  status?: RunStatusFilter;
  workflow?: string;
  initiative?: string;
  q?: string;
}

declare module "@tanstack/react-router" {
  interface HistoryState {
    runList?: { filters: WorkSearchParams; id: string };
    returnRow?: string | undefined;
  }
}
export function WorkPage({ search }: { search: WorkSearchParams }) {
  const navigate = useNavigate();
  const tab: WorkTab = search.tab ?? "runs";
  const statusFilter: RunStatusFilter = search.status ?? "all";
  const returnRow = useLocation({ select: (l) => l.state.returnRow });
  const restored = useRef(false);
  const queryText = search.q ?? "";
  const workflowFilter = search.workflow ?? "";

  const { activeProject, activeWorkspace } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const policyQuery = usePolicyStatus(workspaceReady);
  const runsQuery = useRuns(
    statusFilter === "all" || statusFilter === "finished",
    workspaceReady,
    activeProject,
    activeWorkspace,
  );
  const mutations = useRunMutations();
  const connected = useOptionalRealtimeConnectionState() === "connected";

  const access = useWorkspaceAccess(workspaceReady);
  const runner = hasMinimumRole(initQuery.data?.role, "runner");
  const canRun = runner && access.canStart;
  const canApprove =
    hasMinimumRole(initQuery.data?.role, "approver") && access.canApproveActiveProject;
  const canAdmin = hasMinimumRole(initQuery.data?.role, "admin");
  const immutableRetention = policyQuery.data?.policy.immutable_run_retention ?? false;

  const [pendingAction, setPendingAction] = useState<{
    run: RunView;
    action: "stop" | "resume";
  } | null>(null);
  const [closeTarget, setCloseTarget] = useState<RunView | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<RunView | null>(null);
  /** A run that stopped is not closed, so the daemon asks to be told twice. */
  const forced = deleteTarget?.status === "stopped";
  const [grantTarget, setGrantTarget] = useState<RunView | null>(null);

  // Clean up prune modal (2-step preview via run.prune { dry_run: true }).
  const [pruneOpen, setPruneOpen] = useState(false);
  const [pruneIncludeFinished, setPruneIncludeFinished] = useState(false);
  const [prunePreview, setPrunePreview] = useState<RunPruneResult | null>(null);
  const prunePreviewSeqRef = useRef(0);

  const updateSearch = (patch: Partial<WorkSearchParams>) => {
    void navigate({
      to: "/work",
      search: {
        ...search,
        ...patch,
      },
      replace: true,
    });
  };

  const rawRuns = runsQuery.data?.items ?? [];
  useEffect(() => {
    if (!returnRow || restored.current || !rawRuns.length) return;
    const row = document.getElementById(`run-${returnRow}`);
    if (row) {
      restored.current = true;
      row.focus({ preventScroll: true });
      row.scrollIntoView?.({ block: "center" });
    }
  }, [rawRuns, returnRow]);
  const filteredRuns = useMemo(() => {
    const q = queryText.trim().toLowerCase();
    return rawRuns
      .filter((run) => {
        if (statusFilter === "active" && (run.status === "closed" || run.status === "finished"))
          return false;
        if (statusFilter === "running" && run.status !== "running") return false;
        if (statusFilter === "finished" && run.status !== "finished" && run.status !== "closed")
          return false;
        if (statusFilter === "waiting" && !WAITING.includes(runGroup(run))) return false;
        if (statusFilter === "stopped" && run.status !== "stopped") return false;
        if (workflowFilter && run.workflow !== workflowFilter) return false;
        if (q) {
          const hay =
            `${run.id} ${shortRunId(run.id)} ${run.workflow} ${run.target?.project_id ?? run.project ?? ""} ${run.target?.repository ?? ""} ${run.target?.workspace ?? ""} ${run.target?.work_item ?? ""} ${run.request ?? ""} ${run.branch ?? ""} ${run.base_sha} ${run.route.nodes.map((n) => n.path).join(" ")} ${run.failures?.map((f) => f.node).join(" ") ?? ""}`.toLowerCase();
          if (!hay.includes(q)) return false;
        }
        return true;
      })
      .sort((a, b) => b.id.localeCompare(a.id));
  }, [rawRuns, statusFilter, workflowFilter, queryText]);

  const groups = useMemo(() => groupedRuns(filteredRuns), [filteredRuns]);
  const workflowsPresent = useMemo(
    () => Array.from(new Set(rawRuns.map((r) => r.workflow))).sort(),
    [rawRuns],
  );

  const openPruneDialog = (includeFinished: boolean) => {
    const seq = ++prunePreviewSeqRef.current;
    setPruneIncludeFinished(includeFinished);
    setPrunePreview(null);
    setPruneOpen(true);
    mutations.pruneRuns.mutate(
      { dry_run: true, include_finished: includeFinished },
      {
        onSuccess: (res) => {
          if (prunePreviewSeqRef.current === seq) {
            setPrunePreview(res);
          }
        },
      },
    );
  };

  const actionBlocker = (target: RunView | null) => {
    if (!target) return undefined;
    if (!connected || runsQuery.isPaused)
      return "Reconnect to review the current run before confirming.";
    if (runsQuery.isError) return "Could not check the run. Close this dialog and retry.";
    if (!workspaceReady || runsQuery.isFetching) return "Checking the current run…";
    if (!rawRuns.some((item) => item.id === target.id && item.revision === target.revision)) {
      return "This run changed. Close and review it again.";
    }
    return undefined;
  };
  const stopOrResumeBlocker = actionBlocker(pendingAction?.run ?? null);
  const closeBlocker = actionBlocker(closeTarget);
  const deleteBlocker = actionBlocker(deleteTarget);
  const grantBlocker = actionBlocker(grantTarget);
  const actionMutation = pendingAction?.action === "stop" ? mutations.stopRun : mutations.resumeRun;

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h1 className="text-[1.875rem] font-semibold tracking-tight text-ink-primary">
            {tab === "runs" ? "Runs" : "Delivery"}
          </h1>
          <p className="mt-1 text-label text-ink-muted [overflow-wrap:anywhere]">
            {activeWorkspace ? `${activeWorkspace} / ` : ""}
            {activeProject ? `${activeProject} · ` : ""}
            {tab === "runs"
              ? "Newest first in each group"
              : tab === "items"
                ? "Track requests and review what another team submitted."
                : "Merge queue and work across repositories."}
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {!maintenanceReason && tab === "runs" && canAdmin ? (
            <DropdownMenu.Root>
              <DropdownMenu.Trigger asChild>
                <Button variant="ghost" aria-label="Run administration">
                  <MoreHorizontal className="size-4" />
                </Button>
              </DropdownMenu.Trigger>
              <DropdownMenu.Portal>
                <DropdownMenu.Content
                  align="end"
                  className="z-50 max-w-72 rounded-md border border-border-default bg-surface-overlay p-2 text-label shadow-md"
                >
                  <DropdownMenu.Item
                    className="flex gap-2 items-center min-h-11 cursor-pointer px-2 rounded-sm focus:bg-ctrl-highlight data-[disabled]:opacity-60"
                    disabled={immutableRetention || Boolean(activeProject)}
                    onSelect={() => openPruneDialog(false)}
                  >
                    <Archive className="size-4" />
                    Clean up runs across projects…
                  </DropdownMenu.Item>
                  {immutableRetention || activeProject ? (
                    <p className="max-w-56 p-2 text-caption">
                      {immutableRetention
                        ? "Retention policy prevents cleanup."
                        : "Leave the workspace and switch to the default project to clean up runs."}
                    </p>
                  ) : null}
                </DropdownMenu.Content>
              </DropdownMenu.Portal>
            </DropdownMenu.Root>
          ) : null}
          {tab === "runs" && !maintenanceReason && canRun ? (
            <Button variant="primary" onClick={() => void navigate({ to: "/new" })}>
              <Plus className="size-4" /> New run
            </Button>
          ) : null}
        </div>
      </div>

      {tab !== "runs" && (
        <div className="mt-4">
          <RunTabs
            name="Delivery"
            tabs={deliveryTabs}
            active={tab}
            select={(key) => updateSearch({ tab: key })}
          />
        </div>
      )}
      <div
        className="mt-4"
        {...(tab === "runs"
          ? {}
          : {
              id: "run-panel",
              role: "tabpanel",
              "aria-labelledby": `run-tab-${tab}`,
            })}
      >
        {maintenanceReason ? (
          <MaintenanceNotice reason={maintenanceReason} />
        ) : tab === "items" ? (
          <WorkItems canRun={runner} />
        ) : tab === "queue" ? (
          <MergeQueueTab />
        ) : tab === "initiatives" ? (
          <InitiativesTab initiativeId={search.initiative} />
        ) : (
          <div className="space-y-4">
            {/* Filter bar synced to URL */}
            <div className="flex flex-wrap items-center justify-between gap-3">
              <fieldset
                className="m-0 grid grid-cols-3 sm:flex w-full sm:w-auto border-0 min-w-0 gap-1"
                aria-label="Status filter"
              >
                {(
                  [
                    ["all", "All"],
                    ["active", "Unfinished"],
                    ["waiting", runGroupSays("needs_you")],
                    ["running", runGroupSays("running")],
                    ["stopped", runGroupSays("stopped")],
                    ["finished", "History"],
                  ] as const
                ).map(([val, label]) => (
                  <button
                    key={val}
                    type="button"
                    aria-pressed={statusFilter === val}
                    onClick={() => updateSearch({ status: val })}
                    className={`rounded-md px-1.5 min-h-11 sm:min-h-10 text-label font-medium transition-colors cursor-pointer ${
                      statusFilter === val
                        ? "bg-ctrl-highlight text-tone-accent-fg"
                        : "text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary"
                    }`}
                  >
                    {label}
                  </button>
                ))}
              </fieldset>

              <div className="flex min-w-0 w-full sm:w-auto flex-1 items-center justify-end gap-2">
                {workflowsPresent.length > 1 || workflowFilter.length > 0 ? (
                  <select
                    aria-label="Filter by workflow"
                    value={workflowFilter}
                    onChange={(e) => {
                      const val = e.target.value;
                      updateSearch(val ? { workflow: val } : { workflow: "" });
                    }}
                    className="min-w-0 min-h-11 max-w-[45%] rounded-md border border-border-default bg-surface-base px-2.5 py-1.5 text-label text-ink-primary focus:border-border-focus focus:outline-none"
                  >
                    <option value="">All workflows</option>
                    {workflowFilter && !workflowsPresent.includes(workflowFilter) ? (
                      <option value={workflowFilter}>{workflowFilter}</option>
                    ) : null}
                    {workflowsPresent.map((wf) => (
                      <option key={wf} value={wf}>
                        {wf}
                      </option>
                    ))}
                  </select>
                ) : null}

                <div className="relative min-w-0 flex-1 sm:max-w-56">
                  <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-ink-muted" />
                  <input
                    type="search"
                    value={queryText}
                    onChange={(e) => updateSearch({ q: e.target.value })}
                    placeholder="Find a run or step"
                    aria-label="Filter runs"
                    className="w-full min-h-11 rounded-md border border-border-default bg-surface-base pl-8 pr-2.5 py-1.5 text-label text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
                  />
                </div>
              </div>
            </div>

            {runsQuery.isError ? (
              <ErrorBanner error={runsQuery.error} onRetry={() => void runsQuery.refetch()} />
            ) : null}
            {!pendingAction && mutations.stopRun.isError ? (
              <ErrorBanner error={mutations.stopRun.error} />
            ) : null}
            {!pendingAction && mutations.resumeRun.isError ? (
              <ErrorBanner error={mutations.resumeRun.error} />
            ) : null}
            {mutations.syncRun.isError ? <ErrorBanner error={mutations.syncRun.error} /> : null}
            {!grantTarget && mutations.grantRun.data ? (
              <p role="status" className="flex flex-wrap items-center gap-2 text-label">
                <Link
                  to="/runs/$runId"
                  params={{ runId: mutations.grantRun.data.run.id }}
                  className="font-mono text-code font-medium text-ink-primary hover:text-tone-accent-fg hover:underline"
                >
                  {shortRunId(mutations.grantRun.data.run.id)}
                </Link>
                <span className="text-tone-success-fg">{mutations.grantRun.data.granted}</span>
              </p>
            ) : null}
            {!closeTarget && mutations.closeRun.isError ? (
              <ErrorBanner error={mutations.closeRun.error} />
            ) : null}
            {!deleteTarget && mutations.deleteRun.isError ? (
              <ErrorBanner error={mutations.deleteRun.error} />
            ) : null}

            {runsQuery.isLoading ? (
              <LoadingSkeleton rows={4} label="Loading runs" />
            ) : filteredRuns.length === 0 ? (
              <EmptyState
                title="No matching runs"
                description={
                  queryText || workflowFilter || statusFilter !== "all"
                    ? "Try clearing your search or status filter."
                    : "Start a run to watch tasks, judgments, and human gates here."
                }
              />
            ) : (
              <div className="space-y-6">
                {groups.map(({ group, runs }) => {
                  const name = runGroupSays(group);
                  return (
                    <section key={group} aria-label={name}>
                      <h2 className="mb-2 flex items-center gap-2 text-label font-medium text-ink-muted">
                        <span className="text-ink-body">{name}</span>
                        <span className="tabular-nums">{grouped(runs.length)}</span>
                        {failedOf(breakdownOf(runs.map(runStands))).map((part) => (
                          <Part key={part.mark} of={part} />
                        ))}
                      </h2>
                      <ul className="@container divide-y divide-border-subtle rounded-lg border border-border-subtle">
                        {runs.map((run) => (
                          <RunListRow
                            key={run.id}
                            filters={search}
                            run={run}
                            canRun={canRun}
                            canApprove={canApprove}
                            canAdmin={canAdmin}
                            immutableRetention={immutableRetention}
                            onStop={() => {
                              mutations.stopRun.reset();
                              setPendingAction({ run, action: "stop" });
                            }}
                            onResume={() => {
                              mutations.resumeRun.reset();
                              setPendingAction({ run, action: "resume" });
                            }}
                            onGrant={() => {
                              mutations.grantRun.reset();
                              setGrantTarget(run);
                            }}
                            onSync={() => mutations.syncRun.mutate(run.id)}
                            onClose={() => {
                              mutations.closeRun.reset();
                              setCloseTarget(run);
                            }}
                            onDelete={() => {
                              mutations.deleteRun.reset();
                              setDeleteTarget(run);
                            }}
                          />
                        ))}
                      </ul>
                    </section>
                  );
                })}
              </div>
            )}
          </div>
        )}
      </div>

      {pendingAction ? (
        <ConfirmModal
          open
          title={pendingAction.action === "stop" ? "Stop this run?" : "Resume this run?"}
          description={
            pendingAction.action === "stop"
              ? "This interrupts active work."
              : "This continues from the same base and may use more."
          }
          confirmLabel={pendingAction.action === "stop" ? "Stop run" : "Resume run"}
          confirmTone={pendingAction.action === "stop" ? "danger" : "primary"}
          busy={actionMutation.isPending}
          disabled={!canRun || !!stopOrResumeBlocker}
          onOpenChange={(open) => {
            if (!open) setPendingAction(null);
          }}
          onConfirm={() => {
            if (!canRun || stopOrResumeBlocker) return;
            actionMutation.mutate(
              { run_id: pendingAction.run.id },
              { onSuccess: () => setPendingAction(null) },
            );
          }}
        >
          <p>
            {pendingAction.run.project} · {pendingAction.run.workflow} ·{" "}
            {shortRunId(pendingAction.run.id)} · Revision {pendingAction.run.revision}
          </p>
          {stopOrResumeBlocker ? <p role="status">{stopOrResumeBlocker}</p> : null}
          {actionMutation.isError ? <ErrorBanner error={actionMutation.error} /> : null}
        </ConfirmModal>
      ) : null}

      <ConfirmModal
        open={Boolean(closeTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setCloseTarget(null);
            mutations.closeRun.reset();
          }
        }}
        title={closeTarget ? `Close run ${shortRunId(closeTarget.id)}` : "Close run"}
        description="Terminates any live session, removes the run worktree and exclusively owned local branch, and preserves the event log."
        confirmLabel="Close run"
        confirmTone="danger"
        busy={mutations.closeRun.isPending}
        disabled={!canRun || !!closeBlocker}
        onConfirm={() => {
          if (!closeTarget || !canRun || closeBlocker) return;
          mutations.closeRun.mutate(
            { run_id: closeTarget.id },
            { onSuccess: () => setCloseTarget(null) },
          );
        }}
      >
        {closeBlocker ? <p role="status">{closeBlocker}</p> : null}
        {mutations.closeRun.isError ? <ErrorBanner error={mutations.closeRun.error} /> : null}
        {closeTarget ? (
          <p className="font-mono text-code text-ink-muted">
            {closeTarget.id} · {closeTarget.workflow}
          </p>
        ) : null}
      </ConfirmModal>

      <ConfirmModal
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDeleteTarget(null);
            mutations.deleteRun.reset();
          }
        }}
        title={deleteTarget ? `Delete run ${shortRunId(deleteTarget.id)}` : "Delete run"}
        description="Permanently deletes the event log, snapshots, worktrees, and unreferenced blobs for this run."
        confirmLabel={forced ? "Force delete stopped run" : "Delete run"}
        confirmTone="danger"
        busy={mutations.deleteRun.isPending}
        disabled={!canAdmin || !!deleteBlocker || immutableRetention}
        onConfirm={() => {
          if (!deleteTarget || !canAdmin || deleteBlocker || immutableRetention) return;
          mutations.deleteRun.mutate(
            { run_id: deleteTarget.id, force: forced },
            { onSuccess: () => setDeleteTarget(null) },
          );
        }}
      >
        {deleteBlocker ? <p role="status">{deleteBlocker}</p> : null}
        {mutations.deleteRun.isError ? <ErrorBanner error={mutations.deleteRun.error} /> : null}
        {deleteTarget?.status === "stopped" ? (
          <div className="rounded-sm border border-tone-warning-border bg-tone-warning-bg px-3 py-2 text-label text-tone-warning-fg">
            This run is still stopped and resumable. Deleting it discards its worktree and branch
            permanently.
          </div>
        ) : null}
      </ConfirmModal>

      {grantTarget ? (
        <RaiseLimitDialog
          run={grantTarget}
          blocker={grantBlocker}
          mayGrant={canApprove}
          isGranting={mutations.grantRun.isPending}
          error={mutations.grantRun.error}
          onGrant={(grant) =>
            mutations.grantRun.mutate(grant, { onSuccess: () => setGrantTarget(null) })
          }
          onClose={() => {
            setGrantTarget(null);
            mutations.grantRun.reset();
          }}
        />
      ) : null}

      <ConfirmModal
        open={pruneOpen}
        onOpenChange={(open) => {
          setPruneOpen(open);
          if (!open) {
            mutations.pruneRuns.reset();
          }
        }}
        title="Clean up runs (all projects)"
        description="This operation covers all projects. Review the daemon preview before deleting eligible run records, worktrees, or blobs across your accessible workspace scope."
        confirmLabel={
          prunePreview
            ? `Delete ${prunePreview.deleted_runs.length} ${prunePreview.deleted_runs.length === 1 ? "run" : "runs"}`
            : "Delete runs"
        }
        confirmTone="danger"
        busy={mutations.pruneRuns.isPending}
        disabled={!prunePreview || prunePreview.deleted_runs.length === 0}
        armKey={pruneIncludeFinished ? "with-finished" : "closed-only"}
        onConfirm={() => {
          mutations.pruneRuns.mutate(
            { dry_run: false, include_finished: pruneIncludeFinished },
            { onSuccess: () => setPruneOpen(false) },
          );
        }}
      >
        <label className="flex items-center gap-2 text-body text-ink-body cursor-pointer">
          <input
            type="checkbox"
            checked={pruneIncludeFinished}
            onChange={(e) => openPruneDialog(e.target.checked)}
            className="h-4 w-4 accent-ctrl-primary-bg"
          />
          <span>Also include finished runs (not only closed runs)</span>
        </label>

        {mutations.pruneRuns.isError ? <ErrorBanner error={mutations.pruneRuns.error} /> : null}
        {mutations.pruneRuns.isPending && !prunePreview ? (
          <LoadingSkeleton rows={2} label="Computing cleanup preview" />
        ) : prunePreview ? (
          prunePreview.deleted_runs.length === 0 ? (
            <p className="text-body text-ink-muted">No eligible runs to clean up.</p>
          ) : (
            <div className="rounded-md border border-border-subtle bg-surface-subtle p-3 space-y-1.5 text-caption">
              <p className="text-label text-ink-primary">
                {counted(prunePreview.deleted_runs.length, "run", "runs")} ·{" "}
                {counted(prunePreview.removed_trees.length, "worktree", "worktrees")} ·{" "}
                {counted(prunePreview.removed_branches.length, "branch", "branches")} ·{" "}
                {formatBytes(prunePreview.reclaimed_bytes)} reclaimed
              </p>
              <div className="flex flex-wrap gap-1.5 font-mono">
                {prunePreview.deleted_runs.slice(0, 12).map((id) => (
                  <span key={id} className="rounded-xs bg-surface-base px-1.5 py-0.5 text-ink-body">
                    {shortRunId(id)}
                  </span>
                ))}
              </div>
            </div>
          )
        ) : null}
      </ConfirmModal>
    </main>
  );
}

function RunListRow({
  filters,
  run,
  canRun,
  canApprove,
  canAdmin,
  immutableRetention,
  onStop,
  onResume,
  onGrant,
  onSync,
  onClose,
  onDelete,
}: {
  filters: WorkSearchParams;
  run: RunView;
  canRun: boolean;
  canApprove: boolean;
  canAdmin: boolean;
  immutableRetention: boolean;
  onStop: () => void;
  onResume: () => void;
  onGrant: () => void;
  onSync: () => void;
  onClose: () => void;
  onDelete: () => void;
}) {
  const openDecision = namedDecision(run);
  const historyState = { runList: { filters, id: run.id } };
  const limit = limitReached(run, openDecision);
  const { mark, word } = runStands(run);
  const incident = mark === "failed_needs_you";
  const checks = incident && openDecision ? checksFailed(openDecision) : null;
  const failed = run.failures?.findLast((f) => !openDecision || f.node === openDecision.node);
  const live =
    run.status === "running" && run.sessions.some((s) => s.active && s.standing === "running");
  const stopReasonText =
    limit && openDecision ? null : (limit?.title ?? formatStopReason(run.stop_reason));
  const node = focusStep(run, openDecision);
  const isClosed = run.status === "closed";
  const asks = incident || mark === "needs_you";
  const visits = run.route.nodes.find(({ path }) => path === node)?.sign;
  const tasks = tasksOf(run);
  const workItem = run.target?.work_item;
  const location = [run.target?.workspace, run.target?.project_id ?? run.project]
    .filter(Boolean)
    .join(" / ");

  const renderMenuItems = (ItemComp: typeof DropdownMenu.Item | typeof ContextMenu.Item) => (
    <>
      <ItemComp asChild>
        <Link
          to="/runs/$runId"
          params={{ runId: run.id }}
          className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight"
        >
          <ArrowUpRight className="h-3.5 w-3.5 text-ink-muted" />
          Open run
        </Link>
      </ItemComp>

      {openDecision ? (
        <ItemComp asChild>
          <Link
            to="/runs/$runId/decisions/$decisionId"
            params={{ runId: run.id, decisionId: openDecision.id }}
            className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight"
          >
            <ArrowUpRight className="h-3.5 w-3.5 text-tone-warning-fg" />
            {reviewLabel(openDecision, canApprove)}
          </Link>
        </ItemComp>
      ) : null}

      {canRun && (run.status === "waiting" || run.status === "running") ? (
        <ItemComp
          onSelect={onStop}
          className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
        >
          <Square className="h-3.5 w-3.5 text-ink-muted" />
          Stop
        </ItemComp>
      ) : null}

      {canRun && run.status === "stopped" ? (
        <>
          <ItemComp
            onSelect={onResume}
            className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
          >
            <Play className="h-3.5 w-3.5 text-tone-accent-fg" />
            Resume
          </ItemComp>
          {run.stopped_on ? (
            <ItemComp asChild>
              <Link
                to="/runs/$runId"
                params={{ runId: run.id }}
                className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight"
              >
                <Zap className="h-3.5 w-3.5 text-ink-muted" />
                Go on with another model…
              </Link>
            </ItemComp>
          ) : null}
        </>
      ) : null}

      {canApprove && run.status === "stopped" ? (
        <ItemComp
          onSelect={onGrant}
          className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
        >
          <ShieldAlert className="h-3.5 w-3.5 text-ink-muted" />
          Raise a limit…
        </ItemComp>
      ) : null}

      {canRun &&
      (run.status === "waiting" || run.status === "running" || run.status === "stopped") ? (
        <>
          <ItemComp
            onSelect={onSync}
            className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
          >
            <RefreshCw className="h-3.5 w-3.5 text-ink-muted" />
            Sync
          </ItemComp>
          <ItemComp
            onSelect={onClose}
            className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-tone-danger-fg outline-none hover:bg-tone-danger-bg cursor-pointer"
          >
            <Archive className="h-3.5 w-3.5" />
            Close…
          </ItemComp>
        </>
      ) : null}

      {canAdmin &&
      !immutableRetention &&
      (run.status === "stopped" || run.status === "finished" || run.status === "closed") ? (
        <ItemComp
          onSelect={onDelete}
          className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-tone-danger-fg outline-none hover:bg-tone-danger-bg cursor-pointer"
        >
          <Trash2 className="h-3.5 w-3.5" />
          Delete…
        </ItemComp>
      ) : null}
    </>
  );

  return (
    <ContextMenu.Root>
      <ContextMenu.Trigger asChild>
        <li className="px-4 py-3.5 hover:bg-ctrl-highlight/40 transition-colors [overflow-wrap:anywhere]">
          <div className="grid grid-cols-[20px_minmax(0,1fr)] items-center gap-x-4 gap-y-1 @[640px]:grid-cols-[20px_minmax(0,1fr)_136px_196px]">
            <span className="self-start mt-1 [&>svg]:size-5">
              <Sign of={mark} />
            </span>
            <div className="min-w-0 space-y-1">
              <Link
                to="/runs/$runId"
                params={{ runId: run.id }}
                id={`run-${run.id}`}
                state={historyState}
                className="block py-0.5 text-[1rem] leading-snug tracking-tight font-semibold text-ink-primary hover:text-tone-accent-fg hover:underline"
              >
                {run.request?.trim() || run.workflow}
              </Link>
              <p className="text-label">
                <span
                  data-mark={mark}
                  data-toned={asks}
                  className={incident ? "font-semibold" : "font-medium"}
                >
                  {checks ?? (incident ? "Step failed" : capital(word))}
                </span>
                {limit && openDecision ? <> · {limit.title}</> : null}
                {node && !checks && !limit && (
                  <>
                    {" "}
                    · {node} <Visits sign={visits} />
                  </>
                )}
                {failed?.exit_code != null &&
                !limit &&
                !checks &&
                (incident || run.status === "stopped")
                  ? ` · Exit ${failed.exit_code}`
                  : null}
                {incident && openDecision ? (
                  <> · {capital(markWord("needs_you", answererOf(openDecision.can_resolve)))}</>
                ) : null}
                {run.outcome && isClosed ? ` · ${wordOf("RunStatus", run.status)}` : null}
              </p>
              <p className="text-caption text-ink-muted">
                <span>{run.workflow}</span> ·{" "}
                {[
                  location,
                  workItem,
                  `Run ${shortRunId(run.id)}`,
                  run.branch
                    ? `Branch ${run.branch}`
                    : run.base_sha
                      ? `Base ${run.base_sha.slice(0, 8)}`
                      : null,
                  decodeUlidTimestampMs(run.id)
                    ? `Started ${formatRelativeAge(decodeUlidTimestampMs(run.id))}`
                    : null,
                  run.follows ? `Follows ${shortRunId(run.follows.run)}` : null,
                ]
                  .filter(Boolean)
                  .join(" · ")}
                {totalOf(tasks) > 0 ? (
                  <>
                    {" "}
                    · <Filled counts={tasks} noun={TASKS} named />
                  </>
                ) : null}
              </p>
              {stopReasonText && <p className="text-caption text-ink-muted">{stopReasonText}</p>}
              {(run.target || run.branch) && (
                <details>
                  <summary className="cursor-pointer text-caption text-ink-muted hover:text-tone-accent-fg">
                    Repository and permissions
                  </summary>
                  <div className="mt-2">
                    <RunTarget
                      target={run.target}
                      branch={run.branch}
                      project={run.project}
                      compact
                    />
                  </div>
                </details>
              )}

              {run.worker_recovery ? (
                <div className="mt-1.5 flex items-center gap-2 rounded-sm border border-tone-warning-border bg-tone-warning-bg px-2.5 py-1 text-caption text-tone-warning-fg">
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>
                    Worker recovery:{" "}
                    <span className="font-mono">{run.worker_recovery.lost_worker}</span>
                    {run.worker_recovery.resumed_worker &&
                    run.worker_recovery.resumed_worker !== "pending"
                      ? ` → resumed on ${run.worker_recovery.resumed_worker}`
                      : " awaiting worker recovery"}
                  </span>
                </div>
              ) : null}
            </div>

            {run.usage.meter ? (
              <div className="col-start-2 mt-2 min-w-0 @[640px]:col-start-3 @[640px]:mt-0">
                <UsageMeter of={run.usage.meter} />
              </div>
            ) : null}
            <div className="col-start-2 flex items-center justify-end gap-2 @[640px]:col-start-4">
              {openDecision ? (
                <RunAction run={run} decision={openDecision} canApprove={canApprove} />
              ) : (
                <Link
                  state={historyState}
                  to="/runs/$runId"
                  params={{ runId: run.id }}
                  search={run.receipt ? { record: "receipt" } : {}}
                  className={rowAction}
                >
                  {run.receipt
                    ? "View receipt"
                    : live
                      ? "Open Live"
                      : run.status === "stopped"
                        ? "Review recovery"
                        : "View run"}{" "}
                  <ArrowRight className="size-4" />
                </Link>
              )}
              <DropdownMenu.Root>
                <DropdownMenu.Trigger asChild>
                  <button
                    type="button"
                    aria-label={`Actions for run ${shortRunId(run.id)}`}
                    className="rounded-sm size-11 flex justify-center items-center text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
                  >
                    <MoreHorizontal className="h-4 w-4" />
                  </button>
                </DropdownMenu.Trigger>
                <DropdownMenu.Portal>
                  <DropdownMenu.Content
                    align="end"
                    className="z-50 min-w-[180px] rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
                  >
                    {renderMenuItems(DropdownMenu.Item)}
                  </DropdownMenu.Content>
                </DropdownMenu.Portal>
              </DropdownMenu.Root>
            </div>
          </div>
        </li>
      </ContextMenu.Trigger>
      <ContextMenu.Portal>
        <ContextMenu.Content className="z-50 min-w-[180px] rounded-md border border-border-default bg-surface-overlay p-1 shadow-md">
          {renderMenuItems(ContextMenu.Item)}
        </ContextMenu.Content>
      </ContextMenu.Portal>
    </ContextMenu.Root>
  );
}
