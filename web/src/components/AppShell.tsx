import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useRouterState } from "@tanstack/react-router";
import {
  AlertTriangle,
  ChevronDown,
  FolderGit2,
  GraduationCap,
  Plus,
  Search,
  SunMoon,
} from "lucide-react";
import {
  lazy,
  type MouseEvent,
  type ReactNode,
  Suspense,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import yuntaLogo from "../brand/yunta.svg?no-inline";
import { Interruption } from "../features/inbox/Interruption";
import { useInbox } from "../features/inbox/useInbox";
import { SetupReturn, SetupReturnTarget } from "../features/work/SetupReturn";
import { useActiveProject } from "../lib/project";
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
import { MoreMenu, SectionLinks } from "./Navigation";
import { type ProjectChoices, ProjectChoicesContext } from "./projectChoices";
import { type ProjectTarget, registeredProjects, workspaceLabel } from "./projectTargets";
import { SessionRequiredScreen } from "./SessionRequiredScreen";
import { ErrorBanner, ReadOnlyBanner } from "./StateNotice";
import { ModalDialog } from "./ui";

const LazyCommandPalette = lazy(async () => {
  const mod = await import("./CommandPalette");
  return { default: mod.CommandPalette };
});

const LazyWorkspacePicker = lazy(async () => {
  const mod = await import("./WorkspacePicker");
  return { default: mod.WorkspacePicker };
});

export function AppShell({ children }: { children: ReactNode }) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  // The page on screen. The address changes before it, while the next page loads.
  const pathname = useRouterState({
    select: (s) => s.matches.at(-1)?.pathname ?? s.location.pathname,
  });
  const { connectionState, authError, wsError, clearAuthError, reconnectRealtime } = useRealtime();
  const initQuery = useInitialize();
  const daemonStatusQuery = useDaemonStatus(initQuery.isSuccess && !authError);
  const maintenanceReason =
    daemonStatusQuery.data !== undefined
      ? (daemonStatusQuery.data.maintenance_reason ?? null)
      : (initQuery.data?.maintenance_reason ?? null);
  const workspaceReady = initQuery.isSuccess && !authError && !maintenanceReason;
  const { activeProject, activeWorkspace, setActiveProject, checkSwitchGuard } = useActiveProject();
  const [pickerOpen, setPickerOpen] = useState(false);
  const [setupTarget, setSetupTarget] = useState<HTMLDivElement | null>(null);
  const [pendingProjectSwitch, setPendingProjectSwitch] = useState<{
    target: ProjectTarget;
    message: string;
  } | null>(null);
  const switchButton = useRef<HTMLButtonElement>(null);
  const pickerOpener = useRef<HTMLButtonElement | null>(null);
  function openPicker(event: MouseEvent<HTMLButtonElement>) {
    pickerOpener.current = event.currentTarget;
    setPickerOpen(true);
  }
  // Editing a workspace or confirming a switch replaces the dialog that knows its opener.
  useEffect(() => {
    if (pickerOpen || pendingProjectSwitch || !pickerOpener.current) return;
    const opener = pickerOpener.current;
    pickerOpener.current = null;
    if (document.activeElement === document.body) {
      (opener.isConnected ? opener : switchButton.current)?.focus({ preventScroll: true });
    }
  }, [pickerOpen, pendingProjectSwitch]);
  const projectsQuery = useProjects(workspaceReady);
  const registered = useMemo(
    () => (projectsQuery.isError ? [] : registeredProjects(projectsQuery.data?.items ?? [])),
    [projectsQuery.data?.items, projectsQuery.isError],
  );
  const selected: ProjectTarget =
    activeWorkspace === null
      ? { project: activeProject === "default" ? null : activeProject, workspace: null }
      : { project: activeProject, workspace: activeWorkspace };
  const standalone = registered.find(({ name }) => name === selected.project);
  const {
    access,
    unavailable: workspaceUnavailable,
    runs: activeRunsQuery,
    actionable,
    needs,
    count: waitingDecisionCount,
  } = useInbox(workspaceReady && Boolean(activeWorkspace || standalone), false);
  const { workspace, canStart } = access;
  const unavailable = activeWorkspace ? workspaceUnavailable : !standalone;
  const loadingProject = activeWorkspace ? access.isLoading : projectsQuery.isLoading;
  const missing = selected.project || projectsQuery.isError ? "Unavailable" : "Choose project";
  const displayName = activeWorkspace ? activeProject : standalone?.label;
  const projectName = loadingProject ? "Loading…" : unavailable ? missing : displayName;
  const workspaceName =
    workspace && access.catalog.isSuccess
      ? workspaceLabel(workspace, access.catalog.data.items)
      : null;
  const targetLabel = workspaceName ? `${projectName} in ${workspaceName}` : projectName;
  const changesProject = (target: ProjectTarget) =>
    target.project !== selected.project || target.workspace !== selected.workspace;
  const applyProject = (target: ProjectTarget) => {
    if (changesProject(target)) setActiveProject(target.project, target.workspace);
    if (target.workspace !== null && target.overview) void navigate({ to: "/workspace" });
  };
  const selectProject = (target: ProjectTarget) => {
    setPickerOpen(false);
    const warning = changesProject(target) && checkSwitchGuard();
    if (warning) setPendingProjectSwitch({ target, message: warning });
    else applyProject(target);
  };
  const projectChoices: ProjectChoices = {
    offered: activeWorkspace
      ? access.readableProjects.map((name) => ({ name, path: null }))
      : registered,
    selected: selected.project,
    select: (project) => {
      if (activeWorkspace === null) selectProject({ project, workspace: null });
      else if (project !== null) selectProject({ project, workspace: activeWorkspace });
    },
  };
  const { cycleTheme, theme, notificationsEnabled } = useTheme();
  const [paletteOpen, setPaletteOpen] = useState(false);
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
        void navigate({ to: "/settings/$scope", params: { scope: "project" } });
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

  const isFocusRoute = pathname.startsWith("/editor/");
  const isNewRunRoute = pathname === "/new";
  const isRunRoute = /^\/runs\/[^/]+/.test(pathname);
  // These pages keep a box at the foot of the window, so they grow to fill it. On a phone the box
  // takes the place of the navigation.
  const fillsWindow = isNewRunRoute || isRunRoute;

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

  // A run uses the available height, including the space the navigation actually occupies.
  const pageLayout = isRunRoute
    ? "flex flex-col min-h-0"
    : isFocusRoute
      ? ""
      : `pb-[calc(4.5rem+env(safe-area-inset-bottom))] @min-[64rem]/shell:pb-8 ${isNewRunRoute ? "flex flex-col max-[560px]:pb-0" : ""}`;

  return (
    <div
      className={`@container/shell bg-surface-base text-ink-body flex flex-col ${isRunRoute ? "h-dvh" : "min-h-dvh"}`}
    >
      <header
        className={`sticky top-0 z-30 min-h-[52px] @min-[64rem]/shell:min-h-[58px] shrink-0 border-b border-border-subtle bg-surface-base px-[10px] @min-[40rem]/shell:px-4 @min-[80rem]/shell:px-8 flex items-center justify-between gap-1 @min-[40rem]/shell:gap-2 @min-[80rem]/shell:gap-3 ${isRunRoute && workspaceReady && !unavailable ? "[@media(max-height:440px)]:hidden" : ""}`}
      >
        <div className="flex items-center gap-2 @min-[80rem]/shell:gap-4 min-w-0 shrink-0">
          <Link to="/inbox" className="shrink-0 hover:opacity-90">
            <img
              src={yuntaLogo}
              alt="Yunta"
              className="w-[74px] @min-[40rem]/shell:w-[94px]"
              width="94"
              height="24"
            />
          </Link>

          <nav aria-label="Primary" className="hidden @min-[64rem]/shell:flex items-center gap-1">
            <SectionLinks needs={needs} />
          </nav>
        </div>

        <div className="flex min-w-0 items-center justify-end gap-1 @min-[40rem]/shell:gap-2 @max-[18rem]/shell:flex-wrap @max-[18rem]/shell:py-1">
          {workspaceReady ? (
            <button
              ref={switchButton}
              type="button"
              aria-haspopup="dialog"
              aria-expanded={pickerOpen}
              onClick={openPicker}
              title={`Switch project, ${targetLabel}`}
              className="inline-flex min-h-10 min-w-0 max-w-56 cursor-pointer items-center gap-1.5 rounded-sm border border-border-default px-2 py-1 text-left text-label text-ink-primary hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:outline-border-focus @max-[22rem]/shell:gap-1 @max-[22rem]/shell:px-1 @max-[18rem]/shell:w-full @max-[18rem]/shell:justify-between"
            >
              <span className="sr-only">Switch project,</span>{" "}
              <FolderGit2 className="size-4 shrink-0 text-ink-muted" aria-hidden />
              <span className="min-w-0">
                <span className="block truncate">{projectName}</span>{" "}
                {workspaceName ? (
                  <span className="block truncate text-caption text-ink-muted">
                    in {workspaceName}
                  </span>
                ) : null}
              </span>
              <ChevronDown className="size-3.5 shrink-0 text-ink-muted" aria-hidden />
            </button>
          ) : null}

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
          <button
            type="button"
            onClick={() => setPaletteOpen(true)}
            aria-label="Open command palette"
            title="Search or jump to · ⌘K"
            className="inline-flex size-9 shrink-0 items-center justify-center rounded-sm text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
          >
            <Search className="size-4" />
          </button>

          {mayLaunch && pathname !== "/work" && pathname !== "/editor" && !isFocusRoute ? (
            <Link
              to="/new"
              aria-label="New run"
              title="New run"
              aria-current={isNewRunRoute ? "page" : undefined}
              className={`inline-flex h-9 min-w-9 shrink-0 items-center justify-center gap-2 rounded-sm px-2 @min-[40rem]/shell:px-3 text-label font-semibold ${
                isNewRunRoute
                  ? "bg-tone-accent-bg text-tone-accent-fg"
                  : "bg-ctrl-primary-bg text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
              }`}
            >
              <Plus className="size-4" />
              <span className="hidden @min-[40rem]/shell:inline">New run</span>
            </Link>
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
            <span
              className={
                connectionState === "connected" ? "sr-only" : "hidden @min-[80rem]/shell:inline"
              }
            >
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

          <MoreMenu focus={isFocusRoute} onShortcuts={() => setShortcutsOpen(true)} />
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

      {/* The window of a run says by itself what a person can still do without the daemon. */}
      {initQuery.data && wsError && connectionState !== "connected" ? (
        <div className="mx-auto w-full max-w-5xl px-4 pt-3 md:px-6">
          <ErrorBanner error={wsError} onRetry={reconnectRealtime} />
        </div>
      ) : initQuery.data && connectionState === "reconnecting" && !isRunRoute ? (
        <div
          role="status"
          className="border-b border-tone-warning-border bg-tone-warning-bg/50 px-4 py-1.5 text-center text-caption text-tone-warning-fg"
        >
          Reconnecting to daemon… Drafts remain preserved locally.
        </div>
      ) : null}

      {role && isReadOnly && !isFocusRoute && !isRunRoute ? (
        <div className="mx-auto w-full max-w-5xl px-4 pt-3 md:px-6">
          <ReadOnlyBanner role={role} />
        </div>
      ) : null}

      {initQuery.data?.actor_id && !isReadOnly && !unavailable ? (
        <SetupReturn
          target={setupTarget}
          key={JSON.stringify([initQuery.data.actor_id, activeWorkspace, activeProject])}
          actor={initQuery.data.actor_id}
          workspace={activeWorkspace}
          project={activeProject ?? null}
        />
      ) : null}
      {unavailable && workspaceReady && !loadingProject ? (
        <div role="alert" className="bg-tone-warning-bg py-2 px-4 text-label text-tone-warning-fg">
          The selected workspace or project is unavailable.{" "}
          <button type="button" className="underline cursor-pointer" onClick={openPicker}>
            Choose a project
          </button>
        </div>
      ) : null}

      <div className={`flex-1 min-w-0 ${pageLayout}`}>
        {initQuery.isError ? (
          <main className="mx-auto w-full max-w-2xl px-4 py-10 space-y-4">
            <div className="space-y-1">
              <h1 className="text-title2 text-ink-primary">Workspace unavailable</h1>
              <p className="text-body text-ink-muted">
                Yunta could not initialize this session with the daemon.
              </p>
            </div>
            <ErrorBanner
              error={initQuery.error}
              onRetry={() => void initQuery.refetch({ cancelRefetch: false })}
            />
          </main>
        ) : (
          <SetupReturnTarget.Provider value={setSetupTarget}>
            <ProjectChoicesContext value={projectChoices}>{children}</ProjectChoicesContext>
          </SetupReturnTarget.Provider>
        )}
      </div>

      {!isFocusRoute ? (
        <nav
          aria-label="Mobile navigation"
          className={`print:hidden ${isRunRoute ? "shrink-0 [@media(max-height:540px)]:hidden" : "fixed bottom-0 inset-x-0"} z-30 grid grid-cols-[1fr_0.95fr_1.35fr_1.15fr_0.9fr] @min-[64rem]/shell:hidden items-center border-t border-border-subtle bg-surface-base px-1 pt-1.5 pb-[max(6px,env(safe-area-inset-bottom))] ${fillsWindow ? "max-[560px]:hidden" : ""}`}
        >
          <SectionLinks mobile needs={needs} />
          <MoreMenu mobile onShortcuts={() => setShortcutsOpen(true)} />
        </nav>
      ) : null}

      {pickerOpen && workspaceReady ? (
        <Suspense fallback={null}>
          <LazyWorkspacePicker
            access={access}
            projects={projectsQuery}
            registered={registered}
            selected={selected}
            unavailable={unavailable}
            onClose={() => setPickerOpen(false)}
            onSelect={selectProject}
          />
        </Suspense>
      ) : null}

      {paletteOpen ? (
        <Suspense fallback={null}>
          <LazyCommandPalette
            open={paletteOpen}
            onOpenChange={setPaletteOpen}
            available={workspaceReady && !unavailable}
            canLink={initQuery.data?.can_link_accounts === true}
            isAdmin={hasMinimumRole(role, "admin")}
            mayStartRun={mayLaunch}
          />
        </Suspense>
      ) : null}

      {pendingProjectSwitch ? (
        <ConfirmModal
          open
          onOpenChange={() => setPendingProjectSwitch(null)}
          title="Discard unsaved changes?"
          description={pendingProjectSwitch.message}
          confirmLabel="Discard and switch"
          confirmTone="danger"
          onConfirm={() => {
            applyProject(pendingProjectSwitch.target);
            setPendingProjectSwitch(null);
          }}
        />
      ) : null}

      <ModalDialog
        open={shortcutsOpen}
        onOpenChange={setShortcutsOpen}
        title="Keyboard shortcuts"
        description="The ones of a letter work in the window of a run, while you are not writing."
      >
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-body">
          <ShortcutRow keys="⌘K / Ctrl+K" label="Open command palette" />
          <ShortcutRow keys="⌘, / Ctrl+," label="Open Settings" />
          <ShortcutRow keys="?" label="Toggle keyboard help" />
          <ShortcutRow keys="⌘Enter / Ctrl+Enter" label="Do what the main button does" />
          <ShortcutRow keys="[" label="Open the record of the run" />
          <ShortcutRow keys="j / k" label="Next / previous thing to read" />
          <ShortcutRow keys="n" label="Next thing nobody opened" />
          <ShortcutRow keys="c" label="Write in the box" />
          <ShortcutRow keys="a" label="Ask in the side chat" />
          <ShortcutRow keys="Shift+Click / Shift+↑↓" label="Choose several lines" />
          <ShortcutRow keys="Esc" label="Close what is open" />
        </dl>
      </ModalDialog>
    </div>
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
