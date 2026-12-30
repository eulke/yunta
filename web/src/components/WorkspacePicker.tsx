import { useNavigate } from "@tanstack/react-router";
import { Building2, Check, ChevronRight, Layers, Pencil, Plus } from "lucide-react";
import { useState } from "react";
import { useOrganizationAccess } from "../features/organizations/useOrganizationAccess";
import { WorkspaceEditor } from "../features/work/WorkspaceEditor";
import { useActiveProject } from "../lib/project";
import {
  getAvailableOperationContracts,
  resolveProjectAccess,
  resolveWorkspacePermissions,
} from "../lib/workspaceAccess";
import type { Workspace } from "../protocol/generated";
import { useInitialize, useWorkspaces } from "../protocol/queries";
import { ErrorBanner, LoadingSkeleton } from "./StateNotice";
import { Button, ModalDialog, TonePill } from "./ui";

export function WorkspacePicker({
  onClose,
  onSelect,
}: {
  onClose: () => void;
  onSelect: (project: string | null, workspace: string | null) => void;
}) {
  const navigate = useNavigate();
  const { activeWorkspace, activeProject } = useActiveProject();
  const initQuery = useInitialize();
  const catalog = useWorkspaces();
  const { workspaceAction } = useOrganizationAccess();
  const [editor, setEditor] = useState<Workspace | "new" | null>(null);
  const [filter, setFilter] = useState("");
  const workspaces = catalog.data?.items ?? [];
  const canManageCatalog = Boolean(catalog.data?.can_manage && !catalog.isError);
  const workspacePerms = (ws: Workspace) =>
    catalog.isError
      ? { canManage: false, canConfigure: false }
      : resolveWorkspacePermissions(ws, canManageCatalog);
  const search = filter.trim().toLowerCase();
  const visible = workspaces.filter((workspace) =>
    [workspace.id, workspace.name, workspace.organization ?? "", ...workspace.projects].some(
      (value) => value.toLowerCase().includes(search),
    ),
  );

  const editorPerms = editor && editor !== "new" ? workspacePerms(editor) : null;
  if (editor && (editor === "new" ? canManageCatalog : editorPerms?.canManage)) {
    return (
      <WorkspaceEditor
        initial={editor === "new" ? null : editor}
        catalog={workspaces}
        canConfigure={editor === "new" ? true : Boolean(editorPerms?.canConfigure)}
        canRemove={editor === "new" ? false : Boolean(editorPerms?.canConfigure)}
        onCancel={() => setEditor(null)}
        onSaved={(saved) => {
          setEditor(null);
          setFilter(saved && editor === "new" ? saved.id : "");
          if (saved?.projects.length === 1 && editor === "new") {
            onSelect(saved.projects[0] ?? null, saved.id);
          } else if (!saved && editor !== "new" && editor.id === activeWorkspace) {
            onSelect(null, null);
          }
        }}
      />
    );
  }

  return (
    <ModalDialog
      open
      title="Workspaces"
      description="Choose a project to work in or open a workspace overview. The same project can belong to several workspaces."
      onOpenChange={onClose}
      footer={
        <>
          {activeWorkspace ? (
            <Button variant="ghost" className="mr-auto" onClick={() => onSelect(null, null)}>
              Leave workspace
            </Button>
          ) : null}
          {workspaceAction ? (
            <Button
              variant="ghost"
              onClick={() => {
                onClose();
                void navigate({ to: "/settings/$scope", params: { scope: "organization" } });
              }}
            >
              <Building2 className="h-4 w-4" />
              {workspaceAction}
            </Button>
          ) : null}
          {canManageCatalog ? (
            <Button variant="primary" onClick={() => setEditor("new")}>
              <Plus className="h-4 w-4" /> New workspace
            </Button>
          ) : null}
        </>
      }
    >
      {catalog.isLoading ? <LoadingSkeleton rows={2} label="Loading workspaces" /> : null}
      {catalog.isError ? (
        <ErrorBanner error={catalog.error} onRetry={() => void catalog.refetch()} />
      ) : null}
      {catalog.isSuccess && workspaces.length === 0 ? (
        <p className="rounded-sm bg-surface-subtle p-4 text-body text-ink-muted">
          {canManageCatalog
            ? "Create a workspace to group projects, operations, and automations."
            : "No workspaces are available to your account."}
        </p>
      ) : null}
      {workspaces.length > 0 ? (
        <input
          aria-label="Find workspace or project"
          className="w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body"
          type="search"
          placeholder="Find workspace, organization, or project…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      ) : null}
      {search && !visible.length ? (
        <p className="mt-3 text-label text-ink-muted">No matches</p>
      ) : null}
      <ul className="divide-y divide-border-subtle">
        {visible.map((workspace) => {
          const perms = workspacePerms(workspace);
          const availableContracts = getAvailableOperationContracts(workspace);
          return (
            <li key={workspace.id} className="py-3">
              <div className="flex items-center justify-between gap-2">
                <div className="min-w-0">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <h3 className="text-label font-medium text-ink-primary break-words">
                      {workspace.name}
                    </h3>
                    {workspace.organization ? (
                      <TonePill tone="neutral">{workspace.organization}</TonePill>
                    ) : null}
                  </div>
                  <span className="text-caption text-ink-muted font-mono break-all">
                    {workspace.id}
                  </span>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label={`Open ${workspace.name} overview`}
                    onClick={() => {
                      const nextProject =
                        activeWorkspace === workspace.id &&
                        activeProject &&
                        workspace.projects.includes(activeProject)
                          ? activeProject
                          : (workspace.projects[0] ?? null);
                      if (nextProject) {
                        onSelect(nextProject, workspace.id);
                      } else {
                        onClose();
                      }
                      void navigate({ to: "/workspace" });
                    }}
                  >
                    <Layers className="h-3.5 w-3.5" />
                    Overview
                  </Button>
                  {perms.canManage ? (
                    <Button
                      size="sm"
                      variant="ghost"
                      aria-label={`Edit ${workspace.name}`}
                      onClick={() => setEditor(workspace)}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      {perms.canConfigure ? "Edit" : "Members"}
                    </Button>
                  ) : null}
                </div>
              </div>
              <div className="mt-2 space-y-1">
                {workspace.projects.map((project) => {
                  const active = activeWorkspace === workspace.id && activeProject === project;
                  const access = resolveProjectAccess(workspace, project, {
                    actorId: initQuery.data?.actor_id,
                    role: initQuery.data?.role,
                    catalogCanManage: canManageCatalog,
                  }).access;
                  return (
                    <button
                      key={project}
                      type="button"
                      aria-label={`Open ${project} in ${workspace.name}`}
                      aria-current={active}
                      onClick={() => onSelect(project, workspace.id)}
                      className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-sm px-3 py-2 text-label hover:bg-ctrl-highlight ${active ? "bg-ctrl-selected text-ink-primary" : "text-ink-body"}`}
                    >
                      <span className="mr-auto truncate">{project}</span>
                      {access ? (
                        <span className="text-caption text-ink-muted">{access}</span>
                      ) : null}
                      {active ? (
                        <Check className="h-4 w-4 text-tone-success-fg" />
                      ) : (
                        <ChevronRight className="h-4 w-4 text-ink-muted" />
                      )}
                    </button>
                  );
                })}
              </div>
              {availableContracts.length > 0 ? (
                <div className="mt-2 flex items-center gap-1 flex-wrap text-caption text-ink-muted">
                  Team operations
                  {availableContracts.map((contract) => (
                    <TonePill key={contract.name}>{contract.name}</TonePill>
                  ))}
                </div>
              ) : null}
            </li>
          );
        })}
      </ul>
    </ModalDialog>
  );
}
