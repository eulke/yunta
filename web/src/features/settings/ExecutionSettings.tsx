import { Bot, ChevronRight, Cpu, Plus, Terminal, Trash2 } from "lucide-react";
import { useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import type { CommandReportFormat, Config, KnownCli, LoadsPolicy } from "../../protocol/generated";
import { useProviderModels } from "../../protocol/queries";
import { ExtraValues, inputStyle, SettingValue } from "./SettingsValues";
import { at, type Change, record } from "./useSettingsForm";

export const groups = {
  runners: {
    title: "Runners",
    label: "runner",
    icon: Bot,
    intro:
      "Pair a provider and a model, then choose a fallback order. Workflows refer to runners by name.",
  },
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
const cliOptions = Object.keys({ claude: true, codex: true, antigravity: true } satisfies Record<
  KnownCli,
  boolean
>);
const loadOptions = Object.keys({ run: true, person: true } satisfies Record<LoadsPolicy, boolean>);
const reportOptions = Object.keys({ none: true, junit_xml: true } satisfies Record<
  CommandReportFormat,
  boolean
>);

function AddEntry({
  group,
  providers,
  entries,
  onAdd,
  close,
}: {
  group: Group;
  providers: string[];
  entries: Record<string, unknown>;
  onAdd: (name: string, value: unknown) => void;
  close: () => void;
}) {
  const [name, setName] = useState("");
  const [choice, setChoice] = useState("");
  const [text, setText] = useState("");
  const key = name.trim();
  const duplicate = Object.hasOwn(entries, key);
  const requiresText = group === "commands" || choice === "acp";
  const disabled =
    !key || duplicate || (group !== "commands" && !choice) || (requiresText && !text.trim());
  const add = () => {
    if (disabled) return;
    const value =
      group === "runners"
        ? { provider: choice, ...(text.trim() ? { model: text.trim() } : {}) }
        : group === "commands"
          ? { cmd: text }
          : choice === "acp"
            ? { acp: [text.trim()] }
            : { cli: choice };
    onAdd(key, value);
  };
  return (
    <ModalDialog
      open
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
        <label className="block space-y-1">
          <span>Name</span>
          <input
            className={inputStyle}
            value={name}
            onChange={(e) => setName(e.currentTarget.value)}
          />
        </label>
        {duplicate ? (
          <p role="alert" className="text-tone-danger-fg">
            This name already exists in this scope.
          </p>
        ) : null}
        {group !== "commands" ? (
          <label className="block space-y-1">
            <span>{group === "runners" ? "Provider" : "Launch with"}</span>
            <select
              className={inputStyle}
              value={choice}
              onChange={(e) => setChoice(e.currentTarget.value)}
            >
              <option value="" disabled>
                Select a provider
              </option>
              {(group === "runners" ? providers : cliOptions).map((p) => (
                <option key={p} value={p}>
                  {p}
                </option>
              ))}
              {group === "providers" ? <option value="acp">Custom ACP executable</option> : null}
            </select>
          </label>
        ) : null}
        {requiresText || group === "runners" ? (
          <label className="block space-y-1">
            <span>
              {group === "commands"
                ? "Command"
                : group === "runners"
                  ? "Model (optional)"
                  : "ACP executable"}
            </span>
            <input
              className={inputStyle}
              value={text}
              onChange={(e) => setText(e.currentTarget.value)}
              placeholder={group === "runners" ? "Automatic" : ""}
            />
          </label>
        ) : null}
      </div>
    </ModalDialog>
  );
}

export function ExecutionSettings({
  group,
  values,
  effective,
  personal,
  change,
  canEdit,
}: {
  group: Group;
  values: unknown;
  effective: Config | null;
  personal: boolean;
  change: Change;
  canEdit: boolean;
}) {
  const [adding, setAdding] = useState(false);
  const [expanded, expand] = useState<string | null>(null);
  const items = record(at(values, [group]));
  const providers = Array.from(
    new Set([
      ...Object.keys(record(at(values, ["providers"]))),
      ...Object.keys(effective?.providers ?? {}),
      ...cliOptions,
    ]),
  );
  const runners = Array.from(
    new Set([
      ...Object.keys(record(at(values, ["runners"]))),
      ...Object.keys(effective?.runners ?? {}),
    ]),
  );
  const { title, label, icon: Icon, intro } = groups[group];
  const catalogs = useProviderModels(false);
  const saved = Object.keys(effective?.[group] ?? {}).filter((name) => !Object.hasOwn(items, name));
  return (
    <div className="min-w-0 space-y-3 text-label">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-body font-semibold text-ink-primary">{title}</h3>
        {canEdit ? (
          <Button size="sm" onClick={() => setAdding(true)}>
            <Plus className="size-3.5" />
            Add {label}
          </Button>
        ) : null}
      </div>
      <p className="text-ink-muted">{intro}</p>
      {group === "runners" && canEdit ? (
        <div className="flex flex-wrap items-center gap-2 text-caption">
          <Button
            size="sm"
            variant="ghost"
            disabled={catalogs.isFetching}
            onClick={() => void catalogs.refetch()}
          >
            {catalogs.isFetching ? "Looking up models…" : "Discover models"}
          </Button>
          <span className="text-ink-muted">
            {catalogs.isError
              ? "Discovery failed. Enter a model ID manually."
              : catalogs.data
                ? "Suggestions appear in the model field."
                : "Ask the daemon for model suggestions."}
          </span>
        </div>
      ) : null}
      {group === "providers" && !personal ? (
        <p className="text-caption text-ink-muted">
          Only trusted settings can define gateways and what a provider loads. Use Personal for
          those settings.
        </p>
      ) : null}
      {adding && canEdit ? (
        <AddEntry
          group={group}
          entries={items}
          providers={providers}
          close={() => setAdding(false)}
          onAdd={(name, value) => {
            change({ op: "set", path: [group, name], value });
            expand(name);
            setAdding(false);
          }}
        />
      ) : null}
      {Object.entries(items).map(([name, spec]) => {
        const path = [group, name];
        const data = record(spec);
        const provider = String(data.provider ?? "");
        const catalog = catalogs.data?.find((c) => c.provider === provider);
        const summary =
          group === "runners"
            ? `${provider} · ${data.model ?? "Automatic"}`
            : group === "commands"
              ? String(typeof spec === "string" ? spec : data.cmd)
              : String(data.cli ?? "ACP");
        const control = (
          key: string,
          label: string,
          options: Partial<Parameters<typeof SettingValue>[0]["field"]> = {},
        ) => (
          <SettingValue
            field={{ path: [...path, key], label, ...options }}
            values={values}
            change={change}
          />
        );
        return (
          <div key={name} className="min-w-0 rounded-lg border border-border-subtle">
            <button
              type="button"
              aria-expanded={expanded === name}
              className="flex w-full min-w-0 items-center gap-2 rounded-lg p-3 text-left hover:bg-ctrl-highlight"
              onClick={() => expand(expanded === name ? null : name)}
            >
              <Icon className="size-4 shrink-0 text-ink-muted" />
              <span className="min-w-0 grow">
                <strong className="block text-ink-primary">{name}</strong>
                <span className="block truncate text-caption text-ink-muted">{summary}</span>
              </span>
              <ChevronRight
                className={`size-4 shrink-0 text-ink-muted ${expanded === name ? "rotate-90" : ""}`}
              />
            </button>
            {expanded === name ? (
              <fieldset
                disabled={!canEdit}
                className="min-w-0 divide-y divide-border-subtle border-t border-border-subtle px-3"
              >
                {group === "runners" ? (
                  <>
                    {control("provider", "Provider", {
                      kind: "select",
                      options: providers,
                      required: true,
                    })}
                    {control("model", "Model", {
                      placeholder: "Automatic",
                      hints: catalog?.models,
                      description: catalog?.note ?? "Leave blank to use the provider default.",
                    })}
                    {control("effort", "Reasoning effort", {
                      hints: ["adaptive", "low", "medium", "high", "xhigh", "max", "ultra"],
                      description: "The provider checks which levels it supports.",
                    })}
                    {control("fallback", "Fallback runners", {
                      kind: "list",
                      hints: runners.filter((other) => other !== name),
                      description:
                        "Try these runners in order if the primary runner cannot continue.",
                    })}
                  </>
                ) : group === "providers" ? (
                  <>
                    {data.cli
                      ? control("cli", "CLI", {
                          kind: "select",
                          options: cliOptions,
                          required: true,
                        })
                      : control("acp", "ACP executable and arguments", {
                          kind: "list",
                          required: true,
                        })}
                    {control("command", "Launch command override", {
                      kind: "list",
                      description: "One item per argument, starting with the executable.",
                    })}
                    {control("hosts", "Allowed hosts", { kind: "list" })}
                    {personal
                      ? control("loads", "Load settings from", {
                          kind: "select",
                          options: loadOptions,
                        })
                      : null}
                    <ExtraValues
                      values={Object.fromEntries(
                        Object.entries(data).filter(
                          ([key]) => !["cli", "acp", "command", "hosts", "loads"].includes(key),
                        ),
                      )}
                      path={path}
                      change={change}
                    />
                  </>
                ) : typeof spec === "string" ? (
                  <>
                    {control("cmd", "Command", { path, required: true })}
                    <div className="py-2">
                      <Button
                        size="sm"
                        onClick={() => change({ op: "set", path, value: { cmd: spec } })}
                      >
                        Add command options
                      </Button>
                    </div>
                  </>
                ) : (
                  <>
                    {control("cmd", "Command", { required: true })}
                    {control("environment", "Environment")}
                    {control("network", "Network hosts", { kind: "list" })}
                    {control("secrets", "Secret names", {
                      kind: "list",
                      description: "Reference existing names. Keep secret values out of commands.",
                    })}
                    {control("report", "Test report", { kind: "select", options: reportOptions })}
                    {control("repeatable", "Repeatable", { kind: "toggle" })}
                    {control("flake_sensitive", "Sensitive to flaky results", { kind: "toggle" })}
                  </>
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
          <p className="font-medium">Also in the saved configuration</p>
          {saved.map((name) => (
            <p key={name}>
              {name}
              {group === "runners"
                ? ` · ${effective?.runners?.[name]?.provider} · ${effective?.runners?.[name]?.model ?? "Automatic"}`
                : ""}
            </p>
          ))}
        </div>
      ) : null}
    </div>
  );
}
