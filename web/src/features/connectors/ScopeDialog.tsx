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
  targetLabel,
  withScope,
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
  projects,
  onClose,
  onCloseAutoFocus,
  onBack,
  onApply,
}: {
  item: Choice;
  description: ConnectorDescription;
  catalog: ConnectorCatalog;
  allowsAll: boolean;
  routes: Routes;
  projects: ProjectChoice[];
  onClose: () => void;
  onCloseAutoFocus: (event: Event) => void;
  onBack: (() => void) | null;
  onApply: (routes: Routes) => void;
}) {
  const previous = Object.hasOwn(routes, item.id) ? routes[item.id] : undefined;
  const [kind, setKind] = useState(previous?.kind ?? "");
  const [before] = useState(
    () => new Set(previous?.kind === "projects" ? previous.items.map(targetKey) : []),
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
  const options = [...projects];
  if (previous?.kind === "projects") {
    const current = new Set(projects.map((p) => p.id));
    for (const target of previous.items) {
      const id = targetKey(target);
      if (!current.has(id))
        options.push({ id, label: targetLabel(target), target, unavailable: true });
    }
  }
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
  const next = withScope(routes, item.id, scope);
  const disabled =
    stale || !kind || (kind === "all" && !allowsAll) || !total || sameRoutes(routes, next);
  const add = `Add ${description.source}`;
  const title = previous ? `Edit ${item.label}` : add;

  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      onCloseAutoFocus={onCloseAutoFocus}
      title={title}
      maxWidthClass="max-w-[29rem]"
      {...(!previous ? { description: item.label } : {})}
      footer={
        <div className="flex w-full flex-wrap items-center justify-end gap-2 max-[389px]:gap-1 max-[389px]:[&_button]:px-2">
          {onBack ? (
            <Button variant="ghost" className="mr-auto" onClick={onBack} aria-label="Back">
              <ArrowLeft className="size-4" aria-hidden />
              <span className="max-[389px]:sr-only">Back</span>
            </Button>
          ) : null}
          {previous ? (
            <Button
              variant="ghost"
              className="mr-auto text-tone-danger-fg!"
              onClick={() => onApply(withScope(routes, item.id, null))}
            >
              Remove {description.source}
            </Button>
          ) : null}
          <Button onClick={onClose}>Cancel</Button>
          <Button variant="primary" disabled={disabled} onClick={() => onApply(next)}>
            {previous ? "Apply" : add}
          </Button>
        </div>
      }
    >
      <div className="space-y-3 text-body text-ink-body">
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
            label="Search projects or teams"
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
      </div>
    </ModalDialog>
  );
}
