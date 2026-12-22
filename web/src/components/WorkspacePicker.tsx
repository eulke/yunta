import { Check, ChevronRight, Pencil, Plus } from "lucide-react";
import { useState } from "react";
import { WorkspaceEditor } from "../features/work/WorkspaceEditor";
import { useActiveProject } from "../lib/project";
import type { Workspace } from "../protocol/generated";
import { useWorkspaces } from "../protocol/queries";
import { ErrorBanner, LoadingSkeleton } from "./StateNotice";
import { Button, ModalDialog, TonePill } from "./ui";

export function WorkspacePicker({
  onClose,
  onSelect,
}: {
  onClose: () => void;
  onSelect: (project: string | null, workspace: string | null) => void;
}) {
  const { activeWorkspace, activeProject } = useActiveProject();
  const catalog = useWorkspaces();
  const [editor, setEditor] = useState<Workspace | "new" | null>(null);
  const [filter, setFilter] = useState("");
  const workspaces = catalog.data?.items ?? [];
  const canManage = catalog.data?.can_manage && !catalog.isError;
  const search = filter.trim().toLowerCase();
  const visible = workspaces.filter((workspace) =>
    [workspace.id, workspace.name, ...workspace.projects].some((value) =>
      value.toLowerCase().includes(search),
    ),
  );

  if (editor && canManage) {
    return (
      <WorkspaceEditor
        initial={editor === "new" ? null : editor}
        catalog={workspaces}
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
      description="Choose a project to work in. The same project can belong to several workspaces."
      onOpenChange={onClose}
      footer={
        <>
          {activeWorkspace ? (
            <Button variant="ghost" className="mr-auto" onClick={() => onSelect(null, null)}>
              Leave workspace
            </Button>
          ) : null}
          {canManage ? (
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
          {canManage
            ? "Create a workspace to group projects and connect a Slack channel."
            : "No workspaces are available to your account."}
        </p>
      ) : null}
      {workspaces.length > 0 ? (
        <input
          aria-label="Find workspace or project"
          className="w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body"
          type="search"
          placeholder="Find workspace or project…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      ) : null}
      {search && !visible.length ? (
        <p className="mt-3 text-label text-ink-muted">No matches</p>
      ) : null}
      <ul className="divide-y divide-border-subtle">
        {visible.map((workspace) => (
          <li key={workspace.id} className="py-3">
            <div className="flex items-center justify-between gap-2">
              <div className="min-w-0">
                <h3 className="text-label font-medium text-ink-primary break-words">
                  {workspace.name}
                </h3>
                <span className="text-caption text-ink-muted font-mono break-all">
                  {workspace.id}
                </span>
              </div>
              {canManage ? (
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label={`Edit ${workspace.name}`}
                  onClick={() => setEditor(workspace)}
                >
                  <Pencil className="h-3.5 w-3.5" />
                  Edit
                </Button>
              ) : null}
            </div>
            <div className="mt-2 space-y-1">
              {workspace.projects.map((project) => {
                const active = activeWorkspace === workspace.id && activeProject === project;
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
                    {!canManage ? (
                      <span className="text-caption text-ink-muted">
                        {workspace.members?.find((m) => m.project === project)?.access}
                      </span>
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
            {workspace.available_operations?.length ? (
              <div className="mt-2 flex items-center gap-1 flex-wrap text-caption text-ink-muted">
                Team operations
                {workspace.available_operations.map((name) => (
                  <TonePill key={name}>{name}</TonePill>
                ))}
              </div>
            ) : null}
          </li>
        ))}
      </ul>
    </ModalDialog>
  );
}
