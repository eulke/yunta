import { Building2, Pencil, Plus, Trash2, Users } from "lucide-react";
import { useMemo, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { EmptyState, ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { parseProjectEntry } from "../../lib/project";
import { managedOrganizations, resolveOrganizationPermissions } from "../../lib/workspaceAccess";
import {
  type OrganizationRecord,
  type TeamRecord,
  useOrganizationMutations,
  useOrganizations,
  useProjects,
  useTeamMutations,
  useTeams,
  useWorkspaceEnabled,
  useWorkspaces,
} from "../../protocol/queries";
import {
  Choices,
  FORM_FIELD_CLASS,
  FORM_HINT_CLASS,
  FORM_LABEL_CLASS,
  slugifyId,
  TagListInput,
} from "../workspace/workspaceForms";
import { LinkedAccounts } from "./LinkedAccounts";

export function OrganizationsAndTeamsSection({ workspaceReady }: { workspaceReady: boolean }) {
  const orgsQuery = useOrganizations(workspaceReady);
  const teamsQuery = useTeams(workspaceReady);
  const projectsQuery = useProjects(workspaceReady);
  const workspacesQuery = useWorkspaces(workspaceReady);

  const [editingOrg, setEditingOrg] = useState<OrganizationRecord | "new" | null>(null);
  const [editingTeam, setEditingTeam] = useState<TeamRecord | "new" | null>(null);
  const [orgFilter, setOrgFilter] = useState<string>("");

  const organizations = orgsQuery.data?.items ?? [];
  const teams = teamsQuery.data?.items ?? [];
  const workspaces = workspacesQuery.data?.items ?? [];
  const orgPerms = useMemo(
    () => resolveOrganizationPermissions(orgsQuery.data, orgsQuery.isError),
    [orgsQuery.data, orgsQuery.isError],
  );
  const governedOrganizations = useMemo(
    () => managedOrganizations(organizations, orgPerms),
    [organizations, orgPerms],
  );
  const canManageTeams = Boolean(
    teamsQuery.data?.can_manage &&
      !teamsQuery.isError &&
      (orgPerms.canCreate || orgPerms.managedOrgIds.size > 0),
  );

  const registeredProjects = useMemo(
    () =>
      (projectsQuery.data?.items ?? [])
        .map((entry) => parseProjectEntry(entry).id)
        .filter((id) => id.length > 0),
    [projectsQuery.data?.items],
  );

  const orgNameById = useMemo(
    () => new Map(organizations.map((org) => [org.id, org.name])),
    [organizations],
  );

  const visibleTeams = useMemo(
    () => (orgFilter ? teams.filter((team) => team.organization === orgFilter) : teams),
    [teams, orgFilter],
  );

  const defaultTeamOrgId =
    orgFilter && orgPerms.canManageTeamInOrg(orgFilter)
      ? orgFilter
      : (governedOrganizations[0]?.id ?? "");

  return (
    <div className="space-y-8 border-t border-border-subtle pt-6">
      <section aria-label="Organizations" className="space-y-4">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <div className="flex items-center gap-2">
              <Building2 className="h-4 w-4 text-ink-muted" aria-hidden="true" />
              <h2 className="text-title2 text-ink-primary">Organizations</h2>
            </div>
            <p className="mt-1 text-body text-ink-muted">
              Group registered projects under an organization and assign owners who govern its teams
              and workspaces.
            </p>
          </div>
          {orgPerms.canCreate ? (
            <Button variant="primary" size="sm" onClick={() => setEditingOrg("new")}>
              <Plus className="h-3.5 w-3.5" />
              New organization
            </Button>
          ) : null}
        </div>

        {orgsQuery.isLoading ? <LoadingSkeleton rows={2} label="Loading organizations" /> : null}
        {orgsQuery.isError ? (
          <ErrorBanner error={orgsQuery.error} onRetry={() => void orgsQuery.refetch()} />
        ) : null}

        {orgsQuery.isSuccess && organizations.length === 0 ? (
          <EmptyState
            title="No organizations defined"
            description={
              orgPerms.canCreate
                ? "Create an organization to organize teams, project ownership, and linked workspaces."
                : "No organizations are visible to your account."
            }
          />
        ) : null}

        {organizations.length > 0 ? (
          <ul className="divide-y divide-border-subtle border-y border-border-subtle">
            {organizations.map((org) => {
              const teamCount = teams.filter((team) => team.organization === org.id).length;
              const wsCount = workspaces.filter((ws) => ws.organization === org.id).length;
              const canEditOrg = orgPerms.canManageOrg(org.id);
              return (
                <li key={org.id} className="py-4 space-y-2">
                  <div className="flex flex-wrap items-start justify-between gap-3">
                    <div className="min-w-0">
                      <div className="flex flex-wrap items-center gap-2">
                        <h3 className="text-title3 text-ink-primary break-words">{org.name}</h3>
                        <span className="font-mono text-caption text-ink-muted">{org.id}</span>
                        <TonePill tone="neutral">
                          {teamCount} {teamCount === 1 ? "team" : "teams"}
                        </TonePill>
                        <TonePill tone="neutral">
                          {wsCount} {wsCount === 1 ? "workspace" : "workspaces"}
                        </TonePill>
                      </div>
                    </div>
                    {canEditOrg ? (
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Edit organization ${org.name}`}
                        onClick={() => setEditingOrg(org)}
                      >
                        <Pencil className="h-3.5 w-3.5" />
                        Edit
                      </Button>
                    ) : null}
                  </div>
                  <div className="grid grid-cols-1 gap-2 text-caption sm:grid-cols-2">
                    <div>
                      <span className="text-ink-muted">Owners: </span>
                      {(org.owners ?? []).length > 0 ? (
                        <span className="inline-flex flex-wrap gap-1 align-middle">
                          {(org.owners ?? []).map((owner) => (
                            <TonePill key={owner} tone="accent">
                              {owner}
                            </TonePill>
                          ))}
                        </span>
                      ) : (
                        <span className="text-ink-muted">None</span>
                      )}
                    </div>
                    <div>
                      <span className="text-ink-muted">Projects: </span>
                      {(org.projects ?? []).length > 0 ? (
                        <span className="inline-flex flex-wrap gap-1 align-middle">
                          {(org.projects ?? []).map((project) => (
                            <TonePill key={project} tone="neutral">
                              {project}
                            </TonePill>
                          ))}
                        </span>
                      ) : (
                        <span className="text-ink-muted">None</span>
                      )}
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
        ) : null}
      </section>

      <section aria-label="Teams" className="space-y-4">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <div className="flex items-center gap-2">
              <Users className="h-4 w-4 text-ink-muted" aria-hidden="true" />
              <h2 className="text-title2 text-ink-primary">Teams</h2>
            </div>
            <p className="mt-1 text-body text-ink-muted">
              Assign project ownership and team membership. Workspaces can grant project access to{" "}
              <code className="font-mono text-code">team:&lt;id&gt;</code>.
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {organizations.length > 1 ? (
              <select
                aria-label="Filter teams by organization"
                value={orgFilter}
                onChange={(e) => setOrgFilter(e.target.value)}
                className="rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-label text-ink-primary"
              >
                <option value="">All organizations</option>
                {organizations.map((org) => (
                  <option key={org.id} value={org.id}>
                    {org.name}
                  </option>
                ))}
              </select>
            ) : null}
            {canManageTeams ? (
              <Button
                variant="secondary"
                size="sm"
                disabled={governedOrganizations.length === 0}
                title={
                  governedOrganizations.length === 0
                    ? "Create or own an organization before adding a team"
                    : undefined
                }
                onClick={() => setEditingTeam("new")}
              >
                <Plus className="h-3.5 w-3.5" />
                New team
              </Button>
            ) : null}
          </div>
        </div>

        {teamsQuery.isLoading ? <LoadingSkeleton rows={2} label="Loading teams" /> : null}
        {teamsQuery.isError ? (
          <ErrorBanner error={teamsQuery.error} onRetry={() => void teamsQuery.refetch()} />
        ) : null}

        {teamsQuery.isSuccess && visibleTeams.length === 0 ? (
          <EmptyState
            title={orgFilter ? "No teams in this organization" : "No teams defined"}
            description={
              canManageTeams
                ? governedOrganizations.length === 0
                  ? "Create an organization first, then add teams to own projects and receive workspace grants."
                  : "Create a team to assign project ownership and grant access with team:<id>."
                : "No teams are visible to your account."
            }
          />
        ) : null}

        {visibleTeams.length > 0 ? (
          <ul className="divide-y divide-border-subtle border-y border-border-subtle">
            {visibleTeams.map((team) => {
              const canEditTeam = canManageTeams && orgPerms.canManageTeamInOrg(team.organization);
              return (
                <li key={team.id} className="py-4 space-y-2">
                  <div className="flex flex-wrap items-start justify-between gap-3">
                    <div className="min-w-0 flex flex-wrap items-center gap-2">
                      <h3 className="text-title3 text-ink-primary break-words">{team.name}</h3>
                      <TonePill tone="info">
                        <span className="font-mono">team:{team.id}</span>
                      </TonePill>
                      <TonePill tone="neutral">
                        {orgNameById.get(team.organization) ?? team.organization}
                      </TonePill>
                    </div>
                    {canEditTeam ? (
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Edit team ${team.name}`}
                        onClick={() => setEditingTeam(team)}
                      >
                        <Pencil className="h-3.5 w-3.5" />
                        Edit
                      </Button>
                    ) : null}
                  </div>
                  <div className="grid grid-cols-1 gap-2 text-caption sm:grid-cols-2">
                    <div>
                      <span className="text-ink-muted">Owned projects: </span>
                      {(team.projects ?? []).length > 0 ? (
                        <span className="inline-flex flex-wrap gap-1 align-middle">
                          {(team.projects ?? []).map((project) => (
                            <TonePill key={project} tone="accent">
                              {project}
                            </TonePill>
                          ))}
                        </span>
                      ) : (
                        <span className="text-ink-muted">None</span>
                      )}
                    </div>
                    <div>
                      <span className="text-ink-muted">Members: </span>
                      {(team.members ?? []).length > 0 ? (
                        <span className="inline-flex flex-wrap gap-1 align-middle">
                          {(team.members ?? []).map((member) => (
                            <TonePill key={member} tone="neutral">
                              {member}
                            </TonePill>
                          ))}
                        </span>
                      ) : (
                        <span className="text-ink-muted">None</span>
                      )}
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
        ) : null}
      </section>

      {orgPerms.canCreate ? <LinkedAccounts /> : null}

      {editingOrg &&
      (editingOrg === "new" ? orgPerms.canCreate : orgPerms.canManageOrg(editingOrg.id)) ? (
        <OrganizationEditorModal
          initial={editingOrg === "new" ? null : editingOrg}
          existing={organizations}
          workspaceCount={workspaces.length}
          registeredProjects={registeredProjects}
          canAdministerProjects={orgPerms.canCreate}
          canRemove={orgPerms.canCreate}
          onClose={() => setEditingOrg(null)}
        />
      ) : null}

      {editingTeam &&
      canManageTeams &&
      (editingTeam === "new"
        ? governedOrganizations.length > 0
        : orgPerms.canManageTeamInOrg(editingTeam.organization)) ? (
        <TeamEditorModal
          initial={editingTeam === "new" ? null : editingTeam}
          existing={teams}
          organizations={governedOrganizations}
          defaultOrgId={defaultTeamOrgId}
          onClose={() => setEditingTeam(null)}
        />
      ) : null}
    </div>
  );
}

function OrganizationEditorModal({
  initial,
  existing,
  workspaceCount,
  registeredProjects,
  canAdministerProjects,
  canRemove,
  onClose,
}: {
  initial: OrganizationRecord | null;
  existing: OrganizationRecord[];
  workspaceCount: number;
  registeredProjects: string[];
  canAdministerProjects: boolean;
  canRemove: boolean;
  onClose: () => void;
}) {
  const mutations = useOrganizationMutations();
  const workspaceEnabled = useWorkspaceEnabled(!initial);
  const [name, setName] = useState(initial?.name ?? "");
  const [customId, setCustomId] = useState<string | undefined>(initial?.id);
  const id = customId ?? slugifyId(name);
  const [owners, setOwners] = useState<string[]>(initial?.owners ?? []);
  const [projects, setProjects] = useState<string[]>(initial?.projects ?? []);
  const [confirmRemove, setConfirmRemove] = useState(false);

  const showFirstCatalogWarning =
    !initial &&
    (workspaceEnabled.data === false ||
      (workspaceEnabled.data === undefined && existing.length === 0 && workspaceCount === 0));

  const duplicate = !initial && existing.some((org) => org.id === id);
  const busy = mutations.save.isPending || mutations.remove.isPending;
  const valid = Boolean(name.trim() && id && !duplicate);

  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      maxWidthClass="max-w-[36rem]"
      title={initial ? "Edit organization" : "New organization"}
      description={
        canAdministerProjects
          ? "Assign organization owners and the registered projects managed under this organization."
          : "Update this organization's display name and owners."
      }
      dismissDisabled={busy}
      footer={
        <>
          {initial && canRemove ? (
            <Button
              variant="ghost"
              className="mr-auto text-tone-danger-fg"
              aria-label="Remove organization"
              disabled={busy}
              onClick={() => setConfirmRemove(true)}
            >
              <Trash2 className="h-4 w-4" />
            </Button>
          ) : null}
          <Button variant="secondary" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="organization-editor-form"
            disabled={!valid || busy}
          >
            {mutations.save.isPending
              ? "Saving…"
              : initial
                ? "Save organization"
                : "Create organization"}
          </Button>
        </>
      }
    >
      <form
        id="organization-editor-form"
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || busy) return;
          mutations.save.mutate(
            {
              id,
              name: name.trim(),
              revision: initial?.revision ?? 0,
              owners,
              projects: canAdministerProjects ? projects : (initial?.projects ?? []),
            },
            { onSuccess: () => onClose() },
          );
        }}
      >
        {showFirstCatalogWarning ? (
          <p
            role="note"
            className="rounded-sm border border-tone-warning-border bg-tone-warning-bg p-3 text-label text-tone-warning-fg"
          >
            Creating the first organization activates workspace project grants server-wide—even on
            unassigned projects. Removing the last organization or workspace keeps these checks
            enabled.
          </p>
        ) : null}

        {initial && !canAdministerProjects ? (
          <p className="rounded-sm border border-tone-info-border bg-tone-info-bg/40 p-3 text-caption text-tone-info-fg">
            Organization owners can update the organization name and owners. Registered project
            assignments are managed by server administrators.
          </p>
        ) : null}

        <div className="grid gap-3 sm:grid-cols-2">
          <label className={FORM_LABEL_CLASS}>
            <span>Organization name</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              placeholder="Acme Platform"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Organization ID</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              pattern="[a-z0-9_\-]+"
              maxLength={64}
              disabled={Boolean(initial)}
              value={id}
              onChange={(e) => setCustomId(e.target.value)}
            />
          </label>
        </div>

        {duplicate ? (
          <p role="alert" className="text-label text-tone-danger-fg">
            This organization ID is already in use.
          </p>
        ) : null}

        <TagListInput
          label="Owners"
          hint="Actor IDs or group:<name> subjects allowed to manage this organization and its teams."
          placeholder="alice or group:platform-owners"
          values={owners}
          onChange={setOwners}
          addLabel="Add owner"
          disabled={busy}
        />

        <Choices
          title="Organization projects"
          values={canAdministerProjects ? registeredProjects : (initial?.projects ?? [])}
          selected={canAdministerProjects ? projects : (initial?.projects ?? [])}
          onChange={setProjects}
          disabled={!canAdministerProjects || busy}
        />

        {mutations.save.isError ? <ErrorBanner error={mutations.save.error} /> : null}
        {mutations.remove.isError ? <ErrorBanner error={mutations.remove.error} /> : null}
      </form>

      <ConfirmModal
        open={confirmRemove}
        onOpenChange={setConfirmRemove}
        title="Remove organization?"
        description={`Removes ${initial?.name}. Linked teams or workspaces must be updated before removal succeeds.`}
        confirmLabel="Remove organization"
        confirmTone="danger"
        busy={mutations.remove.isPending}
        onConfirm={() => {
          if (!initial) return;
          mutations.remove.mutate(
            { id: initial.id, revision: initial.revision ?? 0 },
            {
              onSuccess: () => {
                setConfirmRemove(false);
                onClose();
              },
              onError: () => setConfirmRemove(false),
            },
          );
        }}
      />
    </ModalDialog>
  );
}

function TeamEditorModal({
  initial,
  existing,
  organizations,
  defaultOrgId,
  onClose,
}: {
  initial: TeamRecord | null;
  existing: TeamRecord[];
  organizations: OrganizationRecord[];
  defaultOrgId: string;
  onClose: () => void;
}) {
  const mutations = useTeamMutations();
  const [name, setName] = useState(initial?.name ?? "");
  const [customId, setCustomId] = useState<string | undefined>(initial?.id);
  const id = customId ?? slugifyId(name);
  const [organization, setOrganization] = useState(initial?.organization ?? defaultOrgId);
  const [members, setMembers] = useState<string[]>(initial?.members ?? []);
  const [projects, setProjects] = useState<string[]>(initial?.projects ?? []);
  const [confirmRemove, setConfirmRemove] = useState(false);

  const selectedOrg = organizations.find((org) => org.id === organization);
  const availableProjects = selectedOrg?.projects ?? [];

  const duplicate = !initial && existing.some((team) => team.id === id);
  const busy = mutations.save.isPending || mutations.remove.isPending;
  const valid = Boolean(name.trim() && id && organization && !duplicate);

  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      maxWidthClass="max-w-[36rem]"
      title={initial ? "Edit team" : "New team"}
      description="Assign members and the projects owned by this team."
      dismissDisabled={busy}
      footer={
        <>
          {initial ? (
            <Button
              variant="ghost"
              className="mr-auto text-tone-danger-fg"
              aria-label="Remove team"
              disabled={busy}
              onClick={() => setConfirmRemove(true)}
            >
              <Trash2 className="h-4 w-4" />
            </Button>
          ) : null}
          <Button variant="secondary" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button variant="primary" type="submit" form="team-editor-form" disabled={!valid || busy}>
            {mutations.save.isPending ? "Saving…" : initial ? "Save team" : "Create team"}
          </Button>
        </>
      }
    >
      <form
        id="team-editor-form"
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || busy) return;
          mutations.save.mutate(
            {
              id,
              name: name.trim(),
              revision: initial?.revision ?? 0,
              organization,
              members,
              projects: projects.filter((proj) => availableProjects.includes(proj)),
            },
            { onSuccess: () => onClose() },
          );
        }}
      >
        <div className="grid gap-3 sm:grid-cols-2">
          <label className={FORM_LABEL_CLASS}>
            <span>Team name</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              placeholder="Payments Core"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Team ID</span>
            <input
              className={FORM_FIELD_CLASS}
              required
              pattern="[a-z0-9_\-]+"
              maxLength={64}
              disabled={Boolean(initial)}
              value={id}
              onChange={(e) => setCustomId(e.target.value)}
            />
          </label>
        </div>

        {duplicate ? (
          <p role="alert" className="text-label text-tone-danger-fg">
            This team ID is already in use.
          </p>
        ) : null}

        <label className={FORM_LABEL_CLASS}>
          <span>Organization</span>
          <select
            className={FORM_FIELD_CLASS}
            required
            disabled={Boolean(initial)}
            value={organization}
            onChange={(e) => {
              const nextOrg = e.target.value;
              setOrganization(nextOrg);
              const nextAllowed = organizations.find((org) => org.id === nextOrg)?.projects ?? [];
              setProjects((prev) => prev.filter((proj) => nextAllowed.includes(proj)));
            }}
          >
            <option value="">Choose an organization</option>
            {organization && !organizations.some((org) => org.id === organization) ? (
              <option value={organization}>{organization}</option>
            ) : null}
            {organizations.map((org) => (
              <option key={org.id} value={org.id}>
                {org.name} ({org.id})
              </option>
            ))}
          </select>
        </label>

        <TagListInput
          label="Team members"
          hint="Actor IDs or group:<name> subjects belonging to this team. Workspace grants targeting team:<id> apply to these members."
          placeholder="bob or group:payments"
          values={members}
          onChange={setMembers}
          addLabel="Add member"
          disabled={busy}
        />

        <div className="space-y-1">
          <Choices
            title="Owned projects"
            values={availableProjects}
            selected={projects}
            onChange={setProjects}
            disabled={busy}
          />
          <p className={FORM_HINT_CLASS}>
            {availableProjects.length === 0
              ? "Assign projects to this organization first before assigning team project ownership."
              : "Selected projects list this team as their owner in workspace overviews."}
          </p>
        </div>

        {mutations.save.isError ? <ErrorBanner error={mutations.save.error} /> : null}
        {mutations.remove.isError ? <ErrorBanner error={mutations.remove.error} /> : null}
      </form>

      <ConfirmModal
        open={confirmRemove}
        onOpenChange={setConfirmRemove}
        title="Remove team?"
        description={`Removes ${initial?.name}. Any workspace grants targeting team:${initial?.id ?? ""} will no longer match.`}
        confirmLabel="Remove team"
        confirmTone="danger"
        busy={mutations.remove.isPending}
        onConfirm={() => {
          if (!initial) return;
          mutations.remove.mutate(
            { id: initial.id, revision: initial.revision ?? 0 },
            {
              onSuccess: () => {
                setConfirmRemove(false);
                onClose();
              },
              onError: () => setConfirmRemove(false),
            },
          );
        }}
      />
    </ModalDialog>
  );
}
