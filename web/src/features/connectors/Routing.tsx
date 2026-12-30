import { BookMarked, ChevronDown, Eye, FolderClosed, Info, Pencil, Plus } from "lucide-react";
import { useRef, useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { counted } from "../../lib/words";
import type {
  ConnectorCatalog,
  ConnectorDescription,
  ConnectorListResult,
  ConnectorPolicy,
  ConnectorScope,
} from "../../protocol/generated";
import { type Choice, Filter, matches, Picker, type ProjectChoice, projectChoices } from "./Picker";
import { Preview } from "./Preview";
import {
  projectCount,
  projectsIn,
  type Routes,
  routeSummary,
  targetKey,
  targetLabel,
  withScope,
  withSources,
} from "./routes";
import { ScopeDialog } from "./ScopeDialog";

type Dialog =
  | { kind: "choose" }
  | { kind: "edit"; item: Choice | ProjectChoice; fromChooser: boolean }
  | { kind: "preview"; label: string; scope: ConnectorScope };

function groupLabel(scope: ConnectorScope, catalog: ConnectorCatalog) {
  if (scope.kind === "all") return "All projects";
  if (scope.kind === "projects") return "Selected projects";
  if (scope.items.length > 1) return counted(scope.items.length, "team", "teams");
  return catalog.teams.find((team) => team.id === scope.items[0])?.name ?? "Unavailable team";
}

export function Routing({
  description,
  host,
  routes,
  onChange,
  saved,
  unavailable,
}: {
  description: ConnectorDescription;
  host: ConnectorListResult;
  routes: Routes;
  onChange: ((routes: Routes) => void) | undefined;
  saved: ConnectorPolicy;
  unavailable: Set<string>;
}) {
  const { catalog, allows_all, organization } = host;
  const { sources } = saved;
  const [byProject, setByProject] = useState(false);
  const [query, setQuery] = useState("");
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const addButton = useRef<HTMLButtonElement>(null);
  const editButtons = useRef(new Map<string, HTMLButtonElement>());
  const links = description.mode === "links";
  const { source, sources: plural } = description;
  const add = links ? "Add link" : `Add ${source}`;
  const heading =
    source === "project"
      ? `${description.title} ${plural}`
      : plural.charAt(0).toUpperCase() + plural.slice(1);
  const sourceChoices: Choice[] = sources.map(({ id, title }) => ({ id, label: title }));
  const names = new Map(sources.map(({ id, title }) => [id, title]));
  const forward = new Map(Object.entries(routes));
  for (const id of forward.keys()) {
    if (names.has(id)) continue;
    const label = id;
    names.set(id, label);
    sourceChoices.push({ id, label, unavailable: true });
  }
  const projects: ProjectChoice[] = projectChoices(catalog.targets, catalog);
  const known = new Set(projects.map(({ id }) => id));
  const reverse = new Map<string, string[]>();
  for (const [id, scope] of forward) {
    if (scope.kind !== "projects") continue;
    for (const target of scope.items) {
      const key = targetKey(target);
      if (!known.has(key)) {
        known.add(key);
        projects.push({ id: key, label: targetLabel(target), target, unavailable: true });
      }
      const linked = reverse.get(key) ?? [];
      linked.push(id);
      reverse.set(key, linked);
    }
  }
  const choices: (Choice | ProjectChoice)[] = byProject ? projects : sourceChoices;
  const rows = choices.filter(({ id }) => (byProject ? reverse.has(id) : forward.has(id)));
  const origins = choices.filter((item) => !item.unavailable && (links || !forward.has(item.id)));
  const projectSearch = "Search projects or teams";
  const sourceSearch = `Search ${plural}`;
  const Icon = byProject ? FolderClosed : BookMarked;
  const close = () => setDialog(null);
  const choose = () => setDialog({ kind: "choose" });
  const apply = (next: Routes) => {
    onChange?.(next);
    setQuery("");
    close();
  };
  const rendered = rows.flatMap((item) => {
    const scope = byProject ? undefined : forward.get(item.id);
    const related = scope
      ? projectsIn(scope, catalog).map(targetLabel)
      : (reverse.get(item.id) ?? []).map((id) => names.get(id) ?? id);
    const summary = byProject
      ? counted(related.length, source, plural)
      : projectCount(related.length);
    const group = !links && scope ? groupLabel(scope, catalog) : "";
    if (!matches(query, [item.label, group, ...related].join(" "))) return [];
    const missing = item.unavailable;
    const edit = links ? `Edit links for ${item.label}` : `Edit ${item.label}`;
    return [
      <li key={item.id} className="flex items-center justify-between gap-2 py-4 sm:gap-3">
        <div className="flex min-w-0 items-start gap-2.5">
          {links ? (
            <Icon className="mt-0.5 hidden size-4 shrink-0 text-ink-muted sm:block" aria-hidden />
          ) : null}
          <div className="min-w-0">
            <h3 className="text-title3 text-ink-primary">{item.label}</h3>
            {missing ? (
              <p className="mt-1 text-label text-tone-warning-fg">
                {byProject ? "Project unavailable" : "Unavailable to this account"}
              </p>
            ) : !byProject && unavailable.has(item.id) ? (
              <p className="mt-1 text-label text-tone-warning-fg">Review destinations</p>
            ) : null}
            <div className="mt-1 text-label font-normal text-ink-muted">
              {group ? (
                `${group} · ${summary}`
              ) : related.length > 3 ? (
                <details className="group">
                  <summary className="inline-flex cursor-pointer items-center gap-1 text-tone-accent-fg hover:underline pointer-coarse:min-h-11">
                    {summary}
                    <ChevronDown aria-hidden className="size-3.5 group-open:rotate-180" />
                  </summary>
                  <p>{related.join(" · ")}</p>
                </details>
              ) : (
                related.join(" · ")
              )}
            </div>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-0.5 sm:gap-2">
          {missing ? (
            onChange ? (
              <Button
                size="sm"
                aria-label={`Remove ${item.label}`}
                onClick={() =>
                  apply(
                    "target" in item
                      ? withSources(routes, item.target, new Set())
                      : withScope(routes, item.id, null),
                  )
                }
              >
                Remove
              </Button>
            ) : null
          ) : (
            <>
              {scope && !unavailable.has(item.id) ? (
                <Button
                  size="sm"
                  aria-label={`Preview ${item.label}`}
                  aria-haspopup="dialog"
                  onClick={() => setDialog({ kind: "preview", scope, label: item.label })}
                >
                  <Eye className="size-4 max-[389px]:hidden" aria-hidden /> Preview
                </Button>
              ) : null}
              {onChange ? (
                <Button
                  ref={(button) => {
                    if (button) editButtons.current.set(item.id, button);
                    else editButtons.current.delete(item.id);
                  }}
                  size="sm"
                  variant="ghost"
                  aria-label={edit}
                  title={edit}
                  aria-haspopup="dialog"
                  className="size-9 pointer-coarse:size-11"
                  onClick={() => setDialog({ kind: "edit", item, fromChooser: false })}
                >
                  <Pencil className="size-4 shrink-0" aria-hidden />
                </Button>
              ) : null}
            </>
          )}
        </div>
      </li>,
    ];
  });

  return (
    <section className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-base font-semibold tracking-tight text-ink-primary">
          {links ? `${heading} & Yunta projects` : heading}
        </h2>
        {onChange && origins.length && sources.length && catalog.targets.length ? (
          <Button
            ref={addButton}
            size="sm"
            variant={rows.length ? "secondary" : "primary"}
            aria-haspopup="dialog"
            onClick={choose}
          >
            <Plus className="size-4" aria-hidden />
            {add}
          </Button>
        ) : null}
      </div>
      {links ? (
        <div className="flex flex-wrap items-center justify-between gap-2">
          <fieldset
            aria-label="Group links"
            className="flex w-full gap-0.5 rounded-md bg-surface-subtle p-0.5 sm:w-auto"
          >
            {[false, true].map((project) => (
              <Button
                key={String(project)}
                variant="ghost"
                size="sm"
                aria-pressed={byProject === project}
                className="flex-1 whitespace-nowrap aria-pressed:bg-surface-raised aria-pressed:border-border-subtle aria-pressed:text-tone-accent-fg aria-pressed:font-semibold"
                onClick={() => {
                  setByProject(project);
                  setQuery("");
                }}
              >
                By{" "}
                {project
                  ? source === "project"
                    ? "Yunta project"
                    : "project"
                  : source === "project"
                    ? `${description.title} project`
                    : source}
              </Button>
            ))}
          </fieldset>
          {rows.length ? (
            <p className="text-label font-normal text-ink-muted">
              {routeSummary(description, routes, catalog)}
            </p>
          ) : null}
        </div>
      ) : (
        <p className="text-body text-ink-muted">
          People choose projects privately for each request in {description.title}.
        </p>
      )}
      {rows.length > 6 ? (
        <Filter label={links ? "Search links" : sourceSearch} value={query} onChange={setQuery} />
      ) : null}
      {rendered.length ? (
        <ul
          className="divide-y divide-border-subtle border-y border-border-subtle"
          aria-label={byProject ? "Linked projects" : `Linked ${plural}`}
        >
          {rendered}
        </ul>
      ) : (
        <p className="border-y border-border-subtle py-5 text-body text-ink-muted">
          {query
            ? "No matches. Try another name."
            : !onChange
              ? `No ${plural} linked.`
              : !sources.length
                ? `No ${plural} found. Check account access and refresh ${plural}.`
                : !catalog.targets.length
                  ? "Add a project in Yunta, then reload these settings to link it."
                  : !Object.keys(saved.routes).length
                    ? `Choose a ${source} and its Yunta projects to start receiving requests.`
                    : `No ${plural} linked. Saving without links pauses requests.`}
        </p>
      )}
      <p className="flex items-start gap-2 text-label font-normal text-ink-muted">
        <Info aria-hidden className="mt-0.5 size-4 shrink-0" />
        {links
          ? "Links allow requests. Runs start only on request or when a rule matches."
          : "Each person only sees projects they can run in Yunta."}
      </p>
      {dialog?.kind === "choose" ? (
        <ModalDialog
          open
          onOpenChange={close}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            addButton.current?.focus();
          }}
          title={`Choose a ${byProject ? "Yunta project" : source}`}
          maxWidthClass="max-w-[29rem]"
          footer={<Button onClick={close}>Cancel</Button>}
        >
          <Picker
            label={byProject ? projectSearch : sourceSearch}
            choices={origins}
            onPick={(id) => {
              const item = origins.find((choice) => choice.id === id);
              if (item) setDialog({ kind: "edit", item, fromChooser: true });
            }}
          />
        </ModalDialog>
      ) : null}
      {dialog?.kind === "edit" ? (
        <ScopeDialog
          item={dialog.item}
          description={description}
          catalog={catalog}
          allowsAll={allows_all}
          routes={routes}
          sources={sourceChoices}
          projects={projects}
          onApply={apply}
          onClose={close}
          onCloseAutoFocus={(event) => {
            const button = editButtons.current.get(dialog.item.id) ?? addButton.current;
            if (button) {
              event.preventDefault();
              button.focus();
            }
          }}
          onBack={dialog.fromChooser ? choose : null}
        />
      ) : null}
      {dialog?.kind === "preview" ? (
        <Preview
          label={dialog.label}
          scope={dialog.scope}
          organization={organization}
          catalog={catalog}
          onClose={close}
        />
      ) : null}
    </section>
  );
}
