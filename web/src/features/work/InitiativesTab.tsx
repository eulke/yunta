import { Link } from "@tanstack/react-router";
import { Check, ExternalLink, Link2, OctagonX, Pause, Play, Plus, X } from "lucide-react";
import { useMemo, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog, type SemanticTone, TonePill } from "../../components/ui";
import { WhichPlace } from "../../components/WhichPlace";
import { formatRelativeAge, shortRunId } from "../../lib/format";
import { parseProjectEntry, useActiveProject } from "../../lib/project";
import { getAvailableOperationContracts } from "../../lib/workspaceAccess";
import { hasMinimumRole } from "../../protocol/client";
import type {
  InitiativeCheckResult,
  InitiativeSpec,
  InitiativeStageSpec,
  InitiativeStageStatus,
  InitiativeState,
  StageWaitFor,
  UpstreamNoChangesPolicy,
} from "../../protocol/generated";
import {
  useInitiativeMutations,
  useInitiatives,
  useMaintenanceState,
  useProjects,
  useWorkItems,
  useWorkspaceAccess,
  useWorkspaceWorkflows,
} from "../../protocol/queries";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";
import {
  buildUpstreamPlaceholderTokens,
  type StageDraft,
  validateInitiativeStageInputs,
} from "./initiativePlan";

function initiativeTone(state: InitiativeState | InitiativeStageStatus): SemanticTone {
  switch (state) {
    case "completed":
    case "succeeded":
      return "success";
    case "running":
      return "info";
    case "paused":
    case "merged_needs_compensation":
      return "warning";
    case "failed":
    case "aborted":
      return "danger";
    case "defined":
    case "pending":
    case "no_changes":
    case "skipped":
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

export function InitiativesTab({ initiativeId }: { initiativeId?: string | undefined }) {
  const { activeWorkspace } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const listQuery = useInitiatives(workspaceReady);
  const workspaceAccess = useWorkspaceAccess(workspaceReady);
  const mutations = useInitiativeMutations();
  const [abortId, setAbortId] = useState<string | null>(null);
  const [startFromRequestId, setStartFromRequestId] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  const hasWorkspaceRunAccess =
    activeWorkspace === null ||
    (!workspaceAccess.catalog.isError &&
      Boolean(workspaceAccess.workspace) &&
      workspaceAccess.runnableProjects.length > 0);
  const canMutate = hasMinimumRole(initQuery.data?.role, "runner") && hasWorkspaceRunAccess;

  if (maintenanceReason) {
    return <MaintenanceNotice reason={maintenanceReason} />;
  }
  if (!workspaceReady || listQuery.isLoading) {
    return <LoadingSkeleton rows={2} label="Loading initiatives" />;
  }
  if (listQuery.isError) {
    return <ErrorBanner error={listQuery.error} onRetry={() => void listQuery.refetch()} />;
  }

  const initiatives = (listQuery.data?.initiatives ?? []).filter(
    (item) => !initiativeId || item.id === initiativeId,
  );
  const back = initiativeId ? (
    <Link
      to="/work"
      search={{ tab: "initiatives" }}
      className="text-label text-tone-accent-fg hover:underline"
    >
      All initiatives
    </Link>
  ) : null;

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3">
          {back}
          {!initiativeId ? (
            <p className="text-body text-ink-muted">
              Coordinate multi-repository workflow and operation stages with explicit outputs.
            </p>
          ) : null}
        </div>
        {canMutate && !initiativeId ? (
          <Button variant="secondary" size="sm" onClick={() => setCreating(true)}>
            <Plus className="h-3.5 w-3.5" />
            New initiative
          </Button>
        ) : null}
      </div>

      {mutations.start.isError ? (
        <WhichPlace
          error={mutations.start.error}
          onChoose={(place) => {
            const { variables } = mutations.start;
            if (variables) mutations.start.mutate({ ...variables, ...place });
          }}
        />
      ) : null}
      {mutations.pause.isError ? <ErrorBanner error={mutations.pause.error} /> : null}
      {mutations.resume.isError ? <ErrorBanner error={mutations.resume.error} /> : null}
      {!abortId && mutations.abort.isError ? <ErrorBanner error={mutations.abort.error} /> : null}

      {initiatives.length === 0 ? (
        <EmptyState
          title={initiativeId ? "Initiative unavailable" : "No initiatives defined"}
          description={
            initiativeId
              ? "This initiative is unavailable to your account."
              : "Multi-repository initiatives coordinate workflow stages and team operations across repositories."
          }
          action={
            initiativeId ? (
              back
            ) : canMutate ? (
              <Button variant="primary" size="sm" onClick={() => setCreating(true)}>
                <Plus className="h-3.5 w-3.5" />
                New initiative
              </Button>
            ) : undefined
          }
        />
      ) : (
        initiatives.map((init) => (
          <section
            key={init.id}
            className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
          >
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div>
                <div className="flex flex-wrap items-center gap-2">
                  <h2 className="text-title3 text-ink-primary">{init.id}</h2>
                  <TonePill tone={initiativeTone(init.state)}>
                    {init.state.replaceAll("_", " ")}
                  </TonePill>
                  <span className="text-caption text-ink-muted">
                    Updated {formatRelativeAge(init.updated_at_ms)}
                  </span>
                </div>
                {init.description ? (
                  <p className="mt-1 text-body text-ink-muted">{init.description}</p>
                ) : null}
              </div>

              {canMutate ? (
                <div className="flex items-center gap-1.5">
                  {init.state === "defined" ? (
                    <>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => {
                          mutations.start.reset();
                          setStartFromRequestId(init.id);
                        }}
                      >
                        <Link2 className="h-3.5 w-3.5" />
                        From request…
                      </Button>
                      <Button
                        variant="primary"
                        size="sm"
                        onClick={() => mutations.start.mutate({ id: init.id })}
                      >
                        <Play className="h-3.5 w-3.5" />
                        Start
                      </Button>
                    </>
                  ) : null}
                  {init.state === "running" ? (
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => mutations.pause.mutate(init.id)}
                    >
                      <Pause className="h-3.5 w-3.5" />
                      Pause
                    </Button>
                  ) : null}
                  {init.state === "paused" ? (
                    <Button
                      variant="primary"
                      size="sm"
                      onClick={() => mutations.resume.mutate(init.id)}
                    >
                      <Play className="h-3.5 w-3.5" />
                      Resume
                    </Button>
                  ) : null}
                  {init.state === "running" || init.state === "paused" ? (
                    <Button variant="ghost" size="sm" onClick={() => setAbortId(init.id)}>
                      <OctagonX className="h-3.5 w-3.5 text-tone-danger-fg" />
                      Abort
                    </Button>
                  ) : null}
                </div>
              ) : null}
            </div>

            <div className="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-3">
              {init.stages.map((stage) => {
                const outputEntries = Object.entries(stage.outputs ?? {});
                return (
                  <div
                    key={stage.id}
                    className="rounded-sm border border-border-subtle bg-surface-subtle p-3 space-y-1.5"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-mono text-label text-ink-primary truncate">
                        {stage.id}
                      </span>
                      <TonePill tone={initiativeTone(stage.status)}>
                        {stage.status.replaceAll("_", " ")}
                      </TonePill>
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5 text-caption text-ink-muted">
                      <span className="font-mono text-ink-body">{stage.project_id}</span>
                      <span>·</span>
                      {stage.operation ? (
                        <TonePill tone="info">operation {stage.operation}</TonePill>
                      ) : (
                        <span className="font-mono">{stage.workflow}</span>
                      )}
                      {stage.operation_status ? (
                        <TonePill tone="neutral">
                          {stage.operation_status.replaceAll("_", " ")}
                        </TonePill>
                      ) : null}
                    </div>
                    {stage.failure_reason ? (
                      <p className="text-caption text-tone-danger-fg break-words">
                        {stage.failure_reason}
                      </p>
                    ) : null}
                    {stage.run_id ? (
                      <div className="flex items-center gap-3 text-caption">
                        <Link
                          to="/runs/$runId"
                          params={{ runId: stage.run_id }}
                          className="font-mono text-tone-accent-fg hover:underline"
                        >
                          Run {shortRunId(stage.run_id)} →
                        </Link>
                        <Link
                          to="/runs/$runId"
                          params={{ runId: stage.run_id }}
                          search={{ record: "receipt" }}
                          className="text-ink-muted hover:text-ink-primary hover:underline"
                        >
                          Receipt →
                        </Link>
                      </div>
                    ) : null}
                    {stage.pr_url ? (
                      isSafeHttpUrl(stage.pr_url) ? (
                        <a
                          href={stage.pr_url}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="inline-flex max-w-full items-center gap-1 truncate font-mono text-caption text-tone-accent-fg hover:underline"
                        >
                          <span className="truncate">{stage.pr_url}</span>
                          <ExternalLink className="h-3 w-3 shrink-0" />
                        </a>
                      ) : (
                        <p className="truncate font-mono text-caption text-ink-muted">
                          {stage.pr_url}
                        </p>
                      )
                    ) : null}
                    {stage.merge_sha || stage.head_sha ? (
                      <p className="font-mono text-caption text-ink-muted">
                        {stage.merge_sha
                          ? `merge ${stage.merge_sha.slice(0, 10)}`
                          : `head ${stage.head_sha?.slice(0, 10)}`}
                      </p>
                    ) : null}
                    {outputEntries.length > 0 ? (
                      <dl className="border-t border-border-subtle pt-1.5 space-y-0.5 text-caption">
                        {outputEntries.map(([key, value]) => (
                          <div key={key} className="flex items-baseline justify-between gap-2">
                            <dt className="font-mono text-ink-muted">{key}</dt>
                            <dd className="truncate font-mono text-ink-primary" title={value}>
                              {value}
                            </dd>
                          </div>
                        ))}
                      </dl>
                    ) : null}
                  </div>
                );
              })}
            </div>
          </section>
        ))
      )}

      {creating ? (
        <CreateInitiativeDialog
          key={activeWorkspace ?? "__global__"}
          activeWorkspace={activeWorkspace}
          onClose={() => setCreating(false)}
        />
      ) : null}

      {startFromRequestId ? (
        <StartInitiativeFromRequestModal
          initiativeId={startFromRequestId}
          activeWorkspace={activeWorkspace}
          actorId={initQuery.data?.actor_id}
          onClose={() => setStartFromRequestId(null)}
        />
      ) : null}

      <ConfirmModal
        open={Boolean(abortId)}
        onOpenChange={(open) => {
          if (!open) {
            setAbortId(null);
            mutations.abort.reset();
          }
        }}
        title={`Abort initiative ${abortId ?? ""}`}
        description="Aborts active stages and prepares compensation reverts for already-delivered stages."
        confirmLabel="Abort initiative"
        confirmTone="danger"
        busy={mutations.abort.isPending}
        onConfirm={() => {
          if (!abortId) return;
          mutations.abort.mutate(abortId, { onSuccess: () => setAbortId(null) });
        }}
      >
        {mutations.abort.isError ? <ErrorBanner error={mutations.abort.error} /> : null}
        <p>This action stops every in-flight stage under this initiative.</p>
      </ConfirmModal>
    </div>
  );
}

function StartInitiativeFromRequestModal({
  initiativeId,
  activeWorkspace,
  actorId,
  onClose,
}: {
  initiativeId: string;
  activeWorkspace: string | null;
  actorId: string | undefined;
  onClose: () => void;
}) {
  const itemsQuery = useWorkItems(activeWorkspace);
  const mutations = useInitiativeMutations();
  const [selectedWorkItemId, setSelectedWorkItemId] = useState("");

  const eligibleItems = useMemo(
    () =>
      (itemsQuery.data?.items ?? []).filter(
        (item) =>
          !item.initiative_id &&
          !item.operation &&
          (!actorId || item.actor === actorId) &&
          (!activeWorkspace || item.workspace === activeWorkspace),
      ),
    [itemsQuery.data?.items, actorId, activeWorkspace],
  );
  const selectedItem =
    eligibleItems.find((item) => item.id === selectedWorkItemId) ?? eligibleItems[0] ?? null;

  return (
    <ModalDialog
      open
      title={`Start ${initiativeId} from request`}
      description="Connect an existing work item so its ID, origin, and revision history continue seamlessly into this initiative."
      onOpenChange={onClose}
      dismissDisabled={mutations.start.isPending}
      footer={
        <>
          <Button variant="secondary" disabled={mutations.start.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="primary"
            disabled={!selectedItem || mutations.start.isPending}
            onClick={() => {
              if (!selectedItem) return;
              mutations.start.mutate(
                {
                  id: initiativeId,
                  workspace: selectedItem.workspace,
                  work_item: selectedItem.id,
                },
                { onSuccess: () => onClose() },
              );
            }}
          >
            {mutations.start.isPending ? "Starting…" : "Start with request"}
          </Button>
        </>
      }
    >
      <div className="space-y-3">
        {itemsQuery.isLoading ? <LoadingSkeleton rows={2} label="Loading work items" /> : null}
        {itemsQuery.isError ? (
          <ErrorBanner error={itemsQuery.error} onRetry={() => void itemsQuery.refetch()} />
        ) : null}
        {itemsQuery.isSuccess && eligibleItems.length === 0 ? (
          <p className="rounded-sm bg-surface-subtle p-3 text-body text-ink-muted">
            No eligible standalone work items found in this workspace. Submit a request first or
            start the initiative directly.
          </p>
        ) : null}
        {eligibleItems.length > 0 ? (
          <label className={FORM_LABEL_CLASS}>
            <span>Work item to continue</span>
            <select
              aria-label="Work item to continue"
              className={FORM_FIELD_CLASS}
              disabled={mutations.start.isPending}
              value={selectedItem?.id ?? ""}
              onChange={(e) => setSelectedWorkItemId(e.target.value)}
            >
              {eligibleItems.map((item) => (
                <option key={item.id} value={item.id}>
                  {item.id} — {item.request.slice(0, 80)}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        {mutations.start.isError ? <ErrorBanner error={mutations.start.error} /> : null}
      </div>
    </ModalDialog>
  );
}

function CreateInitiativeDialog({
  activeWorkspace,
  onClose,
}: {
  activeWorkspace: string | null;
  onClose: () => void;
}) {
  const { activeProject } = useActiveProject();
  const mutations = useInitiativeMutations();
  const workflowsQuery = useWorkspaceWorkflows(activeWorkspace, Boolean(activeWorkspace));
  const workspaceAccess = useWorkspaceAccess(true, { workflows: workflowsQuery.data?.items });
  const projectsQuery = useProjects(activeWorkspace === null);

  const workspace = workspaceAccess.workspace;
  const projectOptions = useMemo(() => {
    if (activeWorkspace !== null) {
      return workspaceAccess.runnableProjects;
    }
    return (projectsQuery.data?.items ?? [])
      .map((entry) => parseProjectEntry(entry).id)
      .filter((id) => id.length > 0);
  }, [activeWorkspace, workspaceAccess.runnableProjects, projectsQuery.data?.items]);

  const availableContracts = useMemo(() => getAvailableOperationContracts(workspace), [workspace]);
  const contractsByName = useMemo(
    () => new Map(availableContracts.map((contract) => [contract.name, contract])),
    [availableContracts],
  );
  const availableOperations = useMemo(
    () => availableContracts.map((contract) => contract.name),
    [availableContracts],
  );

  const defaultProject =
    activeProject && projectOptions.includes(activeProject)
      ? activeProject
      : (projectOptions[0] ?? "");

  const nextRowKey = useRef(1);
  const [id, setId] = useState("");
  const [description, setDescription] = useState("");
  const [checkResult, setCheckResult] = useState<InitiativeCheckResult | null>(null);
  const [stages, setStages] = useState<StageDraft[]>([
    {
      rowKey: 0,
      id: "stage-1",
      kind: availableOperations.length > 0 ? "operation" : "workflow",
      project_id: defaultProject,
      workflow: "",
      operation: availableOperations[0] ?? "",
      wait_for: "merged",
      on_upstream_no_changes: "skip",
      after: [],
      inputs: [],
    },
  ]);

  const buildSpec = (): InitiativeSpec => {
    const builtStages: InitiativeStageSpec[] = stages.map((stage) => {
      const inputsMap: Record<string, string> = {};
      for (const row of stage.inputs) {
        const k = row.key.trim();
        if (k) inputsMap[k] = row.value;
      }
      const hasInputs = Object.keys(inputsMap).length > 0;
      const after = stage.after.filter((dep) => dep !== stage.id);

      if (stage.kind === "operation") {
        return {
          id: stage.id.trim(),
          project_id: stage.project_id.trim(),
          operation: stage.operation.trim(),
          ...(after.length > 0 ? { after } : {}),
          ...(hasInputs ? { inputs: inputsMap } : {}),
        };
      }

      return {
        id: stage.id.trim(),
        project_id: stage.project_id.trim(),
        workflow: stage.workflow.trim(),
        wait_for: stage.wait_for,
        on_upstream_no_changes: stage.on_upstream_no_changes,
        ...(after.length > 0 ? { after } : {}),
        ...(hasInputs ? { inputs: inputsMap } : {}),
      };
    });

    return {
      id: id.trim(),
      ...(description.trim() ? { description: description.trim() } : {}),
      stages: builtStages,
    };
  };

  const updateStage = (rowKey: number, patch: Partial<StageDraft>) => {
    setCheckResult(null);
    setStages((prev) =>
      prev.map((stage) => (stage.rowKey === rowKey ? { ...stage, ...patch } : stage)),
    );
  };

  const addStage = (kind: "workflow" | "operation") => {
    setCheckResult(null);
    const key = nextRowKey.current++;
    const previousId = stages.at(-1)?.id.trim();
    setStages((prev) => [
      ...prev,
      {
        rowKey: key,
        id: `stage-${prev.length + 1}`,
        kind,
        project_id: defaultProject,
        workflow: "",
        operation: kind === "operation" ? (availableOperations[0] ?? "") : "",
        wait_for: "merged",
        on_upstream_no_changes: "skip",
        after: previousId ? [previousId] : [],
        inputs: [],
      },
    ]);
  };

  const removeStage = (rowKey: number) => {
    setCheckResult(null);
    const removed = stages.find((s) => s.rowKey === rowKey);
    setStages((prev) =>
      prev
        .filter((stage) => stage.rowKey !== rowKey)
        .map((stage) => ({
          ...stage,
          after: removed ? stage.after.filter((dep) => dep !== removed.id) : stage.after,
        })),
    );
  };

  const stageIds = stages.map((s) => s.id.trim());
  const hasDuplicateStageId =
    new Set(stageIds.filter(Boolean)).size !== stageIds.filter(Boolean).length;
  const inputValidationErrors = useMemo(
    () => validateInitiativeStageInputs(stages, contractsByName),
    [stages, contractsByName],
  );
  const stagesValid =
    stages.length > 0 &&
    !hasDuplicateStageId &&
    inputValidationErrors.length === 0 &&
    stages.every(
      (stage) =>
        stage.id.trim() &&
        stage.project_id.trim() &&
        projectOptions.includes(stage.project_id.trim()) &&
        (stage.kind === "operation" ? stage.operation.trim() : stage.workflow.trim()),
    );
  const valid = Boolean(id.trim() && stagesValid);
  const busy = mutations.define.isPending || mutations.check.isPending;

  return (
    <ModalDialog
      open
      maxWidthClass="max-w-[46rem]"
      title="New initiative"
      description="Define ordered workflow and operation stages and pass upstream outputs into downstream inputs."
      onOpenChange={onClose}
      dismissDisabled={busy}
      footer={
        <>
          <Button
            variant="secondary"
            className="mr-auto"
            disabled={!valid || busy}
            onClick={() => {
              setCheckResult(null);
              mutations.check.mutate(
                { spec: buildSpec() },
                { onSuccess: (res) => setCheckResult(res) },
              );
            }}
          >
            {mutations.check.isPending ? "Checking…" : "Check plan"}
          </Button>
          <Button variant="secondary" disabled={busy} onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="create-initiative-form"
            disabled={!valid || busy}
          >
            {mutations.define.isPending ? "Creating…" : "Create initiative"}
          </Button>
        </>
      }
    >
      <form
        id="create-initiative-form"
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || busy) return;
          mutations.define.mutate({ spec: buildSpec() }, { onSuccess: () => onClose() });
        }}
      >
        <div className="grid gap-3 sm:grid-cols-2">
          <label className={FORM_LABEL_CLASS}>
            <span>Initiative ID</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              pattern="[a-z0-9_\-]+"
              placeholder="refund-rollout"
              value={id}
              onChange={(e) => {
                setId(e.target.value);
                setCheckResult(null);
              }}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Description (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              placeholder="Run payments operation then update storefront"
              value={description}
              onChange={(e) => {
                setDescription(e.target.value);
                setCheckResult(null);
              }}
            />
          </label>
        </div>

        {hasDuplicateStageId ? (
          <p role="alert" className="text-label text-tone-danger-fg">
            Each stage must have a unique stage ID.
          </p>
        ) : null}

        {inputValidationErrors.length > 0 ? (
          <div
            role="alert"
            className="rounded-sm border border-tone-danger-border bg-tone-danger-bg/50 p-3 text-caption text-tone-danger-fg space-y-1"
          >
            <p className="font-medium">Fix stage inputs and placeholders before continuing:</p>
            <ul className="list-disc pl-4 space-y-0.5">
              {inputValidationErrors.map((err) => (
                <li key={err}>{err}</li>
              ))}
            </ul>
          </div>
        ) : null}

        <div className="space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-label font-medium text-ink-primary">Stages ({stages.length})</h3>
            <div className="flex flex-wrap items-center gap-2">
              <Button size="sm" variant="secondary" onClick={() => addStage("workflow")}>
                <Plus className="h-3.5 w-3.5" />
                Add workflow stage
              </Button>
              <Button size="sm" variant="secondary" onClick={() => addStage("operation")}>
                <Plus className="h-3.5 w-3.5" />
                Add operation stage
              </Button>
            </div>
          </div>

          {stages.map((stage, stageIndex) => {
            const otherStages = stages.filter((other) => other.rowKey !== stage.rowKey);
            const contract = stage.operation
              ? contractsByName.get(stage.operation.trim())
              : undefined;
            const projectWorkflows = (workflowsQuery.data?.items ?? []).filter(
              (item) =>
                (!stage.project_id || item.project === stage.project_id) && item.can_run !== false,
            );
            const upstreamTokens = buildUpstreamPlaceholderTokens(stage, stages, contractsByName);

            return (
              <fieldset
                key={stage.rowKey}
                className="rounded-sm border border-border-subtle bg-surface-subtle/50 p-3.5 space-y-3"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <legend className="text-label font-medium text-ink-primary">
                    Stage {stageIndex + 1} · {stage.kind === "operation" ? "Operation" : "Workflow"}
                  </legend>
                  <div className="flex items-center gap-2">
                    <select
                      aria-label={`Stage ${stageIndex + 1} kind`}
                      className="rounded-sm border border-border-default bg-surface-base px-2 py-1 text-caption text-ink-primary"
                      value={stage.kind}
                      onChange={(e) =>
                        updateStage(stage.rowKey, {
                          kind: e.target.value as "workflow" | "operation",
                        })
                      }
                    >
                      <option value="workflow">Workflow stage</option>
                      <option value="operation">Operation stage</option>
                    </select>
                    {stages.length > 1 ? (
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Remove stage ${stage.id || stageIndex + 1}`}
                        onClick={() => removeStage(stage.rowKey)}
                      >
                        <X className="h-3.5 w-3.5" />
                      </Button>
                    ) : null}
                  </div>
                </div>

                <div className="grid gap-3 sm:grid-cols-3">
                  <label className={FORM_LABEL_CLASS}>
                    <span>Stage ID</span>
                    <input
                      className={FORM_FIELD_CLASS}
                      required
                      value={stage.id}
                      onChange={(e) => updateStage(stage.rowKey, { id: e.target.value })}
                    />
                  </label>
                  <label className={FORM_LABEL_CLASS}>
                    <span>{stage.kind === "operation" ? "Consumer project" : "Project"}</span>
                    <select
                      className={FORM_FIELD_CLASS}
                      required
                      value={stage.project_id}
                      onChange={(e) => updateStage(stage.rowKey, { project_id: e.target.value })}
                    >
                      <option value="">Choose a project</option>
                      {stage.project_id && !projectOptions.includes(stage.project_id) ? (
                        <option value={stage.project_id}>{stage.project_id}</option>
                      ) : null}
                      {projectOptions.map((proj) => (
                        <option key={proj} value={proj}>
                          {proj}
                        </option>
                      ))}
                    </select>
                  </label>

                  {stage.kind === "operation" ? (
                    <label className={FORM_LABEL_CLASS}>
                      <span>Operation</span>
                      <input
                        className={FORM_FIELD_CLASS}
                        required
                        list={`initiative-ops-${stage.rowKey}`}
                        placeholder="refunds"
                        value={stage.operation}
                        onChange={(e) => updateStage(stage.rowKey, { operation: e.target.value })}
                      />
                      <datalist id={`initiative-ops-${stage.rowKey}`}>
                        {availableOperations.map((name) => (
                          <option key={name} value={name} />
                        ))}
                      </datalist>
                    </label>
                  ) : (
                    <label className={FORM_LABEL_CLASS}>
                      <span>Workflow</span>
                      <input
                        className={FORM_FIELD_CLASS}
                        required
                        list={`initiative-wfs-${stage.rowKey}`}
                        placeholder="release"
                        value={stage.workflow}
                        onChange={(e) => updateStage(stage.rowKey, { workflow: e.target.value })}
                      />
                      <datalist id={`initiative-wfs-${stage.rowKey}`}>
                        {projectWorkflows.map((item) => (
                          <option key={`${item.project}:${item.workflow}`} value={item.workflow} />
                        ))}
                      </datalist>
                    </label>
                  )}
                </div>

                {stage.kind === "workflow" ? (
                  <div className="grid gap-3 sm:grid-cols-2">
                    <label className={FORM_LABEL_CLASS}>
                      <span>Wait for</span>
                      <select
                        className={FORM_FIELD_CLASS}
                        value={stage.wait_for}
                        onChange={(e) =>
                          updateStage(stage.rowKey, { wait_for: e.target.value as StageWaitFor })
                        }
                      >
                        <option value="merged">Merged (exposes pr_url, head_sha, merge_sha)</option>
                        <option value="pr_opened">PR opened (exposes pr_url, head_sha)</option>
                      </select>
                    </label>
                    <label className={FORM_LABEL_CLASS}>
                      <span>On upstream no changes</span>
                      <select
                        className={FORM_FIELD_CLASS}
                        value={stage.on_upstream_no_changes}
                        onChange={(e) =>
                          updateStage(stage.rowKey, {
                            on_upstream_no_changes: e.target.value as UpstreamNoChangesPolicy,
                          })
                        }
                      >
                        <option value="skip">Skip</option>
                        <option value="continue">Continue</option>
                        <option value="fail">Fail</option>
                      </select>
                    </label>
                  </div>
                ) : contract ? (
                  <p className={FORM_HINT_CLASS}>
                    Contract inputs:{" "}
                    <span className="font-mono">
                      {contract.inputs.length > 0 ? contract.inputs.join(", ") : "none"}
                    </span>{" "}
                    · Outputs:{" "}
                    <span className="font-mono">
                      {contract.outputs.length > 0 ? contract.outputs.join(", ") : "none"}
                    </span>
                  </p>
                ) : null}

                {otherStages.length > 0 ? (
                  <div className="space-y-1">
                    <span className="block text-caption font-medium text-ink-muted">
                      Depends on (after)
                    </span>
                    <div className="flex flex-wrap gap-3">
                      {otherStages.map((other) => (
                        <label
                          key={other.rowKey}
                          className="inline-flex items-center gap-1.5 text-caption text-ink-primary cursor-pointer"
                        >
                          <input
                            type="checkbox"
                            checked={stage.after.includes(other.id)}
                            onChange={(e) => {
                              const nextAfter = e.target.checked
                                ? Array.from(new Set([...stage.after, other.id]))
                                : stage.after.filter((dep) => dep !== other.id);
                              updateStage(stage.rowKey, { after: nextAfter });
                            }}
                          />
                          <span className="font-mono">{other.id}</span>
                        </label>
                      ))}
                    </div>
                  </div>
                ) : null}

                <div className="space-y-2 border-t border-border-subtle pt-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="text-caption font-medium text-ink-muted">
                      Stage inputs ({stage.inputs.length})
                    </span>
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() =>
                        updateStage(stage.rowKey, {
                          inputs: [
                            ...stage.inputs,
                            { rowKey: nextRowKey.current++, key: "", value: "" },
                          ],
                        })
                      }
                    >
                      <Plus className="h-3.5 w-3.5" />
                      Add input
                    </Button>
                  </div>

                  {contract && contract.inputs.length > 0 ? (
                    <div className="flex flex-wrap items-center gap-1.5 text-caption text-ink-muted">
                      <span>Declared inputs:</span>
                      {contract.inputs.map((inputName) => (
                        <button
                          key={inputName}
                          type="button"
                          onClick={() => {
                            if (stage.inputs.some((row) => row.key === inputName)) return;
                            updateStage(stage.rowKey, {
                              inputs: [
                                ...stage.inputs,
                                { rowKey: nextRowKey.current++, key: inputName, value: "" },
                              ],
                            });
                          }}
                          className="rounded-sm border border-border-subtle bg-surface-base px-1.5 py-0.5 font-mono text-ink-primary hover:bg-ctrl-highlight cursor-pointer"
                        >
                          + {inputName}
                        </button>
                      ))}
                    </div>
                  ) : null}

                  {upstreamTokens.length > 0 ? (
                    <div className="flex flex-wrap items-center gap-1.5 text-caption text-ink-muted">
                      <span>Use upstream result:</span>
                      {upstreamTokens.map(({ keySuggestion, token }) => (
                        <button
                          key={token}
                          type="button"
                          onClick={() => {
                            updateStage(stage.rowKey, {
                              inputs: [
                                ...stage.inputs,
                                { rowKey: nextRowKey.current++, key: keySuggestion, value: token },
                              ],
                            });
                          }}
                          className="rounded-sm border border-tone-accent-border bg-tone-accent-bg/50 px-1.5 py-0.5 font-mono text-tone-accent-fg hover:bg-tone-accent-bg cursor-pointer"
                        >
                          {token}
                        </button>
                      ))}
                    </div>
                  ) : null}

                  {stage.inputs.map((inputRow, inputIndex) => (
                    <div key={inputRow.rowKey} className="flex items-center gap-2">
                      <input
                        aria-label={`Stage ${stage.id} input key ${inputIndex + 1}`}
                        className={FORM_FIELD_CLASS}
                        placeholder="key"
                        value={inputRow.key}
                        onChange={(e) => {
                          const next = stage.inputs.map((row, idx) =>
                            idx === inputIndex ? { ...row, key: e.target.value } : row,
                          );
                          updateStage(stage.rowKey, { inputs: next });
                        }}
                      />
                      <input
                        aria-label={`Stage ${stage.id} input value ${inputIndex + 1}`}
                        className={`${FORM_FIELD_CLASS} font-mono`}
                        placeholder={`${"$"}{stages.upstream.outputs.refund-id}`}
                        value={inputRow.value}
                        onChange={(e) => {
                          const next = stage.inputs.map((row, idx) =>
                            idx === inputIndex ? { ...row, value: e.target.value } : row,
                          );
                          updateStage(stage.rowKey, { inputs: next });
                        }}
                      />
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Remove input ${inputIndex + 1}`}
                        onClick={() =>
                          updateStage(stage.rowKey, {
                            inputs: stage.inputs.filter((_, idx) => idx !== inputIndex),
                          })
                        }
                      >
                        <X className="h-3.5 w-3.5" />
                      </Button>
                    </div>
                  ))}
                </div>
              </fieldset>
            );
          })}
        </div>

        {checkResult ? (
          checkResult.ok ? (
            <div
              role="status"
              className="flex items-center gap-2 rounded-sm border border-tone-success-border bg-tone-success-bg/50 px-3 py-2 text-label text-tone-success-fg"
            >
              <Check className="h-4 w-4 shrink-0" />
              <span>Initiative plan is valid.</span>
            </div>
          ) : (
            <div
              role="alert"
              className="rounded-sm border border-tone-danger-border bg-tone-danger-bg/50 p-3 text-caption text-tone-danger-fg space-y-1"
            >
              <p className="font-medium">Plan check reported errors:</p>
              <ul className="list-disc pl-4 space-y-0.5">
                {checkResult.errors.map((err) => (
                  <li key={err}>{err}</li>
                ))}
              </ul>
            </div>
          )
        ) : null}

        {mutations.check.isError ? <ErrorBanner error={mutations.check.error} /> : null}
        {mutations.define.isError ? <ErrorBanner error={mutations.define.error} /> : null}
      </form>
    </ModalDialog>
  );
}
