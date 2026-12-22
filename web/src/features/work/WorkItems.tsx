import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Plus } from "lucide-react";
import { useRef, useState } from "react";
import { RunTarget } from "../../components/RunTarget";
import { EmptyState, ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { yuntaClient } from "../../protocol/client";
import type {
  WorkItem,
  WorkRespondParams,
  WorkStatus,
  WorkSubmitParams,
  Workspace,
} from "../../protocol/generated";
import {
  queryKeys,
  useRunPreflight,
  useWorkflows,
  useWorkItems,
  useWorkspaceAccess,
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

export function WorkItems({ canRun }: { canRun: boolean }) {
  const { activeWorkspace, activeProject } = useActiveProject();
  const { catalog, workspace, runnableProjects } = useWorkspaceAccess(true);
  const items = useWorkItems(activeWorkspace);
  const [creating, setCreating] = useState(false);

  return (
    <section className="space-y-4" aria-label="Work items">
      <div className="flex items-start justify-between gap-3">
        <p className="max-w-prose text-body text-ink-muted">
          {workspace
            ? `Requests across ${workspace.name}. Review the target before a run starts.`
            : "Requests across your workspaces. Choose a workspace in the header to submit a request."}
        </p>
        {canRun && workspace && !catalog.isError && runnableProjects.length > 0 ? (
          <Button
            variant="secondary"
            size="sm"
            className="shrink-0"
            onClick={() => setCreating(true)}
          >
            <Plus className="h-3.5 w-3.5" /> New work item
          </Button>
        ) : null}
      </div>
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
          description="Requests from Slack and other teams appear here."
        />
      ) : null}
      <ul className="divide-y divide-border-subtle border-y border-border-subtle">
        {items.data?.items.map((item) => (
          <WorkItemRow key={item.id} item={item} canRespond={canRun && item.can_respond} />
        ))}
      </ul>
      {creating && workspace && !catalog.isError && runnableProjects.length > 0 ? (
        <NewWorkItem
          workspace={{ ...workspace, projects: runnableProjects }}
          activeProject={
            activeProject && runnableProjects.includes(activeProject) ? activeProject : ""
          }
          onClose={() => setCreating(false)}
        />
      ) : null}
    </section>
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
  const qc = useQueryClient();
  const [project, setProject] = useState(activeProject);
  const [operation, setOperation] = useState("");
  const [continueLocally, setContinueLocally] = useState(false);
  const [workflow, setWorkflow] = useState("");
  const [request, setRequest] = useState("");
  const local = !operation || continueLocally;
  const workflows = useWorkflows(local && Boolean(project), project);
  const prior = useRef<{ intent: string; key: string } | null>(null);
  const submit = useMutation({
    mutationFn: (params: WorkSubmitParams) => yuntaClient.call("work.submit", params),
    onSuccess: async () => {
      await qc.invalidateQueries({ queryKey: queryKeys.workItems });
      onClose();
    },
  });
  const valid =
    request.trim() &&
    (!local || workflow.trim()) &&
    (!local || !project || workspace.projects.includes(project)) &&
    (!operation || (workspace.available_operations?.includes(operation) && (!local || project)));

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
          const params = {
            workspace: workspace.id,
            request: request.trim(),
            workflow: local ? workflow.trim() : "",
            ...(local && project ? { project } : {}),
            ...(operation ? { operation } : {}),
          };
          const intent = JSON.stringify(params);
          if (prior.current?.intent !== intent) {
            prior.current = { intent, key: crypto.getRandomValues(new Uint32Array(4)).join("-") };
          }
          submit.mutate({ ...params, idempotency_key: prior.current.key });
        }}
      >
        <fieldset disabled={submit.isPending} className="space-y-4 text-label text-ink-primary">
          {workspace.available_operations?.length ? (
            <label className="block">
              Team operation
              <select
                className={field}
                value={operation}
                onChange={(e) => setOperation(e.target.value)}
              >
                <option value="">Local workflow only</option>
                {workspace.available_operations.map((name) => (
                  <option key={name} value={name}>
                    {name}
                  </option>
                ))}
              </select>
            </label>
          ) : null}
          {operation ? (
            <div className="space-y-2">
              <p className="text-body text-ink-muted">
                The owning team reviews your request and runs its own workflow.
              </p>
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
          {submit.isError ? <ErrorBanner error={submit.error} /> : null}
        </fieldset>
      </form>
    </ModalDialog>
  );
}

function WorkItemRow({ item, canRespond }: { item: WorkItem; canRespond: boolean }) {
  const qc = useQueryClient();
  const [reviewing, setReviewing] = useState(false);
  const accept = item.status === "requested";
  const reviewable = canRespond && (item.status === "ready" || accept);
  const preflight = useRunPreflight(
    item.workflow,
    reviewing && reviewable && Boolean(item.project),
    item.project,
    item.workspace,
  );
  const response = useMutation({
    mutationFn: (params: WorkRespondParams) => yuntaClient.call("work.respond", params),
    onSuccess: async (result) => {
      setReviewing(false);
      if (result.run_id) void qc.invalidateQueries({ queryKey: ["runs"] });
      await qc.invalidateQueries({ queryKey: queryKeys.workItems });
    },
  });
  const busy = response.isPending;
  const report = preflight.data;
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
        {item.source ? <span>via {item.source}</span> : null}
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
                {accept ? "Accept and run" : "Start run"}
              </Button>
            </>
          }
        >
          <div className="space-y-3">
            <p className="text-body text-ink-primary whitespace-pre-wrap break-words">
              {item.request}
            </p>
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
            {report?.errors.map((error) => (
              <p key={error} role="alert" className="text-label text-tone-danger-fg">
                {error}
              </p>
            ))}
            {report?.warnings.map((warning) => (
              <p key={warning} className="text-label text-tone-warning-fg">
                {warning}
              </p>
            ))}
            {response.isError ? <ErrorBanner error={response.error} /> : null}
          </div>
        </ModalDialog>
      ) : null}
    </li>
  );
}
