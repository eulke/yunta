import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  Bot,
  Check,
  ChevronRight,
  Diamond,
  Lock,
  RefreshCw,
  Terminal,
  Workflow,
  Wrench,
} from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { RunTarget } from "../../components/RunTarget";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole, isReadOnlyRole, YuntaRpcError } from "../../protocol/client";
import {
  type ConfigSourceView,
  PREFLIGHT_REFUSAL_RULE,
  PREFLIGHT_STATUS,
  type PreflightIssue,
  type PreflightReport,
  type ProjectInitView,
  type RunView,
  type WorkflowInputView,
} from "../../protocol/generated";
import {
  queryKeys,
  useConfig,
  useMaintenanceState,
  useProjectInitMutation,
  useProjectInitPreview,
  useRunMutations,
  useRunPreflight,
  useWorkflowGraph,
  useWorkflows,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { ExecutionPlan, staleSelections } from "./ExecutionPlan";
import { type SetupDraft, setupKey } from "./SetupReturn";
import {
  afterStart,
  draftScopeKey,
  issueField,
  needsValue,
  REQUEST_FIELD,
  requestFor,
  type StartDraft,
  shownInput,
  startFormFields,
  useStartDraft,
  useStartInFlight,
  withInput,
  withRequest,
} from "./startRunForm";

const REQUEST_FIELD_ID = "start-request";
const WITHHELD_ID = "start-run-withheld";
const ISSUES_ID = "start-run-issues";
const BLOCKED = "Review the issues before starting.";

function blockerTitle({ kind }: PreflightIssue) {
  if (kind.code === "provider")
    return `${kind.provider} · ${kind.issue.replace(/^provider_/, "").replaceAll("_", " ")}`;
  return `View issue · ${kind.code.replaceAll("_", " ")}`;
}

function isConfigSourceView(val: unknown): val is ConfigSourceView {
  return typeof val === "object" && val !== null && "source" in val && "scope" in val;
}

function refusedReport(error: unknown): PreflightReport | null {
  if (!(error instanceof YuntaRpcError) || error.rule !== PREFLIGHT_REFUSAL_RULE) {
    return null;
  }
  const data = error.data;
  if (typeof data !== "object" || data === null) {
    return null;
  }
  const report = data as Partial<PreflightReport>;
  return typeof report.workflow === "string" &&
    (report.mode === "launch" || report.mode === "readiness") &&
    typeof report.ok === "boolean" &&
    Array.isArray(report.warnings)
    ? (report as PreflightReport)
    : null;
}

function fieldId(field: string): string {
  return field === REQUEST_FIELD ? REQUEST_FIELD_ID : `start-input-${field}`;
}

/** Ties a field to its description and to the engine's words about it. */
function fieldAria(id: string, described: boolean, issue: string | null) {
  const describedBy = [described ? `${id}-description` : null, issue ? `${id}-issue` : null]
    .filter((part) => part !== null)
    .join(" ");
  return {
    "aria-invalid": issue !== null,
    ...(describedBy ? { "aria-describedby": describedBy } : {}),
    ...(issue ? { "aria-errormessage": `${id}-issue` } : {}),
  };
}

function formatConfigInvalidLocation(
  kind: Extract<PreflightIssue["kind"], { code: "config_invalid" }>,
): string {
  const linePart = kind.line != null ? `:${kind.line}` : "";
  const colPart = kind.line != null && kind.column != null ? `:${kind.column}` : "";
  return `${kind.path}${linePart}${colPart}`;
}

/**
 * Why the start is not offered, in one line, or `null` when it is: nothing is in flight and the
 * last report answers what the form holds with no issue.
 */
function startWithheld(state: {
  maintenance: boolean;
  checkingAccess: boolean;
  accessDenied: boolean;
  readOnly: boolean;
  mismatchedTarget: boolean;
  workflow: string;
  starting: boolean;
  initializing: boolean;
  editPending: boolean;
  checkFailed: boolean;
  report: PreflightReport | undefined;
}): string | null {
  if (state.maintenance) return "The daemon is in maintenance mode.";
  if (state.checkingAccess) return "Checking access…";
  if (state.accessDenied)
    return "Run access is unavailable for the selected workspace and project.";
  if (state.readOnly) return "Read-only session; runner role required to start a run.";
  if (!state.workflow) return "Choose a workflow to start.";
  if (state.starting)
    return "Starting the run; the form holds still until the run exists or the daemon refuses it.";
  if (state.initializing) return "Initializing the project…";
  if (state.editPending) return "Leave the field to check what it holds.";
  if (state.checkFailed) return "The readiness check failed; retry it above.";
  if (!state.report) return "Checking workflow readiness…";
  if (state.mismatchedTarget)
    return "The preview does not match the selected workspace, project or repository.";
  if (!state.report.ok) return BLOCKED;
  return null;
}

export function StartRunDialog({
  open,
  onOpenChange,
  correction,
  onStarted,
  resume,
}: {
  resume?: SetupDraft;
  correction?: RunView;
  onStarted?: (run: RunView) => void;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const { activeProject: selectedProject, activeWorkspace: selectedWorkspace } = useActiveProject();
  const [requestKey] = useState(() => (correction ? crypto.randomUUID() : undefined));
  const { initQuery, maintenanceReason } = useMaintenanceState(open);
  const role = initQuery.data?.role;
  const actorId = initQuery.data?.actor_id;
  const isReadOnly = isReadOnlyRole(role) || !hasMinimumRole(role, "runner");
  const isAdmin = hasMinimumRole(role, "admin");
  const access = useWorkspaceAccess(open && !maintenanceReason, { run: correction });
  const { activeWorkspace, activeProject } = access;
  const checkingAccess =
    open &&
    !maintenanceReason &&
    (initQuery.isLoading || (Boolean(activeWorkspace) && access.isLoading));
  const accessDenied = open && !maintenanceReason && !checkingAccess && !access.canStart;
  const readOnlyDenied =
    open && !maintenanceReason && !checkingAccess && access.canStart && isReadOnly;
  const dialogActive = open && access.canStart && !isReadOnly && !maintenanceReason;

  const workflowsQuery = useWorkflows(dialogActive, activeProject);
  const { startRun } = useRunMutations();
  const initProjectMutation = useProjectInitMutation();
  const draftScope = draftScopeKey(activeProject, activeWorkspace);
  const projectDraft = useStartDraft(activeProject, activeWorkspace, actorId);
  const [separateDraft, updateSeparate] = useState<StartDraft>(
    () =>
      resume?.draft ?? {
        workflow: correction?.workflow ?? null,
        request: correction?.request ?? "",
        inputs: {},
      },
  );
  const { draft, update } =
    correction || resume ? { draft: separateDraft, update: updateSeparate } : projectDraft;

  const workflows = dialogActive ? (workflowsQuery.data?.items ?? []) : [];
  const workflow =
    correction?.workflow ??
    (workflows.find((summary) => summary.name === draft.workflow) ?? workflows[0])?.name ??
    "";
  const executionKey = JSON.stringify([actorId, draftScope, workflow]);
  const [selection, selectRunners] = useState(() => ({
    key: JSON.stringify([actorId, draftScope, resume?.workflow]),
    runners: resume?.runners ?? {},
  }));
  const runners = selection.key === executionKey ? selection.runners : {};
  const run = requestFor(draft, workflow, activeProject, activeWorkspace, runners);
  const starting = useStartInFlight(activeProject, activeWorkspace);
  const preflightQuery = useRunPreflight(run, dialogActive && workflow.length > 0, !starting);
  const graph = useWorkflowGraph(workflow, null, dialogActive && !!workflow, activeProject);
  const [askAlways, setAskAlways] = useState(resume?.askAlways ?? false);
  const [initSuccessNotice, setInitSuccessNotice] = useState<string | null>(null);
  const [editing, setEditing] = useState<{
    scope: string;
    workflow: string;
    field: string;
    text: string;
  } | null>(null);
  const [optionalOpen, setOptionalOpen] = useState<Record<string, boolean>>(resume?.optional ?? {});
  const [focusField, setFocusField] = useState<string | null>(null);
  const lastPreflightScopeRef = useRef(draftScope);
  if (dialogActive && !preflightQuery.isPlaceholderData && preflightQuery.data !== undefined) {
    lastPreflightScopeRef.current = draftScope;
  }

  const projectConfigQuery = useConfig(
    "project",
    dialogActive && workflowsQuery.isSuccess && workflows.length === 0,
    activeProject,
  );
  const projectConfigView = isConfigSourceView(projectConfigQuery.data)
    ? projectConfigQuery.data
    : null;
  const uninitWithoutWorkflows =
    dialogActive &&
    workflowsQuery.isSuccess &&
    workflows.length === 0 &&
    projectConfigView !== null &&
    (projectConfigView.revision ?? null) === null;

  const latest =
    dialogActive &&
    preflightQuery.data !== undefined &&
    (!preflightQuery.isPlaceholderData || lastPreflightScopeRef.current === draftScope)
      ? preflightQuery.data
      : undefined;
  const declared = latest?.workflow === workflow ? (latest.inputs ?? []) : [];
  const report =
    !dialogActive ||
    preflightQuery.isFetching ||
    preflightQuery.isPlaceholderData ||
    preflightQuery.isError
      ? undefined
      : latest;
  const mismatchedTarget = Boolean(
    report?.ok &&
      ((activeWorkspace &&
        (report.target?.workspace !== activeWorkspace ||
          report.target.project_id !== activeProject)) ||
        (correction &&
          ((report.target?.workspace ?? null) !== activeWorkspace ||
            (correction.target?.repository_id &&
              report.target?.repository_id !== correction.target.repository_id)))),
  );
  const displayedTarget =
    report?.target ?? (!preflightQuery.isError && !mismatchedTarget ? latest?.target : null);
  const issues = report?.issues ?? [];
  const layout = startFormFields(declared);
  const issueAt = (field: string): string | null =>
    issues.find((issue) => issueField(issue, declared) === field)?.message ?? null;
  const blockers = issues.filter((issue) => issueField(issue, declared) === null);

  const preflightNeedsProjectInit = issues.some(
    (issue) =>
      issue.kind.code === "project_not_initialized" || issue.remediation?.kind === "init_project",
  );
  const needsProjectInit = preflightNeedsProjectInit || uninitWithoutWorkflows;
  const initPreviewQuery = useProjectInitPreview(
    dialogActive && isAdmin && needsProjectInit,
    activeProject,
  );

  const resetStartRun = startRun.reset;
  const resetInitProject = initProjectMutation.reset;
  useEffect(() => {
    if (!open) {
      resetStartRun();
      resetInitProject();
      setInitSuccessNotice(null);
      setEditing(null);
      selectRunners({ key: "", runners: {} });
    }
  }, [open, resetStartRun, resetInitProject]);

  const activeEditing =
    dialogActive && editing && editing.scope === draftScope && editing.workflow === workflow
      ? editing
      : null;

  const mutationBusy = starting || initProjectMutation.isPending;

  // A refused start names a field only once the fields take input again.
  useEffect(() => {
    if (focusField === null || mutationBusy) {
      return;
    }
    const target = document.getElementById(fieldId(focusField));
    const focusable =
      target?.getAttribute("role") === "radiogroup"
        ? (target.querySelector<HTMLInputElement>("input:checked") ??
          target.querySelector<HTMLInputElement>("input"))
        : target;
    focusable?.focus();
    setFocusField(null);
  }, [focusField, mutationBusy]);

  const inputNamed = (name: string) => layout.fields.find((input) => input.name === name);
  const committedText = (field: string): string => {
    if (field === REQUEST_FIELD) return draft.request;
    const input = inputNamed(field);
    return input ? shownInput(draft, workflow, input) : "";
  };
  const textOf = (field: string): string =>
    activeEditing?.field === field ? activeEditing.text : committedText(field);
  const editPending =
    activeEditing !== null && activeEditing.text !== committedText(activeEditing.field);

  const edit = (field: string, text: string) =>
    setEditing({ scope: draftScope, workflow, field, text });
  const commit = (field: string, text: string) => {
    setEditing(null);
    if (!dialogActive) {
      return;
    }
    if (field === REQUEST_FIELD) {
      update((held) => withRequest(held, text));
      return;
    }
    const input = inputNamed(field);
    if (input) {
      update((held) => withInput(held, workflow, input, text));
    }
  };
  // Closing keeps an edit not yet committed, as leaving its field does. The form unmounts in the
  // same render, so the readiness check that edit would ask for is asked when the form opens again.
  const close = () => {
    if (mutationBusy) {
      return;
    }
    if (activeEditing) {
      commit(activeEditing.field, activeEditing.text);
    }
    if (resume) pauseSetup();
    else onOpenChange(false);
  };

  const [confirmedBase, setConfirmedBase] = useState<string>();
  const sameBase = correction && report?.ok && correction.base_sha === report.base_sha;
  const baseKey = correction && report ? `${correction.id}:${report.base_sha}` : undefined;
  const plan = latest?.workflow === workflow ? latest.execution : undefined;
  const stale = Boolean(report && staleSelections(report.execution, runners));
  const withheld = stale
    ? "The provider choices changed. Reset or update this run’s choices."
    : sameBase && confirmedBase !== baseKey
      ? "Confirm that you want to repeat the same commit."
      : startWithheld({
          maintenance: Boolean(maintenanceReason),
          checkingAccess,
          accessDenied,
          readOnly: readOnlyDenied,
          mismatchedTarget,
          workflow,
          starting,
          initializing: initProjectMutation.isPending,
          editPending,
          checkFailed: preflightQuery.isError,
          report,
        });

  const firstIssue = withheld === BLOCKED ? issues[0] : undefined;
  const showIssue = () => {
    if (!firstIssue) return;
    const field = issueField(firstIssue, declared);
    if (field) setFocusField(field);
    else {
      const checks = document.getElementById(ISSUES_ID);
      checks?.focus();
      checks?.scrollIntoView?.({ block: "start" });
    }
  };
  const optionalKey = `${draftScope}::${workflow}`;
  const optionalHeld = layout.optional.some(
    (input) => draft.inputs[workflow]?.[input.name] !== undefined,
  );
  const optionalNamed = layout.optional.some((input) => issueAt(input.name) !== null);
  const optionalExpanded = (optionalOpen[optionalKey] ?? optionalHeld) || optionalNamed;

  const key = setupKey(initQuery.data?.actor_id, selectedProject, selectedWorkspace);
  const pauseSetup = () => {
    if (initQuery.data?.actor_id) {
      const input = activeEditing ? inputNamed(activeEditing.field) : undefined;
      const pending = !activeEditing
        ? draft
        : activeEditing.field === REQUEST_FIELD
          ? withRequest(draft, activeEditing.text)
          : input
            ? withInput(draft, workflow, input, activeEditing.text)
            : draft;
      queryClient.setQueryData<SetupDraft>(key, {
        draft: { ...pending, workflow },
        runners,
        workflow,
        askAlways,
        correction,
        optional: optionalOpen,
      });
    }
    onOpenChange(false);
  };

  const closeAndOpenSettings = (scope: "project" | "person", hash = "") => {
    if (mutationBusy) return;
    pauseSetup();
    void navigate({ to: "/settings/$scope", params: { scope }, hash });
  };

  const closeAndOpenDaemon = () => {
    if (mutationBusy) return;
    pauseSetup();
    void navigate({ to: "/daemon" });
  };

  const closeAndOpenProviders = () => {
    if (mutationBusy) return;
    pauseSetup();
    void navigate({ to: "/providers" });
  };

  const closeAndOpenWorkflow = (workflowName: string, exists: boolean) => {
    if (mutationBusy) return;
    pauseSetup();
    if (exists) {
      if (workflowName.includes("/")) {
        if (activeProject && activeProject !== "default") {
          void navigate({ to: "/editor" });
          return;
        }
        void navigate({ to: "/editor/$workflow", params: { workflow: workflowName }, search: {} });
        return;
      }
      const summary = workflows.find((w) => w.name === workflowName);
      let placeParam: string | undefined;
      if (summary) {
        if (summary.place.kind === "other_project") {
          placeParam = `other:${summary.place.project}`;
        } else if (summary.place.kind === "person") {
          placeParam = "person";
        } else if (activeProject && activeProject !== "default") {
          placeParam = `other:${activeProject}`;
        } else {
          placeParam = "project";
        }
      } else if (activeProject && activeProject !== "default") {
        placeParam = `other:${activeProject}`;
      }
      void navigate({
        to: "/editor/$workflow",
        params: { workflow: workflowName },
        search: placeParam ? { place: placeParam } : {},
      });
    } else {
      void navigate({ to: "/editor" });
    }
  };

  const closeAndOpenPacks = () => {
    if (mutationBusy) return;
    pauseSetup();
    void navigate({ to: "/packs" });
  };

  const handleInitProject = () => {
    setInitSuccessNotice(null);
    initProjectMutation.mutate(
      activeProject ? { dry_run: false, project: activeProject } : { dry_run: false },
      {
        onSuccess: (view) => {
          startRun.reset();
          setInitSuccessNotice(
            view.wrote_config
              ? "Initialized .yunta/config.yaml."
              : "Project configuration is already initialized.",
          );
        },
      },
    );
  };

  const handleStart = () => {
    if (withheld !== null) {
      return;
    }
    const asked = run;
    // What the answer does to the form holds even once this dialog is gone, since every form of
    // the scope holds still until it lands; what it does to this dialog runs while it is open.
    void startRun
      .mutateAsync(
        {
          ...asked,
          ask_always: askAlways,
          ...(correction ? { corrects: correction.id, idempotency_key: requestKey } : {}),
        },
        {
          onSuccess: (started) => {
            setAskAlways(false);
            setInitSuccessNotice(null);
            if (resume) queryClient.setQueryData(key, null);
            onOpenChange(false);
            if (onStarted) onStarted(started);
            else void navigate({ to: "/runs/$runId", params: { runId: started.id } });
          },
          onError: (error) => {
            const refused = refusedReport(error);
            const named = (refused?.issues ?? [])
              .map((issue) => issueField(issue, refused?.inputs ?? []))
              .find((field) => field !== null);
            setFocusField(named ?? null);
          },
        },
      )
      .then(
        () => update((held) => afterStart(held, asked.workflow)),
        async (error: unknown) => {
          const refused = refusedReport(error);
          if (!refused) {
            return;
          }
          // A check an invalidation started meanwhile would otherwise replace the refusal.
          const key = queryKeys.preflight(asked);
          await queryClient.cancelQueries({ queryKey: key, exact: true });
          queryClient.setQueryData(key, refused);
        },
      );
  };

  const buildErrorAction = (error: unknown): ReactNode => {
    if (!(error instanceof YuntaRpcError)) {
      return null;
    }
    switch (error.rule) {
      case "project_not_initialized":
        return isAdmin ? (
          <Button
            variant="primary"
            size="sm"
            disabled={initProjectMutation.isPending}
            onClick={handleInitProject}
          >
            {initProjectMutation.isPending ? "Initializing…" : "Initialize project config"}
          </Button>
        ) : (
          <Button variant="secondary" size="sm" onClick={() => closeAndOpenSettings("project")}>
            View Project Settings
          </Button>
        );
      case "config_invalid":
        return (
          <Button variant="secondary" size="sm" onClick={() => closeAndOpenSettings("project")}>
            Open Project Settings
          </Button>
        );
      case "migration_required":
        return (
          <Button variant="secondary" size="sm" onClick={closeAndOpenDaemon}>
            Open Migration panel
          </Button>
        );
      default:
        return null;
    }
  };

  const fieldProps = (input: WorkflowInputView) => ({
    input,
    text: textOf(input.name),
    issue: issueAt(input.name),
    disabled: mutationBusy,
    onEdit: (text: string) => edit(input.name, text),
    onCommit: (text: string) => commit(input.name, text),
    onChoose: (value: string) => update((held) => withInput(held, workflow, input, value)),
  });
  const requestIssue = issueAt(REQUEST_FIELD);

  return (
    <ModalDialog
      open={open}
      onOpenChange={(next) => (next ? onOpenChange(true) : close())}
      dismissDisabled={mutationBusy}
      title={correction ? "Run a correction" : "Start a run"}
      description={
        correction
          ? `Check ${correction.workflow} on the latest base in ${[activeWorkspace, activeProject].filter(Boolean).join(" / ") || "the default project"}. Commit the correction before starting. The original run stays stopped. Review the inputs for this new run.`
          : "Choose a workflow and check the destination before starting."
      }
      maxWidthClass="max-w-[52rem]"
      footer={
        <>
          {/* A live region that stays mounted, so a reason that changes is announced. */}
          <p id={WITHHELD_ID} role="status" className="mr-auto min-w-0 text-caption text-ink-muted">
            {firstIssue ? (
              <button
                type="button"
                className="cursor-pointer text-left font-medium text-tone-warning-fg underline underline-offset-2 [overflow-wrap:anywhere]"
                onClick={showIssue}
                title={firstIssue.message}
              >
                {blockerTitle(firstIssue)}
              </button>
            ) : (
              withheld
            )}
          </p>
          <Button variant="secondary" disabled={mutationBusy} onClick={close}>
            {resume ? "Keep for later" : "Cancel"}
          </Button>
          <Button
            variant="primary"
            aria-disabled={withheld !== null}
            aria-describedby={withheld ? WITHHELD_ID : undefined}
            onClick={handleStart}
          >
            {starting ? "Starting…" : "Start run"}
          </Button>
        </>
      }
    >
      <form onSubmit={(e) => e.preventDefault()} className="space-y-4">
        {correction && report && !mismatchedTarget ? (
          <section className="space-y-2 rounded-md bg-surface-subtle p-3 text-label [overflow-wrap:anywhere]">
            <h3 className="font-semibold">Correction base</h3>
            <p>Previous commit · {correction.base_sha}</p>
            <p>Selected commit · {report.base_sha}</p>
            {sameBase ? (
              <>
                <p className="text-tone-warning-fg" role="alert">
                  The commit has not changed. Commit your fix first or explicitly repeat this
                  commit.
                </p>
                <label className="flex items-center gap-2 min-h-11">
                  <input
                    type="checkbox"
                    checked={confirmedBase === baseKey}
                    onChange={(e) => setConfirmedBase(e.target.checked ? baseKey : undefined)}
                  />
                  Repeat on the same commit
                </label>
              </>
            ) : null}
            <Button
              disabled={mutationBusy}
              onClick={() => {
                setConfirmedBase(undefined);
                void preflightQuery.refetch();
              }}
            >
              Check commit again
            </Button>
          </section>
        ) : null}
        {maintenanceReason ? (
          <div
            role="alert"
            className="space-y-2.5 rounded-md border border-tone-warning-border bg-tone-warning-bg/60 p-3.5 text-body text-tone-warning-fg"
          >
            <div className="flex items-start gap-2">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
              <div className="min-w-0 space-y-0.5">
                <p className="font-medium">Daemon is in Maintenance Mode</p>
                <p className="text-caption opacity-90 break-words">{maintenanceReason}</p>
              </div>
            </div>
            <div>
              <Button variant="secondary" size="sm" onClick={closeAndOpenDaemon}>
                Open Migration panel
              </Button>
            </div>
          </div>
        ) : null}

        {startRun.isError && !refusedReport(startRun.error) ? (
          <ErrorBanner error={startRun.error} action={buildErrorAction(startRun.error)} />
        ) : null}

        {initSuccessNotice ? (
          <div
            role="status"
            className="flex items-center gap-2 border-l-2 border-tone-success-solid bg-tone-success-bg/40 px-3 py-2 text-label text-tone-success-fg"
          >
            <Check className="h-4 w-4 shrink-0" />
            <span>{initSuccessNotice}</span>
          </div>
        ) : null}

        {accessDenied ? (
          <p role="alert" className="text-body text-tone-danger-fg">
            Run access is unavailable for the selected workspace and project.
          </p>
        ) : null}
        {readOnlyDenied ? (
          <p role="alert" className="text-body text-tone-danger-fg">
            Read-only session; runner role required to start a run.
          </p>
        ) : null}
        {mismatchedTarget ? (
          <p role="alert" className="text-body text-tone-danger-fg">
            The preview does not match the selected workspace, project or repository. Choose the
            target again.
          </p>
        ) : null}
        {initProjectMutation.isError ? <ErrorBanner error={initProjectMutation.error} /> : null}

        {dialogActive ? (
          <>
            <div>
              <label htmlFor="start-workflow" className="block text-label text-ink-primary">
                Workflow
              </label>
              <select
                id="start-workflow"
                value={workflow}
                disabled={!!correction || workflowsQuery.isLoading || mutationBusy}
                onChange={(e) => {
                  if (mutationBusy) return;
                  const next = e.target.value;
                  setEditing(null);
                  update((held) => ({ ...held, workflow: next }));
                  selectRunners({ key: "", runners: {} });
                  startRun.reset();
                  setInitSuccessNotice(null);
                }}
                className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-2 text-body text-ink-primary focus:border-border-focus focus:outline-none disabled:opacity-60"
              >
                {workflows.length === 0 ? (
                  <option value="">
                    {workflowsQuery.isLoading ? "Loading workflows…" : "No workflows available"}
                  </option>
                ) : (
                  workflows.map((wf) => (
                    <option key={`${wf.name}:${JSON.stringify(wf.place)}`} value={wf.name}>
                      {wf.description ? `${wf.name} — ${wf.description}` : wf.name}
                    </option>
                  ))
                )}
              </select>
            </div>

            {workflow && graph.isError && (
              <p className="text-label text-ink-muted">
                Step preview unavailable.{" "}
                <button
                  type="button"
                  className="text-tone-accent-fg underline"
                  onClick={() => void graph.refetch()}
                  disabled={graph.isFetching}
                >
                  Try again
                </button>
              </p>
            )}
            {!graph.isError && graph.data?.workflow === workflow && graph.data.nodes.length > 0 && (
              <section aria-label="Workflow steps">
                <ol className="divide-y divide-border-subtle rounded-lg border border-border-subtle overflow-auto max-h-44">
                  {graph.data.nodes.map((step) => {
                    const Icon =
                      step.kind === "gate"
                        ? Diamond
                        : step.kind === "command"
                          ? Terminal
                          : step.kind === "agent"
                            ? Bot
                            : Workflow;
                    return (
                      <li key={step.id} className="flex items-center gap-3 px-4 py-3 text-label">
                        <Icon className="size-4 shrink-0 text-ink-muted" />
                        <span className="font-medium text-ink-primary [overflow-wrap:anywhere]">
                          {step.id}
                        </span>
                        <span className="ml-auto text-caption text-ink-muted">
                          {step.kind}
                          {step.standby ? " · Standby" : ""}
                        </span>
                      </li>
                    );
                  })}
                </ol>
              </section>
            )}
            <section
              aria-label="Run destination"
              className="rounded-lg border border-border-subtle bg-surface-canvas p-3.5 space-y-2"
            >
              <div className="flex flex-wrap gap-2 items-center justify-between">
                <h3 className="text-label font-semibold text-ink-primary">Run destination</h3>
                {workflow && (
                  <Button
                    size="sm"
                    onClick={() => void preflightQuery.refetch()}
                    disabled={mutationBusy || preflightQuery.isFetching}
                  >
                    <RefreshCw className="size-3.5" />
                    Check readiness
                  </Button>
                )}
              </div>
              {displayedTarget ? (
                <RunTarget target={displayedTarget} />
              ) : (
                <p className="text-label text-ink-muted">
                  {activeWorkspace ? `${activeWorkspace} / ` : ""}Project{" "}
                  {activeProject ?? "default"}
                </p>
              )}
            </section>
            {workflow && (plan?.steps.length || run.runners) ? (
              <ExecutionPlan
                key={executionKey}
                plan={plan}
                runners={runners}
                project={activeProject}
                stale={stale}
                disabled={mutationBusy}
                onChange={(next) => {
                  selectRunners({ key: executionKey, runners: next });
                  startRun.reset();
                }}
                onConfigure={
                  isAdmin &&
                  selectedProject === activeProject &&
                  selectedWorkspace === activeWorkspace
                    ? () => closeAndOpenSettings("project", "runners")
                    : undefined
                }
                canProbe={isAdmin && !issues.some((issue) => issue.kind.code === "policy_denied")}
                onProviders={closeAndOpenProviders}
              />
            ) : null}
            {workflowsQuery.isError ? (
              <ErrorBanner
                error={workflowsQuery.error}
                onRetry={() => void workflowsQuery.refetch()}
              />
            ) : null}

            {!workflow && workflowsQuery.isSuccess ? (
              projectConfigQuery.isError ? (
                <ErrorBanner
                  error={projectConfigQuery.error}
                  onRetry={() => void projectConfigQuery.refetch()}
                />
              ) : uninitWithoutWorkflows ? (
                <div
                  role="alert"
                  aria-label="Preflight checks"
                  className="space-y-3 rounded-md border border-tone-warning-border bg-tone-warning-bg/50 p-3.5 text-body text-ink-primary"
                >
                  <div className="flex items-center gap-2 text-label font-medium text-tone-warning-fg">
                    <AlertTriangle className="h-4 w-4 shrink-0" />
                    <span>Initialize this repository before starting a run</span>
                  </div>
                  <ProjectSetupCard
                    message="Repository is not initialized (missing `.yunta/config.yaml` and no starter workflows installed)."
                    secondaryMessages={[]}
                    isAdmin={isAdmin}
                    initPreview={initPreviewQuery.data}
                    initPreviewLoading={initPreviewQuery.isLoading}
                    initPreviewError={initPreviewQuery.isError ? initPreviewQuery.error : null}
                    onRetryInitPreview={() => void initPreviewQuery.refetch()}
                    initPending={initProjectMutation.isPending}
                    onInitProject={handleInitProject}
                    onOpenSettings={closeAndOpenSettings}
                  />
                </div>
              ) : projectConfigQuery.isSuccess ? (
                <div
                  role="status"
                  className="space-y-2 rounded-md border border-border-subtle bg-surface-subtle p-3.5 text-caption text-ink-muted"
                >
                  <p className="text-body text-ink-primary">
                    No workflows are available in this repository yet.
                  </p>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => closeAndOpenWorkflow("", false)}
                    >
                      Open Workflow Studio
                    </Button>
                    <Button variant="secondary" size="sm" onClick={closeAndOpenPacks}>
                      Open Packs
                    </Button>
                  </div>
                </div>
              ) : projectConfigQuery.isLoading ? (
                <div role="status" className="text-caption text-ink-muted">
                  Checking project configuration…
                </div>
              ) : null
            ) : null}

            {workflow ? (
              <div role="status" className="space-y-1.5">
                {report ? (
                  <p
                    className={`flex items-center gap-2 text-caption ${report.ok && !mismatchedTarget ? "text-tone-success-fg" : "text-tone-warning-fg"}`}
                  >
                    {report.ok && !mismatchedTarget ? (
                      <Check className="h-3.5 w-3.5 shrink-0" />
                    ) : (
                      <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                    )}
                    <span>{`Status: ${PREFLIGHT_STATUS[report.mode][report.ok && !mismatchedTarget ? "ok" : "blocked"]}`}</span>
                  </p>
                ) : preflightQuery.isError ? null : (
                  <p className="text-caption text-ink-muted">Checking workflow readiness…</p>
                )}
                {report && report.warnings.length > 0 ? (
                  <ul className="space-y-1 rounded-sm border border-tone-warning-border bg-tone-warning-bg/40 p-2.5 text-caption text-tone-warning-fg">
                    {report.warnings.map((warning) => (
                      <li key={warning}>{warning}</li>
                    ))}
                  </ul>
                ) : null}
              </div>
            ) : null}

            {workflow && preflightQuery.isError ? (
              <ErrorBanner
                error={preflightQuery.error}
                onRetry={() => void preflightQuery.refetch()}
                action={buildErrorAction(preflightQuery.error)}
              />
            ) : null}

            {workflow && blockers.length > 0 ? (
              <PreflightNotice
                issues={blockers}
                isAdmin={isAdmin}
                initPreview={initPreviewQuery.data}
                initPreviewLoading={initPreviewQuery.isLoading}
                initPreviewError={initPreviewQuery.isError ? initPreviewQuery.error : null}
                onRetryInitPreview={() => void initPreviewQuery.refetch()}
                initPending={initProjectMutation.isPending}
                onInitProject={handleInitProject}
                onOpenSettings={closeAndOpenSettings}
                onOpenDaemon={closeAndOpenDaemon}
                onOpenProviders={closeAndOpenProviders}
                onOpenWorkflow={closeAndOpenWorkflow}
              />
            ) : null}

            <div>
              <label htmlFor={REQUEST_FIELD_ID} className="block text-label text-ink-primary">
                Request
                {layout.requestNeeded ? (
                  <span className="ml-1 text-tone-danger-fg" aria-hidden="true">
                    *
                  </span>
                ) : layout.requestOptional ? (
                  <span className="ml-1.5 text-ink-muted font-normal">(optional)</span>
                ) : null}
              </label>
              <textarea
                id={REQUEST_FIELD_ID}
                rows={4}
                value={textOf(REQUEST_FIELD)}
                disabled={mutationBusy}
                aria-required={layout.requestNeeded}
                {...fieldAria(REQUEST_FIELD_ID, false, requestIssue)}
                onFocus={(e) => edit(REQUEST_FIELD, e.currentTarget.value)}
                onChange={(e) => edit(REQUEST_FIELD, e.target.value)}
                onBlur={(e) => commit(REQUEST_FIELD, e.currentTarget.value)}
                placeholder={layout.requestPlaceholder}
                className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none disabled:opacity-60 aria-invalid:border-tone-danger-border"
              />
              {requestIssue ? (
                <p
                  id={`${REQUEST_FIELD_ID}-issue`}
                  className="mt-1 text-caption text-tone-danger-fg"
                >
                  {requestIssue}
                </p>
              ) : null}
            </div>

            {layout.needed.length > 0 ? (
              <div className="space-y-3">
                {layout.needed.map((input) => (
                  <StartInputField key={input.name} {...fieldProps(input)} />
                ))}
              </div>
            ) : null}

            {layout.optional.length > 0 ? (
              <details
                open={optionalExpanded}
                onToggle={(e) => {
                  const isOpen = e.currentTarget.open;
                  setOptionalOpen((prev) => ({ ...prev, [optionalKey]: isOpen }));
                }}
                className="rounded-sm border border-border-subtle bg-surface-subtle/50 p-3"
              >
                <summary className="inline-flex items-center gap-1.5 cursor-pointer text-label text-ink-primary select-none">
                  <ChevronRight
                    className={`h-3.5 w-3.5 transition-transform ${optionalExpanded ? "rotate-90" : ""}`}
                  />
                  <span>Workflow inputs ({layout.optional.length})</span>
                </summary>
                <div className="mt-3 space-y-3">
                  {layout.optional.map((input) => (
                    <StartInputField key={input.name} {...fieldProps(input)} />
                  ))}
                </div>
              </details>
            ) : null}

            <label className="flex items-center gap-2 text-body text-ink-body cursor-pointer">
              <input
                type="checkbox"
                checked={askAlways}
                disabled={mutationBusy}
                onChange={(e) => setAskAlways(e.target.checked)}
                className="h-4 w-4 rounded-xs border-border-default accent-ctrl-primary-bg"
              />
              <span>Pause at every human gate</span>
            </label>
          </>
        ) : checkingAccess ? (
          <LoadingSkeleton rows={2} label="Checking access" />
        ) : null}
      </form>
    </ModalDialog>
  );
}

function PreflightNotice({
  issues,
  isAdmin,
  initPreview,
  initPreviewLoading,
  initPreviewError,
  onRetryInitPreview,
  initPending,
  onInitProject,
  onOpenSettings,
  onOpenDaemon,
  onOpenProviders,
  onOpenWorkflow,
}: {
  issues: PreflightIssue[];
  isAdmin: boolean;
  initPreview: ProjectInitView | undefined;
  initPreviewLoading: boolean;
  initPreviewError: unknown;
  onRetryInitPreview: () => void;
  initPending: boolean;
  onInitProject: () => void;
  onOpenSettings: (scope: "project" | "person") => void;
  onOpenDaemon: () => void;
  onOpenProviders: () => void;
  onOpenWorkflow: (workflow: string, exists: boolean) => void;
}) {
  const initIssues = issues.filter(
    (issue) =>
      issue.kind.code === "project_not_initialized" || issue.remediation?.kind === "init_project",
  );
  const otherIssues = issues.filter(
    (issue) =>
      issue.kind.code !== "project_not_initialized" && issue.remediation?.kind !== "init_project",
  );
  const primaryInitIssue =
    initIssues.find((issue) => issue.kind.code === "project_not_initialized") ?? initIssues[0];
  const secondaryInitIssues = initIssues.filter((issue) => issue !== primaryInitIssue);

  return (
    <div
      role="alert"
      id={ISSUES_ID}
      tabIndex={-1}
      aria-label="Preflight checks"
      className="space-y-3 rounded-md border border-tone-warning-border bg-tone-warning-bg/50 p-3.5 text-body text-ink-primary"
    >
      <div className="flex items-center gap-2 text-label font-medium text-tone-warning-fg">
        <AlertTriangle className="h-4 w-4 shrink-0" />
        <span>Resolve preflight blockers before starting this run</span>
      </div>

      {primaryInitIssue ? (
        <ProjectSetupCard
          message={primaryInitIssue.message}
          secondaryMessages={secondaryInitIssues.map((item) => item.message)}
          isAdmin={isAdmin}
          initPreview={initPreview}
          initPreviewLoading={initPreviewLoading}
          initPreviewError={initPreviewError}
          onRetryInitPreview={onRetryInitPreview}
          initPending={initPending}
          onInitProject={onInitProject}
          onOpenSettings={onOpenSettings}
        />
      ) : null}

      {otherIssues.length > 0 ? (
        <ul className="space-y-2">
          {otherIssues.map((issue) => (
            <li
              key={`${issue.kind.code}:${issue.message}`}
              className="space-y-2 rounded-sm border border-border-subtle bg-surface-base p-3 text-caption"
            >
              <div className="space-y-0.5">
                <div className="flex flex-wrap items-center gap-2">
                  <TonePill tone="danger">{issue.kind.code.replaceAll("_", " ")}</TonePill>
                  {issue.kind.code === "config_invalid" ? (
                    <span className="font-mono text-ink-primary break-all">
                      {formatConfigInvalidLocation(issue.kind)}
                    </span>
                  ) : issue.kind.code === "policy_denied" ||
                    issue.kind.code === "workflow_invalid" ||
                    issue.kind.code === "override_invalid" ? (
                    <span className="font-mono text-ink-muted">{issue.kind.rule}</span>
                  ) : issue.kind.code === "input_missing" || issue.kind.code === "input_invalid" ? (
                    <span className="font-mono text-ink-muted">{issue.kind.input}</span>
                  ) : issue.kind.code === "parallel_runs_cap" ? (
                    <span className="font-mono text-ink-muted tabular-nums">
                      {issue.kind.active}/{issue.kind.limit} active runs
                    </span>
                  ) : issue.kind.code === "gateway_unavailable" ? (
                    <span className="font-mono text-ink-muted">{issue.kind.provider}</span>
                  ) : issue.kind.code === "provider" ? (
                    <span className="font-mono text-ink-muted">
                      {issue.kind.provider} ({issue.kind.issue})
                    </span>
                  ) : null}
                </div>
                <p className="text-body text-ink-primary break-words">{issue.message}</p>
                {issue.fix ? <p className="text-ink-muted break-words">{issue.fix}</p> : null}
              </div>

              <IssueRemediationButton
                issue={issue}
                onOpenSettings={onOpenSettings}
                onOpenDaemon={onOpenDaemon}
                onOpenProviders={onOpenProviders}
                onOpenWorkflow={onOpenWorkflow}
              />
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  );
}

function ProjectSetupCard({
  message,
  secondaryMessages,
  isAdmin,
  initPreview,
  initPreviewLoading,
  initPreviewError,
  onRetryInitPreview,
  initPending,
  onInitProject,
  onOpenSettings,
}: {
  message: string;
  secondaryMessages: string[];
  isAdmin: boolean;
  initPreview: ProjectInitView | undefined;
  initPreviewLoading: boolean;
  initPreviewError: unknown;
  onRetryInitPreview: () => void;
  initPending: boolean;
  onInitProject: () => void;
  onOpenSettings: (scope: "project" | "person") => void;
}) {
  return (
    <div className="space-y-2.5 rounded-sm border border-border-subtle bg-surface-base p-3">
      <div className="flex flex-wrap items-center gap-2">
        <Wrench className="h-4 w-4 text-tone-accent-fg shrink-0" />
        <p className="text-label font-medium text-ink-primary">Project setup required</p>
        <TonePill tone="warning">project not initialized</TonePill>
      </div>
      <p className="text-caption text-ink-body break-words">{message}</p>

      {secondaryMessages.length > 0 ? (
        <ul className="list-disc pl-4 space-y-0.5 text-caption text-ink-muted">
          {secondaryMessages.map((itemMsg) => (
            <li key={itemMsg} className="break-words">
              {itemMsg}
            </li>
          ))}
        </ul>
      ) : null}

      {isAdmin ? (
        <div className="space-y-2.5 pt-1">
          {initPreviewLoading ? (
            <LoadingSkeleton rows={1} label="Loading project initialization preview" />
          ) : initPreviewError ? (
            <ErrorBanner error={initPreviewError} onRetry={onRetryInitPreview} />
          ) : initPreview ? (
            <div className="space-y-2 rounded-sm border border-border-subtle bg-surface-subtle p-2.5 text-caption">
              <dl className="grid grid-cols-1 gap-1.5 sm:grid-cols-2">
                <div className="min-w-0">
                  <dt className="text-ink-muted">Detected providers</dt>
                  <dd className="font-mono text-ink-primary break-words">
                    {initPreview.detected_providers.length > 0
                      ? initPreview.detected_providers.join(", ")
                      : "none detected"}
                  </dd>
                </div>
                <div className="min-w-0">
                  <dt className="text-ink-muted">Test command</dt>
                  <dd className="text-ink-primary break-words">
                    {initPreview.test_command === "true" ? (
                      <span>
                        No tests detected. The placeholder <code>true</code> always passes. Replace
                        it in Settings → Commands before relying on this check.
                      </span>
                    ) : (
                      <code>{initPreview.test_command}</code>
                    )}
                  </dd>
                </div>
              </dl>
              <details className="group">
                <summary className="inline-flex items-center gap-1 cursor-pointer text-label text-tone-accent-fg hover:underline select-none">
                  <ChevronRight className="h-3.5 w-3.5 transition-transform group-open:rotate-90" />
                  <span>Preview .yunta/config.yaml</span>
                </summary>
                <pre className="mt-2 max-h-48 overflow-auto rounded-sm border border-border-subtle bg-surface-base p-2.5 font-mono text-caption text-ink-body whitespace-pre-wrap">
                  {initPreview.config_yaml}
                </pre>
              </details>
            </div>
          ) : null}

          <div className="flex flex-wrap items-center gap-2">
            <Button variant="primary" size="sm" disabled={initPending} onClick={onInitProject}>
              {initPending ? "Initializing…" : "Initialize project config"}
            </Button>
            <Button
              variant="secondary"
              size="sm"
              disabled={initPending}
              onClick={() => onOpenSettings("project")}
            >
              Open Project Settings
            </Button>
          </div>
        </div>
      ) : (
        <div className="space-y-2 pt-1">
          <div className="flex items-start gap-2 text-caption text-tone-info-fg">
            <Lock className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>
              Ask a project Admin to initialize{" "}
              <code className="font-mono">.yunta/config.yaml</code>.
            </span>
          </div>
          <div>
            <Button variant="secondary" size="sm" onClick={() => onOpenSettings("project")}>
              View Project Settings
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}

function IssueRemediationButton({
  issue,
  onOpenSettings,
  onOpenDaemon,
  onOpenProviders,
  onOpenWorkflow,
}: {
  issue: PreflightIssue;
  onOpenSettings: (scope: "project" | "person") => void;
  onOpenDaemon: () => void;
  onOpenProviders: () => void;
  onOpenWorkflow: (workflow: string, exists: boolean) => void;
}) {
  const remediation = issue.remediation;
  const editScope =
    remediation?.kind === "edit_config"
      ? remediation.scope
      : issue.kind.code === "config_invalid"
        ? issue.kind.scope
        : null;
  if (editScope === "person") {
    return (
      <div>
        <Button variant="secondary" size="sm" onClick={() => onOpenSettings("person")}>
          Open Person Settings
        </Button>
      </div>
    );
  }
  if (editScope === "project") {
    return (
      <div>
        <Button variant="secondary" size="sm" onClick={() => onOpenSettings("project")}>
          Open Project Settings
        </Button>
      </div>
    );
  }

  if (remediation?.kind === "run_migrate") {
    return (
      <div>
        <Button variant="secondary" size="sm" onClick={onOpenDaemon}>
          Open Migration panel
        </Button>
      </div>
    );
  }

  // A launch the organization's policy refuses is a `policy_denied` issue with no remediation:
  // nothing on this machine's providers fixes it, so it offers no provider check.
  if (
    remediation?.kind === "check_providers" ||
    issue.kind.code === "provider" ||
    issue.kind.code === "gateway_unavailable"
  ) {
    return (
      <div>
        <Button variant="secondary" size="sm" onClick={onOpenProviders}>
          Open Providers
        </Button>
      </div>
    );
  }

  if (remediation?.kind === "inspect_workflow") {
    const exists = issue.kind.code !== "workflow_not_found";
    return (
      <div>
        <Button
          variant="secondary"
          size="sm"
          onClick={() => onOpenWorkflow(remediation.workflow, exists)}
        >
          Open Workflow Studio
        </Button>
      </div>
    );
  }

  return null;
}

/**
 * One declared input. A text field keeps what the person types apart from what the form holds
 * until they leave it; a choice holds the value picked at once.
 */
function StartInputField({
  input,
  text,
  issue,
  disabled,
  onEdit,
  onCommit,
  onChoose,
}: {
  input: WorkflowInputView;
  text: string;
  issue: string | null;
  disabled: boolean;
  onEdit: (text: string) => void;
  onCommit: (text: string) => void;
  onChoose: (value: string) => void;
}) {
  const id = fieldId(input.name);
  const needed = needsValue(input);
  const description = input.description ? (
    <p id={`${id}-description`} className="mt-0.5 text-caption text-ink-muted">
      {input.description}
    </p>
  ) : null;
  const aria = fieldAria(id, description !== null, issue);
  const issueLine = issue ? (
    <p id={`${id}-issue`} className="mt-1 text-caption text-tone-danger-fg">
      {issue}
    </p>
  ) : null;
  const name = (
    <>
      <span className="font-mono">{input.name}</span>
      {needed ? (
        <span className="ml-1 text-tone-danger-fg" aria-hidden="true">
          *
        </span>
      ) : null}
    </>
  );
  const typing = {
    onFocus: (e: React.FocusEvent<HTMLInputElement | HTMLTextAreaElement>) =>
      onEdit(e.currentTarget.value),
    onChange: (e: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) =>
      onEdit(e.target.value),
    onBlur: (e: React.FocusEvent<HTMLInputElement | HTMLTextAreaElement>) =>
      onCommit(e.currentTarget.value),
  };

  if (input.kind.type === "bool") {
    return (
      <div
        id={id}
        role="radiogroup"
        aria-labelledby={`${id}-label`}
        aria-required={needed}
        {...aria}
        className="min-w-0"
      >
        <span id={`${id}-label`} className="block text-label text-ink-primary">
          {name}
        </span>
        {description}
        <div className="mt-1.5 flex flex-wrap gap-2">
          {["true", "false"].map((value) => (
            <label
              key={value}
              className="inline-flex items-center gap-1.5 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary cursor-pointer has-checked:border-border-focus has-checked:bg-ctrl-highlight has-disabled:opacity-60"
            >
              <input
                type="radio"
                name={id}
                value={value}
                checked={text === value}
                disabled={disabled}
                onChange={() => onChoose(value)}
                className="h-4 w-4 accent-ctrl-primary-bg"
              />
              <span className="font-mono">{value}</span>
            </label>
          ))}
        </div>
        {issueLine}
      </div>
    );
  }

  if (input.kind.type === "enum") {
    const values = input.values ?? [];
    return (
      <div>
        <label htmlFor={id} className="block text-label text-ink-primary">
          {name}
        </label>
        {description}
        <select
          id={id}
          value={values.includes(text) ? text : ""}
          disabled={disabled}
          aria-required={needed}
          {...aria}
          onChange={(e) => onChoose(e.target.value)}
          className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-2 text-body text-ink-primary focus:border-border-focus focus:outline-none disabled:opacity-60 aria-invalid:border-tone-danger-border"
        >
          {input.default == null ? <option value="">Select…</option> : null}
          {values.map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </select>
        {issueLine}
      </div>
    );
  }

  if (input.kind.type === "document") {
    const jsonHint =
      input.kind.document === "tasks" || input.kind.document === "findings"
        ? `Paste ${input.kind.document} JSON…`
        : "Enter document content…";
    return (
      <div>
        <label htmlFor={id} className="block text-label text-ink-primary">
          {name}
        </label>
        {description}
        <textarea
          id={id}
          rows={3}
          value={text}
          disabled={disabled}
          aria-required={needed}
          {...aria}
          {...typing}
          placeholder={jsonHint}
          className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 font-mono text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none disabled:opacity-60 aria-invalid:border-tone-danger-border"
        />
        {issueLine}
      </div>
    );
  }

  return (
    <div>
      <label htmlFor={id} className="block text-label text-ink-primary">
        {name}
      </label>
      {description}
      <input
        id={id}
        type="text"
        inputMode={input.kind.type === "int" ? "numeric" : undefined}
        value={text}
        disabled={disabled}
        aria-required={needed}
        {...aria}
        {...typing}
        placeholder={input.kind.type === "int" ? "Enter an integer…" : `Enter ${input.name}…`}
        className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none disabled:opacity-60 aria-invalid:border-tone-danger-border"
      />
      {issueLine}
    </div>
  );
}
