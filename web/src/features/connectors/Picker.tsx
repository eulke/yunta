import { ChevronRight, Search } from "lucide-react";
import { type KeyboardEvent, useEffect, useId, useRef, useState } from "react";
import { Button } from "../../components/ui";
import { counted, grouped } from "../../lib/words";
import type { ConnectorCatalog, ConnectorTarget } from "../../protocol/generated";
import { targetKey, targetLabel } from "./routes";

export type Choice = { id: string; label: string; detail?: string; unavailable?: boolean };
export type ProjectChoice = Choice & { target: ConnectorTarget };

/** Several screens of choices keep the list responsive even for large installations. */
const PAGE_SIZE = 50;

export function projectChoices(targets: ConnectorTarget[], catalog: ConnectorCatalog) {
  const owners = new Map<string, string[]>();
  for (const team of catalog.teams) {
    for (const target of team.targets) {
      const id = targetKey(target);
      const names = owners.get(id) ?? [];
      names.push(team.name);
      owners.set(id, names);
    }
  }
  return targets.map((target) => ({
    target,
    id: targetKey(target),
    label: targetLabel(target),
    detail: owners.get(targetKey(target))?.join(" · ") ?? "",
  }));
}

export function matches(query: string, text: string) {
  return text.toLowerCase().includes(query.trim().toLowerCase());
}

export function Filter({
  label,
  value,
  onChange,
  onKeyDown,
  inputRef,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  onKeyDown?: (event: KeyboardEvent<HTMLInputElement>) => void;
  inputRef?: React.Ref<HTMLInputElement>;
}) {
  return (
    <label className="flex min-h-10 items-center gap-2 rounded-sm border border-border-default bg-surface-base px-2.5 text-ink-muted focus-within:outline-2 focus-within:-outline-offset-2 focus-within:outline-border-focus pointer-coarse:min-h-11">
      <Search className="size-4 shrink-0" aria-hidden />
      <input
        ref={inputRef}
        type="search"
        className="min-w-0 w-full bg-transparent py-2 text-body text-ink-primary placeholder:text-ink-muted outline-none pointer-coarse:text-base"
        aria-label={label}
        placeholder={label}
        autoComplete="off"
        spellCheck={false}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={onKeyDown}
      />
    </label>
  );
}

type PickerProps = {
  choices: Choice[];
  label: string;
} & (
  | { onPick: (id: string) => void }
  | { selected: Set<string>; onChange: (selected: Set<string>) => void }
);

/** One tab stop for the results, even when the project list is long. */
export function Picker(props: PickerProps) {
  const { choices, label } = props;
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(PAGE_SIZE);
  const [onlySelected, setOnlySelected] = useState(false);
  const [active, setActive] = useState<string>();
  const input = useRef<HTMLInputElement>(null);
  const list = useRef<HTMLFieldSetElement>(null);
  const hint = useId();
  useEffect(() => {
    // Let the dialog remember its opener before moving focus to the search field.
    if (!window.matchMedia?.("(pointer: coarse)").matches)
      queueMicrotask(() => input.current?.focus());
  }, []);
  const selected = "selected" in props ? props.selected : null;
  const visible = choices.filter(
    (item) =>
      (!onlySelected || selected?.has(item.id)) &&
      matches(query, `${item.label} ${item.detail ?? ""}`),
  );
  const shown = visible.slice(0, limit);
  const focusable = shown.filter((item) => !item.unavailable || selected?.has(item.id));
  const current = focusable.some((item) => item.id === active) ? active : focusable[0]?.id;

  function filter(value: string) {
    setQuery(value);
    setLimit(PAGE_SIZE);
    setActive(undefined);
    if (list.current) list.current.scrollTop = 0;
  }

  function navigate(event: KeyboardEvent<HTMLElement>) {
    if (event.target === input.current && event.key !== "ArrowDown") return;
    const controls = list.current?.querySelectorAll<HTMLElement>("input:enabled, button:enabled");
    if (!controls?.length) return;
    const index = Array.from(controls).indexOf(event.currentTarget);
    const next = { ArrowDown: index + 1, ArrowUp: index - 1, Home: 0, End: controls.length - 1 }[
      event.key
    ];
    if (next === undefined) return;
    event.preventDefault();
    if (next < 0) input.current?.focus();
    else controls[Math.min(next, controls.length - 1)]?.focus();
  }

  return (
    <div className="text-label font-normal text-ink-muted [overflow-wrap:anywhere]">
      <Filter label={label} value={query} onChange={filter} onKeyDown={navigate} inputRef={input} />
      <div className="flex min-h-10 flex-wrap items-center justify-between gap-x-2">
        <span role="status">{counted(visible.length, "result", "results")}</span>
        {selected ? (
          <Button
            size="sm"
            variant="ghost"
            aria-pressed={onlySelected}
            className="text-tone-accent-fg! disabled:text-ink-muted! pointer-coarse:min-h-11"
            disabled={!selected.size}
            onClick={() => {
              setOnlySelected(!onlySelected);
              filter("");
            }}
          >
            {onlySelected
              ? "Show all"
              : selected.size
                ? `Show selected (${grouped(selected.size)})`
                : "None selected"}
          </Button>
        ) : null}
      </div>
      <span className="sr-only" id={hint}>
        Use the arrow keys to move, Space to select and Tab to leave the list.
      </span>
      <fieldset
        ref={list}
        aria-label={label.replace(/^Search /, "")}
        aria-describedby={hint}
        className="max-h-[min(32dvh,16rem)] min-h-28 overflow-y-auto overscroll-contain border-y border-border-subtle [scrollbar-gutter:stable]"
      >
        {shown.map(({ id, label, detail, unavailable }) => {
          const checked = selected?.has(id);
          const attrs = {
            "aria-label": label,
            "aria-description": unavailable ? "Unavailable" : detail || undefined,
            tabIndex: id === current ? 0 : -1,
            onFocus: () => setActive(id),
            onKeyDown: navigate,
            disabled: unavailable && !checked,
          };
          const row =
            "flex w-full min-h-11 items-center gap-2.5 px-2 py-2 text-left text-body font-medium text-ink-primary hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-border-focus cursor-pointer";
          const name = (
            <>
              <span className="min-w-0 flex-1">{label}</span>
              {unavailable || detail ? (
                <span className="max-w-[45%] text-right text-caption text-ink-muted">
                  {unavailable ? "Unavailable" : detail}
                </span>
              ) : null}
            </>
          );
          return "onPick" in props ? (
            <button
              key={id}
              {...attrs}
              type="button"
              className={row}
              onClick={() => props.onPick(id)}
            >
              {name}
              <ChevronRight className="size-4 shrink-0 text-ink-muted" aria-hidden />
            </button>
          ) : (
            <label
              key={id}
              className={`${row} has-checked:bg-tone-accent-bg has-disabled:cursor-default has-focus-visible:outline-2 has-focus-visible:-outline-offset-2 has-focus-visible:outline-border-focus`}
            >
              <input
                {...attrs}
                type="checkbox"
                className="size-4 shrink-0 accent-tone-accent-fg"
                checked={checked}
                onChange={(event) => {
                  const next = new Set(props.selected);
                  if (event.target.checked) next.add(id);
                  else next.delete(id);
                  props.onChange(next);
                  if (onlySelected) {
                    if (!next.size) setOnlySelected(false);
                    input.current?.focus();
                  }
                }}
              />
              {name}
            </label>
          );
        })}
        {shown.length < visible.length ? (
          <div className="flex items-center justify-center py-1">
            <Button
              size="sm"
              variant="ghost"
              onClick={() => {
                setLimit(limit + PAGE_SIZE);
                requestAnimationFrame(() => {
                  const next =
                    list.current?.querySelectorAll<HTMLElement>("input, button")[shown.length];
                  next?.focus();
                });
              }}
            >
              Show more ({grouped(shown.length)} of {grouped(visible.length)})
            </Button>
          </div>
        ) : null}
        {!visible.length ? (
          <div className="grid min-h-28 place-content-center justify-items-center">
            <p>{query ? "No matches. Try another name." : "No choices available."}</p>
            {query ? (
              <Button
                size="sm"
                variant="ghost"
                onClick={() => {
                  filter("");
                  input.current?.focus();
                }}
              >
                Clear search
              </Button>
            ) : null}
          </div>
        ) : null}
      </fieldset>
    </div>
  );
}
