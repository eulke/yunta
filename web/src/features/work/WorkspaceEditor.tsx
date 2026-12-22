import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Plus, Trash2, X } from "lucide-react";
import { type ReactNode, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { parseProjectEntry } from "../../lib/project";
import {
  managedOrganizations,
  resolveOrganizationPermissions,
  resolveWorkspacePermissions,
} from "../../lib/workspaceAccess";
import { yuntaClient } from "../../protocol/client";
import type { Operation, Workspace } from "../../protocol/generated";
import {
  queryKeys,
  useOrganizations,
  useProjects,
  useTeams,
  useWorkspaceEnabled,
  useWorkspaceSources,
  useWorkspaceWorkflows,
} from "../../protocol/queries";
import {
  type AutomationRuleDraft,
  AutomationRuleFields,
  createEmptyAutomationDraft,
  toAutomationDraft,
  toAutomationRulePayload,
  validateAutomationDraft,
} from "../workspace/automationRules";
import {
  Choices,
  FORM_FIELD_CLASS,
  FORM_HINT_CLASS,
  FORM_LABEL_CLASS,
  slugifyId,
  TagListInput,
} from "../workspace/workspaceForms";

function parseContractList(raw: string): string[] {
  return Array.from(
    new Set(
      raw
        .split(",")
        .map((item) => item.trim())
        .filter((item) => item.length > 0),
    ),
  );
}

interface OperationDraft {
  name: string;
  project: string;
  workflow: string;
  consumers: string[];
  inputsText: string;
  outputsText: string;
  hadInputs: boolean;
  hadOutputs: boolean;
}

function toOperationDraft(op: Operation): OperationDraft {
  const inputs = op.inputs ?? [];
  const outputs = op.outputs ?? [];
  return {
    name: op.name,
    project: op.project,
    workflow: op.workflow,
    consumers: op.consumers,
    inputsText: inputs.join(", "),
    outputsText: outputs.join(", "),
    hadInputs: op.inputs !== undefined,
    hadOutputs: op.outputs !== undefined,
  };
}

function toOperationPayload(draft: OperationDraft): Operation {
  const inputs = parseContractList(draft.inputsText);
  const outputs = parseContractList(draft.outputsText);
  return {
    name: draft.name,
    project: draft.project,
    workflow: draft.workflow,
    consumers: draft.consumers,
    ...(inputs.length > 0 || draft.hadInputs ? { inputs } : {}),
    ...(outputs.length > 0 || draft.hadOutputs ? { outputs } : {}),
  };
}

function useRows<T extends object>(initial: T[] | undefined) {
  const [rows, setRows] = useState(() => (initial ?? []).map((value, key) => ({ key, value })));
  const nextKey = useRef(rows.length);
  return {
    values: rows.map((row) => row.value),
    add(value: T) {
      setRows([...rows, { key: nextKey.current++, value }]);
    },
    render(
      name: string,
      fields: (value: T, update: (patch: Partial<T>) => void, rowKey: number) => ReactNode,
      readOnly = false,
    ) {
      return rows.map(({ key, value }) => (
        <div key={key} className="flex items-start gap-2 border-b border-border-subtle pb-3">
          <div className="grid min-w-0 flex-1 grid-cols-1 gap-2 sm:grid-cols-2">
            {fields(
              value,
              (patch) =>
                setRows(
                  rows.map((row) =>
                    row.key === key ? { key, value: { ...value, ...patch } } : row,
                  ),
                ),
              key,
            )}
          </div>
          {!readOnly ? (
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Remove ${name}`}
              onClick={() => setRows(rows.filter((row) => row.key !== key))}
            >
              <X className="h-4 w-4" />
            </Button>
          ) : null}
        </div>
      ));
    },
  };
}

function Rules({
  title,
  count,
  children,
  defaultOpen = false,
  onOpen,
}: {
  title: string;
  count: number;
  children: ReactNode;
  defaultOpen?: boolean;
  onOpen?: (open: boolean) => void;
}) {
  return (
    <details
      open={defaultOpen || undefined}
      className="border-t border-border-subtle"
      onToggle={(event) => onOpen?.(event.currentTarget.open)}
    >
      <summary className="cursor-pointer py-3 text-label font-medium text-ink-primary">
        {title} · {count}
      </summary>
      <div className="space-y-3 pb-4">{children}</div>
    </details>
  );
}

export function WorkspaceEditor({
  initial,
  catalog,
  canConfigure: canConfigureProp,
  canRemove = true,
  onCancel,
  onSaved,
}: {
  initial: Workspace | null;
  catalog: Workspace[];
  canConfigure?: boolean;
  canRemove?: boolean;
  onCancel: () => void;
  onSaved: (saved: Workspace | null) => void;
}) {
  const qc = useQueryClient();
  const canConfigure =
    canConfigureProp ?? (initial ? resolveWorkspacePermissions(initial, true).canConfigure : true);
  const membershipOnly = Boolean(initial && !canConfigure);
  const effectiveCanRemove = Boolean(initial && canRemove && canConfigure);

  const registered = useProjects(!membershipOnly);
  const organizationsQuery = useOrganizations(!membershipOnly);
  const teamsQuery = useTeams();
  const workspaceEnabledQuery = useWorkspaceEnabled(!initial);
  const workspaceWorkflowsQuery = useWorkspaceWorkflows(
    initial?.id ?? null,
    Boolean(initial?.id) && canConfigure,
  );

  const [name, setName] = useState(initial?.name ?? "");
  const [customId, setCustomId] = useState(initial?.id);
  const id = customId ?? slugifyId(name);
  const [organization, setOrganization] = useState(initial?.organization ?? "");
  const [administrators, setAdministrators] = useState<string[]>(initial?.administrators ?? []);
  const [projects, setProjects] = useState(initial?.projects ?? []);
  const [showSources, setShowSources] = useState(false);
  const sources = useWorkspaceSources(showSources && canConfigure ? projects : []);
  const [knowledge, setKnowledge] = useState(initial?.knowledge ?? []);
  const members = useRows(initial?.members);
  const channels = useRows(initial?.channels);
  const operations = useRows((initial?.operations ?? []).map(toOperationDraft));
  const automations = useRows<AutomationRuleDraft>(
    (initial?.automations ?? []).map(toAutomationDraft),
  );
  const [confirmRemove, setConfirmRemove] = useState(false);

  const registeredIds = (registered.data?.items ?? [])
    .map((entry) => parseProjectEntry(entry).id)
    .filter(Boolean);
  const organizations = organizationsQuery.data?.items ?? [];
  const orgPerms = resolveOrganizationPermissions(
    organizationsQuery.data,
    organizationsQuery.isError,
  );
  const governedOrgs = managedOrganizations(organizations, orgPerms);
  const isOrgOwnerOnly =
    !initial && organizationsQuery.isSuccess && !orgPerms.canCreate && governedOrgs.length > 0;
  const effectiveOrganization = organization || (isOrgOwnerOnly ? (governedOrgs[0]?.id ?? "") : "");
  const availableOrganizations = !initial && !orgPerms.canCreate ? governedOrgs : organizations;
  const selectedOrg = organizations.find((org) => org.id === effectiveOrganization);
  const selectableProjects =
    effectiveOrganization && selectedOrg ? (selectedOrg.projects ?? []) : registeredIds;

  const teams = teamsQuery.data?.items ?? [];
  const teamSubjects = effectiveOrganization
    ? teams
        .filter((team) => team.organization === effectiveOrganization)
        .map((team) => `team:${team.id}`)
    : [];
  const consumers = catalog
    .filter((w) => w.id !== id && (w.organization ?? "") === effectiveOrganization)
    .map((w) => w.id);
  const workflowOptions = workspaceWorkflowsQuery.data?.items ?? [];

  const showFirstWorkspaceWarning =
    !initial &&
    (workspaceEnabledQuery.data === false ||
      (workspaceEnabledQuery.data === undefined && !catalog.length));

  const missingProject = [
    ...members.values,
    ...channels.values,
    ...(canConfigure ? operations.values : []),
    ...(canConfigure ? automations.values : []),
  ].some((rule) => rule.project && !projects.includes(rule.project));

  const automationIds = automations.values.map((auto) => auto.id.trim());
  const duplicateAutomationId =
    canConfigure &&
    automationIds.some((autoId) => autoId.length > 0) &&
    new Set(automationIds.filter(Boolean)).size !== automationIds.filter(Boolean).length;
  const invalidAutomation =
    canConfigure &&
    automations.values.some(
      (auto) => validateAutomationDraft(auto, projects, channels.values) !== null,
    );

  const duplicate = !initial && catalog.some((w) => w.id === id);
  const valid = membershipOnly
    ? !missingProject
    : Boolean(
        name.trim() &&
          id &&
          !duplicate &&
          (!isOrgOwnerOnly || Boolean(effectiveOrganization)) &&
          projects.length &&
          !missingProject &&
          !duplicateAutomationId &&
          !invalidAutomation &&
          operations.values.every((op) => op.consumers.length),
      );

  const save = useMutation({
    mutationFn: async (workspace: Workspace | null) => {
      if (workspace) return yuntaClient.call("workspace.save", { workspace });
      if (!initial) throw new Error("Select a workspace to remove.");
      await yuntaClient.call("workspace.remove", {
        id: initial.id,
        revision: initial.revision ?? 0,
      });
      return null;
    },
    onSuccess: async (workspace) => {
      await Promise.all(
        [
          queryKeys.workspaces,
          queryKeys.workspaceEnabled,
          ["workspaceWorkflows"],
          queryKeys.workItems,
          queryKeys.projects,
          queryKeys.organizations,
          queryKeys.teams,
          ["preflight"],
        ].map((queryKey) => qc.invalidateQueries({ queryKey })),
      );
      onSaved(workspace);
    },
    onError: () => {
      setConfirmRemove(false);
      void qc.invalidateQueries({ queryKey: queryKeys.workspaces });
    },
  });

  const projectField = (
    project: string | null | undefined,
    update: (id: string) => void,
    optional = false,
    disabled = false,
  ) => (
    <label className={FORM_LABEL_CLASS}>
      <span>Project</span>
      <select
        required={!optional}
        disabled={disabled}
        className={FORM_FIELD_CLASS}
        value={project ?? ""}
        onChange={(e) => update(e.target.value)}
      >
        <option value="">{optional ? "Ask when ambiguous" : "Choose a project"}</option>
        {project && !projects.includes(project) ? (
          <option value={project}>{project} (removed)</option>
        ) : null}
        {projects.map((p) => (
          <option key={p} value={p}>
            {p}
          </option>
        ))}
      </select>
    </label>
  );

  return (
    <ModalDialog
      open
      onOpenChange={onCancel}
      maxWidthClass="max-w-[42rem]"
      title={
        membershipOnly
          ? "Manage workspace members & channels"
          : initial
            ? "Edit workspace"
            : "New workspace"
      }
      description={
        membershipOnly
          ? "Update project access grants and Slack channel bindings for this workspace."
          : "Group registered projects, link an organization, and set access, operations, and automations."
      }
      dismissDisabled={save.isPending}
      footer={
        <>
          {effectiveCanRemove ? (
            <Button
              variant="ghost"
              className="mr-auto text-tone-danger-fg"
              aria-label="Remove workspace"
              disabled={save.isPending}
              onClick={() => setConfirmRemove(true)}
            >
              <Trash2 className="h-4 w-4" />
            </Button>
          ) : null}
          <Button variant="secondary" onClick={onCancel} disabled={save.isPending}>
            Cancel
          </Button>
          <Button
            variant="primary"
            form="workspace-editor"
            type="submit"
            disabled={!valid || save.isPending}
          >
            {save.isPending ? "Saving…" : initial ? "Save changes" : "Create workspace"}
          </Button>
        </>
      }
    >
      <form
        id="workspace-editor"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || save.isPending) return;
          const sanitizedMembers = members.values.map((member) => {
            const isCollective =
              member.subject.startsWith("team:") || member.subject.startsWith("group:");
            if (isCollective) {
              const { slack_user_id: _ignored, ...rest } = member;
              return rest;
            }
            return member;
          });
          if (membershipOnly && initial) {
            const payload: Workspace = {
              id: initial.id,
              name: initial.name,
              revision: initial.revision ?? 0,
              ...(initial.organization ? { organization: initial.organization } : {}),
              ...(initial.administrators !== undefined
                ? { administrators: initial.administrators }
                : {}),
              projects: initial.projects,
              knowledge: initial.knowledge ?? [],
              members: sanitizedMembers,
              channels: channels.values,
              operations: initial.operations ?? [],
              ...(initial.automations !== undefined ? { automations: initial.automations } : {}),
            };
            save.mutate(payload);
            return;
          }
          const payload: Workspace = {
            id,
            name: name.trim(),
            revision: initial?.revision ?? 0,
            ...(effectiveOrganization.trim() ? { organization: effectiveOrganization.trim() } : {}),
            ...(administrators.length > 0 || initial?.administrators !== undefined
              ? { administrators }
              : {}),
            projects,
            knowledge,
            members: sanitizedMembers,
            channels: channels.values,
            operations: operations.values.map(toOperationPayload),
            ...(automations.values.length > 0 || initial?.automations !== undefined
              ? { automations: automations.values.map(toAutomationRulePayload) }
              : {}),
          };
          save.mutate(payload);
        }}
      >
        <div className="mb-4 space-y-4">
          {showFirstWorkspaceWarning ? (
            <p className="rounded-sm border border-tone-warning-border bg-tone-warning-bg p-3 text-label text-tone-warning-fg">
              The first workspace enables project grants for everyone, including on unassigned
              projects. Add access for your team before saving. Removing the last workspace keeps
              these checks enabled.
            </p>
          ) : null}
          {membershipOnly ? (
            <p className="rounded-sm border border-tone-info-border bg-tone-info-bg/40 p-3 text-caption text-tone-info-fg">
              Delegated workspace administrators can update project access grants and Slack
              channels. Other workspace settings are read-only.
            </p>
          ) : null}
          <div className="grid gap-3 sm:grid-cols-2">
            <label className={FORM_LABEL_CLASS}>
              <span>Name</span>
              <input
                className={FORM_FIELD_CLASS}
                required
                disabled={membershipOnly}
                placeholder="Payments"
                value={name}
                onChange={(e) => setName(e.target.value)}
              />
            </label>
            <label className={FORM_LABEL_CLASS}>
              <span>Workspace ID</span>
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
              This workspace ID is in use.
            </p>
          ) : null}

          {availableOrganizations.length > 0 || effectiveOrganization ? (
            <label className={FORM_LABEL_CLASS}>
              <span>{isOrgOwnerOnly ? "Organization" : "Organization (optional)"}</span>
              <select
                className={FORM_FIELD_CLASS}
                required={isOrgOwnerOnly}
                disabled={membershipOnly || Boolean(initial?.organization)}
                value={effectiveOrganization}
                onChange={(e) => {
                  const nextOrg = e.target.value;
                  setOrganization(nextOrg);
                  const nextOrgObj = organizations.find((org) => org.id === nextOrg);
                  if (nextOrgObj) {
                    const allowed = nextOrgObj.projects ?? [];
                    setProjects((prev) => prev.filter((proj) => allowed.includes(proj)));
                  }
                }}
              >
                {!isOrgOwnerOnly ? <option value="">None (standalone workspace)</option> : null}
                {effectiveOrganization &&
                !availableOrganizations.some((org) => org.id === effectiveOrganization) ? (
                  <option value={effectiveOrganization}>{effectiveOrganization}</option>
                ) : null}
                {availableOrganizations.map((org) => (
                  <option key={org.id} value={org.id}>
                    {org.name} ({org.id})
                  </option>
                ))}
              </select>
            </label>
          ) : null}

          {!membershipOnly && registered.isLoading ? (
            <LoadingSkeleton rows={1} label="Loading projects" />
          ) : null}
          {!membershipOnly && registered.isError ? (
            <ErrorBanner error={registered.error} onRetry={() => void registered.refetch()} />
          ) : null}
          <Choices
            title="Projects"
            selected={projects}
            values={membershipOnly ? projects : selectableProjects}
            onChange={setProjects}
            disabled={membershipOnly}
          />
          {!membershipOnly && registered.isSuccess && !selectableProjects.length ? (
            <p className={FORM_HINT_CLASS}>
              {effectiveOrganization
                ? "Assign registered projects to this organization before adding them here."
                : "Register a project with `yunta project add` to make it available here."}
            </p>
          ) : null}
          {missingProject ? (
            <p role="alert" className="text-label text-tone-danger-fg">
              Reassign grants, channels, operations, or automations that use a removed project.
            </p>
          ) : null}
          {duplicateAutomationId ? (
            <p role="alert" className="text-label text-tone-danger-fg">
              Each automation in a workspace requires a unique ID.
            </p>
          ) : null}
        </div>

        <Rules title="Workspace administrators" count={administrators.length}>
          <TagListInput
            label="Delegated administrators"
            hint="User, group:<name>, or team:<id> subjects delegated to manage this workspace's project grants and Slack channels."
            placeholder="carol"
            values={administrators}
            onChange={setAdministrators}
            addLabel="Add admin"
            disabled={membershipOnly || save.isPending}
            suggestions={teamSubjects}
          />
        </Rules>

        <Rules title="Project access" count={members.values.length} defaultOpen={membershipOnly}>
          <p className={FORM_HINT_CLASS}>
            Grant access to a user ID, a team such as <code>team:payments</code>, or an identity
            group such as <code>group:billing</code>. Set a Slack user ID only for an individual
            user.
          </p>
          {teamSubjects.length > 0 ? (
            <datalist id="workspace-subject-suggestions">
              {teamSubjects.map((subject) => (
                <option key={subject} value={subject} />
              ))}
            </datalist>
          ) : null}
          {members.render("grant", (member, update) => {
            const isCollective =
              member.subject.startsWith("team:") || member.subject.startsWith("group:");
            return (
              <>
                <label className={FORM_LABEL_CLASS}>
                  <span>Subject</span>
                  <input
                    className={FORM_FIELD_CLASS}
                    required
                    list={teamSubjects.length > 0 ? "workspace-subject-suggestions" : undefined}
                    placeholder="alice, team:payments, or group:billing"
                    value={member.subject}
                    onChange={(e) => {
                      const nextSubject = e.target.value;
                      if (nextSubject.startsWith("team:") || nextSubject.startsWith("group:")) {
                        update({ subject: nextSubject, slack_user_id: undefined });
                      } else {
                        update({ subject: nextSubject });
                      }
                    }}
                  />
                </label>
                <label className={FORM_LABEL_CLASS}>
                  <span>Slack user ID (optional)</span>
                  <input
                    className={FORM_FIELD_CLASS}
                    placeholder={isCollective ? "Individual users only" : "U01234"}
                    disabled={isCollective}
                    value={isCollective ? "" : (member.slack_user_id ?? "")}
                    onChange={(e) => update({ slack_user_id: e.target.value || undefined })}
                  />
                </label>
                {projectField(member.project, (project) => update({ project }))}
                <label className={FORM_LABEL_CLASS}>
                  <span>Access</span>
                  <select
                    className={FORM_FIELD_CLASS}
                    value={member.access}
                    onChange={(e) => update({ access: e.target.value as typeof member.access })}
                  >
                    <option value="read">Read</option>
                    <option value="run">Run</option>
                    <option value="approve">Approve</option>
                  </select>
                </label>
              </>
            );
          })}
          <Button
            size="sm"
            onClick={() => members.add({ subject: "", project: "", access: "read" })}
          >
            <Plus className="h-3.5 w-3.5" /> Add grant
          </Button>
        </Rules>

        <Rules title="Slack channels" count={channels.values.length} defaultOpen={membershipOnly}>
          <p className={FORM_HINT_CLASS}>
            A fixed project routes requests directly. Without one, a user with several eligible
            projects chooses one.
          </p>
          {channels.render("channel", (channel, update) => (
            <>
              <label className={FORM_LABEL_CLASS}>
                <span>Slack team ID</span>
                <input
                  className={FORM_FIELD_CLASS}
                  required
                  placeholder="T01234"
                  value={channel.team_id}
                  onChange={(e) => update({ team_id: e.target.value })}
                />
              </label>
              <label className={FORM_LABEL_CLASS}>
                <span>Channel ID</span>
                <input
                  className={FORM_FIELD_CLASS}
                  required
                  placeholder="C01234"
                  value={channel.channel_id}
                  onChange={(e) => update({ channel_id: e.target.value })}
                />
              </label>
              {projectField(
                channel.project,
                (project) => update({ project: project || undefined }),
                true,
              )}
            </>
          ))}
          <Button size="sm" onClick={() => channels.add({ team_id: "", channel_id: "" })}>
            <Plus className="h-3.5 w-3.5" /> Add channel
          </Button>
        </Rules>

        {!membershipOnly ? (
          <>
            <Rules title="Knowledge" count={knowledge.length} onOpen={setShowSources}>
              {sources.some((source) => source.isLoading) ? (
                <LoadingSkeleton rows={1} label="Loading knowledge sources" />
              ) : null}
              {sources.map((source, index) =>
                source.isError ? (
                  <ErrorBanner
                    key={projects[index]}
                    error={source.error}
                    onRetry={() => void source.refetch()}
                  />
                ) : null,
              )}
              <Choices
                title="Sources"
                selected={knowledge}
                values={sources.flatMap(
                  (source) => source.data?.sources.map((s) => s.source_id) ?? [],
                )}
                onChange={setKnowledge}
              />
            </Rules>

            <Rules title="Published operations" count={operations.values.length}>
              <p className={FORM_HINT_CLASS}>
                Other workspaces in the same organization can request an operation by name. Declare
                kebab-case input and output contract keys so requests and initiatives pass
                parameters safely.
              </p>
              {operations.render("operation", (operation, update) => (
                <>
                  <label className={FORM_LABEL_CLASS}>
                    <span>Operation name</span>
                    <input
                      className={FORM_FIELD_CLASS}
                      required
                      maxLength={64}
                      pattern="[a-z0-9_\-]+"
                      placeholder="refunds"
                      value={operation.name}
                      onChange={(e) => update({ name: e.target.value })}
                    />
                  </label>
                  {projectField(operation.project, (project) => update({ project }))}
                  <label className={FORM_LABEL_CLASS}>
                    <span>Owner workflow</span>
                    <input
                      className={FORM_FIELD_CLASS}
                      required
                      value={operation.workflow}
                      onChange={(e) => update({ workflow: e.target.value })}
                    />
                  </label>
                  <label className={FORM_LABEL_CLASS}>
                    <span>Declared inputs (optional)</span>
                    <input
                      className={FORM_FIELD_CLASS}
                      placeholder="order-id, reason"
                      value={operation.inputsText}
                      onChange={(e) => update({ inputsText: e.target.value })}
                    />
                  </label>
                  <label className={FORM_LABEL_CLASS}>
                    <span>Declared outputs (optional)</span>
                    <input
                      className={FORM_FIELD_CLASS}
                      placeholder="refund-id, status"
                      value={operation.outputsText}
                      onChange={(e) => update({ outputsText: e.target.value })}
                    />
                  </label>
                  <Choices
                    title="Consumer workspaces"
                    values={consumers}
                    selected={operation.consumers}
                    onChange={(consumers) => update({ consumers })}
                  />
                </>
              ))}
              {consumers.length ? (
                <Button
                  size="sm"
                  onClick={() =>
                    operations.add({
                      name: "",
                      project: "",
                      workflow: "",
                      consumers: [],
                      inputsText: "",
                      outputsText: "",
                      hadInputs: false,
                      hadOutputs: false,
                    })
                  }
                >
                  <Plus className="h-3.5 w-3.5" /> Add operation
                </Button>
              ) : (
                <p className={FORM_HINT_CLASS}>
                  Create another workspace in the same organization to share an operation with it.
                </p>
              )}
            </Rules>

            <Rules title="Automations" count={automations.values.length}>
              <p className={FORM_HINT_CLASS}>
                Route matching Slack, GitHub, or Jira requests to a project workflow using explicit
                source conditions.
              </p>
              {automations.render("automation", (automation, update, rowKey) => (
                <AutomationRuleFields
                  draft={automation}
                  projects={projects}
                  channels={channels.values}
                  workflows={workflowOptions}
                  datalistId={`workspace-automation-workflows-${rowKey}`}
                  onChange={update}
                />
              ))}
              <Button
                size="sm"
                onClick={() => automations.add(createEmptyAutomationDraft(projects[0] ?? ""))}
              >
                <Plus className="h-3.5 w-3.5" /> Add automation
              </Button>
            </Rules>
          </>
        ) : null}

        {save.isError ? <ErrorBanner error={save.error} /> : null}
      </form>

      <ConfirmModal
        open={confirmRemove}
        onOpenChange={setConfirmRemove}
        title="Remove workspace?"
        description={`This removes ${initial?.name} and its routing rules. Registered projects remain available.`}
        confirmLabel="Remove workspace"
        confirmTone="danger"
        busy={save.isPending}
        onConfirm={() => save.mutate(null)}
      />
    </ModalDialog>
  );
}
