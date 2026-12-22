import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import {
  ArrowRight,
  BookOpen,
  Building2,
  FolderGit2,
  GitBranch,
  Layers,
  Pencil,
  Plus,
  Settings,
  Shield,
  Trash2,
  Users,
  Workflow,
  Zap,
} from "lucide-react";
import { useMemo, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog, type SemanticTone, TonePill } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import {
  getAvailableOperationContracts,
  resolveProjectAccess,
  resolveWorkspacePermissions,
} from "../../lib/workspaceAccess";
import { yuntaClient } from "../../protocol/client";
import type { Access, Channel, Role, Workspace } from "../../protocol/generated";
import {
  type OrganizationRecord,
  queryKeys,
  type TeamRecord,
  useMaintenanceState,
  useOrganizations,
  useTeams,
  useWorkspaceSources,
  useWorkspaces,
  useWorkspaceWorkflows,
  type WorkspaceAutomation,
  type WorkspaceWorkflowItem,
} from "../../protocol/queries";
import { WorkspaceEditor } from "../work/WorkspaceEditor";
import {
  AutomationConditionBadges,
  type AutomationRuleDraft,
  AutomationRuleFields,
  createEmptyAutomationDraft,
  toAutomationDraft,
  toAutomationRulePayload,
  validateAutomationDraft,
} from "./automationRules";
import { FORM_HINT_CLASS } from "./workspaceForms";

export type WorkspaceTab =
  "overview" | "projects" | "knowledge" | "members" | "operations" | "automations" | "settings";

export interface WorkspaceSearchParams {
  tab?: WorkspaceTab;
}

const WORKSPACE_TABS: readonly (readonly [WorkspaceTab, string])[] = [
  ["overview", "Overview"],
  ["projects", "Projects"],
  ["knowledge", "Knowledge"],
  ["members", "Members"],
  ["operations", "Operations"],
  ["automations", "Automations"],
  ["settings", "Settings"],
];

function accessTone(access: Access): SemanticTone {
  switch (access) {
    case "approve":
      return "accent";
    case "run":
      return "info";
    case "read":
      return "neutral";
  }
}

function buildWritableWorkspacePayload(
  workspace: Workspace,
  automations: WorkspaceAutomation[],
): Workspace {
  return {
    id: workspace.id,
    name: workspace.name,
    revision: workspace.revision ?? 0,
    ...(workspace.organization ? { organization: workspace.organization } : {}),
    ...(workspace.administrators !== undefined ? { administrators: workspace.administrators } : {}),
    projects: workspace.projects,
    knowledge: workspace.knowledge ?? [],
    members: workspace.members ?? [],
    channels: workspace.channels ?? [],
    operations: workspace.operations ?? [],
    automations,
  };
}

function formatProjectAccessDisplay({
  workspace,
  project,
  actorId,
  role,
  workflows,
  canManageCatalog,
  canManageWorkspace,
  canConfigureWorkspace,
}: {
  workspace: Workspace;
  project: string;
  actorId: string | undefined;
  role: Role | undefined;
  workflows: readonly WorkspaceWorkflowItem[];
  canManageCatalog: boolean;
  canManageWorkspace: boolean;
  canConfigureWorkspace: boolean;
}): { label: string; tone: SemanticTone; detail: string } {
  const decision = resolveProjectAccess(workspace, project, {
    actorId,
    role,
    workflows,
    catalogCanManage: canManageCatalog,
  });
  if (decision.access) {
    const scopeNote = decision.canRun ? "can run" : "read-only";
    const adminSuffix = canManageWorkspace && !canConfigureWorkspace ? " · delegated admin" : "";
    return {
      label: decision.access,
      tone: accessTone(decision.access),
      detail: `Effective project access (${scopeNote})${adminSuffix}`,
    };
  }
  if (canManageWorkspace && !canConfigureWorkspace) {
    return {
      label: "No grant",
      tone: "neutral",
      detail: "Delegated admin without a run or read grant on this project",
    };
  }
  return { label: "No grant", tone: "neutral", detail: "No project grant assigned" };
}

export function WorkspacePage({ search }: { search: WorkspaceSearchParams }) {
  const { activeWorkspace, activeProject, setActiveProject } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const workspacesQuery = useWorkspaces(workspaceReady);
  const organizationsQuery = useOrganizations(workspaceReady);
  const teamsQuery = useTeams(workspaceReady);

  const workspaces = workspacesQuery.data?.items ?? [];
  const organizations = organizationsQuery.data?.items ?? [];
  const teams = teamsQuery.data?.items ?? [];
  const canManageCatalog = Boolean(workspacesQuery.data?.can_manage && !workspacesQuery.isError);
  const workspace = activeWorkspace
    ? workspaces.find((item) => item.id === activeWorkspace)
    : undefined;

  if (maintenanceReason) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9">
        <MaintenanceNotice reason={maintenanceReason} />
      </main>
    );
  }

  return (
    <WorkspaceHubContent
      key={activeWorkspace ?? "__directory__"}
      search={search}
      workspaceReady={workspaceReady}
      actorId={initQuery.data?.actor_id}
      role={initQuery.data?.role}
      activeWorkspace={activeWorkspace}
      activeProject={activeProject}
      setActiveProject={setActiveProject}
      workspace={workspace}
      workspaces={workspaces}
      workspacesLoading={workspacesQuery.isLoading}
      workspacesError={workspacesQuery.isError ? workspacesQuery.error : null}
      onRetryWorkspaces={() => void workspacesQuery.refetch()}
      organizations={organizations}
      teams={teams}
      canManageCatalog={canManageCatalog}
    />
  );
}

function WorkspaceHubContent({
  search,
  workspaceReady,
  actorId,
  role,
  activeWorkspace,
  activeProject,
  setActiveProject,
  workspace,
  workspaces,
  workspacesLoading,
  workspacesError,
  onRetryWorkspaces,
  organizations,
  teams,
  canManageCatalog,
}: {
  search: WorkspaceSearchParams;
  workspaceReady: boolean;
  actorId: string | undefined;
  role: Role | undefined;
  activeWorkspace: string | null;
  activeProject: string | null;
  setActiveProject: (project: string | null, workspace?: string | null) => void;
  workspace: Workspace | undefined;
  workspaces: Workspace[];
  workspacesLoading: boolean;
  workspacesError: unknown;
  onRetryWorkspaces: () => void;
  organizations: OrganizationRecord[];
  teams: TeamRecord[];
  canManageCatalog: boolean;
}) {
  const navigate = useNavigate();
  const qc = useQueryClient();
  const tab: WorkspaceTab = search.tab ?? "overview";

  const [editorMode, setEditorMode] = useState<"edit" | "new" | null>(null);
  const [automationEditor, setAutomationEditor] = useState<
    { mode: "new" } | { mode: "edit"; index: number; value: WorkspaceAutomation } | null
  >(null);
  const [removeAutoIndex, setRemoveAutoIndex] = useState<number | null>(null);

  const perms = workspacesError
    ? { canManage: false, canConfigure: false }
    : resolveWorkspacePermissions(workspace, canManageCatalog);
  const canManageWorkspace = perms.canManage;
  const canConfigureWorkspace = perms.canConfigure;

  const workflowsQuery = useWorkspaceWorkflows(
    workspace?.id ?? null,
    workspaceReady && Boolean(workspace),
  );
  const sourcesQueries = useWorkspaceSources(
    workspaceReady && workspace && tab === "knowledge" ? workspace.projects : [],
  );

  const saveAutomations = useMutation({
    mutationFn: async (nextAutomations: WorkspaceAutomation[]) => {
      if (!workspace) throw new Error("No active workspace");
      return yuntaClient.call("workspace.save", {
        workspace: buildWritableWorkspacePayload(workspace, nextAutomations),
      });
    },
    onSuccess: async () => {
      setAutomationEditor(null);
      setRemoveAutoIndex(null);
      await qc.invalidateQueries({ queryKey: queryKeys.workspaces });
    },
    onError: () => {
      setRemoveAutoIndex(null);
      void qc.invalidateQueries({ queryKey: queryKeys.workspaces });
    },
  });

  const orgById = useMemo(
    () => new Map(organizations.map((org) => [org.id, org])),
    [organizations],
  );
  const teamById = useMemo(() => new Map(teams.map((team) => [team.id, team])), [teams]);
  const teamsByProject = useMemo(() => {
    const map = new Map<string, TeamRecord[]>();
    for (const team of teams) {
      for (const project of team.projects ?? []) {
        const list = map.get(project) ?? [];
        list.push(team);
        map.set(project, list);
      }
    }
    return map;
  }, [teams]);

  const workflowsByProject = useMemo(() => {
    const map = new Map<string, WorkspaceWorkflowItem[]>();
    for (const item of workflowsQuery.data?.items ?? []) {
      const list = map.get(item.project) ?? [];
      list.push(item);
      map.set(item.project, list);
    }
    return map;
  }, [workflowsQuery.data?.items]);

  const setTab = (next: WorkspaceTab) => {
    void navigate({
      to: "/workspace",
      search: next === "overview" ? {} : { tab: next },
      replace: true,
    });
  };

  if (workspacesLoading && !workspace) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9">
        <LoadingSkeleton rows={4} label="Loading workspace" />
      </main>
    );
  }

  if (workspacesError && !workspace) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9">
        <ErrorBanner error={workspacesError} onRetry={onRetryWorkspaces} />
      </main>
    );
  }

  if (!workspace) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-6">
        <div className="flex flex-wrap items-end justify-between gap-4">
          <div>
            <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
              Product workspaces
            </p>
            <h1 className="mt-1 text-title1 text-ink-primary">Workspaces</h1>
            <p className="mt-1 text-body text-ink-muted">
              {activeWorkspace
                ? `Workspace "${activeWorkspace}" is unavailable to your account. Select another workspace or leave workspace mode.`
                : "Select a workspace to inspect its projects, owning teams, installed workflows, operations, and automations."}
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to="/settings/$scope"
              params={{ scope: "organization" }}
              className="inline-flex h-8 items-center gap-1.5 rounded-sm border border-border-default bg-surface-base px-3 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
            >
              <Building2 className="h-3.5 w-3.5 text-ink-muted" />
              Organizations &amp; teams
            </Link>
            {canManageCatalog ? (
              <Button variant="primary" size="sm" onClick={() => setEditorMode("new")}>
                <Plus className="h-3.5 w-3.5" />
                New workspace
              </Button>
            ) : null}
          </div>
        </div>

        {workspaces.length === 0 ? (
          <EmptyState
            title="No workspaces configured"
            description={
              canManageCatalog
                ? "Create a workspace to organize projects around a product, or keep using Yunta directly in your local repository."
                : "No workspaces are assigned to your account. You can continue working on open decisions in Inbox."
            }
            action={
              <div className="flex flex-wrap items-center gap-2">
                {canManageCatalog ? (
                  <Button variant="primary" size="sm" onClick={() => setEditorMode("new")}>
                    <Plus className="h-3.5 w-3.5" />
                    New workspace
                  </Button>
                ) : null}
                <Link
                  to="/inbox"
                  className="inline-flex items-center gap-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-label text-ink-primary hover:bg-ctrl-highlight"
                >
                  Open Inbox
                  <ArrowRight className="h-3.5 w-3.5" />
                </Link>
              </div>
            }
          />
        ) : (
          <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
            {workspaces.map((ws) => {
              const linkedOrg = ws.organization ? orgById.get(ws.organization) : undefined;
              const autoCount = (ws.automations ?? []).filter((auto) => auto.enabled).length;
              return (
                <section
                  key={ws.id}
                  className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="min-w-0">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <h2 className="text-title3 text-ink-primary break-words">{ws.name}</h2>
                        {ws.organization ? (
                          <TonePill tone="neutral">{linkedOrg?.name ?? ws.organization}</TonePill>
                        ) : null}
                      </div>
                      <p className="font-mono text-caption text-ink-muted">{ws.id}</p>
                    </div>
                    <Button
                      size="sm"
                      variant="secondary"
                      onClick={() => {
                        const firstProject = ws.projects[0] ?? null;
                        if (firstProject) {
                          setActiveProject(firstProject, ws.id);
                        }
                      }}
                    >
                      Open
                      <ArrowRight className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                  <div className="flex flex-wrap gap-2 text-caption text-ink-muted">
                    <span>
                      {ws.projects.length} {ws.projects.length === 1 ? "project" : "projects"}
                    </span>
                    <span>·</span>
                    <span>{ws.operations?.length ?? 0} published ops</span>
                    <span>·</span>
                    <span>{autoCount} active automations</span>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {ws.projects.map((project) => (
                      <button
                        key={project}
                        type="button"
                        onClick={() => setActiveProject(project, ws.id)}
                        className="rounded-sm border border-border-subtle bg-surface-subtle px-2 py-0.5 text-caption text-ink-body hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
                      >
                        {project}
                      </button>
                    ))}
                  </div>
                </section>
              );
            })}
          </div>
        )}

        {editorMode === "new" && canManageCatalog ? (
          <WorkspaceEditor
            initial={null}
            catalog={workspaces}
            canRemove={canManageCatalog}
            onCancel={() => setEditorMode(null)}
            onSaved={(saved) => {
              setEditorMode(null);
              if (saved?.projects[0]) {
                setActiveProject(saved.projects[0], saved.id);
              }
            }}
          />
        ) : null}
      </main>
    );
  }

  const linkedOrg = workspace.organization ? orgById.get(workspace.organization) : undefined;
  const allWorkflows = workflowsQuery.data?.items ?? [];
  const workspaceAutomations = workspace.automations ?? [];
  const activeAutomationsCount = workspaceAutomations.filter((auto) => auto.enabled ?? true).length;
  const workspaceOperations = workspace.operations ?? [];
  const availableContracts = getAvailableOperationContracts(workspace);
  const workspaceMembers = workspace.members ?? [];
  const workspaceAdmins = workspace.administrators ?? [];
  const workspaceKnowledge = workspace.knowledge ?? [];
  const workspaceChannels = workspace.channels ?? [];

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
            <span className="font-medium uppercase tracking-wider">
              {linkedOrg ? linkedOrg.name : (workspace.organization ?? "Workspace")}
            </span>
            <span>·</span>
            <span className="font-mono">{workspace.id}</span>
            {workspace.revision !== undefined ? (
              <>
                <span>·</span>
                <span className="font-mono">rev {workspace.revision}</span>
              </>
            ) : null}
            {canManageWorkspace && !canConfigureWorkspace ? (
              <TonePill tone="info">Delegated admin</TonePill>
            ) : null}
          </div>
          <h1 className="mt-1 text-title1 text-ink-primary break-words">{workspace.name}</h1>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Link
            to="/work"
            search={{ tab: "items" }}
            className="inline-flex h-8 items-center gap-1.5 rounded-sm border border-border-default bg-surface-base px-3 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
          >
            <GitBranch className="h-3.5 w-3.5 text-ink-muted" />
            Work items
          </Link>
          {canConfigureWorkspace ? (
            <Button variant="primary" size="sm" onClick={() => setEditorMode("edit")}>
              <Pencil className="h-3.5 w-3.5" />
              Edit workspace
            </Button>
          ) : canManageWorkspace ? (
            <Button variant="secondary" size="sm" onClick={() => setEditorMode("edit")}>
              <Pencil className="h-3.5 w-3.5" />
              Manage members &amp; channels
            </Button>
          ) : null}
        </div>
      </div>

      <div
        role="tablist"
        aria-label="Workspace sections"
        className="flex items-center gap-1 overflow-x-auto whitespace-nowrap border-b border-border-subtle"
      >
        {WORKSPACE_TABS.map(([key, label]) => (
          <button
            key={key}
            role="tab"
            type="button"
            aria-selected={tab === key}
            onClick={() => setTab(key)}
            className={`border-b-2 px-3.5 py-2 text-label font-medium transition-colors cursor-pointer ${
              tab === key
                ? "border-tone-accent-solid text-ink-primary"
                : "border-transparent text-ink-muted hover:text-ink-primary"
            }`}
          >
            {label}
          </button>
        ))}
      </div>

      {tab === "overview" ? (
        <div className="space-y-6">
          <section aria-label="Workspace summary" className="grid grid-cols-2 gap-3 sm:grid-cols-5">
            <StatTile
              icon={<FolderGit2 className="h-4 w-4 text-ink-muted" />}
              label="Projects"
              value={String(workspace.projects.length)}
              onClick={() => setTab("projects")}
            />
            <StatTile
              icon={<Workflow className="h-4 w-4 text-ink-muted" />}
              label="Workflows"
              value={workflowsQuery.isLoading ? "…" : String(allWorkflows.length)}
              onClick={() => setTab("projects")}
            />
            <StatTile
              icon={<BookOpen className="h-4 w-4 text-ink-muted" />}
              label="Knowledge"
              value={String(workspaceKnowledge.length)}
              onClick={() => setTab("knowledge")}
            />
            <StatTile
              icon={<Layers className="h-4 w-4 text-ink-muted" />}
              label="Operations"
              value={String(workspaceOperations.length + availableContracts.length)}
              onClick={() => setTab("operations")}
            />
            <StatTile
              icon={<Zap className="h-4 w-4 text-ink-muted" />}
              label="Automations"
              value={`${activeAutomationsCount}/${workspaceAutomations.length}`}
              onClick={() => setTab("automations")}
            />
          </section>

          <section className="grid grid-cols-1 gap-4 md:grid-cols-2">
            <div className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2.5">
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-title3 text-ink-primary">Organization &amp; governance</h2>
                <Link
                  to="/settings/$scope"
                  params={{ scope: "organization" }}
                  className="text-caption text-tone-accent-fg hover:underline"
                >
                  Manage →
                </Link>
              </div>
              <dl className="space-y-2 text-body">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <dt className="text-ink-muted">Organization</dt>
                  <dd className="text-ink-primary font-medium">
                    {linkedOrg
                      ? `${linkedOrg.name} (${linkedOrg.id})`
                      : (workspace.organization ?? "Standalone")}
                  </dd>
                </div>
                {linkedOrg && (linkedOrg.owners ?? []).length > 0 ? (
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <dt className="text-ink-muted">Organization owners</dt>
                    <dd className="flex flex-wrap gap-1">
                      {(linkedOrg.owners ?? []).map((owner) => (
                        <TonePill key={owner} tone="accent">
                          {owner}
                        </TonePill>
                      ))}
                    </dd>
                  </div>
                ) : null}
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <dt className="text-ink-muted">Workspace admins</dt>
                  <dd className="flex flex-wrap gap-1">
                    {workspaceAdmins.length > 0 ? (
                      workspaceAdmins.map((admin) => (
                        <TonePill key={admin} tone="info">
                          {admin}
                        </TonePill>
                      ))
                    ) : (
                      <span className="text-caption text-ink-muted">None delegated</span>
                    )}
                  </dd>
                </div>
              </dl>
            </div>

            <div className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2.5">
              <h2 className="text-title3 text-ink-primary">Quick destinations</h2>
              <p className="text-caption text-ink-muted">
                Continue in Yunta&apos;s dedicated surfaces scoped to {workspace.name}.
              </p>
              <div className="grid grid-cols-2 gap-2 pt-1 text-label">
                <Link
                  to="/work"
                  search={{ tab: "runs" }}
                  className="rounded-sm border border-border-subtle bg-surface-subtle px-3 py-2 text-ink-primary hover:bg-ctrl-highlight"
                >
                  Runs →
                </Link>
                <Link
                  to="/work"
                  search={{ tab: "items" }}
                  className="rounded-sm border border-border-subtle bg-surface-subtle px-3 py-2 text-ink-primary hover:bg-ctrl-highlight"
                >
                  Work items &amp; diagnose →
                </Link>
                <Link
                  to="/work"
                  search={{ tab: "initiatives" }}
                  className="rounded-sm border border-border-subtle bg-surface-subtle px-3 py-2 text-ink-primary hover:bg-ctrl-highlight"
                >
                  Initiatives →
                </Link>
                <Link
                  to="/knowledge"
                  className="rounded-sm border border-border-subtle bg-surface-subtle px-3 py-2 text-ink-primary hover:bg-ctrl-highlight"
                >
                  Knowledge search →
                </Link>
              </div>
            </div>
          </section>

          <section className="space-y-3">
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-title3 text-ink-primary">Projects at a glance</h2>
              <button
                type="button"
                onClick={() => setTab("projects")}
                className="text-label text-tone-accent-fg hover:underline cursor-pointer"
              >
                Inspect workflows &amp; teams →
              </button>
            </div>
            <ul className="divide-y divide-border-subtle border-y border-border-subtle">
              {workspace.projects.map((project) => {
                const owners = teamsByProject.get(project) ?? [];
                const myAccess = formatProjectAccessDisplay({
                  workspace,
                  project,
                  actorId,
                  role,
                  workflows: allWorkflows,
                  canManageCatalog,
                  canManageWorkspace,
                  canConfigureWorkspace,
                });
                const wfCount = (workflowsByProject.get(project) ?? []).length;
                return (
                  <li
                    key={project}
                    className="flex flex-wrap items-center justify-between gap-3 py-3"
                  >
                    <div className="min-w-0 space-y-0.5">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono text-label text-ink-primary">{project}</span>
                        {activeProject === project ? (
                          <TonePill tone="success">Active</TonePill>
                        ) : null}
                        <TonePill tone={myAccess.tone}>My access: {myAccess.label}</TonePill>
                      </div>
                      <p className="text-caption text-ink-muted">
                        Owning team:{" "}
                        {owners.length > 0
                          ? owners.map((team) => team.name).join(", ")
                          : "Unassigned"}{" "}
                        · {wfCount} {wfCount === 1 ? "workflow" : "workflows"}
                      </p>
                    </div>
                    {activeProject !== project ? (
                      <Button
                        size="sm"
                        variant="ghost"
                        onClick={() => setActiveProject(project, workspace.id)}
                      >
                        Select project
                      </Button>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          </section>
        </div>
      ) : null}

      {tab === "projects" ? (
        <section aria-label="Workspace projects" className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-body text-ink-muted">
              Projects in {workspace.name} with their owning team, your effective access, and
              installed workflows.
            </p>
          </div>
          {workflowsQuery.isError ? (
            <ErrorBanner
              error={workflowsQuery.error}
              onRetry={() => void workflowsQuery.refetch()}
            />
          ) : null}
          {workflowsQuery.isLoading ? (
            <LoadingSkeleton rows={2} label="Loading workspace workflows" />
          ) : null}
          <div className="space-y-4">
            {workspace.projects.map((project) => {
              const owners = teamsByProject.get(project) ?? [];
              const myAccess = formatProjectAccessDisplay({
                workspace,
                project,
                actorId,
                role,
                workflows: allWorkflows,
                canManageCatalog,
                canManageWorkspace,
                canConfigureWorkspace,
              });
              const workflows = workflowsByProject.get(project) ?? [];
              return (
                <article
                  key={project}
                  className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                >
                  <div className="flex flex-wrap items-start justify-between gap-3">
                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <h2 className="font-mono text-title3 text-ink-primary">{project}</h2>
                        {activeProject === project ? (
                          <TonePill tone="success">Active project</TonePill>
                        ) : null}
                        <TonePill tone={myAccess.tone}>My access: {myAccess.label}</TonePill>
                      </div>
                      <p className="text-caption text-ink-muted">{myAccess.detail}</p>
                      <div className="flex flex-wrap items-center gap-1.5 text-caption text-ink-muted">
                        <Users className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                        <span>Owning team:</span>
                        {owners.length > 0 ? (
                          owners.map((team) => (
                            <TonePill key={team.id} tone="neutral">
                              {team.name} (team:{team.id})
                            </TonePill>
                          ))
                        ) : (
                          <span>Unassigned</span>
                        )}
                      </div>
                    </div>
                    {activeProject !== project ? (
                      <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => setActiveProject(project, workspace.id)}
                      >
                        Switch active project
                      </Button>
                    ) : null}
                  </div>

                  <div className="border-t border-border-subtle pt-3 space-y-2">
                    <h3 className="text-caption font-medium uppercase tracking-wider text-ink-muted">
                      Installed workflows ({workflows.length})
                    </h3>
                    {workflows.length === 0 ? (
                      <p className="text-caption text-ink-muted">
                        No installed workflows reported for this project.
                      </p>
                    ) : (
                      <ul className="divide-y divide-border-subtle">
                        {workflows.map((wf) => (
                          <li
                            key={`${project}:${wf.workflow}`}
                            className="flex flex-wrap items-center justify-between gap-2 py-2"
                          >
                            <div className="min-w-0">
                              <div className="flex flex-wrap items-center gap-1.5">
                                <p className="font-mono text-label text-ink-primary">
                                  {wf.workflow}
                                </p>
                                {wf.access ? (
                                  <TonePill tone={accessTone(wf.access)}>{wf.access}</TonePill>
                                ) : null}
                                {wf.can_run === false ? (
                                  <TonePill tone="warning">Read-only</TonePill>
                                ) : null}
                              </div>
                              {wf.description ? (
                                <p className="text-caption text-ink-muted break-words">
                                  {wf.description}
                                </p>
                              ) : null}
                            </div>
                            <Link
                              to="/editor/$workflow"
                              params={{ workflow: wf.workflow }}
                              search={project !== "default" ? { place: `other:${project}` } : {}}
                              className="shrink-0 text-label text-tone-accent-fg hover:underline"
                            >
                              Open in Studio →
                            </Link>
                          </li>
                        ))}
                      </ul>
                    )}
                  </div>
                </article>
              );
            })}
          </div>
        </section>
      ) : null}

      {tab === "knowledge" ? (
        <section aria-label="Workspace knowledge" className="space-y-4">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-prose text-body text-ink-muted">
              Knowledge sources attached to {workspace.name}. Full text search, document previews,
              and learning proposals remain available in Knowledge.
            </p>
            <Link
              to="/knowledge"
              className="inline-flex h-8 shrink-0 items-center gap-1.5 rounded-sm border border-border-default bg-surface-base px-3 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
            >
              <BookOpen className="h-3.5 w-3.5 text-ink-muted" />
              Open Knowledge →
            </Link>
          </div>

          {sourcesQueries.some((query) => query.isLoading) ? (
            <LoadingSkeleton rows={2} label="Loading knowledge sources" />
          ) : null}

          {workspaceKnowledge.length === 0 ? (
            <EmptyState
              title="No workspace knowledge sources selected"
              description="Attach project knowledge sources in the workspace editor so sessions in this workspace share curated context."
              action={
                canConfigureWorkspace ? (
                  <Button size="sm" variant="secondary" onClick={() => setEditorMode("edit")}>
                    Configure knowledge sources
                  </Button>
                ) : undefined
              }
            />
          ) : (
            <ul className="divide-y divide-border-subtle border-y border-border-subtle">
              {workspaceKnowledge.map((sourceId) => {
                const matched = sourcesQueries
                  .flatMap((query, idx) =>
                    (query.data?.sources ?? []).map((src) => ({
                      project: workspace.projects[idx] ?? "",
                      src,
                    })),
                  )
                  .filter((entry) => entry.src.source_id === sourceId);
                return (
                  <li
                    key={sourceId}
                    className="flex flex-wrap items-center justify-between gap-3 py-3"
                  >
                    <div className="min-w-0 space-y-0.5">
                      <p className="font-mono text-label text-ink-primary">{sourceId}</p>
                      <p className="text-caption text-ink-muted">
                        {matched.length > 0
                          ? `Available in ${matched.map((m) => m.project).join(", ")}`
                          : "Configured on workspace"}
                      </p>
                    </div>
                    <Link
                      to="/knowledge"
                      search={{ tab: "search" }}
                      className="text-label text-tone-accent-fg hover:underline"
                    >
                      Search source →
                    </Link>
                  </li>
                );
              })}
            </ul>
          )}
        </section>
      ) : null}

      {tab === "members" ? (
        <section aria-label="Workspace members" className="space-y-6">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-prose text-body text-ink-muted">
              Delegated administrators and project access grants for users, teams (
              <code className="font-mono text-code">team:&lt;id&gt;</code>), and identity groups (
              <code className="font-mono text-code">group:&lt;id&gt;</code>).
            </p>
            {canManageWorkspace ? (
              <Button size="sm" variant="secondary" onClick={() => setEditorMode("edit")}>
                <Pencil className="h-3.5 w-3.5" />
                Manage members &amp; grants
              </Button>
            ) : null}
          </div>

          <div className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2">
            <div className="flex items-center gap-2">
              <Shield className="h-4 w-4 text-ink-muted" aria-hidden="true" />
              <h2 className="text-title3 text-ink-primary">Workspace administrators</h2>
            </div>
            {workspaceAdmins.length > 0 ? (
              <div className="flex flex-wrap gap-1.5 pt-1">
                {workspaceAdmins.map((admin) => (
                  <TonePill key={admin} tone="info">
                    {admin}
                  </TonePill>
                ))}
              </div>
            ) : (
              <p className="text-caption text-ink-muted">
                No delegated workspace administrators assigned.
              </p>
            )}
          </div>

          <div className="space-y-3">
            <h2 className="text-title3 text-ink-primary">
              Project access grants ({workspaceMembers.length})
            </h2>
            {workspaceMembers.length === 0 ? (
              <EmptyState
                title="No project grants visible"
                description={
                  canManageWorkspace
                    ? "Add user, team:<id>, or group:<id> grants to control read, run, and approve access per project."
                    : "Only grants matching your account appear here."
                }
              />
            ) : (
              <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                {workspaceMembers.map((member) => {
                  const isTeam = member.subject.startsWith("team:");
                  const isGroup = member.subject.startsWith("group:");
                  const teamId = isTeam ? member.subject.slice("team:".length) : "";
                  const resolvedTeam = isTeam ? teamById.get(teamId) : undefined;
                  return (
                    <li
                      key={`${member.project}:${member.subject}`}
                      className="flex flex-wrap items-center justify-between gap-3 py-3"
                    >
                      <div className="min-w-0 space-y-0.5">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-mono text-label text-ink-primary break-all">
                            {member.subject}
                          </span>
                          <TonePill tone={isTeam ? "info" : isGroup ? "accent" : "neutral"}>
                            {isTeam ? "Team" : isGroup ? "Group" : "User"}
                          </TonePill>
                          {member.slack_user_id ? (
                            <span className="font-mono text-caption text-ink-muted">
                              Slack {member.slack_user_id}
                            </span>
                          ) : null}
                        </div>
                        {resolvedTeam ? (
                          <p className="text-caption text-ink-muted">
                            {resolvedTeam.name} · {(resolvedTeam.members ?? []).length}{" "}
                            {(resolvedTeam.members ?? []).length === 1 ? "member" : "members"}
                          </p>
                        ) : null}
                      </div>
                      <div className="flex items-center gap-2">
                        <span className="font-mono text-caption text-ink-muted">
                          {member.project}
                        </span>
                        <TonePill tone={accessTone(member.access)}>{member.access}</TonePill>
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        </section>
      ) : null}

      {tab === "operations" ? (
        <section aria-label="Workspace operations" className="space-y-6">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-prose text-body text-ink-muted">
              Operations published by {workspace.name} with declared input/output contracts, plus
              operations shared with this workspace by other teams.
            </p>
            {canConfigureWorkspace ? (
              <Button size="sm" variant="secondary" onClick={() => setEditorMode("edit")}>
                <Pencil className="h-3.5 w-3.5" />
                Manage operations
              </Button>
            ) : null}
          </div>

          <div className="space-y-3">
            <h2 className="text-title3 text-ink-primary">
              Published operations ({workspaceOperations.length})
            </h2>
            {workspaceOperations.length === 0 ? (
              <EmptyState
                title="No operations published"
                description="Publish an operation to expose a workflow contract to other workspaces without sharing repository access."
              />
            ) : (
              <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                {workspaceOperations.map((op) => (
                  <li key={op.name} className="py-4 space-y-2">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono text-title3 text-ink-primary">{op.name}</span>
                        <TonePill tone="neutral">
                          {op.project} / {op.workflow}
                        </TonePill>
                      </div>
                      <div className="flex flex-wrap items-center gap-1 text-caption text-ink-muted">
                        <span>Consumers:</span>
                        {op.consumers.map((consumer) => (
                          <TonePill key={consumer} tone="info">
                            {consumer}
                          </TonePill>
                        ))}
                      </div>
                    </div>
                    <div className="grid grid-cols-1 gap-2 text-caption sm:grid-cols-2">
                      <div>
                        <span className="text-ink-muted">Inputs: </span>
                        {op.inputs && op.inputs.length > 0 ? (
                          <span className="inline-flex flex-wrap gap-1 align-middle">
                            {op.inputs.map((input) => (
                              <TonePill key={input} tone="neutral">
                                <span className="font-mono">{input}</span>
                              </TonePill>
                            ))}
                          </span>
                        ) : (
                          <span className="text-ink-muted">None declared</span>
                        )}
                      </div>
                      <div>
                        <span className="text-ink-muted">Outputs: </span>
                        {op.outputs && op.outputs.length > 0 ? (
                          <span className="inline-flex flex-wrap gap-1 align-middle">
                            {op.outputs.map((output) => (
                              <TonePill key={output} tone="success">
                                <span className="font-mono">{output}</span>
                              </TonePill>
                            ))}
                          </span>
                        ) : (
                          <span className="text-ink-muted">None declared</span>
                        )}
                      </div>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </div>

          <div className="space-y-3">
            <h2 className="text-title3 text-ink-primary">
              Available from other workspaces ({availableContracts.length})
            </h2>
            {availableContracts.length === 0 ? (
              <p className="text-body text-ink-muted">
                No external operations are currently shared with {workspace.name}.
              </p>
            ) : (
              <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                {availableContracts.map((contract) => (
                  <li key={contract.name} className="py-3 space-y-2">
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      <span className="font-mono text-label text-ink-primary">{contract.name}</span>
                      <div className="flex items-center gap-3 text-label">
                        <Link
                          to="/work"
                          search={{ tab: "items" }}
                          className="text-tone-accent-fg hover:underline"
                        >
                          Request in Work items →
                        </Link>
                        <Link
                          to="/work"
                          search={{ tab: "initiatives" }}
                          className="text-ink-muted hover:text-ink-primary hover:underline"
                        >
                          Use in Initiative →
                        </Link>
                      </div>
                    </div>
                    {contract.hasContract ? (
                      <div className="grid grid-cols-1 gap-2 text-caption sm:grid-cols-2">
                        <div>
                          <span className="text-ink-muted">Inputs: </span>
                          {contract.inputs.length > 0 ? (
                            <span className="inline-flex flex-wrap gap-1 align-middle">
                              {contract.inputs.map((input) => (
                                <TonePill key={input} tone="neutral">
                                  <span className="font-mono">{input}</span>
                                </TonePill>
                              ))}
                            </span>
                          ) : (
                            <span className="text-ink-muted">None declared</span>
                          )}
                        </div>
                        <div>
                          <span className="text-ink-muted">Outputs: </span>
                          {contract.outputs.length > 0 ? (
                            <span className="inline-flex flex-wrap gap-1 align-middle">
                              {contract.outputs.map((output) => (
                                <TonePill key={output} tone="success">
                                  <span className="font-mono">{output}</span>
                                </TonePill>
                              ))}
                            </span>
                          ) : (
                            <span className="text-ink-muted">None declared</span>
                          )}
                        </div>
                      </div>
                    ) : null}
                  </li>
                ))}
              </ul>
            )}
          </div>
        </section>
      ) : null}

      {tab === "automations" ? (
        <section aria-label="Workspace automations" className="space-y-4">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-prose text-body text-ink-muted">
              Declarative rules that route matching Slack, GitHub, or Jira requests to a project
              workflow inside {workspace.name}.
            </p>
            {canConfigureWorkspace ? (
              <Button
                size="sm"
                variant="primary"
                onClick={() => setAutomationEditor({ mode: "new" })}
              >
                <Plus className="h-3.5 w-3.5" />
                Add automation
              </Button>
            ) : null}
          </div>

          {saveAutomations.isError && !automationEditor && removeAutoIndex === null ? (
            <ErrorBanner error={saveAutomations.error} />
          ) : null}

          {workspaceAutomations.length === 0 ? (
            <EmptyState
              title="No automations configured"
              description={
                canConfigureWorkspace
                  ? "Add a declarative automation rule to trigger a workflow from Slack, GitHub, or Jira."
                  : "No automations are configured on this workspace."
              }
            />
          ) : (
            <ul className="divide-y divide-border-subtle border-y border-border-subtle">
              {workspaceAutomations.map((auto, index) => (
                <li
                  key={auto.id}
                  className="flex flex-wrap items-start justify-between gap-3 py-3.5"
                >
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono text-label font-medium text-ink-primary">
                        {auto.id}
                      </span>
                      <TonePill tone={(auto.enabled ?? true) ? "success" : "neutral"}>
                        {(auto.enabled ?? true) ? "Enabled" : "Disabled"}
                      </TonePill>
                      <TonePill tone="info">{auto.source}</TonePill>
                    </div>
                    <p className="font-mono text-caption text-ink-body break-all">
                      Pattern: {auto.pattern}
                    </p>
                    <p className="text-caption text-ink-muted">
                      Target: <span className="font-mono text-ink-primary">{auto.project}</span> /{" "}
                      <span className="font-mono text-ink-primary">{auto.workflow}</span>
                    </p>
                    <AutomationConditionBadges conditions={auto.conditions} />
                  </div>
                  {canConfigureWorkspace ? (
                    <div className="flex items-center gap-1.5 shrink-0">
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={saveAutomations.isPending}
                        onClick={() => {
                          const next = workspaceAutomations.map((item, idx) =>
                            idx === index ? { ...item, enabled: !(item.enabled ?? true) } : item,
                          );
                          saveAutomations.mutate(next);
                        }}
                      >
                        {(auto.enabled ?? true) ? "Disable" : "Enable"}
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Edit automation ${auto.id}`}
                        disabled={saveAutomations.isPending}
                        onClick={() => setAutomationEditor({ mode: "edit", index, value: auto })}
                      >
                        <Pencil className="h-3.5 w-3.5" />
                        Edit
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Remove automation ${auto.id}`}
                        className="text-tone-danger-fg"
                        disabled={saveAutomations.isPending}
                        onClick={() => setRemoveAutoIndex(index)}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </Button>
                    </div>
                  ) : null}
                </li>
              ))}
            </ul>
          )}
        </section>
      ) : null}

      {tab === "settings" ? (
        <section aria-label="Workspace settings" className="space-y-6">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-prose text-body text-ink-muted">
              Workspace binding, organization link, Slack channel routing, and related configuration
              pages.
            </p>
            {canConfigureWorkspace ? (
              <Button size="sm" variant="primary" onClick={() => setEditorMode("edit")}>
                <Settings className="h-3.5 w-3.5" />
                Edit workspace settings
              </Button>
            ) : canManageWorkspace ? (
              <Button size="sm" variant="secondary" onClick={() => setEditorMode("edit")}>
                <Settings className="h-3.5 w-3.5" />
                Manage Slack channels
              </Button>
            ) : null}
          </div>

          <div className="divide-y divide-border-subtle border-y border-border-subtle text-body">
            <div className="flex flex-wrap items-center justify-between gap-2 py-3">
              <div>
                <p className="font-medium text-ink-primary">Organization</p>
                <p className="text-caption text-ink-muted">
                  {linkedOrg
                    ? `${linkedOrg.name} (${linkedOrg.id})`
                    : (workspace.organization ?? "Standalone workspace")}
                </p>
              </div>
              <Link
                to="/settings/$scope"
                params={{ scope: "organization" }}
                className="text-label text-tone-accent-fg hover:underline"
              >
                Organizations &amp; policy →
              </Link>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-2 py-3">
              <div>
                <p className="font-medium text-ink-primary">Delegated administrators</p>
                <p className="text-caption text-ink-muted">
                  {workspaceAdmins.length > 0
                    ? workspaceAdmins.join(", ")
                    : "No delegated administrators"}
                </p>
              </div>
              <span className="font-mono text-caption text-ink-muted">
                rev {workspace.revision ?? 0}
              </span>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-2 py-3">
              <div>
                <p className="font-medium text-ink-primary">Project configuration</p>
                <p className="text-caption text-ink-muted">
                  Branch naming, limits, and YAML settings for{" "}
                  <span className="font-mono">{activeProject ?? workspace.projects[0]}</span>
                </p>
              </div>
              <Link
                to="/settings/$scope"
                params={{ scope: "project" }}
                className="text-label text-tone-accent-fg hover:underline"
              >
                Project settings →
              </Link>
            </div>
          </div>

          <div className="space-y-3">
            <h2 className="text-title3 text-ink-primary">
              Slack channels ({workspaceChannels.length})
            </h2>
            {workspaceChannels.length === 0 ? (
              <p className="text-body text-ink-muted">
                No Slack channels are bound to this workspace.
              </p>
            ) : (
              <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                {workspaceChannels.map((channel) => (
                  <li
                    key={`${channel.team_id}:${channel.channel_id}`}
                    className="flex flex-wrap items-center justify-between gap-2 py-2.5 text-label"
                  >
                    <span className="font-mono text-ink-primary">
                      {channel.team_id} / {channel.channel_id}
                    </span>
                    <TonePill tone="neutral">{channel.project ?? "Ask when ambiguous"}</TonePill>
                  </li>
                ))}
              </ul>
            )}
          </div>
        </section>
      ) : null}

      {editorMode === "edit" && canManageWorkspace ? (
        <WorkspaceEditor
          initial={workspace}
          catalog={workspaces}
          canConfigure={canConfigureWorkspace}
          canRemove={canConfigureWorkspace}
          onCancel={() => setEditorMode(null)}
          onSaved={(saved) => {
            setEditorMode(null);
            if (!saved) {
              setActiveProject(null, null);
            } else if (activeProject && !saved.projects.includes(activeProject)) {
              setActiveProject(saved.projects[0] ?? null, saved.id);
            }
          }}
        />
      ) : null}

      {automationEditor && canConfigureWorkspace ? (
        <AutomationEditorModal
          mode={automationEditor.mode}
          initial={automationEditor.mode === "edit" ? automationEditor.value : null}
          existingIds={workspaceAutomations
            .filter((_, idx) => automationEditor.mode === "new" || idx !== automationEditor.index)
            .map((item) => item.id)}
          projects={workspace.projects}
          channels={workspaceChannels}
          workflows={allWorkflows}
          busy={saveAutomations.isPending}
          error={saveAutomations.isError ? saveAutomations.error : null}
          onCancel={() => {
            saveAutomations.reset();
            setAutomationEditor(null);
          }}
          onSave={(nextAuto) => {
            const nextList =
              automationEditor.mode === "new"
                ? [...workspaceAutomations, nextAuto]
                : workspaceAutomations.map((item, idx) =>
                    idx === automationEditor.index ? nextAuto : item,
                  );
            saveAutomations.mutate(nextList);
          }}
        />
      ) : null}

      <ConfirmModal
        open={removeAutoIndex !== null}
        onOpenChange={(open) => {
          if (!open) {
            setRemoveAutoIndex(null);
            saveAutomations.reset();
          }
        }}
        title="Remove automation?"
        description={
          removeAutoIndex !== null && workspaceAutomations[removeAutoIndex]
            ? `Removes automation "${workspaceAutomations[removeAutoIndex].id}" from ${workspace.name}.`
            : "Removes this automation rule."
        }
        confirmLabel="Remove automation"
        confirmTone="danger"
        busy={saveAutomations.isPending}
        onConfirm={() => {
          if (removeAutoIndex === null) return;
          saveAutomations.mutate(workspaceAutomations.filter((_, idx) => idx !== removeAutoIndex));
        }}
      >
        {saveAutomations.isError ? <ErrorBanner error={saveAutomations.error} /> : null}
      </ConfirmModal>
    </main>
  );
}

function StatTile({
  icon,
  label,
  value,
  onClick,
}: {
  icon: React.ReactNode;
  label: string;
  value: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="rounded-md border border-border-subtle bg-surface-base p-3.5 text-left transition-colors hover:bg-ctrl-highlight cursor-pointer"
    >
      <div className="flex items-center justify-between gap-2">
        <span className="text-caption text-ink-muted">{label}</span>
        {icon}
      </div>
      <p className="mt-1.5 font-mono text-title2 text-ink-primary tabular-nums">{value}</p>
    </button>
  );
}

function AutomationEditorModal({
  mode,
  initial,
  existingIds,
  projects,
  channels,
  workflows,
  busy,
  error,
  onCancel,
  onSave,
}: {
  mode: "new" | "edit";
  initial: WorkspaceAutomation | null;
  existingIds: string[];
  projects: string[];
  channels: Channel[];
  workflows: WorkspaceWorkflowItem[];
  busy: boolean;
  error: unknown;
  onCancel: () => void;
  onSave: (automation: WorkspaceAutomation) => void;
}) {
  const [draft, setDraft] = useState<AutomationRuleDraft>(() =>
    initial ? toAutomationDraft(initial) : createEmptyAutomationDraft(projects[0] ?? ""),
  );

  const trimmedId = draft.id.trim();
  const duplicate = existingIds.includes(trimmedId);
  const validationError = validateAutomationDraft(draft, projects, channels);
  const valid = !duplicate && validationError === null;

  return (
    <ModalDialog
      open
      onOpenChange={onCancel}
      maxWidthClass="max-w-[38rem]"
      title={mode === "edit" ? "Edit automation" : "New automation"}
      description="Declare when matching Slack, GitHub, or Jira requests route to a project workflow."
      dismissDisabled={busy}
      footer={
        <>
          <Button variant="secondary" onClick={onCancel} disabled={busy}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="workspace-automation-form"
            disabled={!valid || busy}
          >
            {busy ? "Saving…" : mode === "edit" ? "Save automation" : "Create automation"}
          </Button>
        </>
      }
    >
      <form
        id="workspace-automation-form"
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || busy) return;
          onSave(toAutomationRulePayload(draft));
        }}
      >
        <div className="grid gap-3 sm:grid-cols-2">
          <AutomationRuleFields
            draft={draft}
            projects={projects}
            channels={channels}
            workflows={workflows}
            datalistId="automation-modal-workflows"
            disabled={busy}
            onChange={(patch) => setDraft((prev) => ({ ...prev, ...patch }))}
          />
        </div>

        {duplicate ? (
          <p role="alert" className="text-label text-tone-danger-fg">
            An automation with this ID already exists in this workspace.
          </p>
        ) : null}

        <p className={FORM_HINT_CLASS}>
          Wildcard-only patterns such as <code>*</code> require at least one explicit source
          condition.
        </p>

        {error ? <ErrorBanner error={error} /> : null}
      </form>
    </ModalDialog>
  );
}
