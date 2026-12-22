import { Plus, X } from "lucide-react";
import { useId, useState } from "react";
import { Button, TonePill } from "../../components/ui";

export const FORM_FIELD_CLASS =
  "w-full min-w-0 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus-visible:outline-border-focus";
export const FORM_LABEL_CLASS = "block space-y-1 text-label text-ink-primary";
export const FORM_HINT_CLASS = "text-caption text-ink-muted";

export function slugifyId(name: string): string {
  return name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 64);
}

export function Choices({
  title,
  values,
  selected,
  onChange,
  disabled = false,
}: {
  title: string;
  values: string[];
  selected: string[];
  onChange: (ids: string[]) => void;
  disabled?: boolean;
}) {
  const [filter, setFilter] = useState("");
  const choices = Array.from(new Set([...values, ...selected]));
  const visible = choices.filter((id) => id.toLowerCase().includes(filter.trim().toLowerCase()));
  return (
    <fieldset disabled={disabled} className="min-w-0 space-y-2">
      <legend className="text-label text-ink-primary">
        {title} · {selected.length} selected
      </legend>
      {choices.length > 6 ? (
        <input
          type="search"
          aria-label={`Filter ${title.toLowerCase()}`}
          className={FORM_FIELD_CLASS}
          placeholder="Filter…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      ) : null}
      <div className="max-h-40 overflow-auto rounded-sm border border-border-subtle divide-y divide-border-subtle">
        {visible.length === 0 ? (
          <p className="p-2 text-caption text-ink-muted">
            {filter ? "No matches" : "None available"}
          </p>
        ) : null}
        {visible.map((id) => (
          <label
            key={id}
            className={`flex items-center gap-2 px-3 py-2 text-label ${
              disabled ? "opacity-65 cursor-not-allowed" : "cursor-pointer hover:bg-ctrl-highlight"
            }`}
          >
            <input
              type="checkbox"
              disabled={disabled}
              checked={selected.includes(id)}
              onChange={(e) =>
                onChange(e.target.checked ? [...selected, id] : selected.filter((v) => v !== id))
              }
            />
            <span className="break-all">{id}</span>
          </label>
        ))}
      </div>
    </fieldset>
  );
}

export function TagListInput({
  label,
  hint,
  placeholder,
  values,
  onChange,
  addLabel = "Add",
  disabled = false,
  suggestions,
}: {
  label: string;
  hint?: string;
  placeholder?: string;
  values: string[];
  onChange: (next: string[]) => void;
  addLabel?: string;
  disabled?: boolean;
  suggestions?: string[];
}) {
  const inputId = useId();
  const listId = useId();
  const [draft, setDraft] = useState("");

  const commit = () => {
    const parts = draft
      .split(",")
      .map((part) => part.trim())
      .filter((part) => part.length > 0);
    if (parts.length === 0) return;
    const next = Array.from(new Set([...values, ...parts]));
    onChange(next);
    setDraft("");
  };

  return (
    <div className="space-y-1.5">
      <label htmlFor={inputId} className="block text-label text-ink-primary">
        {label}
      </label>
      {hint ? <p className={FORM_HINT_CLASS}>{hint}</p> : null}
      <div className="flex items-center gap-2">
        <input
          id={inputId}
          type="text"
          disabled={disabled}
          list={suggestions && suggestions.length > 0 ? listId : undefined}
          placeholder={placeholder}
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              commit();
            }
          }}
          className={FORM_FIELD_CLASS}
        />
        <Button
          size="sm"
          variant="secondary"
          disabled={disabled || draft.trim().length === 0}
          onClick={commit}
        >
          <Plus className="h-3.5 w-3.5" />
          {addLabel}
        </Button>
      </div>
      {suggestions && suggestions.length > 0 ? (
        <datalist id={listId}>
          {suggestions.map((item) => (
            <option key={item} value={item} />
          ))}
        </datalist>
      ) : null}
      {values.length > 0 ? (
        <div className="flex flex-wrap gap-1.5 pt-1">
          {values.map((item) => (
            <TonePill key={item} tone="neutral" className="pr-1">
              <span className="font-mono break-all">{item}</span>
              {!disabled ? (
                <button
                  type="button"
                  aria-label={`Remove ${item}`}
                  onClick={() => onChange(values.filter((v) => v !== item))}
                  className="ml-0.5 rounded-full p-0.5 text-ink-muted hover:bg-ctrl-active hover:text-ink-primary cursor-pointer"
                >
                  <X className="h-3 w-3" />
                </button>
              ) : null}
            </TonePill>
          ))}
        </div>
      ) : null}
    </div>
  );
}
