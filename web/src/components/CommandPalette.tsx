import { useNavigate } from "@tanstack/react-router";
import { Command } from "cmdk";
import {
  Activity,
  BookOpen,
  Boxes,
  Building2,
  Cpu,
  FileCode2,
  GitBranch,
  Inbox,
  Layers,
  Play,
  Search,
  Server,
  Settings,
  SunMoon,
} from "lucide-react";
import { Dialog as RadixDialog } from "radix-ui";
import { shortRunId } from "../lib/format";
import { useActiveProject } from "../lib/project";
import { useTheme } from "../lib/theme";
import { useMaintenanceState, useRuns } from "../protocol/queries";

export function CommandPalette({
  open,
  onOpenChange,
  onOpenStartRun,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onOpenStartRun?: () => void;
}) {
  const navigate = useNavigate();
  const { activeProject, activeWorkspace } = useActiveProject();
  const { workspaceReady } = useMaintenanceState();
  const { data: runsData } = useRuns(false, open && workspaceReady, activeProject, activeWorkspace);
  const { cycleTheme, theme } = useTheme();
  const runs = runsData?.items ?? [];

  const go = (to: string) => {
    onOpenChange(false);
    void navigate({ to });
  };

  return (
    <RadixDialog.Root open={open} onOpenChange={onOpenChange}>
      <RadixDialog.Portal>
        <RadixDialog.Overlay className="fixed inset-0 z-50 bg-surface-scrim" />
        <RadixDialog.Content
          aria-label="Command palette"
          className="fixed left-1/2 top-[14%] z-50 w-[min(600px,94vw)] -translate-x-1/2 overflow-hidden rounded-lg border border-border-default bg-surface-overlay shadow-lg focus:outline-none"
        >
          <RadixDialog.Title className="sr-only">Command palette</RadixDialog.Title>
          <RadixDialog.Description className="sr-only">
            Jump to destinations, waiting decisions, active runs, or workspace actions.
          </RadixDialog.Description>
          <Command className="flex flex-col" label="Command palette">
            <div className="flex items-center gap-2 border-b border-border-subtle px-3.5 py-2.5">
              <Search className="h-4 w-4 text-ink-muted shrink-0" />
              <Command.Input
                autoFocus
                placeholder="Jump to view, run ID, decision, or command…"
                className="w-full bg-transparent text-body text-ink-primary placeholder:text-ink-muted focus:outline-none"
              />
              <kbd className="rounded-xs border border-border-subtle bg-surface-subtle px-1.5 py-0.5 font-mono text-caption text-ink-muted">
                Esc
              </kbd>
            </div>

            <Command.List className="max-h-[60dvh] overflow-y-auto p-2">
              <Command.Empty className="py-6 text-center text-body text-ink-muted">
                No matching destinations or runs.
              </Command.Empty>

              <Command.Group
                heading="Navigate"
                className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
              >
                <PaletteItem onSelect={() => go("/today")} icon={<Inbox className="h-4 w-4" />}>
                  Today
                </PaletteItem>
                <PaletteItem onSelect={() => go("/work")} icon={<GitBranch className="h-4 w-4" />}>
                  Work — Runs, Merge Queue, Initiatives
                </PaletteItem>
                <PaletteItem
                  onSelect={() => go("/workspace")}
                  icon={<Layers className="h-4 w-4" />}
                >
                  Workspace — Overview, projects, operations, automations
                </PaletteItem>
                <PaletteItem
                  onSelect={() => go("/settings/organization")}
                  icon={<Building2 className="h-4 w-4" />}
                >
                  Organizations &amp; teams
                </PaletteItem>
                <PaletteItem onSelect={() => go("/health")} icon={<Activity className="h-4 w-4" />}>
                  Health
                </PaletteItem>
                <PaletteItem
                  onSelect={() => go("/knowledge")}
                  icon={<BookOpen className="h-4 w-4" />}
                >
                  Knowledge
                </PaletteItem>
                <PaletteItem
                  onSelect={() => go("/editor")}
                  icon={<FileCode2 className="h-4 w-4" />}
                >
                  Workflows
                </PaletteItem>
                <PaletteItem
                  onSelect={() => go("/settings/person")}
                  icon={<Settings className="h-4 w-4" />}
                >
                  Settings
                </PaletteItem>
              </Command.Group>

              <Command.Group
                heading="Operations"
                className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
              >
                <PaletteItem onSelect={() => go("/packs")} icon={<Boxes className="h-4 w-4" />}>
                  Packs
                </PaletteItem>
                <PaletteItem onSelect={() => go("/providers")} icon={<Cpu className="h-4 w-4" />}>
                  Providers
                </PaletteItem>
                <PaletteItem onSelect={() => go("/daemon")} icon={<Server className="h-4 w-4" />}>
                  Daemon status, migrations &amp; diagnostics
                </PaletteItem>
                {onOpenStartRun && workspaceReady ? (
                  <PaletteItem
                    onSelect={() => {
                      onOpenChange(false);
                      onOpenStartRun();
                    }}
                    icon={<Play className="h-4 w-4" />}
                  >
                    Start a new run…
                  </PaletteItem>
                ) : null}
                <PaletteItem
                  onSelect={() => {
                    cycleTheme();
                    onOpenChange(false);
                  }}
                  icon={<SunMoon className="h-4 w-4" />}
                >
                  Switch theme (current: {theme})
                </PaletteItem>
              </Command.Group>

              {runs.some((r) => r.decisions.some((d) => d.open)) ? (
                <Command.Group
                  heading="Waiting decisions"
                  className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
                >
                  {runs.flatMap((run) =>
                    run.decisions
                      .filter((d) => d.open)
                      .map((dec) => (
                        <PaletteItem
                          key={`${run.id}:${dec.id}`}
                          value={`decision ${run.id} ${shortRunId(run.id)} ${run.workflow} ${dec.node} ${dec.kind}`}
                          onSelect={() => {
                            onOpenChange(false);
                            void navigate({
                              to: "/runs/$runId/decisions/$decisionId",
                              params: { runId: run.id, decisionId: dec.id },
                            });
                          }}
                          icon={<Inbox className="h-4 w-4 text-tone-warning-fg" />}
                        >
                          <span className="font-mono text-code">{shortRunId(run.id)}</span>
                          <span className="text-ink-muted">·</span>
                          <span>{run.workflow}</span>
                          <span className="text-ink-muted">({dec.node})</span>
                        </PaletteItem>
                      )),
                  )}
                </Command.Group>
              ) : null}

              {runs.length > 0 ? (
                <Command.Group
                  heading="Active runs"
                  className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
                >
                  {runs.slice(0, 12).map((run) => (
                    <PaletteItem
                      key={run.id}
                      value={`run ${run.id} ${shortRunId(run.id)} ${run.workflow} ${run.request ?? ""} ${run.status}`}
                      onSelect={() => {
                        onOpenChange(false);
                        void navigate({
                          to: "/runs/$runId",
                          params: { runId: run.id },
                        });
                      }}
                      icon={<GitBranch className="h-4 w-4 text-ink-muted" />}
                    >
                      <span className="font-mono text-code">{shortRunId(run.id)}</span>
                      <span>{run.workflow}</span>
                      {run.request ? (
                        <span className="truncate text-ink-muted">{run.request}</span>
                      ) : null}
                    </PaletteItem>
                  ))}
                </Command.Group>
              ) : null}
            </Command.List>
          </Command>
        </RadixDialog.Content>
      </RadixDialog.Portal>
    </RadixDialog.Root>
  );
}

function PaletteItem({
  icon,
  children,
  onSelect,
  value,
}: {
  icon: React.ReactNode;
  children: React.ReactNode;
  onSelect: () => void;
  value?: string;
}) {
  return (
    <Command.Item
      {...(value ? { value } : {})}
      onSelect={onSelect}
      className="flex items-center gap-2.5 rounded-sm px-2.5 py-2 text-body text-ink-primary cursor-pointer aria-selected:bg-ctrl-selected aria-selected:text-ink-primary"
    >
      <span className="shrink-0 text-ink-muted">{icon}</span>
      <span className="flex items-center gap-2 min-w-0 truncate">{children}</span>
    </Command.Item>
  );
}
