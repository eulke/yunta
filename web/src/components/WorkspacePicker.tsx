import { useNavigate } from "@tanstack/react-router";
import { Building2, Layers, Pencil, Plus } from "lucide-react";
import { Tabs } from "radix-ui";
import { useState } from "react";
import { useOrganizationAccess } from "../features/organizations/useOrganizationAccess";
import { WorkspaceEditor } from "../features/work/WorkspaceEditor";
import {
  getAvailableOperationContracts,
  resolveProjectAccess,
  resolveWorkspacePermissions,
} from "../lib/workspaceAccess";
import type { Workspace } from "../protocol/generated";
import { useWorkspaces } from "../protocol/queries";
import { Find, ProjectPicker, type ProjectPickerProps, ProjectRows } from "./ProjectPicker";
import { workspaceLabel } from "./projectTargets";
import { ErrorBanner, LoadingSkeleton } from "./StateNotice";
import { Button, ModalDialog, TonePill } from "./ui";

const tabStyle =
  "min-h-11 cursor-pointer border-b-2 border-transparent text-label text-ink-muted hover:text-ink-primary aria-selected:border-tone-accent-solid aria-selected:text-ink-primary focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-border-focus";

export function WorkspacePicker(props: ProjectPickerProps) {
  const { access, selected, onClose, onSelect } = props;
  const { activeWorkspace, role, init } = access;
  const navigate = useNavigate();
  const catalog = useWorkspaces();
  const { workspaceAction, permissions } = useOrganizationAccess();
  const [tab, setTab] = useState("projects");
  const [editor, setEditor] = useState<Workspace | "new" | null>(null);
  const [filter, setFilter] = useState("");
  const workspaces = catalog.isSuccess ? (catalog.data.items ?? []) : [];
  const canManageCatalog = catalog.isSuccess && catalog.data.can_manage;
  const workspacePerms = (ws: Workspace) =>
    catalog.isError
      ? { canManage: false, canConfigure: false }
      : resolveWorkspacePermissions(ws, canManageCatalog);

  function readable(workspace: Workspace) {
    const label = workspaceLabel(workspace, workspaces);
    return workspace.projects.flatMap((name) => {
      const level =
        workspace.id === activeWorkspace
          ? access.projectAccess(name)
          : resolveProjectAccess(workspace, name, {
              actorId: init.data?.actor_id,
              role,
              catalogCanManage: canManageCatalog,
            }).access;
      return level ? [{ name, access: level, workspace: workspace.id, workspaceLabel: label }] : [];
    });
  }

  const editorPerms = editor && editor !== "new" ? workspacePerms(editor) : null;
  if (editor && (editor === "new" ? canManageCatalog : editorPerms?.canManage)) {
    return (
      <WorkspaceEditor
        initial={editor === "new" ? null : editor}
        catalog={workspaces}
        canConfigure={editor === "new" || Boolean(editorPerms?.canConfigure)}
        canRemove={editor !== "new" && Boolean(editorPerms?.canConfigure)}
        onCancel={() => setEditor(null)}
        onSaved={(saved) => {
          setEditor(null);
          setFilter(saved && editor === "new" ? saved.id : "");
          if (saved?.projects.length === 1 && editor === "new") {
            const [project] = readable(saved);
            if (project) onSelect({ project: project.name, workspace: saved.id });
          } else if (!saved && editor !== "new" && editor.id === activeWorkspace) {
            setTab("projects");
          }
        }}
      />
    );
  }

  const search = filter.trim().toLowerCase();
  const groups = workspaces.map((workspace) => ({ workspace, projects: readable(workspace) }));
  const scoped = groups.find(({ workspace }) => workspace.id === activeWorkspace)?.projects ?? [];
  const visible = groups.filter(({ workspace, projects }) =>
    [
      workspace.id,
      workspace.name,
      workspace.organization ?? "",
      ...projects.map(({ name }) => name),
    ].some((value) => value.toLowerCase().includes(search)),
  );

  return (
    <ModalDialog open title="Switch project" onOpenChange={onClose}>
      <Tabs.Root value={tab} onValueChange={setTab} className="[overflow-wrap:anywhere]">
        <Tabs.List
          aria-label="Switch project"
          className="flex flex-wrap gap-x-5 border-b border-border-subtle"
        >
          <Tabs.Trigger value="projects" className={tabStyle}>
            Projects
          </Tabs.Trigger>
          <Tabs.Trigger value="workspaces" className={tabStyle}>
            Workspaces
          </Tabs.Trigger>
        </Tabs.List>
        <Tabs.Content value="projects" className="pt-3">
          <ProjectPicker
            {...props}
            scoped={scoped}
            canAdd={role === "admin" && permissions.canCreate}
          />
        </Tabs.Content>
        <Tabs.Content value="workspaces" className="space-y-3 pt-3">
          <p className="text-body text-ink-muted">
            Workspaces are optional. They group projects, access and automations.
          </p>
          {catalog.isLoading ? <LoadingSkeleton rows={2} label="Loading workspaces" /> : null}
          {catalog.isError ? (
            <ErrorBanner error={catalog.error} onRetry={() => void catalog.refetch()} />
          ) : null}
          {catalog.isSuccess && workspaces.length === 0 ? (
            <p role="status" className="text-label text-ink-muted">
              {canManageCatalog
                ? "No workspaces yet."
                : "No workspaces are available to your account."}
            </p>
          ) : null}
          {workspaces.length > 1 || filter ? (
            <Find
              label="Find workspace or project"
              placeholder="Find workspace, organization, or project"
              value={filter}
              onChange={setFilter}
            />
          ) : null}
          {search && catalog.isSuccess && !visible.length ? (
            <p role="status" className="text-label text-ink-muted">
              No matching workspaces.
            </p>
          ) : null}
          <ul className="divide-y divide-border-subtle">
            {visible.map(({ workspace, projects }) => {
              const perms = workspacePerms(workspace);
              const contracts = getAvailableOperationContracts(workspace);
              const label = workspaceLabel(workspace, workspaces);
              const overview =
                projects.find(
                  ({ name }) => workspace.id === selected.workspace && name === selected.project,
                ) ?? projects[0];
              return (
                <li key={workspace.id} className="space-y-2 py-3 first:pt-0">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="min-w-0">
                      <h3 className="text-label font-semibold text-ink-primary">
                        {workspace.name}
                      </h3>
                      <p className="text-caption text-ink-muted">
                        {workspace.organization ? `${workspace.organization} · ` : null}
                        {workspace.id}
                      </p>
                    </div>
                    <div className="flex flex-wrap items-center gap-1">
                      {overview ? (
                        <Button
                          size="sm"
                          variant="ghost"
                          aria-label={`Open ${label} overview`}
                          onClick={() =>
                            onSelect({
                              project: overview.name,
                              workspace: workspace.id,
                              overview: true,
                            })
                          }
                        >
                          <Layers className="size-3.5" aria-hidden />
                          Overview
                        </Button>
                      ) : null}
                      {perms.canManage ? (
                        <Button
                          size="sm"
                          variant="ghost"
                          aria-label={perms.canConfigure ? `Edit ${label}` : `Members of ${label}`}
                          onClick={() => setEditor(workspace)}
                        >
                          <Pencil className="size-3.5" aria-hidden />
                          {perms.canConfigure ? "Edit" : "Members"}
                        </Button>
                      ) : null}
                    </div>
                  </div>
                  {projects.length ? (
                    <ProjectRows rows={projects} selected={selected} onSelect={onSelect} />
                  ) : (
                    <p className="text-label text-ink-muted">
                      No project access in this workspace.
                    </p>
                  )}
                  {contracts.length ? (
                    <div className="flex flex-wrap items-center gap-1 text-caption text-ink-muted">
                      Team operations
                      {contracts.map((contract) => (
                        <TonePill key={contract.name} className="max-w-full whitespace-normal">
                          {contract.name}
                        </TonePill>
                      ))}
                    </div>
                  ) : null}
                </li>
              );
            })}
          </ul>
          {workspaceAction || canManageCatalog ? (
            <div className="flex flex-wrap items-center justify-end gap-2 border-t border-border-subtle pt-3">
              {workspaceAction ? (
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => {
                    onClose();
                    void navigate({ to: "/settings/$scope", params: { scope: "organization" } });
                  }}
                >
                  <Building2 className="size-4 shrink-0" aria-hidden />
                  {workspaceAction}
                </Button>
              ) : null}
              {canManageCatalog ? (
                <Button variant="primary" size="sm" onClick={() => setEditor("new")}>
                  <Plus className="size-4 shrink-0" aria-hidden />
                  New workspace
                </Button>
              ) : null}
            </div>
          ) : null}
        </Tabs.Content>
      </Tabs.Root>
    </ModalDialog>
  );
}
