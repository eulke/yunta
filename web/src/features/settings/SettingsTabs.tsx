import { ChevronDown, Search, X } from "lucide-react";
import { type ReactNode, useId, useRef } from "react";
import { inputStyle } from "./SettingsValues";
import type { SettingsTopic } from "./settingsTopics";
import "./settings-layout.css";

type Topic = SettingsTopic["key"];

export function SettingsTabs({
  topics,
  active,
  choose,
  filter,
  setFilter,
  matches,
  children,
}: {
  topics: { key: Topic; label: string }[];
  active: Topic;
  choose: (key: Topic) => void;
  filter: string;
  setFilter: (value: string) => void;
  matches: number;
  children: ReactNode;
}) {
  const id = useId();
  const search = useRef<HTMLInputElement>(null);
  const searching = Boolean(filter.trim());
  const clear = () => {
    setFilter("");
    search.current?.focus();
  };
  return (
    <div className="settings-topics" data-many={topics.length > 5 || undefined}>
      <div className="settings-tools">
        {searching ? (
          <div role="status" className="min-w-0 text-label text-ink-muted">
            {matches
              ? matches === 1
                ? "1 matching section"
                : `${matches} matching sections`
              : "No matching settings"}
          </div>
        ) : (
          <>
            <div role="tablist" aria-label="Settings sections" className="settings-tabs">
              {topics.map(({ key, label }, index) => (
                <button
                  key={key}
                  type="button"
                  role="tab"
                  id={`${id}-tab-${key}`}
                  aria-selected={active === key}
                  aria-controls={`${id}-panel-${key}`}
                  tabIndex={active === key ? 0 : -1}
                  onClick={() => choose(key)}
                  onKeyDown={(event) => {
                    const next = {
                      ArrowRight: (index + 1) % topics.length,
                      ArrowLeft: (index + topics.length - 1) % topics.length,
                      Home: 0,
                      End: topics.length - 1,
                    }[event.key];
                    if (next === undefined || event.metaKey || event.altKey || event.ctrlKey)
                      return;
                    event.preventDefault();
                    const item = topics[next];
                    if (!item) return;
                    choose(item.key);
                    document
                      .getElementById(`${id}-tab-${item.key}`)
                      ?.focus({ preventScroll: true });
                  }}
                >
                  {label}
                </button>
              ))}
            </div>
            <div className="settings-compact settings-select relative">
              <select
                className={inputStyle}
                aria-label="Configuration category"
                value={active}
                onChange={(event) => {
                  const item = topics.find((t) => t.key === event.currentTarget.value);
                  if (item) choose(item.key);
                }}
              >
                {topics.map(({ key, label }) => (
                  <option key={key} value={key}>
                    {label}
                  </option>
                ))}
              </select>
              <ChevronDown
                aria-hidden
                className="pointer-events-none absolute right-3 top-1/2 size-4 -translate-y-1/2 text-ink-muted"
              />
            </div>
          </>
        )}
        <div className="settings-find">
          <Search
            className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-ink-muted"
            aria-hidden
          />
          <input
            ref={search}
            className={`${inputStyle} pl-8 pr-8`}
            type="search"
            aria-label="Search settings"
            placeholder="Search"
            value={filter}
            onKeyDown={(event) => {
              if (event.key === "Escape" && filter) {
                event.preventDefault();
                clear();
              }
            }}
            onChange={(event) => setFilter(event.currentTarget.value)}
          />
          {filter && (
            <button
              type="button"
              aria-label="Clear search"
              className="absolute inset-y-0 right-0 my-auto flex size-9 cursor-pointer items-center justify-center rounded-sm text-ink-muted hover:text-ink-primary"
              onClick={clear}
            >
              <X className="size-4" aria-hidden />
            </button>
          )}
        </div>
      </div>
      <div
        className="group/settings"
        data-single={searching || matches > 1 ? undefined : ""}
        {...(searching
          ? { role: "region", "aria-label": "Search results" }
          : {
              role: "tabpanel",
              "aria-label": topics.find((topic) => topic.key === active)?.label,
              id: `${id}-panel-${active}`,
            })}
      >
        {children}
      </div>
      {!searching &&
        topics
          .filter((topic) => topic.key !== active)
          .map(({ key, label }) => (
            <div key={key} id={`${id}-panel-${key}`} role="tabpanel" aria-label={label} hidden />
          ))}
    </div>
  );
}
