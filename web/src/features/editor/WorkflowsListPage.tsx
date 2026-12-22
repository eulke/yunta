import { Link, useNavigate } from "@tanstack/react-router";
import "./studio.css";
import { ArrowUpRight, Plus, Search, Workflow } from "lucide-react";
import { lazy, Suspense, useState } from "react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole } from "../../protocol/client";
import type { WorkflowPlace } from "../../protocol/generated";
import { useMaintenanceState, useWorkflows, useWorkspaceAccess } from "../../protocol/queries";

const StudioOutline = lazy(() =>
  import("./StudioOutline").then((m) => ({ default: m.StudioOutline })),
);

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

  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState("All");
  const [current, setCurrent] = useState("");
  const items = workflows.map((wf) => {
    const pack = wf.name.includes("/");
    const place = pack
      ? undefined
      : wf.place.kind === "project" && activeProject
        ? { kind: "other_project" as const, project: activeProject }
        : wf.place;
    const key = place ? encodePlaceParam(place) : "pack";
    const group = pack ? "Pack" : place?.kind === "person" ? "Personal" : "Project";
    return {
      ...wf,
      place,
      group,
      id: `${key}:${wf.name}`,
      search: place ? { place: key } : {},
      unavailable: pack && !!activeProject,
    };
  });
  const groups = ["All", ...new Set(items.map((item) => item.group))];
  const shown = items.filter(
    (wf) =>
      (filter === "All" || wf.group === filter) &&
      `${wf.name} ${wf.description}`.toLowerCase().includes(query.trim().toLowerCase()),
  );
  const selected =
    shown.find((wf) => wf.id === current && !wf.unavailable) ?? shown.find((wf) => !wf.unavailable);
  const cleaned = newName.trim();
  const error = !newName
    ? null
    : !/^[a-z][a-z0-9-]{0,47}$/.test(cleaned)
      ? "Use up to 48 lowercase letters, digits or hyphens, starting with a letter."
      : items.some((wf) => wf.group === "Project" && wf.name === cleaned)
        ? "A workflow with this name already exists in this project."
        : null;
  return (
    <main className="studio-catalog">
      <div className="studio-catalog-row">
        <h1>Workflows</h1>
        {canCreate && (
          <Button variant="primary" size="sm" onClick={() => setCreateOpen(true)}>
            <Plus size={14} />
            New workflow
          </Button>
        )}
      </div>
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : workflowsQuery.isError ? (
        <ErrorBanner error={workflowsQuery.error} onRetry={() => void workflowsQuery.refetch()} />
      ) : workflowsQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading workflows" />
      ) : !items.length ? (
        <EmptyState
          title="No workflows found"
          description={
            canCreate
              ? "Create a workflow here or install a workflow pack."
              : "No workflows are available for this project."
          }
        />
      ) : (
        <>
          <div className="studio-catalog-row">
            <fieldset aria-label="Filter workflows by source">
              {groups.map((group) => (
                <button
                  key={group}
                  type="button"
                  aria-pressed={filter === group}
                  onClick={() => setFilter(group)}
                >
                  {group}
                </button>
              ))}
            </fieldset>
            <label className="studio-search">
              <Search size={15} />
              <input
                type="search"
                aria-label="Find a workflow"
                placeholder="Find a workflow"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
              />
            </label>
          </div>
          <div className="studio-library">
            <ul aria-label="Workflows">
              {shown.map((wf) => (
                <li key={wf.id} data-current={selected?.id === wf.id}>
                  <button
                    type="button"
                    aria-pressed={selected?.id === wf.id}
                    disabled={wf.unavailable}
                    onClick={() => setCurrent(wf.id)}
                  >
                    <span>
                      <Workflow size={15} />
                      <strong>{wf.name}</strong>
                    </span>
                    <small>
                      {wf.group}
                      {wf.place?.kind === "other_project" && ` · ${wf.place.project}`} ·{" "}
                      {wf.node_count} {wf.node_count === 1 ? "node" : "nodes"}
                    </small>
                    <span>
                      {wf.unavailable
                        ? "Switch to the default project to inspect this pack."
                        : wf.description}
                    </span>
                  </button>
                  {!wf.unavailable && (
                    <Link
                      aria-label={`Open ${wf.name} in Studio · ${wf.group}`}
                      to="/editor/$workflow"
                      params={{ workflow: wf.name }}
                      search={wf.search}
                    >
                      <ArrowUpRight size={16} />
                    </Link>
                  )}
                </li>
              ))}
            </ul>
            {selected && (
              <Suspense fallback={<LoadingSkeleton rows={4} label="Loading preview" />}>
                <StudioOutline
                  key={selected.id}
                  name={selected.name}
                  place={selected.place}
                  search={selected.search}
                />
              </Suspense>
            )}
          </div>
          {!shown.length && (
            <div className="studio-catalog-row">
              <p role="status">No workflows match these filters.</p>
              <Button
                onClick={() => {
                  setQuery("");
                  setFilter("All");
                }}
              >
                Clear filters
              </Button>
            </div>
          )}
        </>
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
            if (!cleaned || error || !canCreate) return;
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
          {error && (
            <p role="alert" className="text-tone-danger-fg">
              {error}
            </p>
          )}
          <div className="flex justify-end gap-2">
            <Button variant="secondary" size="sm" onClick={() => setCreateOpen(false)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" size="sm" disabled={!cleaned || !!error}>
              Open in Studio
            </Button>
          </div>
        </form>
      </ModalDialog>
    </main>
  );
}
