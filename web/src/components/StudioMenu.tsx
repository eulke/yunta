import { Link } from "@tanstack/react-router";
import { ChevronDown, ChevronRight, Network } from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { useState } from "react";
import { useActiveProject } from "../lib/project";
import { useWorkflows } from "../protocol/queries";

// Resolve the editable source in the current project. A run may name an old workflow,
// a personal copy or an installed pack that the current project cannot edit.
export function StudioMenu({ shortcut = false }: { shortcut?: boolean }) {
  const { activeProject } = useActiveProject();
  const [open, setOpen] = useState(false);
  const catalog = useWorkflows(open, activeProject);
  const project = activeProject === "default" ? null : activeProject;
  const choices = catalog.isError
    ? []
    : (catalog.data?.items ?? []).filter(
        (wf) =>
          !wf.name.includes("/") &&
          (wf.place.kind !== "other_project" || wf.place.project === project),
      );
  return (
    <DropdownMenu.Root open={open} onOpenChange={setOpen}>
      <DropdownMenu.Trigger asChild>
        {shortcut ? (
          <button type="button" className="inbox-row w-full text-left cursor-pointer">
            <Network />
            <span>
              <strong>Workflow Studio</strong>
              <small>Choose a workflow to edit</small>
            </span>
            <ChevronRight />
          </button>
        ) : (
          <button
            type="button"
            className="inline-flex cursor-pointer items-center gap-1 rounded-sm px-2.5 py-1.5 text-label text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary data-[state=open]:bg-ctrl-highlight"
          >
            Studio <ChevronDown className="size-3.5" />
          </button>
        )}
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          sideOffset={6}
          align="start"
          aria-label="Open in Studio"
          className="z-50 w-72 max-w-[92vw] max-h-[min(60dvh,var(--radix-dropdown-menu-content-available-height))] overflow-auto rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
        >
          <DropdownMenu.Label className="px-3 py-2 text-caption text-ink-muted [overflow-wrap:anywhere]">
            {catalog.isLoading
              ? "Loading workflows…"
              : catalog.isError
                ? "Workflow list unavailable"
                : choices.length
                  ? "Open in Studio"
                  : "No local workflows"}
          </DropdownMenu.Label>
          {choices.map(({ name, place }) => {
            const source =
              place.kind === "person" ? "person" : project ? `other:${project}` : "project";
            return (
              <DropdownMenu.Item key={`${name}:${source}`} asChild>
                <Link
                  className="flex items-center justify-between gap-3 rounded-sm px-3 py-2 text-label text-ink-primary data-highlighted:bg-ctrl-highlight"
                  to="/editor/$workflow"
                  params={{ workflow: name }}
                  search={{ place: source }}
                >
                  <span className="[overflow-wrap:anywhere]">{name}</span>
                  <span className="truncate text-caption text-ink-muted">
                    {source === "person" ? "Personal" : (project ?? "Project")}
                  </span>
                </Link>
              </DropdownMenu.Item>
            );
          })}
          <DropdownMenu.Separator className="my-1 h-px bg-border-subtle" />
          <DropdownMenu.Item asChild>
            <Link
              to="/editor"
              className="block rounded-sm px-3 py-2 text-label text-tone-accent-fg data-highlighted:bg-ctrl-highlight"
            >
              Browse all workflows
            </Link>
          </DropdownMenu.Item>
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}
