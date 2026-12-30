import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import {
  Building2,
  ChevronDown,
  ChevronRight,
  FolderGit2,
  Plus,
  Search,
  Server,
  UserRound,
} from "lucide-react";
import { useEffect, useState } from "react";
import { AddProjectForm } from "../../components/AddProjectForm";
import { registeredProjects } from "../../components/projectTargets";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import type { SettingsGroup } from "../../protocol/generated";
import { ownerKey, useSettingsDirectory } from "../../protocol/ownerSettings";
import { useProjects } from "../../protocol/queries";
import type { SettingsScope } from "./sections";

function previousOwner(key: string) {
  try {
    return sessionStorage.getItem(key);
  } catch {
    return null;
  }
}

export function scopeLabel(group: SettingsGroup) {
  switch (group.owner.kind) {
    case "organization":
      return `All projects in ${group.label}`;
    case "personal":
      return "All personal projects";
    case "server":
      return "All projects without an organization on this server";
  }
}

function groupLabel(group: SettingsGroup, groups: SettingsGroup[]) {
  const { owner, label } = group;
  return owner.kind === "organization" &&
    groups.some((item) => item !== group && item.label === label)
    ? `${label} (${owner.id})`
    : label;
}

/** Project links always resolve through the directory. A remembered preference is
 * only a starting point for a page with no explicit destination. */
export function useSettingsSelection(
  scope: SettingsScope,
  activeProject: string | null,
  actor: string | undefined,
  enabled: boolean,
) {
  const query = useSettingsDirectory(enabled);
  const { owner, organization, project } = useSearch({ strict: false });
  const groups = query.data?.items ?? [];
  const registration = scope === "project" ? (project ?? activeProject ?? "default") : undefined;
  const key = `yunta.settings.owner.${actor ?? ""}`;
  const explicit = organization ? `organization:${organization}` : owner;
  const requested = explicit ?? previousOwner(key);
  const projectOwner = registration
    ? groups.find((group) => group.projects.includes(registration))
    : undefined;
  const moved =
    projectOwner && explicit && explicit !== ownerKey(projectOwner.owner)
      ? projectOwner
      : undefined;
  const selected = registration
    ? moved
      ? undefined
      : projectOwner
    : (groups.find((group) => ownerKey(group.owner) === requested) ??
      (!explicit && groups.length === 1 ? groups[0] : undefined));
  const id = selected && ownerKey(selected.owner);
  useEffect(() => {
    if (!actor || !id || !explicit || explicit !== id) return;
    try {
      sessionStorage.setItem(key, id);
    } catch {
      // Links retain the selection even when storage is unavailable.
    }
  }, [actor, explicit, id, key]);
  return { query, groups, selected, id, registration, moved };
}

export type Selection = ReturnType<typeof useSettingsSelection>;

export function OwnerPicker({ selection, scope }: { selection: Selection; scope: SettingsScope }) {
  const { groups, selected, id } = selection;
  const navigate = useNavigate();
  if (!groups.length) return null;
  const Icon =
    selected?.owner.kind === "personal"
      ? UserRound
      : selected?.owner.kind === "server"
        ? Server
        : Building2;
  const choose = groups.length > 1 || !selected;
  return (
    <div className="relative flex min-h-10 min-w-0 max-w-full items-center gap-2.5 rounded-md px-2.5 text-body font-medium text-ink-primary min-[841px]:mb-5">
      <Icon className="size-[17px] shrink-0 text-ink-muted" aria-hidden />
      <span className="truncate">{selected ? groupLabel(selected, groups) : "Choose owner"}</span>
      {choose && (
        <>
          <ChevronDown className="ml-auto size-4 shrink-0 text-ink-muted" aria-hidden />
          <select
            aria-label="Settings owner"
            className="absolute inset-0 h-full w-full cursor-pointer appearance-none rounded-md border border-border-default bg-transparent text-transparent hover:border-border-strong focus-visible:outline-2 focus-visible:outline-border-focus [&>option]:text-ink-primary"
            value={id ?? ""}
            onChange={(event) => {
              const next = event.target.value;
              void navigate({
                to: "/settings/$scope",
                params: { scope: scope === "project" ? "projects" : scope },
                search: { owner: next },
                resetScroll: true,
              });
            }}
          >
            <option value="" disabled>
              Choose owner
            </option>
            {groups.map((group) => (
              <option key={ownerKey(group.owner)} value={ownerKey(group.owner)}>
                {groupLabel(group, groups)}
              </option>
            ))}
          </select>
        </>
      )}
    </div>
  );
}

export function NoSelection({ selection }: { selection: Selection }) {
  const { query, registration, groups, moved } = selection;
  if (query.isError)
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <LoadingSkeleton rows={3} label="Loading settings" />;
  if (moved && registration) {
    const label = groupLabel(moved, groups);
    return (
      <section className="space-y-3">
        <h1>Project ownership changed</h1>
        <p className="text-body text-ink-body">This project now uses defaults from {label}.</p>
        <Link
          to="/settings/$scope"
          params={{ scope: "project" }}
          search={{ project: registration, owner: ownerKey(moved.owner) }}
          className="inline-flex min-h-11 items-center text-label text-tone-accent-fg hover:underline"
        >
          Open {registration} in {label}
        </Link>
      </section>
    );
  }
  return (
    <div className="space-y-3">
      <h1>
        {registration
          ? "Project unavailable"
          : groups.length
            ? "Choose an owner"
            : "No projects available"}
      </h1>
      <p className="max-w-prose text-body text-ink-body">
        {registration
          ? "This project is no longer available to your account."
          : groups.length
            ? "Choose whose projects you want to manage in the Settings menu."
            : "Ask an administrator for access to a project or organization."}
      </p>
      {registration && (
        <Link
          to="/settings/$scope"
          params={{ scope: "projects" }}
          className="text-label text-tone-accent-fg hover:underline"
        >
          View projects
        </Link>
      )}
    </div>
  );
}

export function SettingsProjects({
  group,
  canAdd,
  refresh,
}: {
  group: SettingsGroup;
  canAdd: boolean;
  refresh: () => Promise<unknown>;
}) {
  const projects = useProjects();
  const navigate = useNavigate();
  const [filter, setFilter] = useState("");
  const [adding, setAdding] = useState(false);
  const query = filter.trim().toLowerCase();
  const known = new Map(
    registeredProjects(projects.data?.items ?? []).map((item) => [item.name ?? "default", item]),
  );
  const listed = group.projects
    .map((project) => {
      const row = known.get(project);
      return { project, label: row?.label ?? project, path: row?.path };
    })
    .filter(
      ({ project, label, path }) =>
        !query || [project, label, path].some((s) => s?.toLowerCase().includes(query)),
    )
    .sort((a, b) => a.label.localeCompare(b.label, undefined, { numeric: true }));
  const owner = ownerKey(group.owner);
  return (
    <section className="min-w-0 space-y-6" aria-labelledby="projects-heading">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h1 id="projects-heading">Projects</h1>
        {canAdd && group.owner.kind !== "organization" && (
          <Button
            variant="secondary"
            size="sm"
            aria-haspopup="dialog"
            onClick={() => setAdding(true)}
          >
            <Plus className="size-4" aria-hidden />
            Add project
          </Button>
        )}
      </div>
      <p className="max-w-prose text-body text-ink-muted">
        {group.owner.kind === "organization"
          ? `Projects inherit settings from ${group.label}.`
          : "Projects inherit your settings for Agents and Delivery."}{" "}
        Open one to confirm pull requests or change its defaults.
      </p>
      {group.projects.length > 1 && (
        <label className="flex min-h-11 items-center gap-2.5 rounded-md border border-border-default bg-surface-base px-3 focus-within:outline-2 focus-within:outline-border-focus">
          <Search className="size-4 shrink-0 text-ink-muted" aria-hidden />
          <input
            type="search"
            aria-label="Find project"
            autoComplete="off"
            spellCheck={false}
            value={filter}
            onChange={(event) => setFilter(event.target.value)}
            placeholder="Find a project"
            className="min-w-0 flex-1 bg-transparent text-body text-ink-primary placeholder:text-ink-muted focus:outline-none"
          />
        </label>
      )}
      {listed.length ? (
        <ul className="divide-y divide-border-subtle border-y border-border-subtle">
          {listed.map(({ project, label, path }) => (
            <li key={project}>
              <Link
                to="/settings/$scope"
                params={{ scope: "project" }}
                search={{ owner, project }}
                className="group flex min-h-14 items-center gap-3 rounded-sm px-2 py-3.5 hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:outline-border-focus"
              >
                <FolderGit2
                  className="size-[18px] shrink-0 text-ink-muted group-hover:text-ink-primary"
                  aria-hidden
                />
                <span className="min-w-0 flex-1">
                  <span className="block text-body font-medium text-ink-primary">{label}</span>
                  {path && (
                    <span className="mt-0.5 block truncate text-label text-ink-muted" title={path}>
                      {path}
                    </span>
                  )}
                </span>
                <ChevronRight className="size-4 shrink-0 text-ink-muted" aria-hidden />
              </Link>
            </li>
          ))}
        </ul>
      ) : (
        <div
          className="space-y-2 border-t border-border-subtle py-5 text-body text-ink-muted"
          role="status"
        >
          <p>{query ? "No projects match this search." : "No projects here yet."}</p>
          {query ? (
            <Button size="sm" variant="ghost" onClick={() => setFilter("")}>
              Clear search
            </Button>
          ) : (
            group.owner.kind === "organization" &&
            canAdd && (
              <Link
                to="/settings/$scope"
                params={{ scope: "organization" }}
                search={{ owner }}
                className="text-tone-accent-fg hover:underline"
              >
                Manage organization projects
              </Link>
            )
          )}
        </div>
      )}
      <ModalDialog title="Add project" open={adding} onOpenChange={setAdding}>
        <AddProjectForm
          onCancel={() => setAdding(false)}
          onAdded={async ({ project }) => {
            setAdding(false);
            await refresh();
            if (project)
              void navigate({
                to: "/settings/$scope",
                params: { scope: "project" },
                search: { owner, project },
              });
          }}
        />
      </ModalDialog>
    </section>
  );
}
