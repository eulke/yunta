import { AlertTriangle } from "lucide-react";
import { type DecisionPlace, isReviewablePlace } from "./DecisionPlaces";

export function PlaceRailList({
  places,
  activePlaceId,
  openedPlaces,
  onSelect,
}: {
  places: readonly DecisionPlace[];
  activePlaceId: string;
  openedPlaces: readonly string[];
  onSelect: (id: string) => void;
}) {
  const groups: Array<{ key: string; title?: string; items: readonly DecisionPlace[] }> = [
    { key: "primary", items: places.filter((p) => p.group === "primary") },
    { key: "tasks", title: "Tasks", items: places.filter((p) => p.group === "tasks") },
    { key: "files", title: "Changed files", items: places.filter((p) => p.group === "files") },
    { key: "says", title: "What it says", items: places.filter((p) => p.group === "says") },
    { key: "you", title: "What you say", items: places.filter((p) => p.group === "you") },
  ];

  return (
    <nav className="space-y-3">
      {groups.map((group) => {
        if (group.items.length === 0) return null;
        return (
          <div key={group.key}>
            {group.title ? (
              <p className="px-2 pb-1 text-caption font-medium text-ink-muted">{group.title}</p>
            ) : null}
            <ul className="space-y-0.5">
              {group.items.map((place) => {
                const active = place.id === activePlaceId;
                const opened = openedPlaces.includes(place.id);
                return (
                  <li key={place.id}>
                    <button
                      type="button"
                      onClick={() => onSelect(place.id)}
                      aria-current={active ? "page" : undefined}
                      className={`flex w-full items-center justify-between gap-2 rounded-sm px-2 py-1.5 text-left text-label transition-colors cursor-pointer ${
                        active
                          ? "bg-ctrl-selected text-ink-primary font-medium"
                          : "text-ink-body hover:bg-ctrl-highlight hover:text-ink-primary"
                      }`}
                    >
                      <span className="flex items-center gap-1.5 min-w-0 truncate">
                        {place.indexNumber ? (
                          <span className="font-mono text-caption text-ink-muted tabular-nums">
                            {place.indexNumber}.
                          </span>
                        ) : null}
                        <span className="truncate">{place.label}</span>
                      </span>

                      <span className="flex items-center gap-1 shrink-0">
                        {place.caution ? (
                          <AlertTriangle
                            aria-label="Attention needed"
                            className="h-3.5 w-3.5 text-tone-warning-fg"
                          />
                        ) : null}
                        {place.noteCount > 0 ? (
                          <span className="inline-flex items-center gap-0.5 rounded-full bg-tone-warning-bg px-1.5 text-caption text-tone-warning-fg tabular-nums">
                            {place.noteCount}
                          </span>
                        ) : place.badge ? (
                          <span className="text-caption text-ink-muted tabular-nums">
                            {place.badge}
                          </span>
                        ) : !opened && isReviewablePlace(place) ? (
                          <span
                            title="Not opened yet"
                            className="h-1.5 w-1.5 rounded-full bg-tone-accent-solid"
                          />
                        ) : null}
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          </div>
        );
      })}
    </nav>
  );
}
