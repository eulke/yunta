import { ArrowLeft } from "lucide-react";
import { useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import type {
  ConnectorCatalog,
  ConnectorDescription,
  ConnectorScope,
} from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";
import { type Choice, Picker, type ProjectChoice } from "./Picker";
import {
  projectCount,
  projectsIn,
  type Routes,
  sameRoutes,
  targetKey,
  withScope,
  withSources,
} from "./routes";

function selectedFirst(choices: Choice[], selected: Set<string>) {
  return choices.toSorted((a, b) => Number(selected.has(b.id)) - Number(selected.has(a.id)));
}

export function ScopeDialog({
  item,
  description,
  catalog,
  allowsAll,
  routes,
  sources,
  projects,
  onClose,
  onCloseAutoFocus,
  onBack,
  onApply,
}: {
  item: Choice | ProjectChoice;
  description: ConnectorDescription;
  catalog: ConnectorCatalog;
  allowsAll: boolean;
  routes: Routes;
  sources: Choice[];
  projects: ProjectChoice[];
  onClose: () => void;
  onCloseAutoFocus: (event: Event) => void;
  onBack: (() => void) | null;
  onApply: (routes: Routes) => void;
}) {
  const target = "target" in item ? item.target : null;
  const previous = !target && Object.hasOwn(routes, item.id) ? routes[item.id] : undefined;
  const groups = description.mode === "groups";
  const [kind, setKind] = useState(previous?.kind ?? (groups ? "" : "projects"));
  const [before] = useState(
    () =>
      new Set(
        target
          ? Object.entries(routes)
              .filter(
                ([, scope]) =>
                  scope.kind === "projects" && scope.items.some((t) => targetKey(t) === item.id),
              )
              .map(([id]) => id)
          : previous?.kind === "projects"
            ? previous.items.map(targetKey)
            : [],
      ),
  );
  const [selected, setSelected] = useState(before);
  const [initialTeams] = useState(() => new Set(previous?.kind === "teams" ? previous.items : []));
  const [teams, setTeams] = useState(initialTeams);
  const teamChoices: Choice[] = catalog.teams.map((team) => ({
    id: team.id,
    label: team.name,
    detail: projectCount(team.targets.length),
  }));
  for (const id of initialTeams) {
    if (!teamChoices.some((team) => team.id === id))
      teamChoices.push({ id, label: id, unavailable: true });
  }
  const options = (target ? sources : projects).filter(
    (option) => !option.unavailable || before.has(option.id),
  );
  const scope: ConnectorScope =
    kind === "all"
      ? { kind }
      : kind === "teams"
        ? { kind, items: [...teams] }
        : {
            kind: "projects",
            items: projects
              .filter((project) => selected.has(project.id))
              .map((project) => project.target),
          };
  const total = projectsIn(scope, catalog).length;
  const stale =
    kind === "teams"
      ? teamChoices.some((t) => t.unavailable && teams.has(t.id))
      : kind === "projects" &&
        options.some((option) => option.unavailable && selected.has(option.id));
  const unlink = !groups && before.size > 0 && !selected.size;
  const next = target
    ? withSources(routes, target, selected)
    : withScope(routes, item.id, unlink ? null : scope);
  const disabled =
    stale ||
    !kind ||
    (kind === "all" && !allowsAll) ||
    (groups ? !total : !selected.size && !unlink) ||
    sameRoutes(routes, next);
  const add = `Add ${description.source}`;
  const title = groups
    ? previous
      ? `Edit ${item.label}`
      : add
    : target
      ? `Link ${description.sources}`
      : "Link projects";

  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      onCloseAutoFocus={onCloseAutoFocus}
      title={title}
      maxWidthClass="max-w-[29rem]"
      {...(!groups || !previous ? { description: item.label } : {})}
      footer={
        <div className="flex w-full flex-wrap items-center justify-end gap-2 max-[389px]:gap-1 max-[389px]:[&_button]:px-2">
          {onBack ? (
            <Button variant="ghost" className="mr-auto" onClick={onBack} aria-label="Back">
              <ArrowLeft className="size-4" aria-hidden />
              <span className="max-[389px]:sr-only">Back</span>
            </Button>
          ) : null}
          {previous && groups ? (
            <Button
              variant="ghost"
              className="mr-auto text-tone-danger-fg!"
              onClick={() => onApply(withScope(routes, item.id, null))}
            >
              Remove {description.source}
            </Button>
          ) : null}
          <Button onClick={onClose}>Cancel</Button>
          <Button
            variant={unlink ? "danger" : "primary"}
            disabled={disabled}
            onClick={() => onApply(next)}
          >
            {unlink ? "Unlink" : groups && !previous ? add : "Apply"}
          </Button>
        </div>
      }
    >
      <div className="space-y-3 text-body text-ink-body">
        {groups ? (
          <label className={FORM_LABEL_CLASS}>
            <span>Available projects</span>
            <select
              className={`${FORM_FIELD_CLASS} min-h-10 pointer-coarse:min-h-11 pointer-coarse:text-base`}
              value={kind}
              onChange={(event) => setKind(event.target.value)}
            >
              <option disabled value="">
                Choose projects…
              </option>
              <option value="teams" disabled={!teamChoices.length}>
                Selected teams
              </option>
              <option value="all" disabled={!allowsAll}>
                All projects ({catalog.targets.length})
              </option>
              <option value="projects">Selected projects</option>
            </select>
          </label>
        ) : null}
        {kind === "teams" ? (
          <>
            <p className="text-label font-normal text-ink-muted">
              New projects from these teams are included automatically.
            </p>
            <Picker
              label="Search teams"
              choices={selectedFirst(teamChoices, initialTeams)}
              selected={teams}
              onChange={setTeams}
            />
            <p role="status">{teams.size ? projectCount(total) : "Select one or more teams."}</p>
          </>
        ) : kind === "projects" ? (
          <Picker
            label={target ? `Search ${description.sources}` : "Search projects or teams"}
            choices={selectedFirst(options, before)}
            selected={selected}
            onChange={setSelected}
          />
        ) : (
          <p className="text-label font-normal text-ink-muted">
            {!allowsAll
              ? "This organization requires a selection of teams or projects."
              : kind === "all"
                ? "Includes current and future projects."
                : "Choose teams or individual projects."}{" "}
            Yunta permissions still apply.
          </p>
        )}
        {stale ? (
          <p role="alert" className="text-tone-warning-fg">
            Remove unavailable selections to apply changes.
          </p>
        ) : null}
        {unlink ? (
          <p role="status" className="text-label text-tone-warning-fg">
            Saving removes all links for {item.label}.
          </p>
        ) : null}
      </div>
    </ModalDialog>
  );
}
