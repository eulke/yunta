import { ChevronRight, Cpu, Plus, Terminal, Trash2 } from "lucide-react";
import { useId, useRef, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { counted } from "../../lib/words";
import type { Config, ConfigCatalog } from "../../protocol/generated";
import {
  AcpInput,
  CommandFields,
  CommandInput,
  cliOptions,
  ProviderFields,
} from "./ExecutionFields";
import { inputStyle } from "./SettingsValues";
import { at, type Change, record } from "./useSettingsForm";

export const groups = {
  providers: {
    title: "Providers",
    label: "provider",
    icon: Cpu,
    intro:
      "Set how Yunta launches a provider. You can use a built-in CLI without creating a custom profile.",
  },
  commands: {
    title: "Commands",
    label: "command",
    icon: Terminal,
    intro: "Define named commands that workflows can run. Saving a command never executes it.",
  },
};
export type Group = keyof typeof groups;

function commandPreview(program: string) {
  const lines = program.trim().split("\n");
  return lines.length > 1 ? `${lines[0]} · ${counted(lines.length, "line", "lines")}` : program;
}

function AddEntry({
  group,
  entries,
  onAdd,
  onCloseAutoFocus,
  close,
}: {
  group: Group;
  entries: Record<string, unknown>;
  onAdd: (name: string, value: unknown) => void;
  onCloseAutoFocus: (event: Event) => void;
  close: () => void;
}) {
  const [name, setName] = useState("");
  const [choice, setChoice] = useState("");
  const [text, setText] = useState("");
  const [args, setArgs] = useState<string[]>([]);
  const id = useId();
  const key = name.trim();
  const problem = Object.hasOwn(entries, key)
    ? "This name already exists in this scope."
    : key && !/^[a-z][a-z0-9-]{0,47}$/.test(key)
      ? "Start with a lowercase letter. Use up to 48 lowercase letters, numbers or hyphens."
      : "";
  const acp = group === "providers" && choice === "acp";
  const disabled =
    !key ||
    Boolean(problem) ||
    (group === "commands" ? !text.trim() : !choice) ||
    (acp && !args[0]?.trim());
  const add = () => {
    if (disabled) return;
    const value = group === "commands" ? { cmd: text } : acp ? { acp: args } : { cli: choice };
    onAdd(key, value);
  };
  return (
    <ModalDialog
      open
      onCloseAutoFocus={onCloseAutoFocus}
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title={`Add ${groups[group].label}`}
      description="This creates an entry in your draft. Save the configuration to use it."
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button disabled={disabled} variant="primary" onClick={add}>
            Add to draft
          </Button>
        </>
      }
    >
      <div className="space-y-3 text-label text-ink-body">
        <div className="space-y-1">
          <label htmlFor={id}>Name</label>
          <input
            id={id}
            className={inputStyle}
            value={name}
            aria-invalid={Boolean(problem)}
            aria-describedby={`${id}-help`}
            autoCapitalize="off"
            spellCheck={false}
            onChange={(e) => setName(e.currentTarget.value)}
          />
          <p
            id={`${id}-help`}
            role={problem ? "alert" : undefined}
            className={problem ? "text-caption text-tone-danger-fg" : "text-caption text-ink-muted"}
          >
            {problem || "Use a short name, such as check-build."}
          </p>
        </div>
        {group === "commands" ? (
          <CommandInput value={text} onChange={setText} />
        ) : (
          <>
            <label className="block space-y-1">
              <span>Launch with</span>
              <select
                className={inputStyle}
                value={choice}
                onChange={(e) => setChoice(e.currentTarget.value)}
              >
                <option value="" disabled>
                  Choose how to launch
                </option>
                {cliOptions.map((p) => (
                  <option key={p} value={p}>
                    {p}
                  </option>
                ))}
                <option value="acp">Custom ACP executable</option>
              </select>
            </label>
            {acp ? <AcpInput value={args} onChange={setArgs} /> : null}
          </>
        )}
      </div>
    </ModalDialog>
  );
}

export function ExecutionSettings({
  group,
  values,
  effective,
  catalog,
  query = "",
  onCreate,
  personal,
  change,
  canEdit,
}: {
  group: Group;
  values: unknown;
  effective: Config | null;
  catalog?: ConfigCatalog | null | undefined;
  query?: string | undefined;
  onCreate?: (() => void) | undefined;
  personal: boolean;
  change: Change;
  canEdit: boolean;
}) {
  const [adding, setAdding] = useState(false);
  const createdRow = useRef<HTMLButtonElement>(null);
  const focusNewRow = useRef(false);
  const [expanded, expand] = useState<string | null>(null);
  const items = record(at(values, [group]));
  const { title, label, icon: Icon, intro } = groups[group];
  const resolved = catalog
    ? {
        providers: catalog.providers.filter((p) => !cliOptions.includes(p.id)).map((p) => p.id),
        commands: catalog.commands,
      }[group]
    : Object.keys(effective?.[group] ?? {});
  const saved = resolved.filter((name) => !Object.hasOwn(items, name));
  const entries = Object.entries(items);
  const term = query.trim().toLowerCase();
  const matches = term ? entries.filter(([name]) => name.toLowerCase().includes(term)) : [];
  const visible = matches.length ? matches : entries;
  const active =
    term && !matches.some(([name]) => name === expanded)
      ? (matches.find(([name]) => name === term)?.[0] ?? visible[0]?.[0])
      : expanded;
  return (
    <div className="min-w-0 space-y-3 text-label">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3
          tabIndex={-1}
          data-group-title={group}
          className="text-body font-semibold text-ink-primary"
        >
          {title}
        </h3>
        {canEdit ? (
          <Button size="sm" onClick={() => setAdding(true)}>
            <Plus className="size-3.5" />
            Add {label}
          </Button>
        ) : null}
      </div>
      <p className="text-ink-muted">{intro}</p>
      {group === "providers" && !personal ? (
        <p className="text-caption text-ink-muted">
          Only trusted settings can define gateways and what a provider loads. Use Person for those
          settings.
        </p>
      ) : null}
      {adding && canEdit ? (
        <AddEntry
          group={group}
          entries={items}
          close={() => setAdding(false)}
          onCloseAutoFocus={(event) => {
            if (!focusNewRow.current) return;
            focusNewRow.current = false;
            const row = createdRow.current;
            if (!row) return;
            event.preventDefault();
            row.focus({ preventScroll: true });
            row.scrollIntoView?.({ block: "center" });
          }}
          onAdd={(name, value) => {
            focusNewRow.current = true;
            onCreate?.();
            change({ op: "set", path: [group, name], value });
            expand(name);
            setAdding(false);
          }}
        />
      ) : null}
      {visible.map(([name, spec]) => {
        const path = [group, name];
        const data = record(spec);
        const summary =
          group === "commands"
            ? commandPreview(typeof spec === "string" ? spec : String(data.cmd ?? ""))
            : String(data.cli ?? "ACP");
        return (
          <div key={name} className="min-w-0 rounded-lg border border-border-subtle">
            <button
              ref={expanded === name ? createdRow : undefined}
              type="button"
              aria-expanded={active === name}
              className="flex w-full min-w-0 items-center gap-2 rounded-lg p-3 text-left hover:bg-ctrl-highlight"
              onClick={() => expand(active === name ? "" : name)}
            >
              <Icon className="size-4 shrink-0 text-ink-muted" />
              <span className="min-w-0 grow">
                <strong className="block text-ink-primary">{name}</strong>
                <span className="block truncate text-caption text-ink-muted">{summary}</span>
              </span>
              <ChevronRight
                className={`size-4 shrink-0 text-ink-muted ${active === name ? "rotate-90" : ""}`}
              />
            </button>
            {active === name ? (
              <fieldset
                disabled={!canEdit}
                className="min-w-0 divide-y divide-border-subtle border-t border-border-subtle px-3"
              >
                {group === "providers" ? (
                  <ProviderFields path={path} values={values} change={change} personal={personal} />
                ) : (
                  <CommandFields values={values} path={path} change={change} catalog={catalog} />
                )}
                {canEdit ? (
                  <div className="py-2">
                    <Button size="sm" variant="ghost" onClick={() => change({ op: "unset", path })}>
                      <Trash2 className="size-3.5" />
                      Remove {name} from draft
                    </Button>
                  </div>
                ) : null}
              </fieldset>
            ) : null}
          </div>
        );
      })}
      {Object.keys(items).length === 0 ? (
        <p className="rounded-lg border border-dashed border-border-subtle p-4 text-ink-muted">
          No {group} defined in this scope.
        </p>
      ) : null}
      {saved.length ? (
        <div className="space-y-1 border-t border-border-subtle pt-2 text-caption text-ink-muted">
          <p className="font-medium">
            {catalog ? "Inherited from other layers" : "Also in the saved configuration"}
          </p>
          {saved.map((name) => (
            <p key={name} className="[overflow-wrap:anywhere]">
              {name}
            </p>
          ))}
        </div>
      ) : null}
    </div>
  );
}
