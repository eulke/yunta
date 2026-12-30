import { BookMarked, Eye, Info, Pencil, Plus } from "lucide-react";
import { type ReactNode, useRef, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { counted, grouped } from "../../lib/words";
import type {
  ConnectorCatalog,
  ConnectorDescription,
  ConnectorListResult,
  ConnectorPolicy,
  ConnectorScope,
} from "../../protocol/generated";
import { type Choice, Filter, matches, Picker, projectChoices } from "./Picker";
import { Preview } from "./Preview";
import {
  projectCount,
  projectsIn,
  type Routes,
  routeSummary,
  targetKey,
  targetLabel,
  withScope,
} from "./routes";
import { ScopeDialog } from "./ScopeDialog";

/** Keep account controls reachable below the first page on a laptop. */
const ROWS_PER_PAGE = 8;

type Dialog =
  | { kind: "choose" }
  | { kind: "edit"; item: Choice }
  | { kind: "preview"; label: string; scope: ConnectorScope };

function groupLabel(scope: ConnectorScope, catalog: ConnectorCatalog) {
  if (scope.kind === "all") return "All projects";
  if (scope.kind === "projects") return "Selected projects";
  if (scope.items.length > 1) return counted(scope.items.length, "team", "teams");
  return catalog.teams.find((team) => team.id === scope.items[0])?.name ?? "Unavailable team";
}

/** Only the account can clear dangling pairs whose project or source no longer exists. */
function removeUnavailable(routes: Routes, saved: ConnectorPolicy, catalog: ConnectorCatalog) {
  const sources = new Set(saved.sources.map((s) => s.id));
  const destinations = new Set(catalog.targets.map(targetKey));
  const next = new Map<string, ConnectorScope>();
  for (const [id, scope] of Object.entries(routes)) {
    if (!sources.has(id)) continue;
    if (scope.kind !== "projects") {
      next.set(id, scope);
      continue;
    }
    const items = scope.items.filter((t) => destinations.has(targetKey(t)));
    if (items.length) next.set(id, { kind: "projects", items });
  }
  return Object.fromEntries(next);
}

/** A connection lists what the provider grants. Projects choose their own links.
 * Shared channels can instead grant access by team or to every project. */
export function Routing({
  description,
  host,
  routes,
  onChange,
  saved,
  unavailable,
  projectLink,
}: {
  description: ConnectorDescription;
  host: ConnectorListResult;
  routes: Routes;
  onChange: ((routes: Routes) => void) | undefined;
  saved: ConnectorPolicy;
  unavailable: Set<string>;
  projectLink: ReactNode;
}) {
  const { catalog, allows_all, organization } = host;
  const { source, sources: plural, mode } = description;
  const groups = mode === "groups";
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(ROWS_PER_PAGE);
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const addButton = useRef<HTMLButtonElement>(null);
  const editButtons = useRef(new Map<string, HTMLButtonElement>());
  const filter = (value: string) => {
    setQuery(value);
    setLimit(ROWS_PER_PAGE);
  };
  const close = () => setDialog(null);
  const choose = () => setDialog({ kind: "choose" });
  const apply = (next: Routes) => {
    onChange?.(next);
    filter("");
    close();
  };
  const heading =
    source === "project"
      ? `${description.title} ${plural}`
      : plural.charAt(0).toUpperCase() + plural.slice(1);
  const byId = new Map(saved.sources.map(({ id, title }) => [id, title]));
  const linked = new Map(Object.entries(routes));
  const missing = [...linked.keys()].filter((id) => !byId.has(id));
  const showCatalog = !groups && !!onChange;
  const rows = showCatalog
    ? [...linked.keys(), ...[...byId.keys()].filter((id) => !linked.has(id))]
    : [...linked.keys()];
  const matchesQuery = rows.filter((id) => {
    if (!query) return true;
    const scope = linked.get(id);
    const related = scope ? projectsIn(scope, catalog).map(targetLabel) : [];
    return matches(query, [byId.get(id) ?? id, ...related].join(" "));
  });
  const origins = groups ? saved.sources.filter((s) => !linked.has(s.id)) : [];
  const add = `Add ${source}`;

  return (
    <section className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1">
        <div>
          <h2 className="text-base font-semibold tracking-tight text-ink-primary">{heading}</h2>
          {rows.length > 0 && (
            <p className="text-label font-normal text-ink-muted">
              {showCatalog
                ? `${grouped(linked.size - missing.length)} of ${counted(saved.sources.length, source, plural)} linked`
                : routeSummary(description, routes, catalog)}
            </p>
          )}
        </div>
        {showCatalog && projectLink}
        {onChange && origins.length && catalog.targets.length ? (
          <Button
            ref={addButton}
            size="sm"
            variant={linked.size ? "secondary" : "primary"}
            aria-haspopup="dialog"
            onClick={choose}
          >
            <Plus className="size-4" aria-hidden />
            {add}
          </Button>
        ) : null}
      </div>
      {showCatalog && !catalog.targets.length ? (
        <p className="text-body text-ink-muted">
          Add a project in Yunta to link {plural} in Settings → Projects.
        </p>
      ) : null}
      {showCatalog && (unavailable.size > 0 || missing.length > 0) ? (
        <Button size="sm" onClick={() => apply(removeUnavailable(routes, saved, catalog))}>
          Remove unavailable links
        </Button>
      ) : null}
      {rows.length > 6 || query ? (
        <Filter label={`Search ${plural}`} value={query} onChange={filter} />
      ) : null}
      {matchesQuery.length ? (
        <ul
          className="divide-y divide-border-subtle border-y border-border-subtle"
          aria-label={heading}
        >
          {matchesQuery.slice(0, limit).map((id) => {
            const scope = linked.get(id);
            const label = byId.get(id) ?? id;
            const related = scope ? projectsIn(scope, catalog).map(targetLabel) : [];
            const missingSource = !byId.has(id);
            return (
              <li key={id} className="flex items-center justify-between gap-2 py-3 sm:gap-3">
                <div className="flex min-w-0 items-start gap-2.5">
                  {!groups && (
                    <BookMarked className="mt-0.5 size-4 shrink-0 text-ink-muted" aria-hidden />
                  )}
                  <div className="min-w-0 [overflow-wrap:anywhere]">
                    <h3 className="text-title3 text-ink-primary">{label}</h3>
                    {missingSource && (
                      <p className="mt-1 text-label text-tone-warning-fg">
                        Unavailable to this account
                      </p>
                    )}
                    {scope && (
                      <p className="mt-1 text-label font-normal text-ink-muted">
                        {groups
                          ? `${groupLabel(scope, catalog)} · ${projectCount(related.length)}`
                          : related.length > 3 && !unavailable.has(id)
                            ? projectCount(related.length)
                            : related.join(" · ")}
                      </p>
                    )}
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-1">
                  {scope && !missingSource && !unavailable.has(id) && (
                    <Button
                      size="sm"
                      aria-label={`Preview ${label}`}
                      aria-haspopup="dialog"
                      onClick={() => setDialog({ kind: "preview", scope, label })}
                    >
                      <Eye className="size-4 max-[389px]:hidden" aria-hidden /> Preview
                    </Button>
                  )}
                  {groups &&
                    onChange &&
                    (missingSource ? (
                      <Button
                        size="sm"
                        aria-label={`Remove ${label}`}
                        onClick={() => apply(withScope(routes, id, null))}
                      >
                        Remove
                      </Button>
                    ) : (
                      <Button
                        ref={(el) => {
                          if (el) editButtons.current.set(id, el);
                          else editButtons.current.delete(id);
                        }}
                        size="sm"
                        variant="ghost"
                        aria-label={`Edit ${label}`}
                        aria-haspopup="dialog"
                        className="size-9 pointer-coarse:size-11"
                        onClick={() => setDialog({ kind: "edit", item: { id, label } })}
                      >
                        <Pencil className="size-4" aria-hidden />
                      </Button>
                    ))}
                </div>
              </li>
            );
          })}
        </ul>
      ) : (
        <p className="border-y border-border-subtle py-5 text-body text-ink-muted">
          {query
            ? "No matches. Try another name."
            : !onChange
              ? `No ${plural} linked.`
              : !saved.sources.length
                ? `No ${plural} found. Check account access and refresh ${plural}.`
                : !catalog.targets.length
                  ? "Add a project in Yunta, then reload these settings to link it."
                  : `Choose a ${source} and its Yunta projects to start receiving requests.`}
        </p>
      )}
      {matchesQuery.length > limit && (
        <div className="flex items-center justify-between gap-2">
          <span role="status" className="text-label text-ink-muted">
            Showing {grouped(limit)} of {grouped(matchesQuery.length)}
          </span>
          <Button size="sm" onClick={() => setLimit(limit + ROWS_PER_PAGE)}>
            Show more
          </Button>
        </div>
      )}
      <p className="flex items-start gap-2 text-label font-normal text-ink-muted">
        <Info aria-hidden className="mt-0.5 size-4 shrink-0" />
        {groups
          ? "Each person only sees projects they can run in Yunta."
          : `This account can read these ${plural}. Choose which ones send requests in Settings → Projects.`}
      </p>
      {dialog?.kind === "choose" && (
        <ModalDialog
          open
          onOpenChange={close}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            addButton.current?.focus();
          }}
          title={`Choose a ${source}`}
          maxWidthClass="max-w-[29rem]"
          footer={<Button onClick={close}>Cancel</Button>}
        >
          <Picker
            label={`Search ${plural}`}
            choices={origins.map(({ id, title }) => ({ id, label: title }))}
            onPick={(id) => setDialog({ kind: "edit", item: { id, label: byId.get(id) ?? id } })}
          />
        </ModalDialog>
      )}
      {dialog?.kind === "edit" && (
        <ScopeDialog
          item={dialog.item}
          description={description}
          catalog={catalog}
          allowsAll={allows_all}
          routes={routes}
          projects={projectChoices(catalog.targets, catalog)}
          onApply={apply}
          onClose={close}
          onCloseAutoFocus={(event) => {
            const button = editButtons.current.get(dialog.item.id) ?? addButton.current;
            if (button) {
              event.preventDefault();
              button.focus();
            }
          }}
          onBack={linked.has(dialog.item.id) ? null : choose}
        />
      )}
      {dialog?.kind === "preview" && (
        <Preview
          label={dialog.label}
          scope={dialog.scope}
          organization={organization}
          catalog={catalog}
          onClose={close}
        />
      )}
    </section>
  );
}
