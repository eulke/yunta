import { Link, useLocation, useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  Archive,
  ArrowRight,
  ArrowUpRight,
  CircleCheck,
  CircleDot,
  Diamond,
  MoreHorizontal,
  PauseCircle,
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
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { deliveryTabs } from "../../components/Navigation";
import { RunAction, RunTabs, rowAction } from "../../components/RunAction";
import { RunTarget } from "../../components/RunTarget";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import {
  decodeUlidTimestampMs,
  formatBytes,
  formatRelativeAge,
  formatStopReason,
  formatTokens,
  groupRuns,
  RUN_GROUP_LABELS,
  RUN_GROUP_ORDER,
  shortRunId,
} from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole } from "../../protocol/client";
import {
  CAP_KINDS,
  type CapKind,
  RUN_ONLY_CAP_KINDS,
  type RunPruneResult,
  type RunView,
} from "../../protocol/generated";
import {
  useMaintenanceState,
  useOptionalRealtimeConnectionState,
  usePolicyStatus,
  useProviders,
  useRunMutations,
  useRuns,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { focusStep, reviewLabel, runDecision, statusOf } from "../runs/runView";
import { InitiativesTab } from "./InitiativesTab";
import { MergeQueueTab } from "./MergeQueueTab";
import { WorkItems } from "./WorkItems";

const LazyStartRunDialog = lazy(async () => {
  const mod = await import("./StartRunDialog");
  return { default: mod.StartRunDialog };
});

export type WorkTab = "runs" | (typeof deliveryTabs)[number][0];
export type RunStatusFilter = "active" | "waiting" | "running" | "stopped" | "finished" | "all";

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
  const providersQuery = useProviders(workspaceReady);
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

  const [startOpen, setStartOpen] = useState(false);
  const [pendingAction, setPendingAction] = useState<{
    run: RunView;
    action: "stop" | "resume";
  } | null>(null);
  const [closeTarget, setCloseTarget] = useState<RunView | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<RunView | null>(null);
  const [runnerTarget, setRunnerTarget] = useState<RunView | null>(null);
  const [selectedRunner, setSelectedRunner] = useState("");
  const [grantTarget, setGrantTarget] = useState<RunView | null>(null);
  const [grantCap, setGrantCap] = useState<CapKind>(CAP_KINDS[0]);
  const [grantNode, setGrantNode] = useState("");
  const [grantAmount, setGrantAmount] = useState("");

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
        if (statusFilter === "waiting" && run.status !== "waiting") return false;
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

  const grouped = useMemo(() => groupRuns(filteredRuns), [filteredRuns]);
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

  // A cap that is the run's alone rises for the whole run; the engine refuses a node for it.
  const grantTakesNode = !(RUN_ONLY_CAP_KINDS as readonly CapKind[]).includes(grantCap);
  const amount = grantAmount.trim();
  const parsedGrantAmount = /^(?:\d+|\d{1,3}(?:,\d{3})+)$/.test(amount)
    ? Number(amount.replaceAll(",", ""))
    : Number.NaN;
  const isDuration = grantCap === "wall_time";
  const isSize = grantCap === "disk" || grantCap === "memory";
  const grantAmountValid =
    isDuration || isSize
      ? amount.length > 0
      : Number.isSafeInteger(parsedGrantAmount) &&
        parsedGrantAmount > 0 &&
        (grantCap !== "tokens" ||
          Number.isSafeInteger((grantTarget?.usage.cap ?? 0) + parsedGrantAmount));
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
  const runnerBlocker = actionBlocker(runnerTarget);
  const runnerReady = canRun && !runnerBlocker && !!selectedRunner.trim();
  const grantUnit =
    grantCap === "tokens"
      ? "weighted tokens"
      : grantCap === "session_tokens"
        ? "session tokens"
        : grantCap;
  const grantLabel =
    isDuration || isSize ? amount : `${parsedGrantAmount.toLocaleString()} ${grantUnit}`;
  const grantReady = canApprove && !grantBlocker && grantAmountValid;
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
            <Button variant="primary" onClick={() => setStartOpen(true)}>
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
                    ["waiting", "Waiting"],
                    ["running", "Running"],
                    ["stopped", "Stopped"],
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
            {!pendingAction && !runnerTarget && mutations.resumeRun.isError ? (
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
                {RUN_GROUP_ORDER.map((groupKey) => {
                  const items = grouped[groupKey];
                  const groupName =
                    groupKey === "needs_you" ? "Waiting for review" : RUN_GROUP_LABELS[groupKey];
                  if (items.length === 0) {
                    return null;
                  }
                  return (
                    <section key={groupKey} aria-label={groupName}>
                      <div className="mb-2 flex items-center justify-between">
                        <h2 className="text-label font-medium text-ink-muted">
                          {groupName} ({items.length})
                        </h2>
                      </div>
                      <ul className="divide-y divide-border-subtle rounded-lg border border-border-subtle">
                        {items.map((run) => (
                          <RunListRow
                            key={run.id}
                            filters={search}
                            actorId={initQuery.data?.actor_id}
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
                            onSwitchRunner={() => {
                              mutations.resumeRun.reset();
                              setRunnerTarget(run);
                              setSelectedRunner(providersQuery.data?.[0]?.id ?? "");
                            }}
                            onGrant={() => {
                              mutations.grantRun.reset();
                              setGrantTarget(run);
                              setGrantCap(CAP_KINDS[0]);
                              setGrantNode("");
                              setGrantAmount("");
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

      {startOpen ? (
        <Suspense fallback={null}>
          <LazyStartRunDialog open={startOpen} onOpenChange={setStartOpen} />
        </Suspense>
      ) : null}

      {pendingAction ? (
        <ConfirmModal
          open
          title={pendingAction.action === "stop" ? "Stop this run?" : "Resume this run?"}
          description={
            pendingAction.action === "stop"
              ? "This interrupts active work."
              : "This continues from the same base and may use more of the run budget."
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
        confirmLabel={
          deleteTarget?.status === "stopped" ? "Force delete stopped run" : "Delete run"
        }
        confirmTone="danger"
        busy={mutations.deleteRun.isPending}
        disabled={!canAdmin || !!deleteBlocker || immutableRetention}
        onConfirm={() => {
          if (!deleteTarget || !canAdmin || deleteBlocker || immutableRetention) return;
          mutations.deleteRun.mutate(
            { run_id: deleteTarget.id, force: deleteTarget.status === "stopped" },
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

      <ModalDialog
        open={Boolean(runnerTarget)}
        dismissDisabled={mutations.resumeRun.isPending}
        onOpenChange={(open) => {
          if (!open && !mutations.resumeRun.isPending) {
            setRunnerTarget(null);
            mutations.resumeRun.reset();
          }
        }}
        title={runnerTarget ? `Switch runner for ${shortRunId(runnerTarget.id)}` : "Switch runner"}
        footer={
          <>
            <Button
              variant="secondary"
              disabled={mutations.resumeRun.isPending}
              onClick={() => {
                setRunnerTarget(null);
                mutations.resumeRun.reset();
              }}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!runnerTarget || !runnerReady || mutations.resumeRun.isPending}
              onClick={() => {
                if (!runnerTarget || !runnerReady) return;
                mutations.resumeRun.mutate(
                  { run_id: runnerTarget.id, runner_override: selectedRunner.trim() },
                  { onSuccess: () => setRunnerTarget(null) },
                );
              }}
            >
              Resume with runner
            </Button>
          </>
        }
      >
        <div className="space-y-3">
          {runnerBlocker ? <p role="status">{runnerBlocker}</p> : null}
          {mutations.resumeRun.isError ? <ErrorBanner error={mutations.resumeRun.error} /> : null}
          <label className="block">
            <span className="text-label text-ink-primary">Runner / provider</span>
            <input
              type="text"
              value={selectedRunner}
              onChange={(e) => setSelectedRunner(e.target.value)}
              placeholder="claude / codex / acp"
              className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
            />
          </label>
          {providersQuery.data && providersQuery.data.length > 0 ? (
            <div className="mt-2 flex flex-wrap gap-1.5">
              {providersQuery.data.map((p) => (
                <button
                  key={p.id}
                  type="button"
                  onClick={() => setSelectedRunner(p.id)}
                  className="rounded-full border border-border-subtle bg-surface-subtle px-2.5 py-0.5 text-caption text-ink-body hover:bg-ctrl-highlight cursor-pointer"
                >
                  {p.id}
                </button>
              ))}
            </div>
          ) : null}
        </div>
      </ModalDialog>

      <ModalDialog
        open={Boolean(grantTarget)}
        dismissDisabled={mutations.grantRun.isPending}
        onOpenChange={(open) => {
          if (!open && !mutations.grantRun.isPending) {
            setGrantTarget(null);
            mutations.grantRun.reset();
          }
        }}
        title={grantTarget ? `Grant cap for ${shortRunId(grantTarget.id)}` : "Grant cap"}
        footer={
          <>
            <Button
              variant="secondary"
              disabled={mutations.grantRun.isPending}
              onClick={() => {
                setGrantTarget(null);
                mutations.grantRun.reset();
              }}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!grantReady || mutations.grantRun.isPending}
              onClick={() => {
                if (!grantTarget || !grantReady) return;
                mutations.grantRun.mutate(
                  {
                    run_id: grantTarget.id,
                    cap: grantCap,
                    amount: grantAmount.trim(),
                    ...(grantTakesNode && grantNode ? { node: grantNode } : {}),
                  },
                  { onSuccess: () => setGrantTarget(null) },
                );
              }}
            >
              {grantAmountValid ? `Add ${grantLabel}` : "Grant cap"}
            </Button>
          </>
        }
      >
        <div className="space-y-3">
          <label className="block">
            <span className="text-label text-ink-primary">Cap</span>
            <select
              value={grantCap}
              onChange={(e) => {
                setGrantCap(e.target.value as CapKind);
                setGrantNode("");
                setGrantAmount("");
              }}
              className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
            >
              {CAP_KINDS.map((cap) => (
                <option key={cap} value={cap}>
                  {cap}
                </option>
              ))}
            </select>
          </label>
          {grantTakesNode ? (
            <label className="block">
              <span className="text-label text-ink-primary">Node</span>
              <select
                value={grantNode}
                onChange={(e) => setGrantNode(e.target.value)}
                className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
              >
                <option value="">the whole run</option>
                {(grantTarget?.route.nodes ?? []).map((node) => (
                  <option key={node.path} value={node.path}>
                    {node.path}
                  </option>
                ))}
              </select>
            </label>
          ) : null}
          <label className="block">
            <span className="text-label text-ink-primary">Amount to add</span>
            <input
              type="text"
              placeholder={isDuration ? "10m or 1h 30m" : isSize ? "512MiB" : "1,000"}
              aria-invalid={amount !== "" && !grantAmountValid}
              value={grantAmount}
              onChange={(e) => setGrantAmount(e.target.value)}
              className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
            />
          </label>
          {grantTarget ? (
            <div className="space-y-1 text-label" role="status">
              <p>
                {grantTarget.project} · {grantTarget.workflow} · Revision {grantTarget.revision}
              </p>
              {grantBlocker ? (
                <p className="text-tone-warning-fg">{grantBlocker}</p>
              ) : !grantAmountValid ? (
                <p>Enter a positive whole number within the supported range.</p>
              ) : grantCap === "tokens" && grantTarget.usage.cap > 0 ? (
                <p>
                  {grantTarget.usage.cap.toLocaleString()} →{" "}
                  {(grantTarget.usage.cap + parsedGrantAmount).toLocaleString()} weighted tokens.
                  This run has used {grantTarget.usage.weighted_tokens.toLocaleString()}.
                </p>
              ) : (
                <p>This adds {grantLabel} to the current allowance.</p>
              )}
              <p>After a grant the run stays stopped. Resume it separately.</p>
            </div>
          ) : null}
          {mutations.grantRun.isError ? <ErrorBanner error={mutations.grantRun.error} /> : null}
        </div>
      </ModalDialog>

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
                {prunePreview.deleted_runs.length} runs · {prunePreview.removed_trees.length}{" "}
                worktrees · {prunePreview.removed_branches.length} branches ·{" "}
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
  actorId,
  run,
  canRun,
  canApprove,
  canAdmin,
  immutableRetention,
  onStop,
  onResume,
  onSwitchRunner,
  onGrant,
  onSync,
  onClose,
  onDelete,
}: {
  filters: WorkSearchParams;
  actorId: string | undefined;
  run: RunView;
  canRun: boolean;
  canApprove: boolean;
  canAdmin: boolean;
  immutableRetention: boolean;
  onStop: () => void;
  onResume: () => void;
  onSwitchRunner: () => void;
  onGrant: () => void;
  onSync: () => void;
  onClose: () => void;
  onDelete: () => void;
}) {
  const openDecision = runDecision(run, canApprove);
  const historyState = { runList: { filters, id: run.id } };
  const incident = openDecision?.kind === "failure";
  const failed = run.failures?.findLast((f) => !openDecision || f.node === openDecision.node);
  const live = run.status === "running" && run.sessions.some((s) => s.active && !s.parked);
  const stopReasonText = formatStopReason(run.stop_reason);
  const Icon = incident
    ? AlertTriangle
    : openDecision
      ? Diamond
      : run.status === "stopped"
        ? PauseCircle
        : run.status === "running"
          ? CircleDot
          : CircleCheck;
  const node = focusStep(run, openDecision);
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
          <ItemComp
            onSelect={onSwitchRunner}
            className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
          >
            <Zap className="h-3.5 w-3.5 text-ink-muted" />
            Switch runner…
          </ItemComp>
        </>
      ) : null}

      {canApprove && run.status === "stopped" ? (
        <ItemComp
          onSelect={onGrant}
          className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
        >
          <ShieldAlert className="h-3.5 w-3.5 text-ink-muted" />
          Grant cap…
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
          <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
            <Icon
              aria-hidden="true"
              className={`size-5 self-start mt-1 shrink-0 ${incident ? "text-tone-danger-fg" : openDecision ? "text-tone-warning-fg" : run.status === "running" ? "text-tone-accent-fg" : "text-ink-muted"}`}
            />
            <div className="min-w-0 flex-1 basis-44 space-y-1">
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
                  className={
                    incident
                      ? "font-semibold text-tone-danger-fg"
                      : openDecision
                        ? "font-medium text-tone-warning-fg"
                        : "font-medium text-ink-body"
                  }
                >
                  {incident ? "Step failed" : statusOf(run, openDecision, canApprove)}
                </span>
                {node && <> · {node}</>}
                {failed && (incident || run.status === "stopped") ? (
                  <span>
                    {" "}
                    · Attempt {failed.visit}
                    {failed.exit_code != null ? ` · Exit ${failed.exit_code}` : ""}
                  </span>
                ) : null}
                {incident ? <span> · {statusOf(run, openDecision, canApprove)}</span> : null}
                {run.status === "closed" && run.outcome ? " · closed" : null}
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
                  run.corrects ? `Correction for ${shortRunId(run.corrects)}` : null,
                  run.tasks.length ? `${run.tasks.length} tasks` : null,
                  run.usage.weighted_tokens
                    ? `${formatTokens(run.usage.weighted_tokens)} tokens`
                    : null,
                ]
                  .filter(Boolean)
                  .join(" · ")}
              </p>
              {stopReasonText && (
                <p className="text-caption text-tone-danger-fg">{stopReasonText}</p>
              )}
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

            <div className="flex flex-wrap items-center gap-2 ml-auto">
              {openDecision ? (
                <RunAction
                  actorId={actorId}
                  run={run}
                  decision={openDecision}
                  canApprove={canApprove}
                />
              ) : (
                <Link
                  state={historyState}
                  to="/runs/$runId"
                  params={{ runId: run.id }}
                  search={run.receipt ? { tab: "receipt" } : live ? { tab: "logs" } : {}}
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
