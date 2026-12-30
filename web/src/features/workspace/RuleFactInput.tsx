import { Check, ChevronDown } from "lucide-react";
import { Popover } from "radix-ui";
import { type KeyboardEvent, useId, useRef, useState } from "react";
import { matches } from "../connectors/Picker";
import type { FactChoice } from "./ruleSources";
import { FORM_FIELD_CLASS } from "./workspaceForms";

/** Render enough results to scroll without mounting an entire organization at once. */
const PAGE_SIZE = 50;

/** One linked source or a pattern. Choosing a label writes the exact fact the connector sends. */
export function RuleFactInput({
  name,
  value,
  hintId,
  example,
  choices,
  onValue,
}: {
  name: string;
  value: string;
  hintId: string | undefined;
  example: string | undefined;
  choices: Map<string, FactChoice> | undefined;
  onValue: (value: string) => void;
}) {
  const props = {
    "aria-label": name,
    "aria-describedby": hintId,
    required: true,
    value,
    placeholder: example,
  };
  const id = useId();
  const input = useRef<HTMLInputElement>(null);
  const [search, setSearch] = useState<string | null>(null);
  const [active, setActive] = useState(-1);
  const [limit, setLimit] = useState(PAGE_SIZE);
  const list = useRef<HTMLDivElement>(null);
  if (!choices?.size) {
    return (
      <input {...props} className={FORM_FIELD_CLASS} onChange={(e) => onValue(e.target.value)} />
    );
  }

  const open = search !== null;
  const results = open
    ? [...choices.values()].filter((choice) => matches(search, `${choice.title} ${choice.value}`))
    : [];
  const filter = (query: string | null) => {
    setSearch(query);
    setActive(-1);
    setLimit(PAGE_SIZE);
    if (list.current) list.current.scrollTop = 0;
  };
  const pick = (option: FactChoice) => {
    onValue(option.value);
    filter(null);
  };
  const onKey = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (!open) filter("");
      const count = open ? results.length : choices.size;
      if (!count) return;
      const next =
        event.key === "ArrowDown" ? Math.min(active + 1, count - 1) : Math.max(active - 1, 0);
      if (next >= limit) setLimit(limit + PAGE_SIZE);
      setActive(next);
      return;
    }
    if (open && event.key === "Enter") {
      event.preventDefault();
      const option = results[active];
      if (option) pick(option);
      else filter(null);
    }
    if (event.key === "Tab") filter(null);
  };
  return (
    <Popover.Root open={open} onOpenChange={(next) => filter(next ? "" : null)}>
      <Popover.Anchor asChild>
        <div className="relative min-w-0 flex-1">
          <input
            {...props}
            placeholder="Search or type"
            role="combobox"
            aria-controls={open ? id : undefined}
            aria-expanded={open}
            aria-autocomplete="list"
            aria-activedescendant={results[active] ? `${id}-${active}` : undefined}
            autoComplete="off"
            spellCheck={false}
            className={`${FORM_FIELD_CLASS} pr-9`}
            ref={input}
            onFocus={() => filter("")}
            onClick={() => {
              if (!open) filter("");
            }}
            onChange={(event) => {
              filter(event.target.value);
              onValue(event.target.value);
            }}
            onKeyDown={onKey}
          />
          <button
            type="button"
            aria-label={`Choose ${name}`}
            tabIndex={-1}
            className="absolute inset-y-0 right-0 grid w-9 place-items-center text-ink-muted hover:text-ink-primary"
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => {
              input.current?.focus();
              filter(open ? null : "");
            }}
          >
            <ChevronDown className="size-4" aria-hidden />
          </button>
        </div>
      </Popover.Anchor>
      <Popover.Portal>
        <Popover.Content
          ref={list}
          role="listbox"
          id={id}
          aria-label={`Suggestions for ${name}`}
          align="start"
          sideOffset={4}
          collisionPadding={12}
          className="z-[60] max-h-[min(14rem,var(--radix-popover-content-available-height))] w-(--radix-popover-trigger-width) min-w-[min(16rem,85vw)] overflow-y-auto overscroll-contain rounded-md border border-border-default bg-surface-overlay p-1 shadow-lg"
          onOpenAutoFocus={(e) => e.preventDefault()}
          onCloseAutoFocus={(e) => e.preventDefault()}
          onScroll={({ currentTarget: panel }) => {
            if (
              limit < results.length &&
              panel.scrollTop + 2 * panel.clientHeight >= panel.scrollHeight
            )
              setLimit(limit + PAGE_SIZE);
          }}
          onInteractOutside={(e) => {
            if (input.current?.parentElement?.contains(e.target as Node)) e.preventDefault();
          }}
        >
          {results.slice(0, limit).map((option, index) => (
            <button
              type="button"
              role="option"
              key={option.value}
              id={`${id}-${index}`}
              aria-selected={value === option.value}
              aria-setsize={results.length}
              aria-posinset={index + 1}
              tabIndex={-1}
              ref={
                active === index ? (el) => el?.scrollIntoView?.({ block: "nearest" }) : undefined
              }
              data-active={active === index}
              className="flex min-h-10 w-full items-center justify-between gap-2 rounded-sm px-2.5 py-2 text-left text-label font-medium text-ink-primary hover:bg-ctrl-highlight data-[active=true]:bg-tone-accent-bg pointer-coarse:min-h-11"
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => pick(option)}
            >
              <span className="min-w-0 [overflow-wrap:anywhere]">
                <span className="block">{option.title}</span>
                {option.title.toLowerCase() !== option.value.toLowerCase() ? (
                  <span className="block text-caption font-normal text-ink-muted">
                    {option.value}
                  </span>
                ) : null}
              </span>
              {value === option.value ? (
                <Check aria-hidden className="size-4 shrink-0 text-tone-accent-fg" />
              ) : null}
            </button>
          ))}
          {!results.length ? (
            <button
              type="button"
              role="option"
              disabled
              aria-selected={false}
              className="px-2.5 py-2 text-left text-label text-ink-muted"
            >
              No matches. You can enter a pattern.
            </button>
          ) : null}
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}
