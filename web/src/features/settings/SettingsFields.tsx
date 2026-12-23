import { useLocation } from "@tanstack/react-router";
import { Search } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui";
import type { Config, ConfigField } from "../../protocol/generated";
import { ExecutionSettings, type Group, groups } from "./ExecutionSettings";
import { ExtraValues, inputStyle, SettingValue } from "./SettingsValues";
import { at, type Change, record } from "./useSettingsForm";

const named = Object.keys(groups) as Group[];

function remaining(values: unknown, known: string[][]): Record<string, unknown> {
  const other: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(record(values))) {
    const matches = known.filter((path) => path[0] === key);
    if (matches.some((path) => path.length === 1)) continue;
    const child = matches.length
      ? remaining(
          value,
          matches.map((path) => path.slice(1)),
        )
      : value;
    if (!matches.length || Object.keys(record(child)).length)
      Object.defineProperty(other, key, { value: child, enumerable: true });
  }
  return other;
}

export function SettingsFields({
  fields,
  values,
  effective,
  personal,
  canEdit,
  change,
  workspacePreview,
}: {
  fields: ConfigField[];
  values: unknown;
  effective: Config | null;
  personal: boolean;
  canEdit: boolean;
  change: Change;
  workspacePreview: (branch: string | undefined, worktree: string | undefined) => ReactNode;
}) {
  const extra = remaining(values, [
    ...fields.map((f) => f.path),
    ...named.map((group) => [group]),
    ["version"],
  ]);
  const sections = Array.from(
    new Set([
      ...fields.slice(0, 1).map((f) => f.section),
      ...named.map((group) => groups[group].title),
      ...fields.map((f) => f.section),
      ...(Object.keys(extra).length ? ["Other settings"] : []),
    ]),
  );
  const hash = useLocation({ select: (location) => location.hash });
  const sectionRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (hash === "runners") sectionRef.current?.scrollIntoView?.({ block: "start" });
  }, [hash]);
  const [chosen, choose] = useState(hash === "runners" ? "Runners" : sections[0]);
  const [filter, setFilter] = useState("");
  const query = filter.trim().toLowerCase();
  const selected = chosen && sections.includes(chosen) ? chosen : sections[0];
  const pick = (section: string) => {
    choose(section);
    setFilter("");
  };
  const matches = (...parts: string[]) => parts.some((part) => part.toLowerCase().includes(query));
  const visible = fields.filter((field) =>
    matches(field.section, field.label, field.description, field.path.join(".")),
  );
  const results = sections.filter((section) => {
    if (!query) return section === selected;
    const group = named.find((key) => groups[key].title === section);
    if (group)
      return matches(section, groups[group].intro, ...Object.keys(record(at(values, [group]))));
    return section === "Other settings"
      ? matches(section, ...Object.keys(extra))
      : visible.some((f) => f.section === section);
  });
  const template = (name: string) => {
    const field = fields.find(
      (f) => f.path[0] === "workspace" && f.path[1] === name && f.path[2] !== "edit_template",
    );
    if (!field) return undefined;
    const value = at(values, field.path);
    return typeof value === "string" ? value : (field.effective ?? undefined);
  };
  return (
    <div
      ref={sectionRef}
      className="grid min-w-0 gap-4 scroll-mt-20 rounded-lg border border-border-subtle bg-surface-canvas p-3 [overflow-wrap:anywhere] md:grid-cols-[11rem_minmax(0,1fr)] md:gap-6 md:p-4"
    >
      <div className="min-w-0 space-y-2">
        <div className="relative">
          <Search
            className="absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-ink-muted"
            aria-hidden
          />
          <input
            className={`${inputStyle} pl-8`}
            type="search"
            aria-label="Search settings"
            placeholder="Find a setting"
            value={filter}
            onChange={(e) => setFilter(e.currentTarget.value)}
          />
        </div>
        <nav aria-label="Configuration categories" className="hidden md:block">
          {sections.map((section) => (
            <button
              type="button"
              key={section}
              onClick={() => pick(section)}
              aria-current={!query && section === selected ? "true" : undefined}
              className="w-full cursor-pointer rounded-md px-2.5 py-2 text-left text-label text-ink-body hover:bg-ctrl-highlight aria-current:bg-tone-accent-bg aria-current:font-semibold aria-current:text-tone-accent-fg"
            >
              {section}
            </button>
          ))}
        </nav>
        <select
          aria-label="Configuration category"
          className={`${inputStyle} md:hidden`}
          value={query ? "" : selected}
          onChange={(e) => pick(e.currentTarget.value)}
        >
          {query ? (
            <option disabled value="">
              Search results
            </option>
          ) : null}
          {sections.map((section) => (
            <option key={section} value={section}>
              {section}
            </option>
          ))}
        </select>
      </div>
      <div className="min-w-0 space-y-4">
        {query ? (
          <div
            className="flex flex-wrap items-center justify-between gap-2 text-label text-ink-muted"
            role="status"
          >
            <span>
              {results.length ? `Matching categories · ${results.length}` : "No matching settings"}
            </span>
            <Button size="sm" variant="ghost" onClick={() => setFilter("")}>
              Clear search
            </Button>
          </div>
        ) : null}
        {results.map((section) => {
          const group = named.find((key) => groups[key].title === section);
          return (
            <section key={section} aria-label={`${section} settings`} className="min-w-0">
              <fieldset className="min-w-0" disabled={!canEdit && !group}>
                {group ? (
                  <ExecutionSettings
                    group={group}
                    values={values}
                    effective={effective}
                    personal={personal}
                    change={change}
                    canEdit={canEdit}
                  />
                ) : (
                  <>
                    <h3 className="text-body font-semibold text-ink-primary">{section}</h3>
                    {section === "Other settings" ? (
                      <ExtraValues values={extra} change={change} />
                    ) : (
                      <div className="divide-y divide-border-subtle">
                        {visible
                          .filter((field) => field.section === section)
                          .map((field) => (
                            <SettingValue
                              key={JSON.stringify(field.path)}
                              field={field}
                              values={values}
                              change={change}
                              inherit
                            />
                          ))}
                      </div>
                    )}
                  </>
                )}
              </fieldset>
              {section === "Workspace"
                ? workspacePreview(template("branch"), template("worktree"))
                : null}
              {section === "Integrations" ? (
                <p className="border-t border-border-subtle pt-3 text-caption text-ink-muted">
                  Yunta does not accept hooks or custom MCP servers here.
                  {!personal
                    ? " Secret sources, the proxy and CA bundle belong in trusted settings such as Personal."
                    : ""}
                </p>
              ) : null}
            </section>
          );
        })}
      </div>
    </div>
  );
}
