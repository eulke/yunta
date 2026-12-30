import { Link } from "@tanstack/react-router";
import { Check, ChevronDown, Plus, X } from "lucide-react";
import { type ReactNode, useEffect, useLayoutEffect, useState, useSyncExternalStore } from "react";
import { Picker, PickerList, RadioRows } from "../../components/Picker";
import { Button } from "../../components/ui";
import { Words } from "../../components/Words";
import type {
  WasmGraphNode,
  WasmRoleBinding,
  WasmRoleDefault,
  WasmWorkflowGraph,
} from "../../lib/domainWasm";
import { yamlList } from "../../lib/yamlList";
import type { Config } from "../../protocol/generated";
import { AgentName } from "../models/AgentName";
import { Connected } from "../models/connected";
import { modelWords, nameOf, providerName } from "../models/model";
import { ProviderMark } from "../models/ProviderMark";
import { ProjectAgentProfiles } from "../models/projectAgentProfiles";
import type { ApplyEdit } from "./StudioProperties";
import { roleBindings } from "./studioLayout";
import "../models/profile-control.css";
import "./role-fields.css";

export interface RoleChoices {
  project: Connected<ProjectAgentProfiles>;
  waiting: string | null;
  defaults: ReadonlyMap<string, WasmRoleDefault>;
  roles: ReadonlyMap<string, WasmRoleBinding>;
  clis: NonNullable<WasmWorkflowGraph["role_clis"]>;
  manage: (() => void) | undefined;
}

/** The workflow supplies defaults. Only the engine says what a role runs at this destination. */
export function useRoleChoices(
  project: string | null,
  config: Config | null | undefined,
  graph?: Pick<WasmWorkflowGraph, "roles" | "role_bindings" | "role_clis">,
  manage?: () => void,
): RoleChoices {
  const [profiles] = useState(
    () => new Connected(new ProjectAgentProfiles(project, config ?? null)),
  );
  useLayoutEffect(
    () => profiles.change((model) => model.configRead(project, config ?? null)),
    [profiles, project, config],
  );
  return {
    project: profiles,
    waiting:
      config === undefined
        ? "Loading agent profiles and assignments…"
        : config === null
          ? "Agent profiles and assignments are unavailable."
          : null,
    defaults: new Map(Object.entries(graph?.roles ?? {})),
    roles: roleBindings(graph),
    clis: graph?.role_clis ?? [],
    manage,
  };
}

/** Refresh the available models while the role controls are visible. */
function useListsOf({ project: profiles }: RoleChoices): void {
  useSyncExternalStore(profiles.subscribe, profiles.version);
  useEffect(() => profiles.ask((model) => model.shown()), [profiles]);
}

/** A workflow model has no local profile icon, even if the project uses the same name. */
function target({ roles, defaults, project }: RoleChoices, name: string) {
  const binding = roles.get(name);
  if (binding?.problem) return null;
  if (binding?.source !== "workflow") return project.model.find(binding?.agent_profile ?? name);
  const profile = defaults.get(name);
  if (!profile) return null;
  const { cli, model, effort } = profile;
  return {
    icon: null,
    cli,
    provider: providerName(cli, cli),
    runs: modelWords({ name: nameOf(cli, model), effort }),
  };
}

/** The role of every step that names none. `null` when the workflow does not say one. */
function defaultRole(properties: [string, string | null][]): string | null {
  const defaults = heldIn(properties, "defaults");
  const role =
    typeof defaults === "object" && defaults !== null && "role" in defaults && defaults.role;
  return typeof role === "string" ? role : null;
}

/** What `key` holds. The inspector gets a list or a map as JSON. */
function heldIn(properties: [string, string | null][], key: string): unknown {
  const text = properties.find(([name]) => name === key)?.[1] ?? null;
  try {
    return text === null ? null : JSON.parse(text);
  } catch {
    return null;
  }
}

/** Whether the inspector offers role choices for this step. */
export function hasRole(node: WasmGraphNode): boolean {
  return node.kind === "agent" || node.kind === "tasks";
}

/** Who runs a step: one role, or the ones that each review the same thing. */
export function StepRoles({
  node,
  workflow,
  roleChoices,
  disabled,
  apply,
}: {
  node: WasmGraphNode;
  /** The properties of the workflow, which can say the role of a step that names none. */
  workflow: [string, string | null][];
  roleChoices: RoleChoices;
  disabled: boolean;
  apply: ApplyEdit;
}) {
  useListsOf(roleChoices);
  const { properties = [] } = node;
  const role = properties.find(([key]) => key === "role")?.[1] ?? null;
  const reviewers = heldIn(properties, "roles");
  const names = Array.isArray(reviewers) ? reviewers.map(String) : [];
  const byDefault = defaultRole(workflow);
  const used = role ?? byDefault;
  const edits = properties.find(([key]) => key === "permissions")?.[1] === "edit";
  const review = (next: string[]) => {
    const remove = (key: string) => ({ op: "remove_key", node: node.id, key }) as const;
    if (next.length === 0) return apply(remove("roles"));
    return apply(
      { op: "set_key", node: node.id, key: "roles", value: yamlList(next) },
      role === null ? undefined : remove("role"),
    );
  };
  const add =
    disabled || node.kind !== "agent" || edits ? null : (
      <Choose
        label="Add reviewer"
        picked={null}
        roleChoices={roleChoices}
        onPick={(name) => review([...(names.length > 0 ? names : used ? [used] : []), name])}
        trigger={
          <Button size="sm" variant="ghost" className="step-role-add">
            <Plus aria-hidden /> Add reviewer
          </Button>
        }
      />
    );
  if (names.length > 0) {
    return (
      <Field title="Reviewers" named={names} roleChoices={roleChoices}>
        {names.map((name, at) => (
          // biome-ignore lint/suspicious/noArrayIndexKey: a list can name one role twice
          <div key={`${at} ${name}`} className="step-reviewer">
            <Control
              label={`Reviewer ${at + 1}`}
              name={name}
              roleChoices={roleChoices}
              disabled={disabled}
              onPick={(next) => review(names.map((each, i) => (i === at ? next : each)))}
            />
            {disabled ? null : (
              <button
                type="button"
                className="step-role-remove"
                aria-label={`Remove reviewer ${name}`}
                onClick={() => review(names.filter((_, i) => i !== at))}
              >
                <X aria-hidden />
              </button>
            )}
          </div>
        ))}
        {add}
      </Field>
    );
  }
  return (
    <Field title="Role" named={used === null ? [] : [used]} roleChoices={roleChoices}>
      <Control
        label="Role"
        name={used}
        isDefault={role === null}
        empty="Choose a role"
        roleChoices={roleChoices}
        disabled={disabled}
        none={
          role === null || byDefault === null
            ? null
            : {
                label: "Workflow default",
                detail: <AgentName name={byDefault} icon={target(roleChoices, byDefault)?.icon} />,
              }
        }
        onNone={() => apply({ op: "remove_key", node: node.id, key: "role" })}
        onPick={(value) => apply({ op: "set_key", node: node.id, key: "role", value })}
      />
      {add}
    </Field>
  );
}

/** The role of every step that names none. */
export function DefaultRole({
  workflow,
  roleChoices,
  disabled,
  apply,
}: {
  workflow: [string, string | null][];
  roleChoices: RoleChoices;
  disabled: boolean;
  apply: ApplyEdit;
}) {
  useListsOf(roleChoices);
  const name = defaultRole(workflow);
  const set = (role: string | null) => apply({ op: "set_default_role", role });
  return (
    <Field title="Default role" named={name === null ? [] : [name]} roleChoices={roleChoices}>
      <Control
        label="Default role"
        name={name}
        empty="None"
        roleChoices={roleChoices}
        disabled={disabled}
        none={name === null ? null : { label: "None", detail: "each step names its own" }}
        onNone={() => set(null)}
        onPick={set}
      />
    </Field>
  );
}

function Field({
  title,
  named,
  roleChoices,
  children,
}: {
  title: string;
  named: ReadonlyArray<string>;
  roleChoices: RoleChoices;
  children: ReactNode;
}) {
  const roles = [...new Set(named)].flatMap((name) => roleChoices.roles.get(name) ?? []);
  const hint = roles.length ? null : roleChoices.project.model.hint(named);
  return (
    <div className="step-roles">
      <h3>{title}</h3>
      {children}
      {hint === null ? null : <p>{hint}</p>}
      {roles.map(({ role, source, agent_profile: profile, problem }) => (
        <p key={role} data-warns={!!problem}>
          {problem ? (
            <Words of={problem} />
          ) : source === "workflow" ? (
            `The workflow sets the model for ${role}.`
          ) : (
            `In ${roleChoices.project.model.place()}, ${role} uses the ${profile} profile.`
          )}
        </p>
      ))}
    </div>
  );
}

interface NoRole {
  readonly label: string;
  readonly detail: ReactNode;
}

function Control({
  label,
  name,
  isDefault = false,
  empty = "",
  roleChoices,
  disabled,
  none = null,
  onNone,
  onPick,
}: {
  label: string;
  name: string | null;
  /** The step does not name it: it is the one of the workflow. */
  isDefault?: boolean;
  /** What it says while there is none. */
  empty?: string;
  roleChoices: RoleChoices;
  disabled: boolean;
  none?: NoRole | null;
  onNone?: () => void;
  onPick: (name: string) => void;
}) {
  const { model } = roleChoices.project;
  const binding = name === null ? null : roleChoices.roles.get(name);
  const here = name === null ? null : target(roleChoices, name);
  const missing = binding?.problem
    ? "Check role"
    : !binding && name !== null && model.lacks(name)
      ? `not in ${model.place()}`
      : null;
  const inherited = name !== null && isDefault ? "the workflow's default" : null;
  const origin = binding && (binding.source === "workflow" ? "Workflow" : "Assigned");
  const said = binding
    ? [
        [name, missing ?? origin, here?.runs].filter(Boolean).join(" "),
        here?.provider,
        inherited,
        binding.source === "workflow" ? null : `assigned to ${binding.agent_profile}`,
      ]
    : [name ?? empty, inherited, missing, here?.runs, here?.provider];
  return (
    <Choose
      label={label}
      picked={isDefault ? null : name}
      roleChoices={roleChoices}
      none={none}
      onNone={onNone}
      onPick={(next) => (next === name && !isDefault ? undefined : onPick(next))}
      trigger={
        <button
          type="button"
          className="profile-control"
          disabled={disabled}
          aria-label={`${label}: ${said.filter(Boolean).join(", ")}`}
        >
          <span data-empty={name === null} title={name ?? undefined}>
            {name !== null && here ? <AgentName name={name} icon={here.icon} /> : (name ?? empty)}
          </span>{" "}
          {missing === null ? null : <small data-state="missing">{missing}</small>}
          {here && !missing ? (
            <small title={`${here.provider} · ${here.runs}`}>
              {origin}
              <ProviderMark cli={here.cli} size={14} />{" "}
              <span className="truncate">{here.runs}</span>
            </small>
          ) : null}
          <ChevronDown aria-hidden />
        </button>
      }
    />
  );
}

/** A single choice per writable name, even when a role and a configured profile share it. */
function Choose({
  label,
  picked,
  roleChoices,
  trigger,
  none = null,
  onNone,
  onPick,
}: {
  label: string;
  picked: string | null;
  roleChoices: RoleChoices;
  trigger: ReactNode;
  /** What stands for no role, when there is one to go back from. */
  none?: NoRole | null;
  onNone?: (() => void) | undefined;
  onPick: (name: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const { model } = roleChoices.project;
  const all = model.all().filter(({ name }) => !roleChoices.roles.has(name));
  const missing =
    picked !== null && !roleChoices.roles.has(picked) && model.lacks(picked) ? picked : null;
  const pick = (take: () => void) => () => {
    setOpen(false);
    take();
  };
  const roleRows = (title: string, inWorkflow: boolean) => {
    const roles = [...roleChoices.roles.values()].filter(
      ({ role }) => roleChoices.defaults.has(role) === inWorkflow,
    );
    if (!roles.length) return null;
    return (
      <>
        <p className="picker-heading">{title}</p>
        {roles.map(({ role, source, agent_profile: profile, problem }) => {
          const here = target(roleChoices, role);
          return (
            <Row
              key={role}
              name={
                <>
                  <AgentName name={role} icon={here?.icon} />
                  <span className="sr-only">
                    {inWorkflow ? " Workflow role" : " Assigned role"}
                  </span>
                </>
              }
              detail={
                problem
                  ? "Check role"
                  : here && (
                      <>
                        <ProviderMark cli={here.cli} size={14} /> {here.runs}
                      </>
                    )
              }
              note={
                problem ? (
                  <Words of={problem} />
                ) : source !== "workflow" ? (
                  `Assigned to ${profile}`
                ) : null
              }
              warns={!!problem}
              disabled={!!problem}
              picked={role === picked}
              onPick={pick(() => onPick(role))}
            />
          );
        })}
      </>
    );
  };
  return (
    <Picker label={label} sheetTitle={label} open={open} onOpenChange={setOpen} trigger={trigger}>
      <PickerList>
        <RadioRows label={label}>
          {none === null ? null : (
            <Row name={none.label} detail={none.detail} onPick={pick(() => onNone?.())} />
          )}
          {missing === null ? null : (
            <Row
              name={missing}
              detail={`not in ${model.place()}`}
              warns
              picked
              onPick={pick(() => onPick(missing))}
            />
          )}
          {roleRows("Workflow roles", true)}
          {roleRows("Assigned roles", false)}
          {roleChoices.roles.size && all.length ? (
            <p className="picker-heading">Agent profiles</p>
          ) : null}
          {all.map(({ name, icon, cli, rule }) => (
            <Row
              key={name}
              name={<AgentName name={name} icon={icon} />}
              detail={
                <>
                  <ProviderMark cli={cli} size={14} /> {rule}
                </>
              }
              picked={name === picked}
              onPick={pick(() => onPick(name))}
            />
          ))}
        </RadioRows>
        {roleChoices.waiting ? (
          <p className="picker-empty" role="status">
            {roleChoices.waiting}
          </p>
        ) : all.length || roleChoices.roles.size ? null : (
          <p className="picker-empty">
            Add a workflow role or configure an agent profile in Settings.
          </p>
        )}
      </PickerList>
      <footer className="picker-foot">
        {roleChoices.manage && roleChoices.clis.length ? (
          <button type="button" className="picker-link" onClick={pick(roleChoices.manage)}>
            Manage roles
          </button>
        ) : (
          <span>Each project sets its models.</span>
        )}
        <Link
          to="/settings/$scope"
          params={{ scope: "execution" }}
          search={{ layer: "project" }}
          hash="profiles"
          className="picker-link"
        >
          Open Settings
        </Link>
      </footer>
    </Picker>
  );
}

function Row({
  name,
  detail,
  note,
  disabled = false,
  warns = false,
  picked = false,
  onPick,
}: {
  name: ReactNode;
  detail: ReactNode;
  note?: ReactNode;
  disabled?: boolean;
  warns?: boolean;
  picked?: boolean;
  onPick: () => void;
}) {
  return (
    // biome-ignore lint/a11y/useSemanticElements: a native radio picks as the arrows walk
    <button
      type="button"
      role="radio"
      aria-disabled={disabled}
      aria-checked={picked}
      className="picker-row role-choice"
      data-warns={warns}
      onClick={disabled ? undefined : onPick}
    >
      <b>{name}</b> <small>{detail}</small> {picked ? <Check aria-hidden /> : null}
      {note ? <em>{note}</em> : null}
    </button>
  );
}
