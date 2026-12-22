import { Link, useNavigate } from "@tanstack/react-router";
import { ArrowRight, FileCode2, Plus } from "lucide-react";
import { useState } from "react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole } from "../../protocol/client";
import type { WorkflowPlace } from "../../protocol/generated";
import { useMaintenanceState, useWorkflows, useWorkspaceAccess } from "../../protocol/queries";

function formatPlace(place: WorkflowPlace): string {
  if (place.kind === "other_project") return `project:${place.project}`;
  return place.kind;
}

function encodePlaceParam(place: WorkflowPlace): string {
  if (place.kind === "other_project") return `other:${place.project}`;
  return place.kind;
}

export function WorkflowsListPage() {
  const navigate = useNavigate();
  const { activeProject: project } = useActiveProject();
  const activeProject = project === "default" ? null : project;
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const workflowsQuery = useWorkflows(workspaceReady, project);
  const workflows = workflowsQuery.data?.items ?? [];
  const access = useWorkspaceAccess(workspaceReady);
  const canCreate =
    access.canStart && hasMinimumRole(initQuery.data?.role, "runner") && !maintenanceReason;

  const [createOpen, setCreateOpen] = useState(false);
  const [newName, setNewName] = useState("");

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Workflow Studio
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Workflows</h1>
        </div>

        {canCreate ? (
          <Button variant="primary" size="sm" onClick={() => setCreateOpen(true)}>
            <Plus className="h-3.5 w-3.5" />
            <span>New workflow</span>
          </Button>
        ) : null}
      </div>

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : workflowsQuery.isError ? (
        <ErrorBanner error={workflowsQuery.error} onRetry={() => void workflowsQuery.refetch()} />
      ) : workflowsQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading workflows" />
      ) : workflows.length === 0 ? (
        <EmptyState
          title="No workflows found"
          description="Create a workflow here or install a workflow pack."
        />
      ) : (
        <ul className="divide-y divide-border-subtle border-y border-border-subtle">
          {workflows.map((wf) => {
            const isPackWorkflow = wf.name.includes("/");
            const secondaryPackUnsupported = isPackWorkflow && Boolean(activeProject);
            const linkPlace = isPackWorkflow
              ? undefined
              : wf.place.kind === "project" && activeProject
                ? `other:${activeProject}`
                : encodePlaceParam(wf.place);
            return (
              <li key={`${wf.name}:${JSON.stringify(wf.place)}`}>
                {secondaryPackUnsupported ? (
                  <div
                    aria-disabled="true"
                    className="flex items-center justify-between gap-4 py-3.5 px-2 -mx-2 rounded-sm opacity-70"
                  >
                    <div className="min-w-0 space-y-0.5">
                      <div className="flex flex-wrap items-center gap-2">
                        <FileCode2 className="h-4 w-4 text-ink-muted shrink-0" />
                        <span className="font-mono text-code font-medium text-ink-primary">
                          {wf.name}
                        </span>
                        <TonePill tone="neutral">{wf.node_count} nodes</TonePill>
                        <TonePill tone="info">{formatPlace(wf.place)}</TonePill>
                      </div>
                      <p className="text-caption text-ink-muted">
                        Switch Active project to Default project to inspect pack-provided workflows
                        in Studio.
                      </p>
                    </div>
                  </div>
                ) : (
                  <Link
                    to="/editor/$workflow"
                    params={{ workflow: wf.name }}
                    search={linkPlace ? { place: linkPlace } : {}}
                    className="flex items-center justify-between gap-4 py-3.5 hover:bg-ctrl-highlight px-2 -mx-2 rounded-sm transition-colors"
                  >
                    <div className="min-w-0 space-y-0.5">
                      <div className="flex flex-wrap items-center gap-2">
                        <FileCode2 className="h-4 w-4 text-ink-muted shrink-0" />
                        <span className="font-mono text-code font-medium text-ink-primary">
                          {wf.name}
                        </span>
                        <TonePill tone="neutral">{wf.node_count} nodes</TonePill>
                        <TonePill tone="info">{formatPlace(wf.place)}</TonePill>
                      </div>
                      {wf.description ? (
                        <p className="text-body text-ink-muted truncate">{wf.description}</p>
                      ) : null}
                    </div>
                    <ArrowRight className="h-4 w-4 text-ink-muted shrink-0" />
                  </Link>
                )}
              </li>
            );
          })}
        </ul>
      )}

      <ModalDialog
        open={createOpen && canCreate}
        onOpenChange={setCreateOpen}
        title="New workflow"
        description="Choose a short lowercase identifier (letters, digits, hyphens)."
      >
        <form
          className="space-y-4"
          onSubmit={(e) => {
            e.preventDefault();
            const cleaned = newName.trim().replace(/[^a-zA-Z0-9_-]/g, "-");
            if (!cleaned || !canCreate) return;
            setCreateOpen(false);
            setNewName("");
            void navigate({
              to: "/editor/$workflow",
              params: { workflow: cleaned },
              search: activeProject ? { place: `other:${activeProject}` } : { place: "project" },
            });
          }}
        >
          <input
            type="text"
            value={newName}
            onChange={(e) => setNewName(e.target.value)}
            placeholder="release-check"
            aria-label="Workflow name"
            className="w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 font-mono text-code text-ink-primary focus:border-border-focus focus:outline-none"
          />
          <div className="flex justify-end gap-2">
            <Button variant="secondary" size="sm" onClick={() => setCreateOpen(false)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" size="sm" disabled={!newName.trim()}>
              Open in Studio
            </Button>
          </div>
        </form>
      </ModalDialog>
    </main>
  );
}
