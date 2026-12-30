import { Link } from "@tanstack/react-router";
import { Check, Plus, RefreshCw, Search, Settings } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";
import type { Access } from "../protocol/generated";
import type { useProjects, useWorkspaceAccess } from "../protocol/queries";
import { AddProjectForm } from "./AddProjectForm";
import type { ProjectTarget, RegisteredProject } from "./projectTargets";
import { ErrorBanner, LoadingSkeleton } from "./StateNotice";
import { Button } from "./ui";

export interface ProjectPickerProps {
  access: ReturnType<typeof useWorkspaceAccess>;
  projects: ReturnType<typeof useProjects>;
  registered: RegisteredProject[];
  selected: ProjectTarget;
  unavailable: boolean;
  onClose: () => void;
  onSelect: (target: ProjectTarget) => void;
}

export function Find({
  label,
  placeholder,
  value,
  onChange,
}: {
  label: string;
  placeholder: string;
  value: string;
  onChange: (value: string) => void;
}) {
  return (
    <label className="flex min-h-11 items-center gap-2 rounded-sm border border-border-default bg-surface-base px-3 focus-within:border-border-focus focus-within:outline-1 focus-within:outline-border-focus">
      <Search className="size-4 shrink-0 text-ink-muted" aria-hidden />
      <input
        type="search"
        aria-label={label}
        placeholder={placeholder}
        className="min-w-0 flex-1 py-2 text-body text-ink-primary placeholder:text-ink-muted focus:outline-none"
        value={value}
        onChange={(event) => onChange(event.target.value)}
      />
    </label>
  );
}

interface WorkspaceProject {
  name: string;
  access: Access;
  workspace: string;
  workspaceLabel: string;
}

export function ProjectRows({
  rows,
  selected,
  onSelect,
}: {
  rows: readonly (RegisteredProject | WorkspaceProject)[];
  selected: ProjectTarget;
  onSelect: ProjectPickerProps["onSelect"];
}) {
  return (
    <ul className="space-y-1">
      {rows.map((row) => {
        const scoped = "workspace" in row;
        const active =
          selected.project === row.name && selected.workspace === (scoped ? row.workspace : null);
        const label = scoped ? row.name : row.label;
        return (
          <li key={row.name ?? "default"}>
            <button
              type="button"
              aria-current={active || undefined}
              onClick={() =>
                onSelect(
                  scoped
                    ? { project: row.name, workspace: row.workspace }
                    : { project: row.name, workspace: null },
                )
              }
              className="flex min-h-11 w-full cursor-pointer items-center gap-2 rounded-sm px-3 py-2 text-left text-body text-ink-primary hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-border-focus aria-current:bg-tone-accent-bg aria-current:text-tone-accent-fg"
            >
              <span className="sr-only">Open</span>{" "}
              <span className="min-w-0 flex-1 font-medium">
                <span>{label}</span>{" "}
                {!scoped && row.path ? (
                  <span
                    className={`mt-0.5 block font-mono text-caption ${active ? "" : "text-ink-muted"}`}
                  >
                    {row.path}
                  </span>
                ) : null}
              </span>{" "}
              {scoped ? (
                <span className={`text-caption ${active ? "" : "text-ink-muted"}`}>
                  {row.access} <span className="sr-only">access in {row.workspaceLabel}</span>
                </span>
              ) : (
                <span className="sr-only">without a workspace</span>
              )}
              {active ? <Check className="size-4 shrink-0" aria-hidden /> : null}
            </button>
          </li>
        );
      })}
    </ul>
  );
}

export function ProjectPicker({
  access,
  projects,
  registered,
  selected,
  unavailable,
  onSelect,
  onClose,
  canAdd,
  scoped,
}: ProjectPickerProps & { canAdd: boolean; scoped: WorkspaceProject[] }) {
  const [filter, setFilter] = useState("");
  const [adding, setAdding] = useState(false);
  const instructions = useId();
  const guide = useRef<HTMLDivElement>(null);
  const opener = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (adding) guide.current?.scrollIntoView?.({ block: "nearest" });
  }, [adding]);
  const { activeWorkspace, catalog } = access;
  const standalone = registered.find(({ name }) => (name ?? "default") === selected.project);
  const search = filter.trim().toLowerCase();
  const matches = (value: string) => value.toLowerCase().includes(search);
  const inWorkspace = scoped.filter(({ name }) => matches(name));
  const outside = registered.filter(
    ({ label, path, name }) =>
      matches(label) || matches(name ?? "default") || (path && matches(path)),
  );
  const busy = projects.isFetching || Boolean(activeWorkspace && catalog.isFetching);
  const resolved =
    projects.isSuccess && (!activeWorkspace || (catalog.isSuccess && !access.isLoading));
  const count = registered.length + scoped.length;
  return (
    <div className="@container/projects space-y-3">
      <p className="text-body text-ink-muted">
        A project is a checkout on the computer running Yunta.{" "}
        {canAdd ? (
          <Link
            to="/settings/$scope"
            params={{ scope: "projects" }}
            onClick={onClose}
            className="text-ink-primary underline underline-offset-2"
          >
            Manage projects
          </Link>
        ) : null}
      </p>
      {count > 1 || filter ? (
        <Find
          label="Find project"
          placeholder={
            registered.some(({ path }) => path) ? "Find by name or path" : "Find by name"
          }
          value={filter}
          onChange={setFilter}
        />
      ) : null}
      {projects.isLoading ? <LoadingSkeleton rows={2} label="Loading projects" /> : null}
      {projects.isError ? (
        <ErrorBanner error={projects.error} onRetry={() => void projects.refetch()} />
      ) : null}
      {activeWorkspace && access.isLoading ? (
        <LoadingSkeleton rows={1} label="Loading workspace" />
      ) : null}
      {activeWorkspace && catalog.isError ? (
        <ErrorBanner error={catalog.error} onRetry={() => void catalog.refetch()} />
      ) : null}
      {activeWorkspace && !access.isLoading && catalog.isSuccess && unavailable ? (
        <p role="alert" className="text-label text-tone-warning-fg">
          The selected workspace or project is unavailable. Choose another project to continue.
        </p>
      ) : null}
      {resolved && count === 0 ? (
        <p role="status" className="text-label text-ink-muted">
          No projects are available to your account.
          {canAdd ? null : " Ask an administrator for access."}
        </p>
      ) : null}
      {resolved && count > 0 && !inWorkspace.length && !outside.length ? (
        <p role="status" className="text-label text-ink-muted">
          No matching projects.
        </p>
      ) : null}
      {inWorkspace[0] ? (
        <div className="space-y-1">
          <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
            <h3 className="text-label text-ink-muted">In {inWorkspace[0].workspaceLabel}</h3>
            {standalone ? (
              <Button
                size="sm"
                variant="ghost"
                onClick={() => onSelect({ project: standalone.name, workspace: null })}
              >
                Leave workspace
              </Button>
            ) : null}
          </div>
          <ProjectRows rows={inWorkspace} selected={selected} onSelect={onSelect} />
        </div>
      ) : null}
      {outside.length > 0 ? (
        <div className="space-y-2">
          {activeWorkspace ? (
            <h3 className="text-label text-ink-muted">Without a workspace</h3>
          ) : null}
          <ProjectRows rows={outside} selected={selected} onSelect={onSelect} />
        </div>
      ) : null}
      <div className="flex flex-wrap items-center gap-1 border-t border-border-subtle pt-3 @max-[25rem]/projects:[&_svg]:hidden">
        {!unavailable ? (
          <Link
            to="/settings/$scope"
            params={{ scope: "project" }}
            onClick={onClose}
            className="mr-auto inline-flex min-h-11 items-center gap-1.5 rounded-sm px-2 text-label text-ink-body hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-border-focus sm:min-h-8 @max-[18rem]/projects:basis-full"
          >
            <Settings className="size-4 shrink-0" aria-hidden />
            Project settings
          </Link>
        ) : null}
        <Button
          variant="ghost"
          size="sm"
          aria-disabled={busy}
          onClick={() => {
            void projects.refetch();
            if (activeWorkspace) void catalog.refetch();
          }}
        >
          <RefreshCw className={`size-4 shrink-0 ${busy ? "animate-spin" : ""}`} aria-hidden />
          Refresh
        </Button>
        {canAdd ? (
          <Button
            size="sm"
            ref={opener}
            aria-expanded={adding}
            aria-controls={adding ? instructions : undefined}
            onClick={() => setAdding(!adding)}
          >
            <Plus className="size-4 shrink-0" aria-hidden />
            Add project
          </Button>
        ) : null}
      </div>
      {canAdd && adding ? (
        <div id={instructions} ref={guide} className="space-y-2 text-body text-ink-body">
          <AddProjectForm
            submitLabel="Add and open"
            onAdded={onSelect}
            onCancel={() => {
              setAdding(false);
              opener.current?.focus();
            }}
          />
          <p className="text-caption text-ink-muted">
            Or use an unused name in a terminal on that computer, then choose Refresh.
          </p>
          <code className="block rounded-sm bg-surface-subtle px-3 py-2 font-mono text-code text-ink-primary">
            yunta project add shop /srv/shop
          </code>
        </div>
      ) : null}
    </div>
  );
}
