import { useNavigate } from "@tanstack/react-router";
import { Command, useCommandState } from "cmdk";
import { FileCode2, GitBranch, Play, Search, Settings, SunMoon } from "lucide-react";
import { Dialog as RadixDialog } from "radix-ui";
import { useWorkflowCatalog } from "../features/editor/workflowCatalog";
import { capital } from "../features/models/words";
import { useOrganizationAccess } from "../features/organizations/useOrganizationAccess";
import { type SettingsAccess, visibleSettings } from "../features/settings/sections";
import { topics } from "../features/settings/settingsTopics";
import { shortRunId } from "../lib/format";
import { type Answerer, answererOf, markOf, markWord } from "../lib/marks";
import { useActiveProject } from "../lib/project";
import { useTheme } from "../lib/theme";
import { useRuns } from "../protocol/queries";
import { Sign } from "./count/Sign";
import { deliveryTabs, preferences, primary, systemLinks, workspaceLinks } from "./Navigation";
import { ErrorBanner } from "./StateNotice";
import { UsageMeter } from "./UsageMeter";

/** Whose answer a decision needs, the reader first. */
const ANSWERERS: readonly Answerer[] = ["reader", "approver"];

export function CommandPalette({
  open,
  onOpenChange,
  mayStartRun,
  canLink,
  isAdmin,
  available,
}: {
  open: boolean;
  available: boolean;
  canLink: boolean;
  isAdmin: boolean;
  onOpenChange: (open: boolean) => void;
  /** Whether the person may start a run in the project selected. */
  mayStartRun: boolean;
}) {
  const navigate = useNavigate();
  const { activeProject, activeWorkspace } = useActiveProject();
  const enabled = open && available;
  const { canManage, permissions } = useOrganizationAccess(enabled);
  const {
    data: runsData,
    isError: runsIsError,
    error: runsError,
    refetch: refetchRuns,
  } = useRuns(false, enabled, activeProject, activeWorkspace);
  const { items, recentItems, workflowsQuery } = useWorkflowCatalog(enabled);
  const workflows = [
    ...recentItems,
    ...items.filter((wf) => !wf.unavailable && !recentItems.includes(wf)),
  ];
  const { cycleTheme, theme } = useTheme();
  const runs = enabled ? (runsData?.items ?? []) : [];
  const waiting = runs.flatMap((run) =>
    run.decisions
      .filter((dec) => dec.open && dec.kind !== "pull_request")
      .map((dec) => ({ run, dec })),
  );
  const asked = ANSWERERS.map((answerer) => ({
    answerer,
    decisions: waiting.filter(({ dec }) => answererOf(dec.can_resolve) === answerer),
  })).filter(({ decisions }) => decisions.length > 0);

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
                placeholder="Search workflows, runs, decisions or commands…"
                className="w-full bg-transparent text-body text-ink-primary placeholder:text-ink-muted focus:outline-none"
              />
              <kbd className="rounded-xs border border-border-subtle bg-surface-subtle px-1.5 py-0.5 font-mono text-caption text-ink-muted">
                Esc
              </kbd>
            </div>

            <Command.List className="max-h-[60dvh] overflow-y-auto p-2">
              {enabled && (runsIsError || workflowsQuery.isError) ? (
                <div className="px-2 py-1.5">
                  <ErrorBanner
                    error={runsIsError ? runsError : workflowsQuery.error}
                    onRetry={() => {
                      if (runsIsError) void refetchRuns();
                      if (workflowsQuery.isError) void workflowsQuery.refetch();
                    }}
                  />
                </div>
              ) : null}
              <Command.Empty className="py-6 text-center text-body text-ink-muted">
                No matches.
              </Command.Empty>

              <Command.Group
                heading="Navigate"
                className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
              >
                {[
                  ...primary.filter((d) => d.label !== "Delivery"),
                  ...workspaceLinks,
                  ...systemLinks,
                  preferences,
                ].map(({ label, icon: Icon, link }) => (
                  <PaletteItem
                    key={label}
                    icon={<Icon className="size-4" />}
                    value={
                      label === "Workflows"
                        ? "Workflows Studio"
                        : label === "Daemon"
                          ? "Daemon migrations diagnostics"
                          : label
                    }
                    onSelect={() => {
                      onOpenChange(false);
                      void navigate(link);
                    }}
                  >
                    {label}
                  </PaletteItem>
                ))}
                {deliveryTabs.map(([tab, label]) => (
                  <PaletteItem
                    key={tab}
                    icon={<GitBranch className="size-4" />}
                    onSelect={() => {
                      onOpenChange(false);
                      void navigate({ to: "/work", search: { tab } });
                    }}
                  >
                    Delivery / {label}
                  </PaletteItem>
                ))}
                {enabled && (
                  <SettingsCommands
                    access={{
                      canLink,
                      canManageOrganization: canManage,
                      serverAdmin: isAdmin && permissions.canCreate,
                    }}
                    close={() => onOpenChange(false)}
                  />
                )}
              </Command.Group>
              {workflows.length > 0 && (
                <Command.Group
                  heading="Open in Studio"
                  className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
                >
                  {workflows.map((wf) => (
                    <PaletteItem
                      key={wf.id}
                      value={`studio ${wf.id} ${wf.group}`}
                      onSelect={() => {
                        onOpenChange(false);
                        void navigate({
                          to: "/editor/$workflow",
                          params: { workflow: wf.name },
                          search: wf.search,
                        });
                      }}
                      icon={<FileCode2 className="size-4" />}
                    >
                      <span className="truncate">{wf.name}</span>
                      <span className="shrink-0 text-caption text-ink-muted">
                        {wf.group}
                        {wf.place?.kind === "other_project" && ` · ${wf.place.project}`}
                      </span>
                    </PaletteItem>
                  ))}
                </Command.Group>
              )}
              <Command.Group
                heading="Actions"
                className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
              >
                {mayStartRun && available ? (
                  <PaletteItem
                    onSelect={() => {
                      onOpenChange(false);
                      void navigate({ to: "/new" });
                    }}
                    icon={<Play className="h-4 w-4" />}
                  >
                    New run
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

              {asked.map(({ answerer, decisions }) => (
                <Command.Group
                  key={answerer}
                  heading={capital(markWord("needs_you", answerer))}
                  className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-caption [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-ink-muted"
                >
                  {decisions.map(({ run, dec }) => (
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
                      icon={<Sign of={markOf("DecisionKind", dec.kind)} />}
                    >
                      <span className="font-mono text-code">{shortRunId(run.id)}</span>
                      <span className="text-ink-muted">·</span>
                      <span>{run.workflow}</span>
                      <span className="text-ink-muted">({dec.node})</span>
                    </PaletteItem>
                  ))}
                </Command.Group>
              ))}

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
                      <span className="ml-auto w-34 shrink-0 whitespace-normal max-sm:hidden">
                        <UsageMeter of={run.usage.meter} />
                      </span>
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

/** Keep the initial list short. Search exposes the pages and direct links to their sections. */
function SettingsCommands({ access, close }: { access: SettingsAccess; close: () => void }) {
  const navigate = useNavigate();
  const query = useCommandState((state) => state.search.trim().toLowerCase());
  if (!query) return null;
  return visibleSettings(access).flatMap(({ links }) =>
    links.flatMap(([scope, label]) => {
      const section = scope === "projects" ? "general" : scope;
      const matches = topics.filter(
        (topic) => topic.surface === section && section !== "delivery" && query !== "settings",
      );
      return [undefined, ...matches].map((topic) => {
        const name = topic ? `Settings / ${label} / ${topic.label}` : `Settings / ${label}`;
        const terms =
          scope === "delivery"
            ? " pull requests PRs forge Git merge"
            : scope === "organization"
              ? " teams"
              : "";
        return (
          <PaletteItem
            key={name}
            value={name + terms}
            icon={<Settings className="size-4" aria-hidden />}
            onSelect={() => {
              close();
              void navigate({
                to: "/settings/$scope",
                params: { scope: topic && scope === "projects" ? "project" : scope },
                ...(topic && { hash: topic.key }),
              });
            }}
          >
            {name}
          </PaletteItem>
        );
      });
    }),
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
      <span className="flex flex-1 items-center gap-2 min-w-0 truncate">{children}</span>
    </Command.Item>
  );
}
