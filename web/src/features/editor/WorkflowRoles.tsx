import { Pencil, Plus, X } from "lucide-react";
import { useId, useLayoutEffect, useRef, useSyncExternalStore } from "react";
import { Button } from "../../components/ui";
import { Words } from "../../components/Words";
import type { KnownCli } from "../../protocol/generated";
import { effortName, modelWords, providerName } from "../models/model";
import { ProviderMark } from "../models/ProviderMark";
import { roleNameProblem } from "../models/roleName";
import type { RoleChoices } from "./RoleFields";
import type { ApplyEdit } from "./StudioProperties";

export interface RoleDraft {
  kind: "role";
  creating: boolean;
  name: string;
  cli: KnownCli | "";
  model: string;
  effort: string;
}

interface RoleEditorProps {
  roleChoices: RoleChoices;
  disabled: boolean;
  setDraft: (draft: RoleDraft | null) => void;
  apply: ApplyEdit;
}

/** Editing an existing default keeps the name that steps and destination assignments use. */
function RoleForm({
  roleChoices: { defaults, clis, project },
  disabled,
  draft,
  setDraft,
  apply,
}: RoleEditorProps & { draft: RoleDraft }) {
  const form = useRef<HTMLFormElement>(null);
  const list = useId();
  useLayoutEffect(() => {
    form.current?.querySelector<HTMLElement>("input, select")?.focus();
  }, []);

  const name = draft.name.trim();
  const model = draft.model.trim();
  const problem =
    draft.creating && defaults.has(name)
      ? "This role already has a default. Edit it or choose a different name."
      : roleNameProblem(name);
  const cli = clis.find((option) => option.cli === draft.cli);
  const models = cli ? project.model.modelsFor(cli.cli) : [];
  const current = defaults.get(name);
  const unchanged =
    current &&
    draft.cli === current.cli &&
    model === current.model &&
    draft.effort === (current.effort ?? "");
  const ready = !disabled && name && model && !problem && !unchanged;
  return (
    <form
      ref={form}
      data-pending="true"
      className="space-y-2"
      onKeyDown={(event) => {
        if (event.key === "Escape") setDraft(null);
        if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
          event.preventDefault();
          event.currentTarget.requestSubmit();
        }
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (!ready || !cli) return;
        const profile = {
          cli: cli.cli,
          model,
          ...(draft.effort ? { effort: draft.effort } : {}),
        };
        if (apply({ op: "set_role", role: name, agent_profile: profile })) setDraft(null);
      }}
    >
      {draft.creating ? (
        <label>
          Role name
          <input
            required
            disabled={disabled}
            autoComplete="off"
            autoCapitalize="none"
            spellCheck={false}
            placeholder="reviewer"
            value={draft.name}
            aria-invalid={!!problem}
            aria-describedby={problem ? `${list}-problem` : undefined}
            onChange={(event) => setDraft({ ...draft, name: event.target.value })}
          />
        </label>
      ) : null}
      {problem ? (
        <p role="alert" id={`${list}-problem`} className="text-tone-danger-fg">
          {problem}
        </p>
      ) : null}
      <div className="grid grid-cols-2 gap-2">
        <label>
          CLI
          <select
            required
            aria-label="CLI"
            disabled={disabled}
            value={draft.cli}
            onChange={(event) => {
              const selected = clis.find((option) => option.cli === event.target.value);
              if (selected) setDraft({ ...draft, cli: selected.cli, model: "", effort: "" });
            }}
          >
            <option value="" disabled>
              Choose…
            </option>
            {clis.map(({ cli }) => (
              <option key={cli} value={cli}>
                {providerName(cli, cli)}
              </option>
            ))}
          </select>
        </label>
        <label>
          Effort
          <select
            aria-label="Effort"
            disabled={disabled || !cli}
            value={draft.effort}
            onChange={(event) => setDraft({ ...draft, effort: event.target.value })}
          >
            <option value="">Model default</option>
            {cli?.efforts.map((level) => (
              <option key={level} value={level}>
                {effortName(level)}
              </option>
            ))}
          </select>
        </label>
      </div>
      <label>
        Model ID
        <input
          required
          disabled={disabled || !cli}
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          list={list}
          placeholder={cli ? (models[0]?.id ?? "Enter a fixed model ID") : "Choose a CLI first"}
          value={draft.model}
          onChange={(event) => setDraft({ ...draft, model: event.target.value })}
        />
      </label>
      <datalist id={list}>
        {models.map(({ id, name }) => (
          <option key={id} value={id} label={name} />
        ))}
      </datalist>
      <div className="flex justify-end gap-1">
        <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
          Cancel
        </Button>
        <Button size="sm" variant="primary" type="submit" disabled={!ready || !cli}>
          {draft.creating ? "Create role" : "Apply"}
        </Button>
      </div>
    </form>
  );
}

export function WorkflowRoles({
  roleChoices,
  readOnly,
  disabled,
  draft,
  setDraft,
  apply,
}: RoleEditorProps & { readOnly: boolean; draft: RoleDraft | null }) {
  const { defaults, roles, clis, project } = roleChoices;
  const opener = useRef<HTMLButtonElement | null>(null);
  const add = useRef<HTMLButtonElement | null>(null);
  const editing = draft !== null;
  useSyncExternalStore(project.subscribe, project.version);
  useLayoutEffect(() => {
    if (!editing) opener.current?.focus();
  }, [editing]);
  if (!draft && !defaults.size && (readOnly || !clis.length)) return null;
  const locked = readOnly || disabled || !clis.length;
  const editor = draft && (
    <RoleForm
      roleChoices={roleChoices}
      disabled={locked}
      draft={draft}
      setDraft={setDraft}
      apply={apply}
    />
  );

  return (
    <section className="step-roles workflow-roles" aria-label="Workflow roles">
      <div className="flex items-center justify-between gap-2">
        <h3>Workflow roles</h3>
        {!readOnly && (
          <Button
            ref={add}
            size="sm"
            variant="ghost"
            className="step-role-add"
            disabled={locked || editing}
            onClick={(event) => {
              opener.current = event.currentTarget;
              setDraft({ kind: "role", creating: true, name: "", cli: "", model: "", effort: "" });
            }}
          >
            <Plus aria-hidden /> Add role
          </Button>
        )}
      </div>
      <p>Steps use the model saved with each role unless the destination assigns a profile.</p>
      {draft?.creating ? editor : null}
      {[...defaults].map(([role, profile]) => {
        const binding = roles.get(role);
        return (
          <div className="workflow-role space-y-2" key={role}>
            <div className="flex gap-1 items-center">
              <div className="min-w-0 grow">
                <strong>{role}</strong>
                <div className="flex gap-1 items-center text-ink-muted">
                  <ProviderMark cli={profile.cli} size={14} />
                  <span>
                    {providerName(profile.cli, profile.cli)} ·{" "}
                    {modelWords({ name: profile.model, effort: profile.effort })}
                  </span>
                </div>
                {binding && (binding.problem || binding.source !== "workflow") ? (
                  <p data-warns={!!binding.problem}>
                    {binding.problem ? (
                      <Words of={binding.problem} />
                    ) : (
                      `Assigned to ${binding.agent_profile} in ${project.model.place()}.`
                    )}
                  </p>
                ) : null}
              </div>
              {!readOnly && (
                <>
                  <Button
                    variant="ghost"
                    size="sm"
                    aria-label={`Edit role ${role}`}
                    disabled={locked || editing}
                    onClick={(event) => {
                      opener.current = event.currentTarget;
                      setDraft({
                        kind: "role",
                        creating: false,
                        name: role,
                        cli: profile.cli,
                        model: profile.model,
                        effort: profile.effort ?? "",
                      });
                    }}
                  >
                    <Pencil size={14} aria-hidden />
                  </Button>
                  <Button
                    variant="ghost"
                    size="sm"
                    aria-label={`Remove role ${role}`}
                    title="Remove this default. Steps keep the role name."
                    disabled={locked || editing}
                    onClick={() => {
                      if (apply({ op: "set_role", role, agent_profile: null }))
                        add.current?.focus();
                    }}
                  >
                    <X size={14} aria-hidden />
                  </Button>
                </>
              )}
            </div>
            {draft && !draft.creating && draft.name === role ? editor : null}
          </div>
        );
      })}
    </section>
  );
}
