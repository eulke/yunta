import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import "./studio.css";
import { ArrowUpRight, ChevronDown, ChevronUp, Plus, Search, Workflow } from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState } from "react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { hasMinimumRole } from "../../protocol/client";
import { workflowNameError } from "../workflowBuilder";
import { type Creation, WorkflowCreation } from "./WorkflowCreation";
import { useWorkflowCatalog } from "./workflowCatalog";

const StudioOutline = lazy(() =>
  import("./StudioOutline").then((m) => ({ default: m.StudioOutline })),
);

type View = { query: string; filter: string; current: string };

export interface WorkflowCatalogSearch {
  create?: boolean;
  fromRun?: string;
}

export function WorkflowsListPage(search: WorkflowCatalogSearch) {
  const catalog = useWorkflowCatalog();
  return <Catalog key={JSON.stringify(catalog.scope)} catalog={catalog} search={search} />;
}

function Catalog({
  catalog,
  search: { create, fromRun },
}: {
  catalog: ReturnType<typeof useWorkflowCatalog>;
  search: WorkflowCatalogSearch;
}) {
  const navigate = useNavigate();
  const client = useQueryClient();
  const {
    activeProject,
    initQuery,
    maintenanceReason,
    workflowsQuery,
    access,
    unavailable,
    items,
    recentItems,
    scope,
  } = catalog;
  const viewKey = ["workflowCatalogView", ...scope];
  const [previous] = useState(() => client.getQueryData<View>(viewKey));
  const returnTo = useRef(create || fromRun ? undefined : previous?.current);
  const canCreate =
    workflowsQuery.isSuccess &&
    !unavailable &&
    access.canStart &&
    hasMinimumRole(initQuery.data?.role, "runner") &&
    !maintenanceReason;

  const toggle = useRef<HTMLButtonElement>(null);
  const [creation, setCreation] = useState<Creation | null>(null);
  const [scratch, setScratch] = useState(false);
  const [newName, setNewName] = useState("");

  useEffect(() => {
    if (!canCreate || (!create && !fromRun)) return;
    setCreation(fromRun ? { run: fromRun } : "task");
    void navigate({ to: "/editor", search: {}, replace: true, resetScroll: false });
  }, [canCreate, create, fromRun, navigate]);

  const close = () => {
    setCreation(null);
    toggle.current?.focus();
  };

  const [query, setQuery] = useState(previous?.query ?? "");
  const [filter, setFilter] = useState(previous?.filter ?? "All");
  const [current, setCurrent] = useState(previous?.current ?? "");
  const groups = [
    "All",
    ...(recentItems.length ? ["Recent"] : []),
    ...new Set(items.map((wf) => wf.group)),
  ];
  const source = groups.includes(filter) ? filter : "All";
  const shown = (source === "Recent" ? recentItems : items).filter(
    (wf) =>
      (source === "All" || source === "Recent" || wf.group === source) &&
      `${wf.name} ${wf.description}`.toLowerCase().includes(query.trim().toLowerCase()),
  );
  const remember = (id: string) => {
    client.setQueryData<View>(viewKey, { query, filter: source, current: id });
  };
  const selected =
    shown.find((wf) => wf.id === current && !wf.unavailable) ?? shown.find((wf) => !wf.unavailable);
  const cleaned = newName.trim();
  const error = workflowNameError(
    cleaned,
    items.some((wf) => wf.group === "Project" && wf.name === cleaned),
  );
  return (
    <main className="studio-catalog">
      <div className="studio-catalog-row">
        <h1>Workflows</h1>
        {canCreate && (
          <Button
            ref={toggle}
            variant="primary"
            size="sm"
            className="creation-toggle"
            aria-expanded={!!creation}
            onClick={() => (creation ? close() : setCreation("task"))}
          >
            <Plus size={14} />
            New workflow
            {creation ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          </Button>
        )}
      </div>
      {canCreate && creation && (
        <WorkflowCreation
          catalog={catalog}
          source={creation}
          onChange={setCreation}
          onClose={close}
          onScratch={() => setScratch(true)}
        />
      )}
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : workflowsQuery.isError ? (
        <ErrorBanner error={workflowsQuery.error} onRetry={() => void workflowsQuery.refetch()} />
      ) : access.isLoading || workflowsQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading workflows" />
      ) : unavailable ? (
        <EmptyState
          title="Workflow catalog unavailable"
          description="Choose a workspace and project you can access."
        />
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
                  aria-pressed={source === group}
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
                    ref={(row) => {
                      if (row && !row.disabled && returnTo.current === wf.id) {
                        returnTo.current = undefined;
                        row.focus({ preventScroll: true });
                        row.scrollIntoView?.({ block: "nearest" });
                      }
                    }}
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
                      onClick={() => remember(wf.id)}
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
                  onOpen={() => remember(selected.id)}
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
        open={scratch && canCreate}
        onOpenChange={setScratch}
        title="New workflow"
        description="Choose a short lowercase identifier (letters, digits, hyphens)."
      >
        <form
          className="space-y-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (!cleaned || error || !canCreate) return;
            remember(selected?.id ?? "");
            setScratch(false);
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
            <Button variant="secondary" size="sm" onClick={() => setScratch(false)}>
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
