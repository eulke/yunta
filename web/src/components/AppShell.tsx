import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useRouterState } from "@tanstack/react-router";
import {
  Activity,
  AlertTriangle,
  BookOpen,
  Boxes,
  Building2,
  Cpu,
  FileCode2,
  GitBranch,
  GraduationCap,
  Inbox,
  Keyboard,
  Layers,
  MoreHorizontal,
  Plus,
  Search,
  Server,
  Settings,
  SunMoon,
  Workflow,
} from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { lazy, type ReactNode, Suspense, useEffect, useMemo, useRef, useState } from "react";
import yuntaLogo from "../brand/yunta.svg?no-inline";
import { Interruption } from "../features/inbox/Interruption";
import { useInbox } from "../features/inbox/useInbox";
import { SetupReturn } from "../features/work/SetupReturn";
import { parseProjectEntry, useActiveProject } from "../lib/project";
import { useTheme } from "../lib/theme";
import { isTypingOrDialogOpen } from "../lib/ui-helpers";
import {
  hasMinimumRole,
  isReadOnlyRole,
  isUnauthenticatedError,
  type YuntaRpcError,
} from "../protocol/client";
import {
  queryKeys,
  useDaemonStatus,
  useInitialize,
  useProjects,
  useRealtime,
} from "../protocol/queries";
import { ConfirmModal } from "./ConfirmModal";
import { SessionRequiredScreen } from "./SessionRequiredScreen";
import { ReadOnlyBanner } from "./StateNotice";
import { StudioMenu } from "./StudioMenu";
import { ModalDialog } from "./ui";

const LazyCommandPalette = lazy(async () => {
  const mod = await import("./CommandPalette");
  return { default: mod.CommandPalette };
});

const LazyStartRunDialog = lazy(async () => {
  const mod = await import("../features/work/StartRunDialog");
  return { default: mod.StartRunDialog };
});

const LazyWorkspacePicker = lazy(async () => {
  const mod = await import("./WorkspacePicker");
  return { default: mod.WorkspacePicker };
});

const PRIMARY_NAV = [
  { to: "/inbox", label: "Inbox", icon: Inbox },
  { to: "/work", label: "Runs", icon: GitBranch },
  { to: "/editor", label: "Workflows", icon: Workflow },
  { to: "/health", label: "Health", icon: Activity },
] as const;

export function AppShell({ children }: { children: ReactNode }) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const pathname = useRouterState({ select: (s) => s.location.pathname });
  const { connectionState, authError, clearAuthError } = useRealtime();
  const initQuery = useInitialize();
  const daemonStatusQuery = useDaemonStatus(initQuery.isSuccess && !authError);
  const maintenanceReason =
    daemonStatusQuery.data !== undefined
      ? (daemonStatusQuery.data.maintenance_reason ?? null)
      : (initQuery.data?.maintenance_reason ?? null);
  const workspaceReady = initQuery.isSuccess && !authError && !maintenanceReason;
  const { activeProject, activeWorkspace, setActiveProject, checkSwitchGuard } = useActiveProject();
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pendingProjectSwitch, setPendingProjectSwitch] = useState<{
    next: string | null;
    workspace: string | null;
    message: string;
  } | null>(null);
  const projectsQuery = useProjects(workspaceReady);
  const registeredProjects = useMemo(
    () =>
      (projectsQuery.data?.items ?? [])
        .map(parseProjectEntry)
        .filter((entry) => entry.id.length > 0),
    [projectsQuery.data?.items],
  );
  const {
    access,
    unavailable,
    runs: activeRunsQuery,
    actionable,
    count: waitingDecisionCount,
  } = useInbox(workspaceReady, false);
  const { workspace, canStart } = access;
  const projectOptions = activeWorkspace
    ? access.readableProjects
    : registeredProjects.map(({ id }) => id).filter((id) => id !== "default");
  const selectProject = (next: string | null, workspace: string | null) => {
    setPickerOpen(false);
    if (next === activeProject && workspace === activeWorkspace) return;
    const warning = checkSwitchGuard();
    if (warning) setPendingProjectSwitch({ next, workspace, message: warning });
    else setActiveProject(next, workspace);
  };
  const { cycleTheme, theme, notificationsEnabled } = useTheme();
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [startRunOpen, setStartRunOpen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);

  const prevMaintenanceReasonRef = useRef<string | null>(maintenanceReason);
  useEffect(() => {
    const prev = prevMaintenanceReasonRef.current;
    prevMaintenanceReasonRef.current = maintenanceReason;
    if (prev !== null && maintenanceReason === null) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.initialize });
      void queryClient.invalidateQueries({ queryKey: ["migrationPlan"] });
      void queryClient.invalidateQueries({ queryKey: ["runs"] });
      void queryClient.invalidateQueries({ queryKey: ["run"] });
      void queryClient.invalidateQueries({ queryKey: ["decision"] });
      void queryClient.invalidateQueries({ queryKey: ["runEvents"] });
      void queryClient.invalidateQueries({ queryKey: ["runReceipt"] });
      void queryClient.invalidateQueries({ queryKey: ["runVerify"] });
      void queryClient.invalidateQueries({ queryKey: ["workflowGraph"] });
      void queryClient.invalidateQueries({ queryKey: ["workflowSource"] });
      void queryClient.invalidateQueries({ queryKey: ["preflight"] });
      void queryClient.invalidateQueries({ queryKey: ["mergeQueue"] });
      void queryClient.invalidateQueries({ queryKey: queryKeys.initiatives });
      void queryClient.invalidateQueries({ queryKey: ["knowledgeSearch"] });
      void queryClient.invalidateQueries({ queryKey: ["knowledgeDoc"] });
      void queryClient.invalidateQueries({ queryKey: ["workflows"] });
      void queryClient.invalidateQueries({ queryKey: ["config"] });
      void queryClient.invalidateQueries({ queryKey: ["adoptionStatus"] });
      void queryClient.invalidateQueries({ queryKey: ["packs"] });
      void queryClient.invalidateQueries({ queryKey: ["metricsSummary"] });
      void queryClient.invalidateQueries({ queryKey: ["metricsFlaky"] });
      void queryClient.invalidateQueries({ queryKey: queryKeys.projects });
      void queryClient.invalidateQueries({ queryKey: queryKeys.organizations });
      void queryClient.invalidateQueries({ queryKey: queryKeys.teams });
      void queryClient.invalidateQueries({ queryKey: queryKeys.workspaces });
      void queryClient.invalidateQueries({ queryKey: ["workspaceWorkflows"] });
      void queryClient.invalidateQueries({ queryKey: queryKeys.workItems });
      void queryClient.invalidateQueries({ queryKey: ["workItemDetail"] });
      void queryClient.invalidateQueries({ queryKey: queryKeys.policyStatus });
      void queryClient.invalidateQueries({ queryKey: queryKeys.providers });
      void queryClient.invalidateQueries({ queryKey: queryKeys.providerModels });
    }
  }, [maintenanceReason, queryClient]);

  useEffect(() => {
    if (notificationsEnabled && waitingDecisionCount > 0) {
      document.title = `(${waitingDecisionCount}) Yunta`;
    } else {
      document.title = "Yunta";
    }
  }, [notificationsEnabled, waitingDecisionCount]);

  const effectiveAuthError =
    authError ??
    (isUnauthenticatedError(initQuery.error) ? (initQuery.error as YuntaRpcError) : null);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen((prev) => !prev);
        return;
      }
      if ((event.metaKey || event.ctrlKey) && event.key === ",") {
        event.preventDefault();
        void navigate({ to: "/settings/$scope", params: { scope: "person" } });
        return;
      }
      if (
        !event.metaKey &&
        !event.ctrlKey &&
        !event.altKey &&
        event.key === "?" &&
        !isTypingOrDialogOpen(event.target)
      ) {
        event.preventDefault();
        setShortcutsOpen((prev) => !prev);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [navigate]);

  if (effectiveAuthError) {
    return (
      <SessionRequiredScreen
        error={effectiveAuthError}
        onRetry={() => {
          void (async () => {
            const res = await initQuery.refetch({ cancelRefetch: false });
            if (res.isSuccess && !res.isError) {
              clearAuthError();
            }
          })();
        }}
      />
    );
  }

  const role = initQuery.data?.role;
  const isReadOnly = isReadOnlyRole(role);
  const mayLaunch = workspaceReady && !unavailable && canStart && hasMinimumRole(role, "runner");

  const isDecisionRoute = pathname.includes("/decisions/");
  const isStudioCanvasRoute = pathname.startsWith("/editor/");
  const isFocusRoute = isDecisionRoute || isStudioCanvasRoute;

  const wsTone =
    connectionState === "connected"
      ? "bg-tone-success-solid"
      : connectionState === "reconnecting" || connectionState === "connecting"
        ? "bg-tone-warning-solid"
        : "bg-tone-danger-solid";
  const wsLabel =
    connectionState === "connected"
      ? "Live"
      : connectionState === "reconnecting"
        ? "Reconnecting"
        : connectionState === "connecting"
          ? "Connecting"
          : "Offline";

  return (
    <div className="min-h-dvh bg-surface-base text-ink-body flex flex-col">
      <header className="sticky top-0 z-30 h-[52px] lg:h-[58px] shrink-0 border-b border-border-subtle bg-surface-base px-2.5 sm:px-4 xl:px-8 flex items-center justify-between gap-1 sm:gap-3">
        <div className="flex items-center gap-4 min-w-0">
          <Link to="/inbox" className="shrink-0 hover:opacity-90">
            <img
              src={yuntaLogo}
              alt="Yunta"
              className="w-[74px] sm:w-[94px]"
              width="94"
              height="24"
            />
          </Link>

          {!isStudioCanvasRoute ? (
            <nav aria-label="Primary" className="hidden lg:flex items-center gap-1">
              {PRIMARY_NAV.map((item) => {
                const active =
                  pathname === item.to ||
                  (item.to === "/work" &&
                    (pathname.startsWith("/runs") || pathname.startsWith("/work/"))) ||
                  (item.to === "/editor" && pathname.startsWith("/editor"));
                return (
                  <Link
                    key={item.to}
                    to={item.to}
                    className={`inline-flex items-center gap-1.5 rounded-sm px-2.5 py-1.5 text-label transition-colors ${
                      active
                        ? "bg-tone-accent-bg/50 font-semibold text-tone-accent-fg"
                        : "text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary"
                    }`}
                  >
                    <span>{item.label}</span>
                    {item.to === "/inbox" && waitingDecisionCount > 0 ? (
                      <span className="font-mono text-caption text-tone-warning-fg tabular-nums">
                        {waitingDecisionCount}
                      </span>
                    ) : null}
                  </Link>
                );
              })}
              {workspaceReady && !unavailable && (
                <StudioMenu key={JSON.stringify([activeWorkspace, activeProject])} />
              )}
            </nav>
          ) : null}
        </div>

        <div className="flex min-w-0 items-center gap-1 sm:gap-2">
          <Interruption
            key={JSON.stringify([initQuery.data?.actor_id, activeWorkspace, activeProject])}
            cases={actionable}
            live={
              workspaceReady &&
              !unavailable &&
              connectionState === "connected" &&
              !activeRunsQuery.isError
            }
          />
          {workspaceReady ? (
            <button
              type="button"
              aria-label={workspace ? `Workspaces, active ${workspace.name}` : "Workspaces"}
              aria-haspopup="dialog"
              onClick={() => setPickerOpen(true)}
              title={workspace?.name ?? "Workspaces"}
              className="inline-flex min-w-0 shrink-0 max-w-32 items-center gap-1.5 rounded-sm px-2 py-1 text-label text-ink-primary hover:bg-ctrl-highlight cursor-pointer"
            >
              <Layers className="h-4 w-4 shrink-0" />
              <span className="hidden xl:block truncate">{workspace?.name ?? "Workspaces"}</span>
            </button>
          ) : null}
          {projectOptions.length > 0 || activeProject ? (
            <select
              aria-label="Active project"
              value={activeProject ?? ""}
              onChange={(e) => selectProject(e.target.value || null, activeWorkspace)}
              disabled={unavailable}
              className="min-w-0 max-w-20 sm:max-w-36 rounded-sm border border-border-default bg-surface-subtle px-2 py-1 text-caption text-ink-primary truncate cursor-pointer"
            >
              {!activeWorkspace ? <option value="">Default project</option> : null}
              {activeProject && !projectOptions.includes(activeProject) ? (
                <option value={activeProject}>{unavailable ? "Unavailable" : activeProject}</option>
              ) : null}
              {projectOptions.map((project) => (
                <option key={project} value={project}>
                  {project}
                </option>
              ))}
            </select>
          ) : null}

          <button
            type="button"
            onClick={() => setPaletteOpen(true)}
            aria-label="Open command palette"
            title="Search or jump to · ⌘K"
            className="inline-flex size-9 shrink-0 items-center justify-center rounded-sm text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
          >
            <Search className="size-4" />
          </button>

          {mayLaunch && pathname !== "/work" && !isFocusRoute ? (
            <button
              type="button"
              aria-label="New run"
              title="New run"
              onClick={() => setStartRunOpen(true)}
              className="inline-flex h-9 min-w-9 shrink-0 cursor-pointer items-center justify-center gap-2 rounded-sm bg-ctrl-primary-bg px-2 sm:px-3 text-label font-semibold text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
            >
              <Plus className="size-4" />
              <span className="hidden sm:inline">New run</span>
            </button>
          ) : null}
          {!isFocusRoute && (
            <Link
              to="/inbox"
              search={{ guide: "start" }}
              title="Getting started"
              aria-label="Getting started"
              className="hidden sm:inline-flex size-9 shrink-0 items-center justify-center text-ink-muted hover:bg-ctrl-highlight rounded-sm"
            >
              <GraduationCap className="size-[18px]" />
            </Link>
          )}
          <span
            role="status"
            title={`Realtime connection: ${wsLabel}`}
            aria-label={`Realtime connection: ${wsLabel}`}
            className="inline-flex shrink-0 items-center gap-1.5 text-caption text-ink-muted"
          >
            <span className={`h-1.5 w-1.5 rounded-full ${wsTone}`} aria-hidden="true" />
            <span className={connectionState === "connected" ? "sr-only" : "hidden xl:inline"}>
              {wsLabel}
            </span>
          </span>

          <button
            type="button"
            onClick={cycleTheme}
            aria-label={`Switch theme (current ${theme})`}
            title={`Theme: ${theme}`}
            className="hidden sm:block rounded-sm p-2 text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
          >
            <SunMoon className="h-4 w-4" />
          </button>

          <DropdownMenu.Root open={moreOpen} onOpenChange={setMoreOpen}>
            <DropdownMenu.Trigger asChild>
              <button
                type="button"
                aria-label="More destinations"
                className="inline-flex items-center gap-1 rounded-sm p-1.5 text-label text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
              >
                <span className="hidden xl:inline">More</span>
                <MoreHorizontal className="size-4" />
              </button>
            </DropdownMenu.Trigger>
            <DropdownMenu.Portal>
              <DropdownMenu.Content
                align="end"
                sideOffset={6}
                className="z-50 min-w-[200px] rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
              >
                <MenuLink to="/knowledge" icon={<BookOpen className="size-4" />}>
                  Knowledge
                </MenuLink>
                <MenuLink to="/workspace" icon={<Layers className="h-4 w-4" />}>
                  Workspace
                </MenuLink>
                <MenuLink to="/settings/organization" icon={<Building2 className="h-4 w-4" />}>
                  Organizations &amp; teams
                </MenuLink>
                <MenuLink to="/editor" icon={<FileCode2 className="h-4 w-4" />}>
                  Workflows
                </MenuLink>
                <MenuLink to="/packs" icon={<Boxes className="h-4 w-4" />}>
                  Packs
                </MenuLink>
                <MenuLink to="/providers" icon={<Cpu className="h-4 w-4" />}>
                  Providers
                </MenuLink>
                <MenuLink to="/daemon" icon={<Server className="h-4 w-4" />}>
                  Daemon
                </MenuLink>
                <DropdownMenu.Separator className="my-1 h-px bg-border-subtle" />
                <DropdownMenu.Item
                  onSelect={cycleTheme}
                  className="flex sm:hidden cursor-pointer items-center gap-2 px-2.5 py-2 text-label focus:bg-ctrl-highlight"
                >
                  <SunMoon className="size-4" /> Theme · {theme}
                </DropdownMenu.Item>
                <MenuLink to="/settings/person" icon={<Settings className="h-4 w-4" />}>
                  Settings
                </MenuLink>
                <DropdownMenu.Item
                  onSelect={() => setShortcutsOpen(true)}
                  className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight cursor-pointer"
                >
                  <Keyboard className="h-4 w-4 text-ink-muted" />
                  Keyboard shortcuts
                </DropdownMenu.Item>
              </DropdownMenu.Content>
            </DropdownMenu.Portal>
          </DropdownMenu.Root>
        </div>
      </header>

      {maintenanceReason ? (
        <div
          role="alert"
          className="border-b border-tone-warning-border bg-tone-warning-bg px-4 py-2.5 text-body text-tone-warning-fg md:px-6"
        >
          <div className="mx-auto flex w-full max-w-5xl flex-wrap items-center justify-between gap-3">
            <div className="flex items-start gap-2 min-w-0">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
              <div className="min-w-0">
                <p className="font-medium">Daemon is in Maintenance Mode</p>
                <p className="text-caption opacity-90 break-words">{maintenanceReason}</p>
              </div>
            </div>
            <Link
              to="/daemon"
              className="inline-flex shrink-0 items-center rounded-sm border border-tone-warning-border bg-surface-base px-3 py-1 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
            >
              Open Migrations
            </Link>
          </div>
        </div>
      ) : null}

      {initQuery.data && connectionState === "reconnecting" ? (
        <div
          role="status"
          className="border-b border-tone-warning-border bg-tone-warning-bg/50 px-4 py-1.5 text-center text-caption text-tone-warning-fg"
        >
          Reconnecting to daemon… Drafts remain preserved locally.
        </div>
      ) : null}

      {role && isReadOnly && !isFocusRoute ? (
        <div className="mx-auto w-full max-w-5xl px-4 pt-3 md:px-6">
          <ReadOnlyBanner role={role} />
        </div>
      ) : null}

      {initQuery.data?.actor_id && !isReadOnly && !unavailable ? (
        <SetupReturn
          key={JSON.stringify([initQuery.data.actor_id, activeWorkspace, activeProject])}
          actor={initQuery.data.actor_id}
          workspace={activeWorkspace}
          project={activeProject ?? null}
        />
      ) : null}
      {unavailable && workspaceReady && !access.isLoading ? (
        <div role="alert" className="bg-tone-warning-bg py-2 px-4 text-label text-tone-warning-fg">
          The selected workspace or project is unavailable.{" "}
          <button
            type="button"
            className="underline cursor-pointer"
            onClick={() => setPickerOpen(true)}
          >
            Choose a workspace
          </button>
        </div>
      ) : null}

      <div
        className={`flex-1 min-w-0 ${isFocusRoute ? "" : "pb-[calc(4.5rem+env(safe-area-inset-bottom))] lg:pb-8"}`}
      >
        {children}
      </div>

      {!isFocusRoute ? (
        <nav
          aria-label="Mobile navigation"
          className="fixed bottom-0 inset-x-0 z-30 grid grid-cols-[1fr_1fr_1.35fr_1fr_1fr] lg:hidden items-center border-t border-border-subtle bg-surface-base px-1 pt-1.5 pb-[max(6px,env(safe-area-inset-bottom))]"
        >
          {PRIMARY_NAV.map((item) => {
            const Icon = item.icon;
            const active =
              pathname === item.to ||
              (item.to === "/work" &&
                (pathname.startsWith("/runs") || pathname.startsWith("/work/")));
            return (
              <Link
                key={item.to}
                to={item.to}
                className={`relative flex min-h-11 flex-col justify-center items-center gap-1 rounded-sm py-1 text-[0.7rem] ${
                  active ? "text-tone-accent-fg font-medium" : "text-ink-muted"
                }`}
              >
                <Icon className="size-[18px]" />
                <span>
                  {item.label}
                  {item.to === "/inbox" && waitingDecisionCount ? (
                    <span className="absolute top-0 left-[55%] rounded-full px-1 text-[10px] bg-tone-warning-bg text-tone-warning-fg">
                      {waitingDecisionCount}
                    </span>
                  ) : null}
                </span>
              </Link>
            );
          })}
          <button
            type="button"
            onClick={() => setMoreOpen(true)}
            aria-haspopup="menu"
            aria-expanded={moreOpen}
            className="relative flex min-h-11 flex-col justify-center items-center gap-1 rounded-sm py-1 text-[0.7rem] text-ink-muted cursor-pointer"
          >
            <MoreHorizontal className="size-[18px]" />
            <span>More</span>
          </button>
        </nav>
      ) : null}

      {pickerOpen && workspaceReady ? (
        <Suspense fallback={null}>
          <LazyWorkspacePicker onClose={() => setPickerOpen(false)} onSelect={selectProject} />
        </Suspense>
      ) : null}

      {paletteOpen ? (
        <Suspense fallback={null}>
          <LazyCommandPalette
            open={paletteOpen}
            onOpenChange={setPaletteOpen}
            {...(hasMinimumRole(role, "runner") && canStart && !maintenanceReason
              ? { onOpenStartRun: () => setStartRunOpen(true) }
              : {})}
          />
        </Suspense>
      ) : null}

      {startRunOpen ? (
        <Suspense fallback={null}>
          <LazyStartRunDialog open={startRunOpen} onOpenChange={setStartRunOpen} />
        </Suspense>
      ) : null}

      <ConfirmModal
        open={pendingProjectSwitch !== null}
        onOpenChange={(open) => {
          if (!open) {
            setPendingProjectSwitch(null);
          }
        }}
        title="Discard unsaved changes?"
        description={
          pendingProjectSwitch?.message ??
          "Switching projects discards your unsaved edits on this page."
        }
        confirmLabel="Discard and switch"
        confirmTone="danger"
        onConfirm={() => {
          if (pendingProjectSwitch) {
            setActiveProject(pendingProjectSwitch.next, pendingProjectSwitch.workspace);
            setPendingProjectSwitch(null);
          }
        }}
      />

      <ModalDialog
        open={shortcutsOpen}
        onOpenChange={setShortcutsOpen}
        title="Keyboard shortcuts"
        description="Available across the workspace and Plan Review Desk."
      >
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-body">
          <ShortcutRow keys="⌘K / Ctrl+K" label="Open command palette" />
          <ShortcutRow keys="⌘, / Ctrl+," label="Open Settings" />
          <ShortcutRow keys="?" label="Toggle keyboard help" />
          <ShortcutRow keys="[" label="Toggle Plan Review place rail" />
          <ShortcutRow keys="j / k" label="Next / previous place in Plan Review" />
          <ShortcutRow keys="n" label="Next unopened place in Plan Review" />
          <ShortcutRow keys="p" label="Toggle proof files in active task" />
          <ShortcutRow keys="c" label="Focus the pinned decision bar" />
          <ShortcutRow keys="Shift+Click" label="Extend inline note line range" />
          <ShortcutRow keys="Esc" label="Close open composer or dialog" />
        </dl>
      </ModalDialog>
    </div>
  );
}

function MenuLink({ to, icon, children }: { to: string; icon: ReactNode; children: ReactNode }) {
  return (
    <DropdownMenu.Item asChild>
      <Link
        to={to}
        className="flex items-center gap-2 rounded-sm px-2.5 py-1.5 text-label text-ink-primary outline-none hover:bg-ctrl-highlight"
      >
        <span className="text-ink-muted">{icon}</span>
        <span>{children}</span>
      </Link>
    </DropdownMenu.Item>
  );
}

function ShortcutRow({ keys, label }: { keys: string; label: string }) {
  return (
    <>
      <dt>
        <kbd className="rounded-xs border border-border-default bg-surface-subtle px-1.5 py-0.5 font-mono text-caption text-ink-primary">
          {keys}
        </kbd>
      </dt>
      <dd className="text-ink-body">{label}</dd>
    </>
  );
}
