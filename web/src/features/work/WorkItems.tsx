import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Check, ExternalLink, GitBranch, History, Plus, Sparkles } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { OperationInputs } from "../../components/OperationInputs";
import { RunTarget } from "../../components/RunTarget";
import { EmptyState, ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import {
  Button,
  EvidenceDrawer,
  ModalDialog,
  type SemanticTone,
  TonePill,
} from "../../components/ui";
import { WhichPlace } from "../../components/WhichPlace";
import { Words } from "../../components/Words";
import { sourceTitle } from "../../lib/bridges";
import { formatRelativeAge, shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { getAvailableOperationContracts } from "../../lib/workspaceAccess";
import { hasMinimumRole, yuntaClient } from "../../protocol/client";
import type {
  Role,
  WorkItem,
  WorkRespondParams,
  WorkStatus,
  WorkSubmitParams,
  Workspace,
} from "../../protocol/generated";
import {
  queryKeys,
  useInitiative,
  useInitiativeMutations,
  useInitiatives,
  useKnownBridges,
  useRunPreflight,
  useWorkDiagnose,
  useWorkflows,
  useWorkItemDetail,
  useWorkItems,
  useWorkspaceAccess,
  useWorkspaceWorkflows,
  type WorkDiagnoseSuggestion,
} from "../../protocol/queries";

const field =
  "mt-1.5 block w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-2 text-body text-ink-primary focus-visible:outline-border-focus";
const statusLabels: Record<WorkStatus, string> = {
  needs_selection: "Choose project",
  ready: "Ready",
  requested: "Awaiting review",
  running: "Running",
  finished: "Finished",
  declined: "Declined",
  stopped: "Stopped",
  closed: "Closed",
};

function statusTone(status: string): SemanticTone {
  switch (status) {
    case "finished":
    case "succeeded":
    case "completed":
    case "delivered":
      return "success";
    case "running":
      return "info";
    case "needs_selection":
    case "requested":
    case "waiting":
    case "stopped":
      return "warning";
    case "declined":
    case "failed":
    case "aborted":
      return "danger";
    default:
      return "neutral";
  }
}

function isSafeHttpUrl(raw: string | null | undefined): raw is string {
  if (!raw) return false;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "https:" || parsed.protocol === "http:";
  } catch {
    return false;
  }
}

export function WorkItems({ canRun }: { canRun: boolean }) {
  const { activeWorkspace, activeProject } = useActiveProject();
  return (
    <WorkItemsContent
      key={activeWorkspace ?? "__all__"}
      canRun={canRun}
      activeWorkspace={activeWorkspace}
      activeProject={activeProject}
    />
  );
}

function WorkItemsContent({
  canRun,
  activeWorkspace,
  activeProject,
}: {
  canRun: boolean;
  activeWorkspace: string | null;
  activeProject: string | null;
}) {
  const {
    init,
    role,
    isLoading: accessLoading,
    catalog,
    workspace,
    readableProjects,
    runnableProjects,
  } = useWorkspaceAccess(true);
  const items = useWorkItems(activeWorkspace);
  const [creating, setCreating] = useState(false);
  const [diagnosing, setDiagnosing] = useState(false);
  const isViewer = role === "viewer";
  const hasRunnerRole = hasMinimumRole(role, "runner");
  const canSubmitWork = canRun && hasRunnerRole;
  const diagnosableProjects = isViewer ? readableProjects : hasRunnerRole ? runnableProjects : [];
  const accessReady = !accessLoading && !init.isError && !catalog.isError;
  const canDiagnose = Boolean(workspace) && accessReady && diagnosableProjects.length > 0;
  const diagnoseDisabledReason =
    !workspace || !accessReady || diagnosableProjects.length > 0
      ? null
      : isViewer
        ? "Diagnosis requires read access to at least one project in this workspace."
        : hasRunnerRole
          ? "Diagnosis requires run access to at least one project in this workspace. Read-only grants cannot be diagnosed by runner roles."
          : "Your session role cannot diagnose requests in this workspace.";

  return (
    <section className="space-y-4" aria-label="Work items">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <p className="max-w-prose text-body text-ink-muted">
          {workspace
            ? `Requests across ${workspace.name}. Review the target before a run starts.`
            : "Requests across your workspaces. Choose a workspace in the header to submit or diagnose a request."}
        </p>
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          {workspace && !catalog.isError ? (
            <Button
              variant="secondary"
              size="sm"
              disabled={!canDiagnose}
              title={diagnoseDisabledReason ?? undefined}
              onClick={() => setDiagnosing(true)}
            >
              <Sparkles className="h-3.5 w-3.5" /> Diagnose request
            </Button>
          ) : null}
          {canSubmitWork && workspace && !catalog.isError && runnableProjects.length > 0 ? (
            <Button variant="secondary" size="sm" onClick={() => setCreating(true)}>
              <Plus className="h-3.5 w-3.5" /> New work item
            </Button>
          ) : null}
        </div>
      </div>
      {diagnoseDisabledReason ? (
        <p className="text-caption text-ink-muted">{diagnoseDisabledReason}</p>
      ) : null}
      {catalog.isError ? (
        <ErrorBanner error={catalog.error} onRetry={() => void catalog.refetch()} />
      ) : null}
      {items.isLoading ? <LoadingSkeleton rows={3} label="Loading requests" /> : null}
      {items.isError ? (
        <ErrorBanner error={items.error} onRetry={() => void items.refetch()} />
      ) : null}
      {items.data?.items.length === 0 ? (
        <EmptyState
          title="No work items"
          description="Requests from other tools, automations, and other teams appear here."
        />
      ) : null}
      <WorkItemList
        items={items.data?.items ?? []}
        canSubmitWork={canSubmitWork}
        activeWorkspace={activeWorkspace}
      />
      {creating && canSubmitWork && workspace && !catalog.isError && runnableProjects.length > 0 ? (
        <NewWorkItem
          workspace={{ ...workspace, projects: runnableProjects }}
          activeProject={
            activeProject && runnableProjects.includes(activeProject) ? activeProject : ""
          }
          onClose={() => setCreating(false)}
        />
      ) : null}
      {diagnosing && workspace && canDiagnose ? (
        <DiagnoseWorkDialog
          workspace={workspace}
          role={role}
          diagnosableProjects={diagnosableProjects}
          runnableProjects={hasRunnerRole ? runnableProjects : []}
          activeProject={activeProject}
          onClose={() => setDiagnosing(false)}
        />
      ) : null}
    </section>
  );
}

function DiagnoseWorkDialog({
  workspace,
  role,
  diagnosableProjects,
  runnableProjects,
  activeProject,
  onClose,
}: {
  workspace: Workspace;
  role: Role | undefined;
  diagnosableProjects: string[];
  runnableProjects: string[];
  activeProject: string | null;
  onClose: () => void;
}) {
  const workflowsQuery = useWorkspaceWorkflows(workspace.id, true);
  const diagnose = useWorkDiagnose();
  const isViewer = role === "viewer";
  const canSubmit = hasMinimumRole(role, "runner");
  const hasAuthoritativeProjectAccess = workspace.project_access != null;
  const workflowEntries = workflowsQuery.data?.items ?? [];

  const [request, setRequest] = useState("");
  const [projectHint, setProjectHint] = useState(
    activeProject && diagnosableProjects.includes(activeProject) ? activeProject : "",
  );
  const [workflowHint, setWorkflowHint] = useState("");
  const [diagnosedRequest, setDiagnosedRequest] = useState<string | null>(null);
  const [selectedIndex, setSelectedIndex] = useState<number | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  const submit = useSubmitWork(onClose);

  const isSuggestionRunnable = (project: string, workflow: string): boolean => {
    if (!canSubmit) return false;
    const entry = workflowEntries.find(
      (item) => item.project === project && item.workflow === workflow,
    );
    if (entry) {
      return (
        entry.can_run && (!hasAuthoritativeProjectAccess || runnableProjects.includes(project))
      );
    }
    return runnableProjects.includes(project);
  };

  const suggestions: WorkDiagnoseSuggestion[] = diagnose.data?.suggestions ?? [];
  const selectedSuggestion = selectedIndex !== null ? (suggestions[selectedIndex] ?? null) : null;
  const selectedRunnable = selectedSuggestion
    ? isSuggestionRunnable(selectedSuggestion.project, selectedSuggestion.workflow)
    : false;
  const canSubmitSelected = Boolean(
    selectedSuggestion && diagnosedRequest && confirmed && selectedRunnable,
  );
  const busy = diagnose.isPending || submit.isPending;

  const invalidateDiagnosisSelection = () => {
    setSelectedIndex(null);
    setConfirmed(false);
    setDiagnosedRequest(null);
    submit.reset();
  };

  const availableWorkflows = workflowEntries.filter(
    (entry) =>
      diagnosableProjects.includes(entry.project) &&
      (!projectHint || entry.project === projectHint) &&
      (isViewer || entry.can_run),
  );

  return (
    <ModalDialog
      open
      maxWidthClass="max-w-[40rem]"
      title="Diagnose request (read-only)"
      description={`Inspect candidate destinations in ${workspace.name} without starting a run or modifying files.`}
      onOpenChange={onClose}
      dismissDisabled={busy}
      footer={
        <>
          <Button variant="secondary" disabled={busy} onClick={onClose}>
            Close
          </Button>
          {selectedSuggestion ? (
            <Button
              variant="primary"
              disabled={!canSubmitSelected || busy}
              onClick={() => {
                if (!selectedSuggestion || !diagnosedRequest || !canSubmitSelected || busy) return;
                submit.mutate({
                  workspace: workspace.id,
                  project: selectedSuggestion.project,
                  workflow: selectedSuggestion.workflow,
                  request: diagnosedRequest,
                });
              }}
            >
              {submit.isPending ? "Submitting…" : "Confirm and submit work item"}
            </Button>
          ) : null}
        </>
      }
    >
      <div className="space-y-4">
        <form
          className="space-y-3"
          onSubmit={(event) => {
            event.preventDefault();
            const trimmed = request.trim();
            if (!trimmed || busy) return;
            setSelectedIndex(null);
            setConfirmed(false);
            submit.reset();
            diagnose.mutate(
              {
                workspace: workspace.id,
                request: trimmed,
                ...(projectHint ? { project: projectHint } : {}),
                ...(workflowHint.trim() ? { workflow: workflowHint.trim() } : {}),
              },
              {
                onSuccess: () => {
                  setDiagnosedRequest(trimmed);
                },
              },
            );
          }}
        >
          <p className="rounded-sm border border-tone-info-border bg-tone-info-bg/40 px-3 py-2 text-caption text-tone-info-fg">
            Read-only diagnosis only suggests candidate destinations and reasons. Nothing runs until
            you explicitly select a destination, confirm submission, and later approve starting the
            work item.
          </p>
          <label className="block text-label text-ink-primary">
            Request to diagnose
            <textarea
              className={field}
              required
              rows={3}
              disabled={busy}
              placeholder="Describe the change, bug, or incident to route…"
              value={request}
              onChange={(e) => {
                setRequest(e.target.value);
                invalidateDiagnosisSelection();
              }}
            />
          </label>
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <label className="block text-label text-ink-primary">
              Project hint (optional)
              <select
                className={field}
                disabled={busy}
                value={projectHint}
                onChange={(e) => {
                  setProjectHint(e.target.value);
                  invalidateDiagnosisSelection();
                }}
              >
                <option value="">Any authorized project</option>
                {diagnosableProjects.map((proj) => (
                  <option key={proj} value={proj}>
                    {proj}
                  </option>
                ))}
              </select>
            </label>
            <label className="block text-label text-ink-primary">
              Workflow hint (optional)
              <input
                className={field}
                disabled={busy}
                list="diagnose-workflows"
                placeholder="Any installed workflow"
                value={workflowHint}
                onChange={(e) => {
                  setWorkflowHint(e.target.value);
                  invalidateDiagnosisSelection();
                }}
              />
              <datalist id="diagnose-workflows">
                {availableWorkflows.map((wf) => (
                  <option key={`${wf.project}:${wf.workflow}`} value={wf.workflow} />
                ))}
              </datalist>
            </label>
          </div>
          <div className="flex justify-end">
            <Button
              type="submit"
              variant={diagnosedRequest ? "secondary" : "primary"}
              size="sm"
              disabled={!request.trim() || diagnosableProjects.length === 0 || busy}
            >
              <Sparkles className="h-3.5 w-3.5" />
              {diagnose.isPending ? "Diagnosing…" : "Run read-only diagnosis"}
            </Button>
          </div>
        </form>

        {diagnose.isError ? <ErrorBanner error={diagnose.error} /> : null}
        {submit.isError ? <SubmitRefusal submit={submit} /> : null}

        {diagnosedRequest !== null && diagnose.isSuccess ? (
          <div className="space-y-3 border-t border-border-subtle pt-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-label font-medium text-ink-primary">
                Suggested destinations ({suggestions.length})
              </h3>
              {diagnose.data.mode ? (
                <TonePill tone="neutral">{diagnose.data.mode.replaceAll("_", " ")}</TonePill>
              ) : null}
            </div>
            {diagnose.data.summary ? (
              <p className="text-caption text-ink-muted">{diagnose.data.summary}</p>
            ) : null}
            {suggestions.length === 0 ? (
              <p className="rounded-sm bg-surface-subtle p-3 text-body text-ink-muted">
                No destination matched this request. Refine the request or add a project/workflow
                hint.
              </p>
            ) : (
              <fieldset className="space-y-2">
                <legend className="sr-only">Choose a suggested destination</legend>
                {suggestions.map((suggestion, index) => {
                  const selected = selectedIndex === index;
                  const runnable = isSuggestionRunnable(suggestion.project, suggestion.workflow);
                  return (
                    <label
                      key={`${suggestion.project}:${suggestion.workflow}:${suggestion.reason}`}
                      className={`block rounded-sm border p-3 transition-colors cursor-pointer ${
                        selected
                          ? "border-ctrl-selected-border bg-ctrl-selected/60"
                          : "border-border-subtle bg-surface-base hover:bg-ctrl-highlight"
                      }`}
                    >
                      <div className="flex items-start gap-2.5">
                        <input
                          type="radio"
                          name="diagnose-suggestion"
                          checked={selected}
                          onChange={() => {
                            setSelectedIndex(index);
                            setConfirmed(false);
                            submit.reset();
                          }}
                          className="mt-1"
                        />
                        <div className="min-w-0 flex-1 space-y-1">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-mono text-label font-medium text-ink-primary">
                              {suggestion.project}
                            </span>
                            <span className="text-caption text-ink-muted">/</span>
                            <span className="font-mono text-label text-ink-primary">
                              {suggestion.workflow}
                            </span>
                            {suggestion.matched_rule ? (
                              <TonePill tone="info">rule {suggestion.matched_rule}</TonePill>
                            ) : null}
                            {!runnable ? (
                              <TonePill tone="warning">Read-only access</TonePill>
                            ) : null}
                          </div>
                          <p className="text-body text-ink-body break-words">
                            <span className="font-medium text-ink-muted">Why: </span>
                            {suggestion.reason}
                          </p>
                        </div>
                      </div>
                    </label>
                  );
                })}
              </fieldset>
            )}

            {selectedSuggestion ? (
              <div className="rounded-sm border border-border-default bg-surface-subtle p-3 space-y-2">
                <p className="text-label font-medium text-ink-primary">Selected destination</p>
                <p className="text-caption text-ink-body">
                  Workspace <span className="font-mono">{workspace.id}</span> · Project{" "}
                  <span className="font-mono">{selectedSuggestion.project}</span> · Workflow{" "}
                  <span className="font-mono">{selectedSuggestion.workflow}</span>
                </p>
                {selectedRunnable ? (
                  <label className="flex items-start gap-2 text-body text-ink-primary cursor-pointer">
                    <input
                      type="checkbox"
                      checked={confirmed}
                      onChange={(e) => setConfirmed(e.target.checked)}
                      className="mt-1"
                    />
                    <span>
                      I confirm submitting this request to{" "}
                      <strong className="font-mono">{selectedSuggestion.project}</strong> with
                      workflow <strong className="font-mono">{selectedSuggestion.workflow}</strong>.
                    </span>
                  </label>
                ) : (
                  <p role="alert" className="text-caption text-tone-warning-fg">
                    Your account does not have run access on {selectedSuggestion.project}, so this
                    destination cannot be submitted.
                  </p>
                )}
              </div>
            ) : null}
          </div>
        ) : null}
      </div>
    </ModalDialog>
  );
}

function WorkItemDetailDrawer({
  item,
  activeWorkspace,
  canRun,
  onClose,
}: {
  item: WorkItem;
  activeWorkspace: string | null;
  canRun: boolean;
  onClose: () => void;
}) {
  const detailQuery = useWorkItemDetail(item.id, activeWorkspace, true);
  const detailMatch = detailQuery.isSuccess
    ? detailQuery.data.items.find((candidate) => candidate.id === item.id)
    : undefined;
  const detail = detailMatch ?? item;
  const submittedInputs =
    detailQuery.isError || (detailQuery.isSuccess && !detailMatch)
      ? undefined
      : detail.operation_inputs;
  const initiativeQuery = useInitiative(
    detail.initiative_id ?? null,
    Boolean(detail.initiative_id),
  );
  const bridges = useKnownBridges();
  const canContinueAsInitiative = canRun && !detail.initiative_id && !detail.operation;
  const [connectOpen, setConnectOpen] = useState(false);
  const [selectedInitiativeId, setSelectedInitiativeId] = useState("");
  const definedInitiativesQuery = useInitiatives(canContinueAsInitiative && connectOpen);
  const initiativeMutations = useInitiativeMutations();
  const definedInitiatives = useMemo(
    () =>
      (definedInitiativesQuery.data?.initiatives ?? []).filter((init) => init.state === "defined"),
    [definedInitiativesQuery.data?.initiatives],
  );
  const effectiveInitiativeId = selectedInitiativeId || (definedInitiatives[0]?.id ?? "");

  const history = detail.history ?? [];
  const runs = detail.runs ?? [];
  const fallbackRunId = runs.length === 0 && detail.run_id ? detail.run_id : null;
  const initiative = initiativeQuery.data;

  return (
    <EvidenceDrawer
      open
      wide
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={`Work item ${detail.id}`}
      subtitle={`${detail.workspace}${detail.project ? ` / ${detail.project}` : ""}${detail.workflow ? ` · ${detail.workflow}` : ""}`}
    >
      <div className="space-y-6">
        {detailQuery.isError ? (
          <ErrorBanner error={detailQuery.error} onRetry={() => void detailQuery.refetch()} />
        ) : null}

        <section className="space-y-2.5">
          <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
            <TonePill tone={statusTone(detail.status)}>{statusLabels[detail.status]}</TonePill>
            {detail.operation ? (
              <TonePill tone="info">Operation {detail.operation}</TonePill>
            ) : null}
            {detail.source ? <span>via {sourceTitle(detail.source, bridges)}</span> : null}
            <span>by {detail.actor}</span>
          </div>
          <p className="whitespace-pre-wrap break-words text-body text-ink-primary">
            {detail.request}
          </p>
          <OperationInputs
            inputs={submittedInputs}
            description="Exact values submitted by the requester."
          />
          {detail.preview ? <RunTarget target={detail.preview} /> : null}
          {detail.explanation ? (
            <div className="rounded-sm border border-border-subtle bg-surface-subtle p-3 text-caption space-y-1">
              <p className="font-medium text-ink-primary">
                Routing decision: {detail.explanation.decision}
              </p>
              <p className="text-ink-muted">
                Origin: {detail.explanation.origin} · Audience: {detail.explanation.audience}
                {detail.explanation.current_access
                  ? ` · Access: ${detail.explanation.current_access}`
                  : ""}
              </p>
            </div>
          ) : null}
          {detail.outputs && Object.keys(detail.outputs).length > 0 ? (
            <dl className="rounded-sm border border-border-subtle bg-surface-subtle p-3 space-y-1 text-caption">
              <dt className="font-medium text-ink-primary">Work item outputs</dt>
              {Object.entries(detail.outputs).map(([key, value]) => (
                <div key={key} className="flex items-baseline justify-between gap-2">
                  <dt className="font-mono text-ink-muted">{key}</dt>
                  <dd className="font-mono text-ink-primary break-all">{value}</dd>
                </div>
              ))}
            </dl>
          ) : null}
          {canContinueAsInitiative ? (
            <div className="rounded-sm border border-border-subtle bg-surface-subtle/60 p-3 space-y-2.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-1.5 text-label font-medium text-ink-primary">
                  <GitBranch className="h-3.5 w-3.5 text-ink-muted" />
                  <span>Continue in an initiative</span>
                </div>
                {!connectOpen ? (
                  <Button
                    size="sm"
                    variant="secondary"
                    onClick={() => {
                      initiativeMutations.start.reset();
                      setConnectOpen(true);
                    }}
                  >
                    Connect initiative…
                  </Button>
                ) : null}
              </div>
              {connectOpen ? (
                <div className="space-y-2.5">
                  <p className="text-caption text-ink-muted">
                    Start a defined initiative from this request while preserving its work item ID
                    and revision history.
                  </p>
                  {definedInitiativesQuery.isLoading ? (
                    <LoadingSkeleton rows={1} label="Loading defined initiatives" />
                  ) : definedInitiativesQuery.isError ? (
                    <ErrorBanner
                      error={definedInitiativesQuery.error}
                      onRetry={() => void definedInitiativesQuery.refetch()}
                    />
                  ) : definedInitiatives.length === 0 ? (
                    <p className="text-caption text-ink-muted">
                      No defined initiatives are ready to start.{" "}
                      <Link
                        to="/work"
                        search={{ tab: "initiatives" }}
                        onClick={onClose}
                        className="text-tone-accent-fg hover:underline"
                      >
                        Create one in Initiatives →
                      </Link>
                    </p>
                  ) : (
                    <div className="flex flex-wrap items-end gap-2">
                      <label className="min-w-0 flex-1 text-caption text-ink-primary">
                        <span>Initiative to start</span>
                        <select
                          aria-label="Initiative to start"
                          className={field}
                          disabled={initiativeMutations.start.isPending}
                          value={effectiveInitiativeId}
                          onChange={(e) => setSelectedInitiativeId(e.target.value)}
                        >
                          {definedInitiatives.map((init) => (
                            <option key={init.id} value={init.id}>
                              {init.description ? `${init.id} — ${init.description}` : init.id}
                            </option>
                          ))}
                        </select>
                      </label>
                      <Button
                        size="sm"
                        variant="primary"
                        disabled={!effectiveInitiativeId || initiativeMutations.start.isPending}
                        onClick={() => {
                          if (!effectiveInitiativeId) return;
                          initiativeMutations.start.mutate(
                            {
                              id: effectiveInitiativeId,
                              workspace: detail.workspace,
                              work_item: detail.id,
                            },
                            {
                              onSuccess: () => {
                                setConnectOpen(false);
                                void detailQuery.refetch();
                              },
                            },
                          );
                        }}
                      >
                        {initiativeMutations.start.isPending ? "Starting…" : "Start initiative"}
                      </Button>
                    </div>
                  )}
                  {initiativeMutations.start.isError ? (
                    <ErrorBanner error={initiativeMutations.start.error} />
                  ) : null}
                </div>
              ) : null}
            </div>
          ) : null}
        </section>

        <section aria-label="Related runs and deliveries" className="space-y-2.5">
          <h3 className="text-title3 text-ink-primary">Related runs &amp; deliveries</h3>
          {detailQuery.isLoading ? (
            <LoadingSkeleton rows={2} label="Loading work item details" />
          ) : runs.length === 0 && !fallbackRunId ? (
            <p className="text-body text-ink-muted">No runs have started for this work item yet.</p>
          ) : (
            <ul className="divide-y divide-border-subtle border-y border-border-subtle">
              {runs.map((run) => (
                <li key={run.run_id} className="py-3 space-y-1.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono text-label text-ink-primary">
                        {shortRunId(run.run_id)}
                      </span>
                      <TonePill tone={statusTone(run.status)}>
                        {run.status.replaceAll("_", " ")}
                      </TonePill>
                      {run.outcome ? (
                        <TonePill tone={statusTone(run.outcome)}>
                          {run.outcome.replaceAll("_", " ")}
                        </TonePill>
                      ) : null}
                      {run.verified === true ? (
                        <TonePill tone="success">Verified</TonePill>
                      ) : run.verified === false ? (
                        <TonePill tone="warning">Verification failed</TonePill>
                      ) : (
                        <TonePill tone="neutral">No verification result</TonePill>
                      )}
                      <span className="font-mono text-caption text-ink-muted">{run.project}</span>
                      <span className="font-mono text-caption text-ink-muted">{run.workflow}</span>
                      {run.stage_id ? (
                        <TonePill tone="neutral">stage {run.stage_id}</TonePill>
                      ) : null}
                    </div>
                    <div className="flex flex-wrap items-center gap-3 text-label">
                      <Link
                        to="/runs/$runId"
                        params={{ runId: run.run_id }}
                        onClick={onClose}
                        className="text-tone-accent-fg hover:underline"
                      >
                        Open run →
                      </Link>
                      <Link
                        to="/runs/$runId"
                        params={{ runId: run.run_id }}
                        search={{ record: "receipt" }}
                        onClick={onClose}
                        className="text-ink-muted hover:text-ink-primary hover:underline"
                      >
                        Receipt →
                      </Link>
                    </div>
                  </div>
                  {isSafeHttpUrl(run.pr_url) ? (
                    <a
                      href={run.pr_url}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="inline-flex items-center gap-1 font-mono text-caption text-tone-accent-fg hover:underline break-all"
                    >
                      {run.pr_url}
                      <ExternalLink className="h-3 w-3 shrink-0" />
                    </a>
                  ) : null}
                </li>
              ))}
              {fallbackRunId ? (
                <li className="flex flex-wrap items-center justify-between gap-2 py-3">
                  <span className="font-mono text-label text-ink-primary">
                    {shortRunId(fallbackRunId)}
                  </span>
                  <div className="flex items-center gap-3 text-label">
                    <Link
                      to="/runs/$runId"
                      params={{ runId: fallbackRunId }}
                      onClick={onClose}
                      className="text-tone-accent-fg hover:underline"
                    >
                      Open run →
                    </Link>
                    <Link
                      to="/runs/$runId"
                      params={{ runId: fallbackRunId }}
                      search={{ record: "receipt" }}
                      onClick={onClose}
                      className="text-ink-muted hover:text-ink-primary hover:underline"
                    >
                      Receipt →
                    </Link>
                  </div>
                </li>
              ) : null}
            </ul>
          )}
        </section>

        {detail.initiative_id ? (
          <section aria-label="Related initiative stages" className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-title3 text-ink-primary">
                Initiative <span className="font-mono">{detail.initiative_id}</span>
              </h3>
              <Link
                to="/work"
                search={{ tab: "initiatives", initiative: detail.initiative_id }}
                onClick={onClose}
                className="text-label text-tone-accent-fg hover:underline"
              >
                Open initiative →
              </Link>
            </div>
            {initiativeQuery.isLoading ? (
              <LoadingSkeleton rows={1} label="Loading initiative stages" />
            ) : initiativeQuery.isError ? (
              <ErrorBanner error={initiativeQuery.error} />
            ) : initiative ? (
              <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                {initiative.stages.map((stage) => (
                  <li key={stage.id} className="py-2.5 space-y-1">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono text-label text-ink-primary">{stage.id}</span>
                        <TonePill tone={statusTone(stage.status)}>
                          {stage.status.replaceAll("_", " ")}
                        </TonePill>
                        <span className="text-caption text-ink-muted">
                          {stage.project_id} · {stage.operation ?? stage.workflow}
                        </span>
                      </div>
                      {stage.run_id ? (
                        <div className="flex items-center gap-3 text-caption">
                          <Link
                            to="/runs/$runId"
                            params={{ runId: stage.run_id }}
                            onClick={onClose}
                            className="font-mono text-tone-accent-fg hover:underline"
                          >
                            Run {shortRunId(stage.run_id)} →
                          </Link>
                          <Link
                            to="/runs/$runId"
                            params={{ runId: stage.run_id }}
                            search={{ record: "receipt" }}
                            onClick={onClose}
                            className="text-ink-muted hover:text-ink-primary hover:underline"
                          >
                            Receipt
                          </Link>
                        </div>
                      ) : null}
                    </div>
                    {isSafeHttpUrl(stage.pr_url) ? (
                      <a
                        href={stage.pr_url}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex items-center gap-1 font-mono text-caption text-tone-accent-fg hover:underline break-all"
                      >
                        {stage.pr_url}
                        <ExternalLink className="h-3 w-3 shrink-0" />
                      </a>
                    ) : null}
                  </li>
                ))}
              </ul>
            ) : null}
          </section>
        ) : null}

        <section aria-label="Revision history" className="space-y-2.5">
          <h3 className="text-title3 text-ink-primary">Revision history ({history.length})</h3>
          {detailQuery.isLoading ? (
            <LoadingSkeleton rows={2} label="Loading history" />
          ) : history.length === 0 ? (
            <p className="text-body text-ink-muted">No revision history entries recorded yet.</p>
          ) : (
            <ol className="divide-y divide-border-subtle border-y border-border-subtle">
              {history.map((entry) => (
                <li
                  key={`${entry.revision}-${entry.status}-${entry.kind}-${entry.actor ?? ""}-${entry.at_ms ?? ""}-${entry.run_id ?? ""}`}
                  className="py-3 space-y-1"
                >
                  <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
                    <span className="font-mono text-ink-primary">r{entry.revision}</span>
                    <TonePill tone={statusTone(entry.status)}>
                      {statusLabels[entry.status]}
                    </TonePill>
                    <span className="font-mono text-ink-muted">
                      {entry.kind.replaceAll("_", " ")}
                    </span>
                    {entry.actor ? <span>by {entry.actor}</span> : null}
                    {entry.project ? <span className="font-mono">{entry.project}</span> : null}
                    {entry.stage_id ? (
                      <TonePill tone="neutral">stage {entry.stage_id}</TonePill>
                    ) : null}
                    {entry.at_ms != null ? <span>{formatRelativeAge(entry.at_ms)}</span> : null}
                    {entry.run_id ? (
                      <Link
                        to="/runs/$runId"
                        params={{ runId: entry.run_id }}
                        onClick={onClose}
                        className="font-mono text-tone-accent-fg hover:underline"
                      >
                        Run {shortRunId(entry.run_id)} →
                      </Link>
                    ) : null}
                  </div>
                  {entry.summary ? (
                    <p className="text-body text-ink-body break-words">{entry.summary}</p>
                  ) : null}
                </li>
              ))}
            </ol>
          )}
        </section>
      </div>
    </EvidenceDrawer>
  );
}

/** Submits a request. The same one sent again keeps its key, so the server takes it once. */
function useSubmitWork(onSubmitted: () => void) {
  const qc = useQueryClient();
  const prior = useRef<{ intent: string; key: string } | null>(null);
  return useMutation({
    mutationFn: (params: Omit<WorkSubmitParams, "idempotency_key">) => {
      const intent = JSON.stringify(params);
      if (prior.current?.intent !== intent) {
        prior.current = { intent, key: crypto.getRandomValues(new Uint32Array(4)).join("-") };
      }
      return yuntaClient.call("work.submit", { ...params, idempotency_key: prior.current.key });
    },
    onSuccess: async () => {
      await qc.invalidateQueries({ queryKey: queryKeys.workItems });
      onSubmitted();
    },
  });
}

/** Why the server did not take a request, with the places to send it to when it asks for one. */
function SubmitRefusal({ submit }: { submit: ReturnType<typeof useSubmitWork> }) {
  return (
    <WhichPlace
      error={submit.error}
      onChoose={(place) => {
        if (submit.variables) submit.mutate({ ...submit.variables, ...place });
      }}
    />
  );
}

function NewWorkItem({
  workspace,
  activeProject,
  onClose,
}: {
  workspace: Workspace;
  activeProject: string;
  onClose: () => void;
}) {
  const availableContracts = useMemo(() => getAvailableOperationContracts(workspace), [workspace]);
  const [project, setProject] = useState(activeProject);
  const [operation, setOperation] = useState("");
  const [operationInputs, setOperationInputs] = useState<Record<string, string>>({});
  const [continueLocally, setContinueLocally] = useState(false);
  const [workflow, setWorkflow] = useState("");
  const [request, setRequest] = useState("");
  const local = !operation || continueLocally;
  const workflows = useWorkflows(local && Boolean(project), project);
  const submit = useSubmitWork(onClose);

  const selectedContract = availableContracts.find((contract) => contract.name === operation);
  const declaredInputKeys = (selectedContract?.inputs ?? []).filter((key) => key !== "request");
  const valid =
    request.trim() &&
    (!local || workflow.trim()) &&
    (!local || !project || workspace.projects.includes(project)) &&
    (!operation || (Boolean(selectedContract) && (!local || project)));

  return (
    <ModalDialog
      open
      title="New work item"
      description={`Submit a request to ${workspace.name}. Starting a run requires a separate review.`}
      onOpenChange={onClose}
      dismissDisabled={submit.isPending}
      footer={
        <>
          <Button disabled={submit.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            type="submit"
            variant="primary"
            form="new-work-item"
            disabled={!valid || submit.isPending}
          >
            {submit.isPending ? "Submitting…" : "Submit request"}
          </Button>
        </>
      }
    >
      <form
        id="new-work-item"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || submit.isPending) return;
          const inputsPayload: Record<string, string> = {};
          if (operation) {
            for (const key of declaredInputKeys) {
              const rawVal = operationInputs[key]?.trim();
              if (rawVal) inputsPayload[key] = rawVal;
            }
          }
          const hasInputs = Object.keys(inputsPayload).length > 0;
          submit.mutate({
            workspace: workspace.id,
            request: request.trim(),
            workflow: local ? workflow.trim() : "",
            ...(local && project ? { project } : {}),
            ...(operation ? { operation } : {}),
            ...(hasInputs ? { inputs: inputsPayload } : {}),
          });
        }}
      >
        <fieldset disabled={submit.isPending} className="space-y-4 text-label text-ink-primary">
          {availableContracts.length > 0 ? (
            <label className="block">
              Team operation
              <select
                className={field}
                value={operation}
                onChange={(e) => {
                  setOperation(e.target.value);
                  setOperationInputs({});
                }}
              >
                <option value="">Local workflow only</option>
                {availableContracts.map((contract) => (
                  <option key={contract.name} value={contract.name}>
                    {contract.name}
                  </option>
                ))}
              </select>
            </label>
          ) : null}
          {operation ? (
            <div className="space-y-3">
              <p className="text-body text-ink-muted">
                The owning team reviews your request and runs its own workflow.
              </p>
              {selectedContract && selectedContract.outputs.length > 0 ? (
                <p className="text-caption text-ink-muted">
                  Declared outputs:{" "}
                  <span className="font-mono text-ink-primary">
                    {selectedContract.outputs.join(", ")}
                  </span>
                </p>
              ) : null}
              {declaredInputKeys.length > 0 ? (
                <div className="space-y-2.5 rounded-sm border border-border-subtle bg-surface-subtle/50 p-3">
                  <p className="text-caption font-medium text-ink-primary">Operation inputs</p>
                  {declaredInputKeys.map((inputKey) => (
                    <label key={inputKey} className="block text-label text-ink-primary">
                      <span className="font-mono">{inputKey}</span>
                      <input
                        className={field}
                        placeholder={`Value for ${inputKey}`}
                        value={operationInputs[inputKey] ?? ""}
                        onChange={(e) =>
                          setOperationInputs((prev) => ({
                            ...prev,
                            [inputKey]: e.target.value,
                          }))
                        }
                      />
                    </label>
                  ))}
                </div>
              ) : null}
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={continueLocally}
                  onChange={(e) => setContinueLocally(e.target.checked)}
                />
                Continue with a local workflow after success
              </label>
            </div>
          ) : null}
          {local ? (
            <>
              <label className="block">
                Target project
                <select
                  className={field}
                  value={project}
                  required={Boolean(operation)}
                  onChange={(e) => {
                    setProject(e.target.value);
                    setWorkflow("");
                  }}
                >
                  <option value="">
                    {operation ? "Choose a project" : "Resolve from workspace"}
                  </option>
                  {workspace.projects.map((id) => (
                    <option key={id} value={id}>
                      {id}
                    </option>
                  ))}
                </select>
              </label>
              <label className="block">
                Local workflow
                <input
                  className={field}
                  required
                  list="local-workflows"
                  value={workflow}
                  onChange={(e) => setWorkflow(e.target.value)}
                />
                <datalist id="local-workflows">
                  {project
                    ? workflows.data?.items.map((w) => <option key={w.name} value={w.name} />)
                    : null}
                </datalist>
              </label>
              {project && workflows.isError ? (
                <ErrorBanner error={workflows.error} onRetry={() => void workflows.refetch()} />
              ) : null}
            </>
          ) : null}
          <label className="block">
            Request
            <textarea
              className={field}
              required
              rows={4}
              value={request}
              onChange={(e) => setRequest(e.target.value)}
            />
          </label>
          {submit.isError ? <SubmitRefusal submit={submit} /> : null}
        </fieldset>
      </form>
    </ModalDialog>
  );
}

export function WorkItemList({
  items,
  canSubmitWork,
  activeWorkspace,
  onRespond,
}: {
  onRespond?: ((item: WorkItem) => void) | undefined;
  items: readonly WorkItem[];
  canSubmitWork: boolean;
  activeWorkspace: string | null;
}) {
  const [inspectingItemId, setInspectingItemId] = useState<string | null>(null);
  const inspectingItem = inspectingItemId
    ? (items.find((candidate) => candidate.id === inspectingItemId) ?? null)
    : null;

  return (
    <>
      <ul className="divide-y divide-border-subtle border-y border-border-subtle">
        {items.map((item) => (
          <WorkItemRow
            key={item.id}
            item={item}
            canRespond={canSubmitWork && item.can_respond}
            onInspect={() => setInspectingItemId(item.id)}
            onRespond={onRespond}
          />
        ))}
      </ul>
      {inspectingItem ? (
        <WorkItemDetailDrawer
          key={inspectingItem.id}
          item={inspectingItem}
          activeWorkspace={activeWorkspace}
          canRun={canSubmitWork}
          onClose={() => setInspectingItemId(null)}
        />
      ) : null}
    </>
  );
}

function WorkItemRow({
  item,
  canRespond,
  onInspect,
  onRespond,
}: {
  onRespond?: ((item: WorkItem) => void) | undefined;
  item: WorkItem;
  canRespond: boolean;
  onInspect: () => void;
}) {
  const qc = useQueryClient();
  const bridges = useKnownBridges();
  const [reviewing, setReviewing] = useState(false);
  const accept = item.status === "requested";
  const reviewable = canRespond && (item.status === "ready" || accept);
  useEffect(() => {
    if (!reviewable) {
      setReviewing(false);
    }
  }, [reviewable]);
  const preflight = useRunPreflight(
    {
      workflow: item.workflow,
      ...(item.project ? { project: item.project } : {}),
      ...(item.workspace ? { workspace: item.workspace } : {}),
    },
    reviewing && reviewable && Boolean(item.project),
  );
  const response = useMutation({
    mutationFn: (params: WorkRespondParams) => yuntaClient.call("work.respond", params),
    onSuccess: async (result) => {
      setReviewing(false);
      onRespond?.(result);
      if (result.run_id) void qc.invalidateQueries({ queryKey: ["runs"] });
      await qc.invalidateQueries({ queryKey: queryKeys.workItems });
      void qc.invalidateQueries({ queryKey: ["workItemDetail"] });
    },
  });
  const busy = response.isPending;
  const report = preflight.isPlaceholderData ? undefined : preflight.data;
  const wrongTarget =
    report?.ok &&
    (report.target?.workspace !== item.workspace || report.target.project_id !== item.project);
  return (
    <li className="space-y-2 py-4">
      <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
        <TonePill tone={canRespond ? "accent" : "neutral"}>{statusLabels[item.status]}</TonePill>
        {item.operation ? (
          <span className="text-ink-primary">Operation {item.operation}</span>
        ) : null}
        <span>
          {item.workspace}
          {item.project ? ` / ${item.project}` : ""}
        </span>
        {item.workflow ? <span>{item.workflow}</span> : null}
        {item.source ? <span>via {sourceTitle(item.source, bridges)}</span> : null}
        <span>by {item.actor}</span>
        {item.initiative_id ? (
          <Link
            to="/work"
            search={{ tab: "initiatives", initiative: item.initiative_id }}
            className="text-tone-accent-fg hover:underline"
          >
            Initiative {item.initiative_id}
          </Link>
        ) : null}
      </div>
      <p className="whitespace-pre-wrap break-words text-body text-ink-primary">{item.request}</p>
      <div className="flex flex-wrap items-center gap-2">
        <span
          className="mr-auto max-w-40 truncate font-mono text-caption text-ink-muted"
          title={item.id}
        >
          {item.id}
        </span>
        <Button size="sm" variant="ghost" aria-label={`History for ${item.id}`} onClick={onInspect}>
          <History className="h-3.5 w-3.5" />
          History
        </Button>
        {item.run_id ? (
          <Link
            to="/runs/$runId"
            params={{ runId: item.run_id }}
            className="text-label text-tone-accent-fg hover:underline"
          >
            Run {shortRunId(item.run_id)} →
          </Link>
        ) : null}
        {canRespond && item.status === "needs_selection"
          ? item.choices.map((project) => (
              <Button
                key={project}
                aria-label={
                  project === item.suggested_project
                    ? `Select ${project} (suggested)`
                    : `Select ${project}`
                }
                size="sm"
                disabled={busy}
                onClick={() => response.mutate({ id: item.id, action: "select", project })}
              >
                Select {project}
                {project === item.suggested_project ? (
                  <TonePill tone="accent">Suggested</TonePill>
                ) : null}
              </Button>
            ))
          : null}
        {reviewable ? (
          <Button size="sm" onClick={() => setReviewing(true)}>
            {accept ? "Review request" : "Review and start"}
          </Button>
        ) : null}
      </div>
      {response.isError && !reviewing ? <ErrorBanner error={response.error} /> : null}
      {reviewing && reviewable ? (
        <ModalDialog
          open
          title={accept ? "Review team request" : "Review work item"}
          description={`${item.workspace} / ${item.project} · ${item.workflow}`}
          onOpenChange={setReviewing}
          dismissDisabled={busy}
          footer={
            <>
              {accept ? (
                <Button
                  variant="danger"
                  className="mr-auto"
                  disabled={busy}
                  onClick={() => response.mutate({ id: item.id, action: "decline" })}
                >
                  Decline
                </Button>
              ) : null}
              <Button onClick={() => setReviewing(false)} disabled={busy}>
                Cancel
              </Button>
              <Button
                variant="primary"
                disabled={
                  busy ||
                  !item.project ||
                  wrongTarget ||
                  preflight.isFetching ||
                  preflight.isError ||
                  !report?.ok
                }
                onClick={() =>
                  response.mutate({ id: item.id, action: accept ? "accept" : "start" })
                }
              >
                <Check className="h-3.5 w-3.5" />
                {accept ? "Accept and run" : "Start run"}
              </Button>
            </>
          }
        >
          <div className="space-y-3">
            <p className="text-body text-ink-primary whitespace-pre-wrap break-words">
              {item.request}
            </p>
            <OperationInputs
              inputs={item.operation_inputs}
              description={
                accept
                  ? "Review these requester-submitted values before accepting and running."
                  : "Exact values submitted with this work item."
              }
            />
            {preflight.isLoading ? <LoadingSkeleton rows={1} label="Checking target" /> : null}
            {preflight.isError ? (
              <ErrorBanner error={preflight.error} onRetry={() => void preflight.refetch()} />
            ) : null}
            {wrongTarget ? (
              <p role="alert" className="text-label text-tone-danger-fg">
                The preview does not match this work item.
              </p>
            ) : null}
            {report?.target ? <RunTarget target={report.target} /> : null}
            {report?.issues.map((issue) => (
              <p
                key={`${issue.kind.code}:${issue.message}`}
                role="alert"
                className="text-label text-tone-danger-fg"
              >
                {issue.message}
              </p>
            ))}
            {report?.warnings.map((warning) => (
              <p key={warning} className="text-label text-tone-warning-fg">
                <Words of={warning} />
              </p>
            ))}
            {response.isError ? <ErrorBanner error={response.error} /> : null}
          </div>
        </ModalDialog>
      ) : null}
    </li>
  );
}
