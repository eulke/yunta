import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Plus, Trash2, X } from "lucide-react";
import { type ReactNode, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { parseProjectEntry } from "../../lib/project";
import { yuntaClient } from "../../protocol/client";
import type { Workspace } from "../../protocol/generated";
import { queryKeys, useProjects, useWorkspaceSources } from "../../protocol/queries";

const field =
  "w-full min-w-0 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus-visible:outline-border-focus";
const label = "block space-y-1 text-label text-ink-primary";
const hint = "text-caption text-ink-muted";

function slug(name: string) {
  return name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 64);
}

function Choices({
  title,
  values,
  selected,
  onChange,
}: {
  title: string;
  values: string[];
  selected: string[];
  onChange: (ids: string[]) => void;
}) {
  const [filter, setFilter] = useState("");
  const choices = Array.from(new Set([...values, ...selected]));
  const visible = choices.filter((id) => id.toLowerCase().includes(filter.trim().toLowerCase()));
  return (
    <fieldset className="min-w-0 space-y-2">
      <legend className="text-label text-ink-primary">
        {title} · {selected.length} selected
      </legend>
      {choices.length > 6 ? (
        <input
          type="search"
          aria-label={`Filter ${title.toLowerCase()}`}
          className={field}
          placeholder="Filter…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      ) : null}
      <div className="max-h-40 overflow-auto rounded-sm border border-border-subtle divide-y divide-border-subtle">
        {visible.length === 0 ? (
          <p className="p-2 text-caption text-ink-muted">
            {filter ? "No matches" : "None available"}
          </p>
        ) : null}
        {visible.map((id) => (
          <label
            key={id}
            className="flex cursor-pointer items-center gap-2 px-3 py-2 text-label hover:bg-ctrl-highlight"
          >
            <input
              type="checkbox"
              checked={selected.includes(id)}
              onChange={(e) =>
                onChange(e.target.checked ? [...selected, id] : selected.filter((v) => v !== id))
              }
            />
            <span className="break-all">{id}</span>
          </label>
        ))}
      </div>
    </fieldset>
  );
}

function useRows<T extends object>(initial: T[] | undefined) {
  const [rows, setRows] = useState(() => (initial ?? []).map((value, key) => ({ key, value })));
  const nextKey = useRef(rows.length);
  return {
    values: rows.map((row) => row.value),
    add(value: T) {
      setRows([...rows, { key: nextKey.current++, value }]);
    },
    render(name: string, fields: (value: T, update: (patch: Partial<T>) => void) => ReactNode) {
      return rows.map(({ key, value }) => (
        <div key={key} className="flex items-start gap-2 border-b border-border-subtle pb-3">
          <div className="grid min-w-0 flex-1 grid-cols-1 gap-2 sm:grid-cols-2">
            {fields(value, (patch) =>
              setRows(
                rows.map((row) => (row.key === key ? { key, value: { ...value, ...patch } } : row)),
              ),
            )}
          </div>
          <Button
            size="sm"
            variant="ghost"
            aria-label={`Remove ${name}`}
            onClick={() => setRows(rows.filter((row) => row.key !== key))}
          >
            <X className="h-4 w-4" />
          </Button>
        </div>
      ));
    },
  };
}

function Rules({
  title,
  count,
  children,
  onOpen,
}: {
  title: string;
  count: number;
  children: ReactNode;
  onOpen?: (open: boolean) => void;
}) {
  return (
    <details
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
  onCancel,
  onSaved,
}: {
  initial: Workspace | null;
  catalog: Workspace[];
  onCancel: () => void;
  onSaved: (saved: Workspace | null) => void;
}) {
  const qc = useQueryClient();
  const registered = useProjects();
  const [name, setName] = useState(initial?.name ?? "");
  const [customId, setCustomId] = useState(initial?.id);
  const id = customId ?? slug(name);
  const [projects, setProjects] = useState(initial?.projects ?? []);
  const [showSources, setShowSources] = useState(false);
  const sources = useWorkspaceSources(showSources ? projects : []);
  const [knowledge, setKnowledge] = useState(initial?.knowledge ?? []);
  const members = useRows(initial?.members);
  const channels = useRows(initial?.channels);
  const operations = useRows(initial?.operations);
  const [confirmRemove, setConfirmRemove] = useState(false);
  const consumers = catalog.map((w) => w.id).filter((other) => other !== id);
  const registeredIds = (registered.data?.items ?? [])
    .map((entry) => parseProjectEntry(entry).id)
    .filter(Boolean);
  const missingProject = [...members.values, ...channels.values, ...operations.values].some(
    (rule) => rule.project && !projects.includes(rule.project),
  );
  const duplicate = !initial && catalog.some((w) => w.id === id);
  const valid =
    name.trim() &&
    id &&
    !duplicate &&
    projects.length &&
    !missingProject &&
    operations.values.every((op) => op.consumers.length);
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
        [queryKeys.workspaces, queryKeys.workItems, queryKeys.projects, ["preflight"]].map(
          (queryKey) => qc.invalidateQueries({ queryKey }),
        ),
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
  ) => (
    <label className={label}>
      <span>Project</span>
      <select
        required={!optional}
        className={field}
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
      maxWidthClass="max-w-[38rem]"
      title={initial ? "Edit workspace" : "New workspace"}
      description="Group registered projects, then set access and routing rules."
      dismissDisabled={save.isPending}
      footer={
        <>
          {initial ? (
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
          save.mutate({
            id,
            name: name.trim(),
            revision: initial?.revision ?? 0,
            projects,
            knowledge,
            members: members.values,
            channels: channels.values,
            operations: operations.values,
          });
        }}
      >
        <div className="mb-4 space-y-4">
          {!catalog.length ? (
            <p className="rounded-sm border border-tone-warning-border bg-tone-warning-bg p-3 text-label text-tone-warning-fg">
              The first workspace enables project grants for everyone. Add access for your team
              before saving. Removing the last workspace keeps these checks enabled.
            </p>
          ) : null}
          <div className="grid gap-3 sm:grid-cols-2">
            <label className={label}>
              <span>Name</span>
              <input
                className={field}
                required
                placeholder="Payments"
                value={name}
                onChange={(e) => setName(e.target.value)}
              />
            </label>
            <label className={label}>
              <span>Workspace ID</span>
              <input
                className={field}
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
          {registered.isLoading ? <LoadingSkeleton rows={1} label="Loading projects" /> : null}
          {registered.isError ? (
            <ErrorBanner error={registered.error} onRetry={() => void registered.refetch()} />
          ) : null}
          <Choices
            title="Projects"
            selected={projects}
            values={registeredIds}
            onChange={setProjects}
          />
          {registered.isSuccess && !registeredIds.length ? (
            <p className={hint}>
              Register a project with <code>yunta project add</code> to make it available here.
            </p>
          ) : null}
          {missingProject ? (
            <p role="alert" className="text-label text-tone-danger-fg">
              Reassign grants, channels or operations that use a removed project.
            </p>
          ) : null}
        </div>
        <Rules title="Project access" count={members.values.length}>
          <p className={hint}>
            Grant access to a user ID or group such as group:billing. Set a Slack user ID to link a
            user to their requests.
          </p>
          {members.render("grant", (member, update) => (
            <>
              <label className={label}>
                <span>Subject</span>
                <input
                  className={field}
                  required
                  value={member.subject}
                  onChange={(e) => update({ subject: e.target.value })}
                />
              </label>
              <label className={label}>
                <span>Slack user ID (optional)</span>
                <input
                  className={field}
                  placeholder="U01234"
                  value={member.slack_user_id ?? ""}
                  onChange={(e) => update({ slack_user_id: e.target.value || undefined })}
                />
              </label>
              {projectField(member.project, (project) => update({ project }))}
              <label className={label}>
                <span>Access</span>
                <select
                  className={field}
                  value={member.access}
                  onChange={(e) => update({ access: e.target.value as typeof member.access })}
                >
                  <option value="read">Read</option>
                  <option value="run">Run</option>
                  <option value="approve">Approve</option>
                </select>
              </label>
            </>
          ))}
          <Button
            size="sm"
            onClick={() => members.add({ subject: "", project: "", access: "read" })}
          >
            <Plus className="h-3.5 w-3.5" /> Add grant
          </Button>
        </Rules>
        <Rules title="Slack channels" count={channels.values.length}>
          <p className={hint}>
            A fixed project routes requests directly. Without one, a user with several eligible
            projects chooses one.
          </p>
          {channels.render("channel", (channel, update) => (
            <>
              <label className={label}>
                <span>Slack team ID</span>
                <input
                  className={field}
                  required
                  placeholder="T01234"
                  value={channel.team_id}
                  onChange={(e) => update({ team_id: e.target.value })}
                />
              </label>
              <label className={label}>
                <span>Channel ID</span>
                <input
                  className={field}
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
            values={sources.flatMap((source) => source.data?.sources.map((s) => s.source_id) ?? [])}
            onChange={setKnowledge}
          />
        </Rules>
        <Rules title="Published operations" count={operations.values.length}>
          <p className={hint}>
            Other workspaces can request an operation by name. Your team reviews the request before
            running the workflow.
          </p>
          {operations.render("operation", (operation, update) => (
            <>
              <label className={label}>
                <span>Operation name</span>
                <input
                  className={field}
                  required
                  maxLength={64}
                  pattern="[a-z0-9_\-]+"
                  placeholder="refunds"
                  value={operation.name}
                  onChange={(e) => update({ name: e.target.value })}
                />
              </label>
              {projectField(operation.project, (project) => update({ project }))}
              <label className={label}>
                <span>Owner workflow</span>
                <input
                  className={field}
                  required
                  value={operation.workflow}
                  onChange={(e) => update({ workflow: e.target.value })}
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
              onClick={() => operations.add({ name: "", project: "", workflow: "", consumers: [] })}
            >
              <Plus className="h-3.5 w-3.5" /> Add operation
            </Button>
          ) : (
            <p className={hint}>Create another workspace to share an operation with it.</p>
          )}
        </Rules>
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
