import { ArrowDown, ArrowUp, Plus, RotateCcw, X } from "lucide-react";
import { useId, useLayoutEffect, useRef, useState } from "react";
import { Button } from "../../components/ui";
import { isAmount } from "../../lib/amounts";
import type { ConfigField } from "../../protocol/generated";
import { choiceFor, displayValue } from "./settingsChoices";
import {
  formatQuantity,
  integerError,
  type MeasuredKind,
  magnitude,
  splitQuantity,
  units,
} from "./settingsQuantities";
import { at, type Change, type FieldIssue, record, useFieldValidation } from "./useSettingsForm";

export const inputStyle =
  "min-h-[44px] sm:min-h-9 pointer-coarse:min-h-[44px] min-w-0 w-full rounded-md border border-border-default bg-surface-base px-2.5 py-2 text-label text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-2 focus:outline-border-focus aria-invalid:border-tone-danger-border disabled:opacity-60";

type Field = Pick<ConfigField, "path" | "label"> &
  Partial<ConfigField> & {
    hints?: string[] | undefined;
    placeholder?: string | undefined;
    required?: boolean;
  };

type InputProps = {
  id: string;
  "aria-describedby": string;
  "aria-invalid": boolean;
};

function ItemList({
  field,
  props,
  items,
  onChange,
}: {
  field: Field;
  props: InputProps;
  items: string[];
  onChange: (items: string[]) => void;
}) {
  const { label, hints, path } = field;
  const [adding, setAdding] = useState(false);
  const list = useRef<HTMLFieldSetElement>(null);
  const focus = useRef<number | null>(null);
  const ordered = ["guards", "fallback", "command", "acp"].includes(path.at(-1) ?? "");
  const rows = adding ? [...items, ""] : items;
  useLayoutEffect(() => {
    if (focus.current === null || !list.current) return;
    const inputs = list.current.querySelectorAll("input");
    const target =
      inputs[focus.current] ?? list.current.querySelector<HTMLButtonElement>("[data-add]");
    target?.focus();
    focus.current = null;
  });
  function move(from: number, to: number) {
    if (to < 0 || to >= items.length || from >= items.length) return;
    const next = items.slice();
    const [moved] = next.splice(from, 1);
    if (moved === undefined) return;
    next.splice(to, 0, moved);
    focus.current = to;
    onChange(next);
  }
  function remove(index: number) {
    focus.current = Math.min(index, rows.length - 2);
    if (index === items.length) setAdding(false);
    else onChange(items.toSpliced(index, 1));
  }
  return (
    <fieldset className="min-w-0 space-y-2" ref={list} aria-describedby={props["aria-describedby"]}>
      <legend className="sr-only">{label}</legend>
      {Object.entries(rows).map(([position, text]) => {
        const index = Number(position);
        const draft = index === items.length;
        const row = `${label} ${index + 1}`;
        const unknown = path[0] === "guards" && hints && text.trim() && !hints.includes(text);
        const warning = `${props.id}-warning-${index}`;
        return (
          <div key={position}>
            <div className="flex flex-wrap items-center gap-1">
              {ordered ? (
                <span aria-hidden className="text-caption tabular-nums text-ink-muted">
                  {index + 1}.
                </span>
              ) : null}
              <input
                className={`${inputStyle} flex-1 basis-28`}
                aria-label={row}
                aria-invalid={props["aria-invalid"] && !draft}
                aria-describedby={
                  unknown ? `${props["aria-describedby"]} ${warning}` : props["aria-describedby"]
                }
                list={hints?.length ? `${props.id}-options` : undefined}
                autoComplete="off"
                value={text}
                onKeyDown={(e) => {
                  if (draft && e.key === "Escape") remove(index);
                  if (ordered && e.altKey && ["ArrowUp", "ArrowDown"].includes(e.key)) {
                    e.preventDefault();
                    move(index, index + (e.key === "ArrowUp" ? -1 : 1));
                  }
                }}
                onChange={(e) => {
                  const value = e.currentTarget.value;
                  if (draft) {
                    if (!value.trim()) return;
                    setAdding(false);
                    onChange([...items, value]);
                  } else {
                    onChange(items.with(index, value));
                  }
                }}
              />
              <div className="ml-auto flex gap-1">
                {ordered && !draft && items.length > 1 ? (
                  <>
                    <Button
                      size="sm"
                      className="min-w-[44px]"
                      aria-label={`Move ${row} up`}
                      disabled={index === 0}
                      onClick={() => move(index, index - 1)}
                    >
                      <ArrowUp className="size-4" />
                    </Button>
                    <Button
                      size="sm"
                      className="min-w-[44px]"
                      aria-label={`Move ${row} down`}
                      disabled={index === items.length - 1}
                      onClick={() => move(index, index + 1)}
                    >
                      <ArrowDown className="size-4" />
                    </Button>
                  </>
                ) : null}
                <Button
                  size="sm"
                  className="min-w-[44px]"
                  variant="ghost"
                  aria-label={`Remove ${row}`}
                  onClick={() => remove(index)}
                >
                  <X className="size-4" />
                </Button>
              </div>
            </div>
            {unknown ? (
              <p id={warning} className="text-caption text-tone-warning-fg">
                No matching command in this draft. Choose a configured command or define it in
                Commands.
              </p>
            ) : null}
          </div>
        );
      })}
      <Button
        size="sm"
        data-add
        id={props.id}
        aria-describedby={props["aria-describedby"]}
        aria-label={`Add item to ${label}`}
        onClick={() => {
          if (adding) list.current?.querySelectorAll("input")[items.length]?.focus();
          else {
            focus.current = items.length;
            setAdding(true);
          }
        }}
      >
        <Plus className="size-3.5" /> Add item
      </Button>
    </fieldset>
  );
}

export function ChoiceGroup({
  label,
  options,
  selected,
  onChange,
  props,
  compact,
}: {
  label: string;
  options: {
    value: string;
    label: string;
    effect?: string | undefined;
    blocked?: string | undefined;
  }[];
  selected: string;
  onChange: (choice: string) => void;
  props: InputProps;
  compact?: boolean;
}) {
  return (
    <fieldset className="min-w-0" aria-describedby={props["aria-describedby"]}>
      <legend className="sr-only">{label}</legend>
      <div className={compact ? "flex flex-wrap gap-1" : "space-y-1"}>
        {options.map((option) => {
          const extra = option.blocked || option.effect;
          const id = `${props.id}-choice-${option.value}`;
          return (
            <label
              key={option.value}
              className={`flex min-h-[44px] gap-2 rounded-md border px-2.5 py-2 text-label has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-border-focus ${compact ? "grow items-center" : "items-start"} ${selected === option.value ? "border-tone-accent-border bg-tone-accent-bg text-tone-accent-fg" : "border-border-subtle text-ink-primary"} ${option.blocked ? "cursor-not-allowed" : "cursor-pointer"}`}
            >
              <input
                className={`size-4 shrink-0 accent-ctrl-primary-bg ${compact ? "" : "mt-0.5"}`}
                type="radio"
                name={props.id}
                value={option.value}
                checked={selected === option.value}
                aria-label={option.label}
                disabled={Boolean(option.blocked)}
                aria-invalid={props["aria-invalid"]}
                aria-describedby={
                  extra ? `${props["aria-describedby"]} ${id}` : props["aria-describedby"]
                }
                onChange={() => onChange(option.value)}
              />
              <span className="min-w-0">
                {option.label}
                {extra ? (
                  <span className="block text-caption text-ink-muted" id={id}>
                    {option.effect}
                    {option.blocked ? (
                      <span className="block font-medium text-tone-warning-fg">
                        {option.blocked}
                      </span>
                    ) : null}
                  </span>
                ) : null}
              </span>
            </label>
          );
        })}
      </div>
    </fieldset>
  );
}

function QuantityInput({
  field,
  kind,
  props,
  value,
  placeholder,
  set,
}: {
  field: Field;
  kind: MeasuredKind;
  props: InputProps;
  value: string;
  placeholder: string | undefined;
  set: (value: string) => void;
}) {
  const { input, reject } = useFieldValidation(field.path);
  const simple = splitQuantity(value, kind);
  const normalized = magnitude(value, kind);
  const base = kind === "duration" ? "s" : "B";
  const [preference, prefer] = useState<string>();
  const inherited = placeholder
    ? splitQuantity(formatQuantity(placeholder, kind), kind)
    : undefined;
  const mode = input?.unit ?? preference;
  const advanced =
    mode === "advanced" || (Boolean(value) && !simple && (!mode || normalized === undefined));
  const unit = input?.unit ?? simple?.unit ?? (value ? base : (mode ?? inherited?.unit ?? base));
  const amount =
    typeof input?.raw === "string"
      ? input.raw
      : advanced
        ? value
        : (simple?.amount ?? normalized?.toString() ?? "");
  const update = (raw: string, next: string) => {
    prefer(next);
    const message =
      next === "advanced"
        ? !raw.trim() && "Enter a value or reset this setting."
        : integerError(raw, field.rules);
    if (message) reject({ label: field.label, message, raw, unit: next });
    else set(next === "advanced" ? raw : raw + next);
  };
  return (
    <div className="space-y-1">
      <div className="flex flex-wrap gap-1.5">
        <input
          {...props}
          type="text"
          inputMode={advanced ? "text" : "numeric"}
          className={`${inputStyle} flex-1 basis-24`}
          value={amount}
          placeholder={
            advanced ? placeholder : inherited?.unit === unit ? inherited.amount : "Amount"
          }
          onChange={(e) => update(e.currentTarget.value, advanced ? "advanced" : unit)}
        />
        {advanced ? null : (
          <select
            className={`${inputStyle} basis-24`}
            aria-label={`${field.label} unit`}
            value={unit}
            onChange={(e) => {
              const next = e.currentTarget.value;
              if (amount || input) update(amount, next);
              else prefer(next);
            }}
          >
            {Object.keys(units[kind]).map((name) => (
              <option key={name} value={name}>
                {name}
              </option>
            ))}
          </select>
        )}
      </div>
      <Button
        size="sm"
        variant="ghost"
        aria-label={`${advanced ? "Use amount and unit for" : "Advanced value for"} ${field.label}`}
        disabled={
          Boolean(input) || (advanced && Boolean(value) && !simple && normalized === undefined)
        }
        onClick={() =>
          prefer(
            advanced ? (simple?.unit ?? (value ? base : (inherited?.unit ?? base))) : "advanced",
          )
        }
      >
        {advanced ? "Use amount and unit" : "Advanced value"}
      </Button>
    </div>
  );
}

function revealFocusedError(message: HTMLElement | null) {
  const describedBy = document.activeElement?.getAttribute("aria-describedby");
  if (message && describedBy?.split(" ").includes(message.id)) {
    message.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }
}

/** Why the daemon or this screen cannot take what a field says. */
export function FieldIssueText({ issue, label }: { issue: FieldIssue; label: string }) {
  if (!issue.rule) return issue.message;
  return (
    <>
      <p>
        {issue.message} Correct {label} before saving.
      </p>
      <details>
        <summary className="cursor-pointer">Technical details</summary>
        <code>{issue.rule}</code>
        {issue.location ? (
          <p>
            {issue.location}
            {issue.message}
          </p>
        ) : null}
      </details>
    </>
  );
}

export function SettingValue({
  field,
  values,
  change,
  inherit = false,
  concise = false,
}: {
  field: Field;
  values: unknown;
  change: Change;
  inherit?: boolean;
  concise?: boolean;
}) {
  const { path, kind, label, effective, description, hints, options = [], rules } = field;
  const id = useId();
  const value = at(values, path);
  const { input, reject, issue } = useFieldValidation(path);
  const explicit = value !== undefined;
  const reset = () => change({ op: "unset", path });
  const set = (value: unknown) => change({ op: "set", path, value });
  const list = `${id}-options`;
  const descriptionId = `${id}-description`;
  const props = {
    id,
    "aria-describedby": issue ? `${descriptionId} ${id}-error` : descriptionId,
    "aria-invalid": Boolean(issue),
  };
  const choices = kind === "toggle" ? ["true", "false"] : options;
  const chosen = value === undefined ? "" : Array.isArray(value) ? value.join(", ") : String(value);
  const commandDefault =
    path[0] === "commands" && (path.at(-1) === "report" || kind === "toggle")
      ? kind === "toggle"
        ? "false"
        : "none"
      : undefined;
  const inherited = rules?.inherited ?? (!explicit ? effective : undefined) ?? commandDefault;
  const fallback = inherit ? "Inherit" : "Default";
  const formatted = (raw: string) => displayValue(field, raw);
  const defaultLabel = inherited != null ? `${fallback} · ${formatted(inherited)}` : fallback;
  const selectable =
    kind === "select" || kind === "toggle" || (kind === "number" && choices.length > 0);
  const radios =
    kind === "toggle" ||
    (selectable && choices.length <= 4 && (rules?.blocked || (inherit && !concise)));
  const optionsWithDefault = [
    ...(field.required ? [] : [{ value: "", label: defaultLabel }]),
    ...(chosen && !choices.includes(chosen) ? [{ value: chosen, label: chosen }] : []),
    ...choices.map((choice) => ({
      value: choice,
      label: formatted(choice),
      effect: choiceFor(path, choice)?.effect,
      blocked: rules?.blocked?.[choice],
    })),
  ];
  const select = (choice: string) => {
    if (!choice) reset();
    else if (kind === "number") {
      const message = integerError(choice, rules);
      if (message) reject({ label, raw: choice, message });
      else set(Number(choice));
    } else set(kind === "toggle" ? choice === "true" : choice);
  };
  const showRequested = explicit && effective != null && formatted(chosen) !== formatted(effective);
  const showsDefault = selectable && !explicit && !field.required && inherited === effective;
  const effect =
    concise && selectable && !radios
      ? choiceFor(path, chosen || inherited || "")?.effect
      : undefined;
  const describeOrigin = concise
    ? explicit || (effect && rules?.origin)
    : !showsDefault || rules?.origin;
  const labelStyle = "block text-label font-medium text-ink-primary";
  return (
    <div
      data-setting-path={JSON.stringify(path)}
      className="grid min-w-0 gap-2 py-3 lg:grid-cols-[minmax(0,1fr)_minmax(0,1fr)] lg:gap-4"
    >
      <div className="min-w-0 space-y-1">
        {kind === "list" || radios ? (
          <span className={labelStyle}>{label}</span>
        ) : (
          <label className={labelStyle} htmlFor={id}>
            {label}
          </label>
        )}
        <div className="space-y-1 text-caption text-ink-muted" id={descriptionId}>
          {effect || description ? <p>{effect ?? description}</p> : null}
          {inherit && (describeOrigin || rules?.impact) ? (
            <p className={explicit ? "text-tone-accent-fg" : ""}>
              {explicit ? "Set here" : "Inherited"}
              {!explicit && rules?.origin ? ` from ${rules.origin}` : ""}
              {explicit && !showRequested && rules?.quantity ? ` · ${formatted(chosen)}` : ""}
              {showRequested && kind !== "list" ? ` · Requested ${formatted(chosen)}` : ""}
              {effective != null && (!explicit || kind === "list" || showRequested || rules?.impact)
                ? ` · Effective ${formatted(effective)}`
                : ""}
            </p>
          ) : null}
          {rules?.zero ? <p>{rules.zero}</p> : null}
          {rules?.impact ? <p className="text-tone-warning-fg">{rules.impact}</p> : null}
          {path.join(".") === "env.pass" && effective === "" ? (
            <p>No environment variables pass through.</p>
          ) : null}
        </div>
        {!concise && choices.some((value) => choiceFor(path, value)) ? (
          <details className="text-caption text-ink-muted">
            <summary className="cursor-pointer max-sm:py-3 pointer-coarse:py-3">
              Configuration keys
            </summary>
            {choices.map((value) => (
              <p key={value}>
                {formatted(value)} · <code>{value}</code>
              </p>
            ))}
          </details>
        ) : null}
      </div>
      <div className="min-w-0 space-y-1">
        {kind === "list" ? (
          <ItemList
            field={field}
            props={props}
            items={Array.isArray(input?.raw) ? input.raw : Array.isArray(value) ? value : []}
            onChange={(items) => {
              if (items.some((item) => !item.trim()))
                reject({ raw: items, label, message: "Fill in the empty item or remove it." });
              else if (path.join(".") === "env.pass" && items.some((item) => /[=\s]/.test(item)))
                reject({
                  raw: items,
                  label,
                  message: "Enter variable names only, without spaces or values.",
                });
              else set(items);
            }}
          />
        ) : radios ? (
          <ChoiceGroup
            label={label}
            options={optionsWithDefault}
            selected={chosen}
            onChange={select}
            props={props}
            compact={kind === "toggle"}
          />
        ) : selectable ? (
          <select
            {...props}
            className={inputStyle}
            value={chosen}
            onChange={(e) => select(e.currentTarget.value)}
          >
            {optionsWithDefault.map((option) => (
              <option
                key={option.value}
                value={option.value}
                disabled={Boolean(rules?.blocked?.[option.value])}
              >
                {option.label}
              </option>
            ))}
          </select>
        ) : rules?.quantity && !isAmount(rules.quantity) ? (
          <QuantityInput
            field={field}
            kind={rules.quantity}
            props={props}
            value={chosen}
            placeholder={inherited ?? undefined}
            set={set}
          />
        ) : (
          <input
            {...props}
            type="text"
            inputMode={kind === "number" ? "numeric" : undefined}
            className={inputStyle}
            list={hints?.length ? list : undefined}
            value={typeof input?.raw === "string" ? input.raw : chosen}
            placeholder={field.placeholder ?? inherited ?? (inherit ? "Inherited" : "Optional")}
            autoComplete="off"
            onChange={(e) => {
              const raw = e.currentTarget.value;
              if (kind === "number") {
                const message = integerError(raw, rules);
                if (message) reject({ raw, label, message });
                else set(Number(raw));
              } else if (!raw.trim() && (inherit || field.required)) {
                reject({
                  raw,
                  label,
                  message: field.required
                    ? "Enter a value."
                    : "Enter a value or reset to inherited.",
                });
              } else if (!raw) reset();
              else set(raw);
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
        {issue ? (
          <div
            ref={revealFocusedError}
            id={`${id}-error`}
            role="alert"
            className="text-caption text-tone-danger-fg"
          >
            <FieldIssueText issue={issue} label={label} />
          </div>
        ) : null}
        {(explicit || input) && !field.required && !radios && !(concise && selectable) ? (
          <Button
            variant="ghost"
            size="sm"
            aria-label={inherit ? `Reset to inherited · ${label}` : `Reset ${label}`}
            onClick={reset}
          >
            <RotateCcw className="size-3" /> {inherit ? "Reset to inherited" : "Reset"}
          </Button>
        ) : null}
      </div>
    </div>
  );
}

const sensitive = /^(env|secrets?|headers|tokens?|password|api_key)$/i;

function TreeNode({
  label,
  path,
  value,
  onChange,
  masked,
}: {
  label: string;
  path: string[];
  value: unknown;
  onChange: (value: unknown) => void;
  masked: boolean;
}) {
  const id = useId();
  const { input, issue, reject, resolve } = useFieldValidation(path);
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
              path={[...path, key]}
              label={Array.isArray(value) ? `Item ${Number(key) + 1}` : key}
              value={child}
              masked={masked || sensitive.test(key)}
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
    <div
      data-setting-path={JSON.stringify(path)}
      className="grid min-w-0 gap-1 py-2 text-label text-ink-primary"
    >
      <label htmlFor={id}>{label}</label>
      {typeof value === "boolean" ? (
        <input
          id={id}
          type="checkbox"
          checked={value}
          onChange={(e) => onChange(e.currentTarget.checked)}
        />
      ) : typeof value === "string" && value.includes("\n") && !masked ? (
        <textarea
          id={id}
          className={inputStyle}
          value={value}
          onChange={(e) => onChange(e.currentTarget.value)}
        />
      ) : (
        <input
          id={id}
          type={masked ? "password" : "text"}
          inputMode={typeof value === "number" ? "numeric" : undefined}
          aria-invalid={Boolean(issue)}
          aria-describedby={issue ? `${id}-error` : undefined}
          className={inputStyle}
          autoComplete="off"
          value={String(input?.raw ?? value ?? "")}
          onChange={(e) => {
            const raw = e.currentTarget.value;
            if (typeof value !== "number") return onChange(raw);
            const message = integerError(raw);
            if (message) reject({ label, raw, message });
            else {
              if (input) resolve();
              onChange(Number(raw));
            }
          }}
        />
      )}
      {issue ? (
        <p
          ref={revealFocusedError}
          id={`${id}-error`}
          className="text-caption text-tone-danger-fg"
          role="alert"
        >
          {issue.message}
        </p>
      ) : null}
    </div>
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
        const masked = keys.some((k) => sensitive.test(k));
        if (key === "access" && path.at(-1) === "gateway") {
          return (
            <SettingValue
              key={key}
              field={{
                path: keys,
                label: "Gateway access",
                kind: "select",
                options: ["public", "private"],
                description:
                  "Public accepts internet endpoints. Private allows internal and loopback endpoints.",
                rules: { inherited: "public" },
              }}
              values={path.reduceRight<unknown>((v, k) => ({ [k]: v }), values)}
              change={change}
            />
          );
        }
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
            path={keys}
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
