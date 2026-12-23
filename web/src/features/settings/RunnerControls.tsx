import { ArrowDown, ArrowUp, RotateCcw, X } from "lucide-react";
import { useId, useRef, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import type {
  ConfigCatalog,
  ConfigEdit,
  ProviderModelCatalogView,
  ProviderStatusView,
} from "../../protocol/generated";
import { inputStyle, SettingValue } from "./SettingsValues";
import { at, type Change, record } from "./useSettingsForm";

export type RunnerOptions = {
  catalog: ConfigCatalog | null | undefined;
  providers: string[];
  models: ProviderModelCatalogView[] | undefined;
  status: ProviderStatusView[] | undefined;
};

export function ProviderSelect({
  options,
  value,
  choose,
}: {
  options: RunnerOptions;
  value: string;
  choose: (v: string) => void;
}) {
  return (
    <label className="block min-w-0 space-y-1">
      <span>Provider</span>
      <select className={inputStyle} value={value} onChange={(e) => choose(e.currentTarget.value)}>
        <option value="" disabled>
          Select a provider
        </option>
        {value && !options.providers.includes(value) ? (
          <option value={value}>{value} · unresolved</option>
        ) : null}
        {options.providers.map((id) => {
          const state = options.status?.find((row) => row.id === id);
          return (
            <option key={id} value={id}>
              {id}
              {state ? (state.available ? " · detected" : " · unavailable") : ""}
            </option>
          );
        })}
      </select>
    </label>
  );
}

export function ModelInput({
  options,
  provider,
  value,
  choose,
  adding = false,
}: {
  options: RunnerOptions;
  provider: string;
  value: string;
  choose: (v: string) => void;
  adding?: boolean;
}) {
  const id = useId();
  const models = options.models?.find((row) => row.provider === provider);
  const hints = models?.models ?? [];
  return (
    <div className="min-w-0 space-y-1">
      <label htmlFor={id}>{adding ? "Model (optional)" : "Model"}</label>
      <input
        id={id}
        autoComplete="off"
        spellCheck={false}
        className={inputStyle}
        list={hints.length ? `${id}-models` : undefined}
        value={value}
        placeholder="Automatic"
        aria-describedby={`${id}-hint`}
        onChange={(e) => choose(e.currentTarget.value)}
      />
      {hints.length ? (
        <datalist id={`${id}-models`}>
          {hints.map((model) => (
            <option key={model} value={model} />
          ))}
        </datalist>
      ) : null}
      <p className="text-caption text-ink-muted" id={`${id}-hint`}>
        {models?.note ||
          (hints.length
            ? "Pick a suggestion or enter a model ID."
            : "Leave blank for the provider default or enter a model ID.")}
        {models?.default_model ? ` Default: ${models.default_model}.` : ""}
      </p>
      {value ? (
        <Button
          size="sm"
          variant="ghost"
          aria-label="Use automatic model"
          onClick={() => choose("")}
        >
          <RotateCcw className="size-3.5" />
          Use automatic
        </Button>
      ) : null}
    </div>
  );
}

function Fallbacks({
  options,
  name,
  selected,
  onChange,
}: {
  options: RunnerOptions;
  name: string;
  selected: string[];
  onChange: (names: string[]) => void;
}) {
  const [filter, setFilter] = useState("");
  const picker = useRef<HTMLSelectElement>(null);
  const known = new Map(
    options.catalog?.runners.map((r) => [r.name, `${r.provider} · ${r.model ?? "Automatic"}`]),
  );
  for (const provider of options.providers)
    if (!known.has(provider)) known.set(provider, "Provider default");
  const available = Array.from(known).filter(([id]) => id !== name && !selected.includes(id));
  const matches = available.filter(([id, detail]) =>
    `${id} ${detail}`.toLowerCase().includes(filter.trim().toLowerCase()),
  );
  const swap = (index: number, step: number) => {
    const result = selected.slice();
    const other = index + step,
      value = selected[index],
      peer = selected[other];
    if (value === undefined || peer === undefined) return;
    result[index] = peer;
    result[other] = value;
    onChange(result);
  };
  const add = (id: string) => {
    if (id) {
      onChange([...selected, id]);
      setFilter("");
    }
  };
  return (
    <fieldset className="min-w-0 space-y-2 py-3">
      <legend className="pt-3 font-medium">Fallback runners</legend>
      <p className="text-caption text-ink-muted">
        Yunta tries these alternatives in order when the primary runner cannot continue.
      </p>
      <ol className="space-y-1.5">
        {selected.map((id, index) => {
          const issue =
            id === name
              ? "This is the primary runner."
              : selected.indexOf(id) !== index
                ? "This alternative is already in the list."
                : options.catalog && !known.has(id)
                  ? "Unresolved in this draft. Check the name before running."
                  : null;
          return (
            <li
              key={selected.indexOf(id) === index ? id : `${id}-duplicate-${index}`}
              className="flex min-w-0 items-center gap-1 rounded-md border border-border-subtle p-1.5"
            >
              <span className="px-1 text-caption tabular-nums text-ink-muted">{index + 1}</span>
              <div className="min-w-0 grow [overflow-wrap:anywhere]">
                <span className="font-medium">{id}</span>
                {issue ? (
                  <p className="text-caption text-tone-warning-fg">{issue}</p>
                ) : (
                  <p className="text-caption text-ink-muted">{known.get(id)}</p>
                )}
              </div>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Move ${id} up`}
                className="min-w-11 sm:min-w-0"
                aria-disabled={index === 0}
                onClick={() => swap(index, -1)}
              >
                <ArrowUp className="size-4" />
              </Button>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Move ${id} down`}
                className="min-w-11 sm:min-w-0"
                aria-disabled={index === selected.length - 1}
                onClick={() => swap(index, 1)}
              >
                <ArrowDown className="size-4" />
              </Button>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Remove ${id}`}
                className="min-w-11 sm:min-w-0"
                onClick={() => {
                  setFilter("");
                  onChange(selected.toSpliced(index, 1));
                  requestAnimationFrame(() => picker.current?.focus());
                }}
              >
                <X className="size-4" />
              </Button>
            </li>
          );
        })}
      </ol>
      {available.length > 8 || filter ? (
        <input
          className={inputStyle}
          type="search"
          aria-label="Filter fallbacks"
          placeholder="Filter by name, provider or model"
          value={filter}
          onChange={(e) => setFilter(e.currentTarget.value)}
        />
      ) : null}
      {filter && !matches.length ? (
        <div role="status" className="flex flex-wrap items-center gap-2 text-caption">
          No matching alternatives.
          <Button
            size="sm"
            onClick={() => {
              setFilter("");
              requestAnimationFrame(() => picker.current?.focus());
            }}
          >
            Clear filter
          </Button>
        </div>
      ) : null}
      <select
        ref={picker}
        aria-label="Add fallback"
        className={inputStyle}
        value=""
        disabled={matches.length === 0}
        onChange={(e) => add(e.currentTarget.value)}
      >
        <option value="" disabled>
          {available.length ? "Add fallback…" : "No other runners or providers"}
        </option>
        {matches.map(([id, detail]) => (
          <option key={id} value={id}>
            {id} · {detail}
          </option>
        ))}
      </select>
    </fieldset>
  );
}

export function RunnerControls({
  options,
  name,
  values,
  change,
}: {
  options: RunnerOptions;
  name: string;
  values: unknown;
  change: Change;
}) {
  const path = ["runners", name];
  const data = record(at(values, path));
  const provider = String(data.provider ?? "");
  const model = String(data.model ?? "");
  const effort = String(data.effort ?? "");
  const [next, setNext] = useState("");
  const choices = options.catalog?.providers.find((p) => p.id === provider);
  const nextProvider = options.catalog?.providers.find((p) => p.id === next);
  const resetEffort = Boolean(
    effort &&
      (!nextProvider ||
        (nextProvider.cli && !nextProvider.efforts.includes(effort.trim().toLowerCase()))),
  );
  const set = (key: string, value: unknown): ConfigEdit => ({
    op: "set",
    path: [...path, key],
    value,
  });
  const unset = (key: string): ConfigEdit => ({ op: "unset", path: [...path, key] });
  const accept = (keep: boolean) => {
    const edits = [set("provider", next)];
    if (resetEffort) edits.push(unset("effort"));
    if (!keep && model) edits.push(unset("model"));
    change(...edits);
    setNext("");
  };
  return (
    <>
      <div className="grid min-w-0 gap-3 py-3 md:grid-cols-2">
        <ProviderSelect
          options={options}
          value={provider}
          choose={(id) => {
            if (model || effort) setNext(id);
            else change(set("provider", id));
          }}
        />
        <ModelInput
          options={options}
          provider={provider}
          value={model}
          choose={(id) => change(id ? set("model", id) : unset("model"))}
        />
      </div>
      {next ? (
        <ModalDialog
          open
          onOpenChange={(open) => {
            if (!open) setNext("");
          }}
          title={`Switch to ${next}?`}
          description={`Review the settings for ${name} before changing its provider.`}
          footer={
            <div className="grid w-full gap-2 sm:flex sm:justify-end">
              <Button variant="ghost" onClick={() => setNext("")}>
                Cancel
              </Button>
              {model ? <Button onClick={() => accept(true)}>Keep model ID</Button> : null}
              <Button variant="primary" onClick={() => accept(false)}>
                {model ? "Use automatic model" : "Change provider"}
              </Button>
            </div>
          }
        >
          <div className="space-y-2 text-label text-ink-body [overflow-wrap:anywhere]">
            {model ? (
              <p>
                The current model is <strong>{model}</strong>. Use the default for {next} or keep
                this ID if you know it works there.
              </p>
            ) : null}
            {effort ? (
              <p>
                {resetEffort
                  ? `Effort “${effort}” is not confirmed for ${next}. The provider default applies instead.`
                  : `Reasoning effort stays at ${effort}.`}
              </p>
            ) : null}
          </div>
        </ModalDialog>
      ) : null}
      <SettingValue
        field={{
          path: [...path, "effort"],
          label: "Reasoning effort",
          ...(choices?.cli
            ? {
                kind: "select",
                options: choices.efforts,
                description: `Supported by ${choices.cli}. Default lets the provider decide.`,
              }
            : {
                description:
                  "Enter a level supported by this provider. Leave blank for its default.",
              }),
        }}
        values={values}
        change={change}
      />
      {choices?.cli && effort && !choices.efforts.includes(effort.trim().toLowerCase()) ? (
        <p role="alert" className="pb-2 text-caption text-tone-danger-fg">
          Choose a level supported by {provider} or reset this field.
        </p>
      ) : null}
      <Fallbacks
        name={name}
        options={options}
        selected={Array.isArray(data.fallback) ? data.fallback : []}
        onChange={(list) => change(list.length ? set("fallback", list) : unset("fallback"))}
      />
    </>
  );
}
