import { useNavigate } from "@tanstack/react-router";
import { AlertTriangle, Check, ChevronRight, Lock, Wrench } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole, isReadOnlyRole, YuntaRpcError } from "../../protocol/client";
import type {
  ConfigSourceView,
  PreflightIssue,
  PreflightReport,
  ProjectInitView,
} from "../../protocol/generated";
import {
  useConfig,
  useMaintenanceState,
  useProjectInitMutation,
  useProjectInitPreview,
  useRunMutations,
  useRunPreflight,
  useWorkflows,
} from "../../protocol/queries";

function isConfigSourceView(val: unknown): val is ConfigSourceView {
  return typeof val === "object" && val !== null && "source" in val && "scope" in val;
}

function formatConfigInvalidLocation(
  kind: Extract<PreflightIssue["kind"], { code: "config_invalid" }>,
): string {
  const linePart = kind.line != null ? `:${kind.line}` : "";
  const colPart = kind.line != null && kind.column != null ? `:${kind.column}` : "";
  return `${kind.path}${linePart}${colPart}`;
}

export function StartRunDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const navigate = useNavigate();
  const { activeProject } = useActiveProject();
  const { initQuery, maintenanceReason } = useMaintenanceState(open);
  const role = initQuery.data?.role;
  const isReadOnly = isReadOnlyRole(role) || !hasMinimumRole(role, "runner");
  const isAdmin = hasMinimumRole(role, "admin");
  const dialogActive = open && !isReadOnly && !maintenanceReason;

  const workflowsQuery = useWorkflows(dialogActive, activeProject);
  const { startRun } = useRunMutations();
  const initProjectMutation = useProjectInitMutation();

  const workflows = workflowsQuery.data?.items ?? [];
  const [selectedWorkflow, setSelectedWorkflow] = useState("");
  const [request, setRequest] = useState("");
  const [askAlways, setAskAlways] = useState(false);
  const [initSuccessNotice, setInitSuccessNotice] = useState<string | null>(null);

  const effectiveWorkflow = selectedWorkflow || workflows[0]?.name || "";
  const preflightQuery = useRunPreflight(
    effectiveWorkflow,
    dialogActive && Boolean(effectiveWorkflow),
    activeProject,
  );
  const projectConfigQuery = useConfig(
    "project",
    dialogActive && workflowsQuery.isSuccess && workflows.length === 0,
    activeProject,
  );
  const projectConfigView = isConfigSourceView(projectConfigQuery.data)
    ? projectConfigQuery.data
    : null;
  const uninitWithoutWorkflows =
    workflowsQuery.isSuccess &&
    workflows.length === 0 &&
    projectConfigView !== null &&
    (projectConfigView.revision ?? null) === null;
  const preflight = preflightQuery.data;
  const issues = preflight?.issues ?? [];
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
    }
  }, [open, resetStartRun, resetInitProject]);

  const mutationBusy = startRun.isPending || initProjectMutation.isPending;

  const closeAndOpenSettings = (scope: "project" | "person") => {
    if (mutationBusy) return;
    onOpenChange(false);
    void navigate({ to: "/settings/$scope", params: { scope } });
  };

  const closeAndOpenDaemon = () => {
    if (mutationBusy) return;
    onOpenChange(false);
    void navigate({ to: "/daemon" });
  };

  const closeAndOpenProviders = () => {
    if (mutationBusy) return;
    onOpenChange(false);
    void navigate({ to: "/providers" });
  };

  const closeAndOpenWorkflow = (workflowName: string, exists: boolean) => {
    if (mutationBusy) return;
    onOpenChange(false);
    if (exists) {
      if (workflowName.includes("/")) {
        if (activeProject) {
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
        } else if (activeProject) {
          placeParam = `other:${activeProject}`;
        } else {
          placeParam = "project";
        }
      } else if (activeProject) {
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
    onOpenChange(false);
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

  const preflightBlocksStart =
    Boolean(maintenanceReason) ||
    preflightQuery.isLoading ||
    preflightQuery.isFetching ||
    preflightQuery.isError ||
    !preflight ||
    !preflight.ok;

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!effectiveWorkflow || preflightBlocksStart || startRun.isPending) {
      return;
    }
    startRun.mutate(
      {
        workflow: effectiveWorkflow,
        request: request.trim() || null,
        ask_always: askAlways,
        ...(activeProject ? { project: activeProject } : {}),
      },
      {
        onSuccess: (run) => {
          setRequest("");
          setAskAlways(false);
          setInitSuccessNotice(null);
          onOpenChange(false);
          void navigate({ to: "/runs/$runId", params: { runId: run.id } });
        },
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

  return (
    <ModalDialog
      open={open}
      onOpenChange={(next) => {
        if (!next && mutationBusy) {
          return;
        }
        onOpenChange(next);
      }}
      dismissDisabled={mutationBusy}
      title="Start a run"
      description="Launch a workflow on the current repository."
      maxWidthClass="max-w-[38rem]"
      footer={
        <>
          <Button variant="secondary" disabled={mutationBusy} onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button
            variant="primary"
            disabled={!effectiveWorkflow || preflightBlocksStart || startRun.isPending}
            onClick={(e) => handleSubmit(e)}
          >
            {startRun.isPending ? "Starting…" : "Start run"}
          </Button>
        </>
      }
    >
      <form onSubmit={handleSubmit} className="space-y-4">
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

        {startRun.isError ? (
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

        {initProjectMutation.isError ? <ErrorBanner error={initProjectMutation.error} /> : null}

        <div>
          <label htmlFor="start-workflow" className="block text-label text-ink-primary">
            Workflow
          </label>
          <select
            id="start-workflow"
            value={effectiveWorkflow}
            disabled={Boolean(maintenanceReason) || workflowsQuery.isLoading || mutationBusy}
            onChange={(e) => {
              if (mutationBusy) return;
              setSelectedWorkflow(e.target.value);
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

        {workflowsQuery.isError ? (
          <ErrorBanner error={workflowsQuery.error} onRetry={() => void workflowsQuery.refetch()} />
        ) : null}

        {!maintenanceReason && !effectiveWorkflow && workflowsQuery.isSuccess ? (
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

        {!maintenanceReason && effectiveWorkflow ? (
          preflightQuery.isLoading ? (
            <div role="status" className="text-caption text-ink-muted">
              Checking workflow readiness…
            </div>
          ) : preflightQuery.isError ? (
            <ErrorBanner
              error={preflightQuery.error}
              onRetry={() => void preflightQuery.refetch()}
              action={buildErrorAction(preflightQuery.error)}
            />
          ) : preflight && !preflight.ok ? (
            <PreflightNotice
              report={preflight}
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
          ) : preflight?.ok ? (
            <div className="space-y-1.5">
              <div
                role="status"
                className="flex items-center gap-2 text-caption text-tone-success-fg"
              >
                <Check className="h-3.5 w-3.5 shrink-0" />
                <span>Preflight checks passed for {preflight.workflow}.</span>
              </div>
              {preflight.warnings.length > 0 ? (
                <ul className="space-y-1 rounded-sm border border-tone-warning-border bg-tone-warning-bg/40 p-2.5 text-caption text-tone-warning-fg">
                  {preflight.warnings.map((warning) => (
                    <li key={warning}>{warning}</li>
                  ))}
                </ul>
              ) : null}
            </div>
          ) : null
        ) : null}

        <div>
          <label htmlFor="start-request" className="block text-label text-ink-primary">
            Request
          </label>
          <textarea
            id="start-request"
            rows={4}
            value={request}
            onChange={(e) => setRequest(e.target.value)}
            placeholder="Describe the change or issue for this run…"
            className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
          />
        </div>

        <label className="flex items-center gap-2 text-body text-ink-body cursor-pointer">
          <input
            type="checkbox"
            checked={askAlways}
            onChange={(e) => setAskAlways(e.target.checked)}
            className="h-4 w-4 rounded-xs border-border-default accent-ctrl-primary-bg"
          />
          <span>Pause at every human gate</span>
        </label>
      </form>
    </ModalDialog>
  );
}

function PreflightNotice({
  report,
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
  report: PreflightReport;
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
  const issues = report.issues ?? [];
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
                    issue.kind.code === "workflow_invalid" ? (
                    <span className="font-mono text-ink-muted">{issue.kind.rule}</span>
                  ) : issue.kind.code === "parallel_runs_cap" ? (
                    <span className="font-mono text-ink-muted tabular-nums">
                      {issue.kind.active}/{issue.kind.limit} active runs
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

      {issues.length === 0 && report.errors.length > 0 ? (
        <ul className="list-disc pl-4 space-y-1 text-caption text-tone-danger-fg">
          {report.errors.map((errText) => (
            <li key={errText} className="break-words">
              {errText}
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
                  <dd className="font-mono text-ink-primary break-words">
                    {initPreview.test_command}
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

  if (remediation?.kind === "run_migrate" || issue.kind.code === "maintenance_required") {
    return (
      <div>
        <Button variant="secondary" size="sm" onClick={onOpenDaemon}>
          Open Migration panel
        </Button>
      </div>
    );
  }

  if (remediation?.kind === "check_providers" || issue.kind.code === "no_providers_available") {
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
