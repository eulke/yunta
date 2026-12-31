import { useId, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import type { ConfigCatalog, KnownCli } from "../../protocol/generated";
import { ExtraValues, inputStyle, SettingValue } from "./SettingsValues";
import { at, type Change, record, useFieldValidation } from "./useSettingsForm";

export const cliOptions = Object.keys({
  claude: true,
  codex: true,
  antigravity: true,
} satisfies Record<KnownCli, boolean>);

export function CommandInput({
  value,
  onChange,
}: {
  value: string;
  onChange: (v: string) => void;
}) {
  const id = useId();
  const invalid = !value.trim();
  return (
    <div className="min-w-0 space-y-1 py-2">
      <label htmlFor={id}>Command</label>
      <textarea
        className={`${inputStyle} resize-y font-mono`}
        id={id}
        rows={Math.min(12, Math.max(3, value.split("\n").length))}
        placeholder="Enter a command"
        value={value}
        autoCapitalize="off"
        spellCheck={false}
        required
        aria-describedby={`${id}-hint`}
        aria-invalid={invalid}
        onChange={(e) => onChange(e.currentTarget.value)}
      />
      <p
        className={invalid ? "text-caption text-tone-danger-fg" : "text-caption text-ink-muted"}
        id={`${id}-hint`}
      >
        {invalid
          ? "Enter a command before saving."
          : "Line breaks are preserved. Saving does not run the command."}
      </p>
    </div>
  );
}

export function AcpInput({
  value,
  onChange,
}: {
  value: string[];
  onChange: (next: string[]) => void;
}) {
  const [program = "", ...args] = value;
  const help = useId();
  const flag = program.match(/\s(-{1,2}\w\S*)/u)?.[1];
  return (
    <div className="space-y-2">
      <label className="block space-y-1">
        <span>ACP executable</span>
        <input
          className={inputStyle}
          value={program}
          aria-describedby={help}
          placeholder="Path to executable"
          autoComplete="off"
          onChange={(e) => onChange([e.currentTarget.value, ...args])}
        />
      </label>
      <label className="block space-y-1">
        <span>Arguments · one per line</span>
        <textarea
          spellCheck={false}
          className={`${inputStyle} font-mono`}
          value={args.join("\n")}
          rows={2}
          placeholder="Optional"
          onChange={(e) =>
            onChange([program, ...(e.currentTarget.value ? e.currentTarget.value.split("\n") : [])])
          }
        />
      </label>
      <p
        id={help}
        role={flag ? "alert" : undefined}
        className={flag ? "text-caption text-tone-warning-fg" : "text-caption text-ink-muted"}
      >
        {flag
          ? `“${flag}” looks like a flag. Move it to Arguments unless it belongs to the file name.`
          : "A path with spaces is one executable. Put flags and their values on separate lines."}
      </p>
    </div>
  );
}

export function ProviderFields({
  path,
  values,
  personal,
  change,
}: {
  path: string[];
  values: unknown;
  personal: boolean;
  change: Change;
}) {
  const data = record(at(values, path));
  const gateway = record(data.gateway);
  const [switchTo, setSwitch] = useState("");
  const [args, setArgs] = useState<string[]>([]);
  const switchLaunch = (kind: string) => {
    if (data.cli && kind !== "acp") {
      change({ op: "set", path: [...path, "cli"], value: kind });
    } else {
      setArgs([]);
      setSwitch(kind);
    }
  };
  const apply = () => {
    const acp = switchTo === "acp";
    change(
      { op: "unset", path: [...path, acp ? "cli" : "acp"] },
      { op: "set", path: [...path, acp ? "acp" : "cli"], value: acp ? args : switchTo },
    );
    setSwitch("");
  };
  const others = Object.fromEntries(
    Object.entries(data).filter(
      ([key]) => !["cli", "acp", "command", "hosts", "loads"].includes(key),
    ),
  );
  if (personal && Object.keys(gateway).length) {
    const rest = { ...gateway };
    delete rest.access;
    others.gateway = rest;
  }
  return (
    <>
      <label className="block space-y-1 py-3">
        <span>Launch with</span>
        <select
          className={inputStyle}
          value={String(data.cli ?? "acp")}
          onChange={(e) => switchLaunch(e.currentTarget.value)}
        >
          {cliOptions.map((c) => (
            <option key={c} value={c}>
              {c}
            </option>
          ))}
          <option value="acp">Custom ACP executable</option>
        </select>
      </label>
      {switchTo ? (
        <ModalDialog
          open
          onOpenChange={(open) => {
            if (!open) setSwitch("");
          }}
          title="Change launch method?"
          description="This replaces the existing CLI or ACP command in the draft. A launch command override still takes precedence."
          footer={
            <>
              <Button variant="ghost" onClick={() => setSwitch("")}>
                Cancel
              </Button>
              <Button
                variant="primary"
                disabled={switchTo === "acp" && !args[0]?.trim()}
                onClick={apply}
              >
                Change launch method
              </Button>
            </>
          }
        >
          {switchTo === "acp" ? (
            <AcpInput value={args} onChange={setArgs} />
          ) : (
            <p>Use {switchTo} instead of the current ACP command.</p>
          )}
        </ModalDialog>
      ) : null}
      {!data.cli ? (
        <SettingValue
          field={{
            path: [...path, "acp"],
            label: "ACP executable and arguments",
            kind: "list",
            required: true,
            description: "Put the executable first, then add each argument separately.",
          }}
          values={values}
          change={change}
        />
      ) : null}
      <SettingValue
        field={{
          path: [...path, "command"],
          label: "Launch command override",
          kind: "list",
          description:
            "Overrides the selected launch command. Add the executable first, then one argument per item.",
        }}
        values={values}
        change={change}
      />
      <SettingValue
        field={{ path: [...path, "hosts"], label: "Allowed hosts", kind: "list" }}
        values={values}
        change={change}
      />
      {personal ? (
        <SettingValue
          field={{
            path: [...path, "loads"],
            label: "Load settings from",
            placeholder: "Use the session setting",
            resetLabel: "Use the session setting",
            kind: "select",
            options: ["run", "person"],
          }}
          values={values}
          change={change}
        />
      ) : null}
      {personal && Object.keys(gateway).length ? (
        <SettingValue
          field={{
            path: [...path, "gateway", "access"],
            label: "Gateway access",
            rules: { inherited: "public" },
            kind: "select",
            options: ["public", "private"],
            description: "Defaults to public. Private access permits private gateway addresses.",
          }}
          values={values}
          change={change}
        />
      ) : null}
      <ExtraValues values={others} path={path} change={change} />
    </>
  );
}

export function CommandFields({
  path,
  values,
  catalog,
  change,
}: {
  path: string[];
  values: unknown;
  catalog: ConfigCatalog | null | undefined;
  change: Change;
}) {
  const spec = at(values, path);
  const data = record(spec);
  const short = typeof spec === "string";
  const commandPath = short ? path : [...path, "cmd"];
  const { input, reject } = useFieldValidation(commandPath);
  const env = String(data.environment ?? "");
  const environments = catalog?.environments;
  const id = useId();
  const unresolved = env && environments && !environments.includes(env);
  return (
    <>
      <div data-setting-path={JSON.stringify(commandPath)}>
        <CommandInput
          value={typeof input?.raw === "string" ? input.raw : short ? spec : String(data.cmd ?? "")}
          onChange={(value) => {
            if (!value.trim()) {
              reject({
                label: `command · ${path[1]}`,
                raw: value,
                message: "Enter a command before saving.",
              });
            } else change({ op: "set", path: commandPath, value });
          }}
        />
      </div>
      {short ? (
        <div className="py-2">
          <Button
            size="sm"
            disabled={Boolean(input)}
            onClick={() => change({ op: "set", path, value: { cmd: spec } })}
          >
            Add command options
          </Button>
        </div>
      ) : (
        <>
          <div className="space-y-1 py-3">
            <label htmlFor={id}>Environment</label>
            {environments ? (
              <select
                id={id}
                className={inputStyle}
                value={env}
                aria-describedby={`${id}-hint`}
                onChange={(e) =>
                  change(
                    e.currentTarget.value
                      ? { op: "set", path: [...path, "environment"], value: e.currentTarget.value }
                      : { op: "unset", path: [...path, "environment"] },
                  )
                }
              >
                <option value="">Default</option>
                {unresolved ? (
                  <option disabled value={env}>
                    {env} · unresolved
                  </option>
                ) : null}
                {environments.map((e) => (
                  <option key={e} value={e}>
                    {e}
                  </option>
                ))}
              </select>
            ) : (
              <input
                id={id}
                className={inputStyle}
                value={env}
                aria-describedby={`${id}-hint`}
                onChange={(e) =>
                  change(
                    e.currentTarget.value
                      ? { op: "set", path: [...path, "environment"], value: e.currentTarget.value }
                      : { op: "unset", path: [...path, "environment"] },
                  )
                }
              />
            )}
            <p
              className={
                unresolved ? "text-caption text-tone-warning-fg" : "text-caption text-ink-muted"
              }
              id={`${id}-hint`}
            >
              {unresolved
                ? "Choose a configured environment before running."
                : environments?.length === 0
                  ? "No named environments are configured."
                  : environments
                    ? "Choose an environment from this draft."
                    : "Environment suggestions are unavailable."}
            </p>
          </div>
          <SettingValue
            field={{ path: [...path, "network"], label: "Network hosts", kind: "list" }}
            values={values}
            change={change}
          />
          <SettingValue
            field={{
              path: [...path, "secrets"],
              label: "Secret names",
              kind: "list",
              hints: catalog?.secrets,
              description: "Use existing names like TEST_KEY. Never paste a secret value.",
            }}
            values={values}
            change={change}
          />
          <SettingValue
            field={{
              path: [...path, "report"],
              label: "Test report",
              kind: "select",
              options: ["none", "junit_xml"],
              rules: { inherited: "none" },
            }}
            values={values}
            change={change}
          />
          <SettingValue
            field={{
              path: [...path, "repeatable"],
              label: "Repeatable",
              kind: "toggle",
              rules: { inherited: "false" },
            }}
            values={values}
            change={change}
          />
          <SettingValue
            field={{
              path: [...path, "flake_sensitive"],
              label: "Sensitive to flaky results",
              kind: "toggle",
              rules: { inherited: "false" },
            }}
            values={values}
            change={change}
          />
        </>
      )}
    </>
  );
}
