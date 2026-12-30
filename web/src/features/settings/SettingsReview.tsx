import { ArrowRight, ChevronRight } from "lucide-react";
import { type ReactNode, useState } from "react";
import { Button } from "../../components/ui";
import type { ConfigField, ConfigForm } from "../../protocol/generated";
import { named, nestedLabels, otherSettings, titleOf } from "./SettingsFields";
import { displayValue } from "./settingsChoices";
import { at, record } from "./useSettingsForm";

type Change = {
  path: string[];
  section: string;
  label: string;
  from?: string;
  to: string;
};

function reviewValue(field: ConfigField, value: unknown) {
  if (value === undefined) {
    const fallback = field.rules?.inherited;
    return fallback == null ? "Default" : `${displayValue(field, fallback) || "Empty"} (default)`;
  }
  if (Array.isArray(value)) {
    if (value.some((item) => typeof item !== "string")) return null;
    return displayValue(field, value.join(", "));
  }
  if (value === null || typeof value === "object") return null;
  return displayValue(field, String(value)) || "Empty";
}

function entryChange(labels: Record<string, string>, before: unknown, after: unknown) {
  if (before === undefined) return "Added";
  if (after === undefined) return "Removed";
  if (typeof before === "string" && typeof after === "string") return labels.cmd ?? "Edited";
  const edited = Object.entries(labels)
    .filter(([key]) => JSON.stringify(at(before, [key])) !== JSON.stringify(at(after, [key])))
    .map(([, label]) => label);
  return edited.join(" · ") || "Edited";
}

/** Only summarize what the form can name. A source edit or an unknown field needs the exact file comparison. */
function changes(before: ConfigForm, after: ConfigForm): Change[] {
  const extra = (form: ConfigForm) => JSON.stringify(otherSettings(form.values, form.fields));
  if (extra(before) !== extra(after)) return [];
  const rows: Change[] = [];
  for (const field of after.fields) {
    const { path, section, label } = field;
    const previous = at(before.values, path);
    const next = at(after.values, path);
    if (JSON.stringify(previous) === JSON.stringify(next)) continue;
    const from = reviewValue(field, previous);
    const to = reviewValue(field, next);
    if (from === null || to === null || from === to) return [];
    rows.push({ path, section, label, from, to });
  }
  for (const group of named) {
    const was = record(at(before.values, [group]));
    const now = record(at(after.values, [group]));
    for (const label of new Set([...Object.keys(was), ...Object.keys(now)])) {
      const path = [group, label];
      const previous = at(was, [label]);
      const next = at(now, [label]);
      if (JSON.stringify(previous) === JSON.stringify(next)) continue;
      if (group === "assignments") {
        rows.push({
          path,
          section: titleOf(group),
          label,
          from: typeof previous === "string" ? previous : "Default",
          to: typeof next === "string" ? next : "Default",
        });
        continue;
      }
      const to = entryChange(nestedLabels[group], previous, next);
      rows.push({ path, section: titleOf(group), label, to });
    }
  }
  return rows;
}

export function SettingsReview({
  before,
  after,
  children,
}: {
  before: ConfigForm | undefined;
  after: ConfigForm | undefined;
  children: ReactNode;
}) {
  const [expanded, setExpanded] = useState(false);
  const rows = before && after ? changes(before, after) : [];
  if (!rows.length) return children;
  return (
    <div className="space-y-3">
      <ul
        aria-label="Changed settings"
        className="divide-y divide-border-subtle border-y border-border-subtle"
      >
        {rows.map(({ path, section, label, from, to }) => (
          <li
            key={JSON.stringify(path)}
            className="grid min-w-0 gap-1 py-3 text-body [overflow-wrap:anywhere] sm:grid-cols-[2fr_3fr] sm:items-center sm:gap-5"
          >
            <div>
              <div className="font-medium text-ink-primary">{label}</div>
              <div className="text-caption text-ink-muted">{section}</div>
            </div>
            <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 sm:justify-end">
              {from ? (
                <>
                  <span className="text-ink-muted">
                    <span className="sr-only">From </span>
                    {from}
                  </span>
                  <ArrowRight className="size-4 shrink-0 text-ink-muted" aria-hidden />
                  <span className="sr-only">to </span>
                </>
              ) : null}
              <span className="font-medium text-ink-primary">{to}</span>
            </div>
          </li>
        ))}
      </ul>
      <Button
        variant="ghost"
        size="sm"
        className="-ml-3"
        aria-expanded={expanded}
        onClick={() => setExpanded(!expanded)}
      >
        <ChevronRight className={expanded ? "size-4 rotate-90" : "size-4"} aria-hidden />
        {expanded ? "Hide YAML changes" : "Show YAML changes"}
      </Button>
      {expanded ? children : null}
    </div>
  );
}
