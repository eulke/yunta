import { Plus } from "lucide-react";
import { useId, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import type {
  ConfigAgentProfileChoice,
  ConfigCatalog,
  ConfigScope,
} from "../../protocol/generated";
import { roleNameProblem } from "../models/roleName";
import { SettingsGroupHeading } from "./SettingsGroupHeading";
import { inputStyle } from "./SettingsValues";
import { at, type Change, record } from "./useSettingsForm";

const sources: Record<ConfigScope, string> = {
  machine: "Machine",
  shared: "Shared defaults",
  person: "This computer",
  organization: "Organization",
  project: "This project",
  run_flags: "This run",
};

function Profiles({ profiles }: { profiles: ConfigAgentProfileChoice[] }) {
  return profiles.map(({ name, provider, model }) => (
    <option key={name} value={name}>
      {[name, provider, model].filter(Boolean).join(" · ")}
    </option>
  ));
}

function AddAssignment({
  roles,
  profiles,
  change,
  close,
}: {
  roles: string[];
  profiles: ConfigAgentProfileChoice[];
  change: Change;
  close: () => void;
}) {
  const [name, setName] = useState("");
  const [choice, choose] = useState("");
  const error = useId();
  const role = name.trim();
  const problem =
    roleNameProblem(role) ||
    (roles.includes(role) && "This role already has an assignment. Change it in the list.");
  const ready = role && !problem && profiles.some((profile) => profile.name === choice);
  return (
    <ModalDialog
      title="Assign a workflow role"
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <form
        className="grid min-w-0 gap-4 text-label text-ink-body"
        onSubmit={(event) => {
          event.preventDefault();
          if (!ready) return;
          change({ op: "set", path: ["assignments", role], value: choice });
          close();
        }}
      >
        <div>
          <label className="grid gap-1.5">
            Workflow role
            <input
              className={inputStyle}
              value={name}
              onChange={(event) => setName(event.target.value)}
              aria-invalid={!!problem}
              aria-describedby={error}
              placeholder="reviewer"
              autoCapitalize="none"
              spellCheck={false}
            />
          </label>
          <p
            id={error}
            className={`mt-1 text-caption ${problem ? "text-tone-danger-fg" : "text-ink-muted"}`}
          >
            {problem || "Use the role name requested by the workflow."}
          </p>
        </div>
        <label className="grid gap-1.5">
          Agent profile
          <select
            className={inputStyle}
            value={choice}
            onChange={(event) => choose(event.target.value)}
          >
            <option value="" disabled>
              Choose a profile
            </option>
            <Profiles profiles={profiles} />
          </select>
        </label>
        <div className="flex flex-wrap justify-end gap-2">
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button type="submit" disabled={!ready}>
            Add assignment
          </Button>
        </div>
      </form>
    </ModalDialog>
  );
}

/** A project overrides the target by name. Reset removes only the local key. */
export function RoleAssignments({
  catalog,
  values,
  personal,
  shared = false,
  canEdit,
  change,
  openProfiles,
  query = "",
}: {
  catalog: ConfigCatalog | null | undefined;
  values: unknown;
  personal: boolean;
  shared?: boolean;
  canEdit: boolean;
  change: Change;
  openProfiles: () => void;
  query?: string | undefined;
}) {
  const [adding, setAdding] = useState(false);
  const profiles = catalog?.agent_profiles ?? [];
  const local = record(at(values, ["assignments"]));
  const assignments = catalog?.assignments ?? {};
  const names = [...new Set([...Object.keys(assignments), ...Object.keys(local)])].sort();
  const matches = names.filter((name) =>
    [name, assignments[name]?.agent_profile].some((part) => part?.toLowerCase().includes(query)),
  );
  return (
    <div className="min-w-0 space-y-3 text-label">
      <SettingsGroupHeading
        id="roles"
        title="Workflow roles"
        intro={
          shared || personal
            ? "Choose which profile handles each role across your projects."
            : "Choose a profile to override a role’s default for this project."
        }
      >
        {canEdit && profiles.length > 0 && (
          <Button size="sm" onClick={() => setAdding(true)}>
            <Plus className="size-3.5" aria-hidden /> Assign role
          </Button>
        )}
      </SettingsGroupHeading>
      {!catalog ? (
        <p className="text-ink-muted">Resolve the configuration error to see available profiles.</p>
      ) : !profiles.length && canEdit ? (
        <div className="flex flex-wrap items-center gap-2">
          <p>Add an agent profile before assigning a role.</p>
          <Button size="sm" variant="secondary" onClick={openProfiles}>
            Open agent profiles
          </Button>
        </div>
      ) : !names.length ? (
        <p className="border-t border-border-subtle pt-3 text-ink-body">
          No assignments. Each role uses its workflow default or a profile with the same name.
        </p>
      ) : null}
      <ul className="divide-y divide-border-subtle">
        {(matches.length ? matches : names).map((role) => {
          const path = ["assignments", role];
          const own = at(local, [role]);
          const current = assignments[role];
          const target = typeof own === "string" ? own : current?.agent_profile;
          if (!target) return null;
          const origin =
            typeof own === "string"
              ? shared
                ? "shared"
                : personal
                  ? "person"
                  : "project"
              : current?.source;
          const problem = current?.agent_profile === target ? current?.problem : null;
          const missing = !profiles.some((profile) => profile.name === target);
          return (
            <li key={role} data-setting-path={JSON.stringify(path)} className="min-w-0 py-3">
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <div className="min-w-0 flex-1 basis-28">
                  <div className="font-medium text-ink-primary">{role}</div>
                  {origin && <p className="text-caption text-ink-muted">{sources[origin]}</p>}
                </div>
                {canEdit ? (
                  <div className="flex min-w-0 flex-[2_1_16rem] flex-wrap items-center gap-1">
                    <select
                      aria-label={`Agent profile for ${role}`}
                      aria-invalid={Boolean(problem) || missing}
                      className={`${inputStyle} flex-1 basis-40`}
                      value={target}
                      disabled={!profiles.length}
                      onChange={(event) => change({ op: "set", path, value: event.target.value })}
                    >
                      {missing && (
                        <option disabled value={target}>
                          {target} · Unavailable
                        </option>
                      )}
                      <Profiles profiles={profiles} />
                    </select>
                    {typeof own === "string" && (
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label={`Reset ${role}`}
                        onClick={() => change({ op: "unset", path })}
                      >
                        Reset
                      </Button>
                    )}
                  </div>
                ) : (
                  <span className="font-medium text-ink-primary">{target}</span>
                )}
              </div>
              {problem && <p className="mt-1 text-caption text-tone-danger-fg">{problem}</p>}
            </li>
          );
        })}
      </ul>
      {canEdit && adding && (
        <AddAssignment
          profiles={profiles}
          roles={names}
          change={change}
          close={() => setAdding(false)}
        />
      )}
    </div>
  );
}
