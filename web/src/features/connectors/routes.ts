import { counted } from "../../lib/words";
import type {
  ConnectorCatalog,
  ConnectorDescription,
  ConnectorPolicy,
  ConnectorScope,
  ConnectorTarget,
} from "../../protocol/generated";

export type Routes = ConnectorPolicy["routes"];

export const projectCount = (n: number) => counted(n, "project", "projects");

export function targetKey({ workspace, project }: ConnectorTarget) {
  return JSON.stringify([workspace ?? null, project]);
}

export function targetLabel({ workspace, project }: ConnectorTarget) {
  return workspace ? `${workspace} / ${project}` : project;
}

/** A team selection follows membership. Only the count uses today's projects. */
export function projectsIn(scope: ConnectorScope, catalog: ConnectorCatalog) {
  if (scope.kind === "projects") return scope.items;
  if (scope.kind === "all") return catalog.targets;
  const teams = new Set(scope.items);
  const keys = new Set(
    catalog.teams
      .filter((team) => teams.has(team.id))
      .flatMap((team) => team.targets.map(targetKey)),
  );
  return catalog.targets.filter((target) => keys.has(targetKey(target)));
}

/** A draft keeps unavailable selections until the operator removes or replaces them. */
export function unavailableDestinations(
  routes: Routes,
  catalog: ConnectorCatalog,
  allowsAll: boolean,
) {
  const projects = new Set(catalog.targets.map(targetKey));
  const teams = new Set(catalog.teams.map((team) => team.id));
  const unavailable = new Set<string>();
  for (const [source, scope] of Object.entries(routes)) {
    if (
      (scope.kind === "all" && !allowsAll) ||
      (scope.kind === "projects" && scope.items.some((item) => !projects.has(targetKey(item)))) ||
      (scope.kind === "teams" && scope.items.some((id) => !teams.has(id))) ||
      !projectsIn(scope, catalog).length
    )
      unavailable.add(source);
  }
  return unavailable;
}

function members(scope: ConnectorScope) {
  switch (scope.kind) {
    case "projects":
      return scope.items.map(targetKey);
    case "teams":
      return scope.items;
    case "all":
      return [];
  }
}

export function sameScope(a: ConnectorScope, b: ConnectorScope) {
  if (a.kind !== b.kind) return false;
  const previous = new Set(members(a));
  const current = members(b);
  return previous.size === current.length && current.every((id) => previous.has(id));
}

export function sameRoutes(saved: Routes, draft: Routes) {
  return (
    Object.keys(saved).length === Object.keys(draft).length &&
    Object.entries(saved).every(([id, scope]) => {
      const next = draft[id];
      return Object.hasOwn(draft, id) && next && sameScope(scope, next);
    })
  );
}

export function withScope(routes: Routes, source: string, scope: ConnectorScope | null): Routes {
  if (scope) return { ...routes, [source]: scope };
  const remaining = { ...routes };
  delete remaining[source];
  return remaining;
}

/** A reverse edit replaces just the pairs for this project, across all sources. */
export function withSources(routes: Routes, target: ConnectorTarget, sources: Set<string>): Routes {
  const next = new Map(Object.entries(routes));
  for (const id of new Set([...next.keys(), ...sources])) {
    const scope = next.get(id);
    if (scope && scope.kind !== "projects") continue;
    const items = (scope?.items ?? []).filter((item) => targetKey(item) !== targetKey(target));
    if (sources.has(id)) items.push(target);
    if (items.length) next.set(id, { kind: "projects", items });
    else next.delete(id);
  }
  return Object.fromEntries(next);
}

export function routeSummary(
  description: ConnectorDescription,
  routes: Routes,
  catalog: ConnectorCatalog,
) {
  const scopes = Object.values(routes);
  const projects = new Set(scopes.flatMap((scope) => projectsIn(scope, catalog).map(targetKey)));
  const sources = counted(scopes.length, description.source, description.sources);
  const destinations =
    description.source === "project"
      ? counted(projects.size, "Yunta project", "Yunta projects")
      : projectCount(projects.size);
  return `${sources} · ${destinations}`;
}
