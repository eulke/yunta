import { Plus, RotateCcw, X } from "lucide-react";
import { useId } from "react";
import { Button } from "../../components/ui";
import type { ConfigField } from "../../protocol/generated";
import { at, type Change, record } from "./useSettingsForm";

export const inputStyle =
  "min-w-0 w-full rounded-md border border-border-default bg-surface-base px-2.5 py-2 text-label text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-2 focus:outline-border-focus disabled:opacity-60";

type Field = Pick<ConfigField, "path" | "label"> &
  Partial<ConfigField> & {
    hints?: string[] | undefined;
    placeholder?: string | undefined;
    required?: boolean;
  };

function ItemList({
  label,
  id,
  items,
  list,
  onChange,
}: {
  label: string;
  id: string;
  items: string[];
  list: string;
  onChange: (items: string[]) => void;
}) {
  return (
    <div className="space-y-1.5">
      {Object.entries(items).map(([position, text]) => {
        const index = Number(position);
        return (
          <div className="flex items-center gap-1.5" key={position}>
            <input
              className={inputStyle}
              aria-label={`${label} ${index + 1}`}
              list={list}
              value={text}
              onChange={(e) => onChange(items.with(index, e.currentTarget.value))}
            />
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Remove ${label} ${index + 1}`}
              onClick={() => onChange(items.toSpliced(index, 1))}
            >
              <X className="size-4" />
            </Button>
          </div>
        );
      })}
      <Button
        size="sm"
        id={id}
        aria-label={`Add item to ${label}`}
        onClick={() => onChange([...items, ""])}
      >
        <Plus className="size-3.5" />
        Add item
      </Button>
    </div>
  );
}

export function SettingValue({
  field,
  values,
  change,
  inherit = false,
}: {
  field: Field;
  values: unknown;
  change: Change;
  inherit?: boolean;
}) {
  const { path, kind, label, effective, description, hints, options = [] } = field;
  const id = useId();
  const value = at(values, path);
  const explicit = value !== undefined;
  const reset = () => change({ op: "unset", path });
  const set = (value: unknown) => change({ op: "set", path, value });
  const list = `${id}-options`;
  const descriptionId = `${id}-description`;
  const choices = kind === "toggle" ? ["true", "false"] : options;
  const chosen = value === undefined ? "" : String(value);
  return (
    <div className="grid min-w-0 gap-2 py-3 lg:grid-cols-[minmax(0,1fr)_minmax(0,1fr)] lg:gap-4">
      <div className="min-w-0 space-y-1">
        <label className="block text-label font-medium text-ink-primary" htmlFor={id}>
          {label}
        </label>
        <div className="space-y-1 text-caption text-ink-muted" id={descriptionId}>
          {description ? <p>{description}</p> : null}
          {inherit ? (
            <p className={explicit ? "text-tone-accent-fg" : ""}>
              {explicit ? "Set here" : "Inherited"}
              {effective && (kind === "list" || (explicit && chosen !== effective))
                ? ` · Effective ${effective}`
                : ""}
            </p>
          ) : null}
        </div>
      </div>
      <div className="min-w-0 space-y-1">
        {kind === "list" ? (
          <ItemList
            id={id}
            label={label}
            list={list}
            items={Array.isArray(value) ? value : []}
            onChange={set}
          />
        ) : kind === "select" || kind === "toggle" ? (
          <select
            id={id}
            className={inputStyle}
            aria-describedby={descriptionId}
            value={chosen}
            onChange={(e) => {
              const choice = e.currentTarget.value;
              if (!choice) reset();
              else set(kind === "toggle" ? choice === "true" : choice);
            }}
          >
            {!field.required ? (
              <option value="">
                {inherit ? "Inherit" : "Default"}
                {effective && !explicit ? ` · ${effective}` : ""}
              </option>
            ) : null}
            {chosen && !choices.includes(chosen) ? <option value={chosen}>{chosen}</option> : null}
            {choices.map((choice) => (
              <option key={choice} value={choice}>
                {kind === "toggle"
                  ? choice === "true"
                    ? "On"
                    : "Off"
                  : choice.replaceAll("_", " ")}
              </option>
            ))}
          </select>
        ) : (
          <input
            id={id}
            aria-describedby={descriptionId}
            type={kind === "number" ? "number" : "text"}
            className={inputStyle}
            list={list}
            value={chosen}
            placeholder={field.placeholder ?? effective ?? (inherit ? "Inherited" : "Optional")}
            autoComplete="off"
            onChange={(e) => {
              const input = e.currentTarget;
              if (!input.value && !field.required) reset();
              else set(kind === "number" ? input.valueAsNumber : input.value);
            }}
          />
        )}
        {hints?.length ? (
          <datalist id={list}>
            {hints.map((hint) => (
              <option key={hint} value={hint} />
            ))}
          </datalist>
        ) : null}
        {explicit && !field.required ? (
          <Button variant="ghost" size="sm" aria-label={`Reset ${label}`} onClick={reset}>
            <RotateCcw className="size-3" /> {inherit ? "Reset to inherited" : "Reset"}
          </Button>
        ) : null}
      </div>
    </div>
  );
}

function TreeNode({
  label,
  value,
  onChange,
  masked,
}: {
  label: string;
  value: unknown;
  onChange: (value: unknown) => void;
  masked: boolean;
}) {
  const id = useId();
  if (Array.isArray(value) || (value && typeof value === "object")) {
    return (
      <details className="min-w-0 py-2">
        <summary className="cursor-pointer text-label font-medium text-ink-primary">
          {label} · {Object.keys(value).length}
        </summary>
        <div className="ml-1 min-w-0 divide-y divide-border-subtle border-l border-border-subtle pl-2">
          {Object.entries(value).map(([key, child]) => (
            <TreeNode
              key={key}
              label={Array.isArray(value) ? `Item ${Number(key) + 1}` : key}
              value={child}
              masked={masked || ["env", "secrets", "headers"].includes(key)}
              onChange={(next) =>
                onChange(
                  Array.isArray(value)
                    ? value.with(Number(key), next)
                    : { ...record(value), [key]: next },
                )
              }
            />
          ))}
        </div>
      </details>
    );
  }
  return (
    <label htmlFor={id} className="grid min-w-0 gap-1 py-2 text-label text-ink-primary">
      {label}
      {typeof value === "boolean" ? (
        <input
          id={id}
          type="checkbox"
          checked={value}
          onChange={(e) => onChange(e.currentTarget.checked)}
        />
      ) : (
        <input
          id={id}
          type={masked ? "password" : typeof value === "number" ? "number" : "text"}
          className={inputStyle}
          autoComplete="off"
          value={String(value ?? "")}
          onChange={(e) =>
            onChange(
              typeof value === "number" ? e.currentTarget.valueAsNumber : e.currentTarget.value,
            )
          }
        />
      )}
    </label>
  );
}

export function ExtraValues({
  values,
  path = [],
  change,
}: {
  values: unknown;
  path?: string[];
  change: Change;
}) {
  return (
    <div className="min-w-0 divide-y divide-border-subtle">
      {Object.entries(record(values)).map(([key, child]) => {
        const keys = [...path, key];
        const masked = keys.some((k) => ["env", "secrets", "headers"].includes(k));
        return child && typeof child === "object" && !Array.isArray(child) ? (
          <details key={key} className="py-2">
            <summary className="cursor-pointer text-label font-medium text-ink-primary">
              {key}
            </summary>
            <div className="ml-1 border-l border-border-subtle pl-2">
              <ExtraValues values={child} path={keys} change={change} />
            </div>
          </details>
        ) : (
          <TreeNode
            key={key}
            label={key}
            value={child}
            masked={masked}
            onChange={(value) => change({ op: "set", path: keys, value })}
          />
        );
      })}
    </div>
  );
}
