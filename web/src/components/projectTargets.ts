import { parseProjectEntry } from "../lib/project";
import type { Workspace } from "../protocol/generated";

export type ProjectTarget =
  | { readonly project: string | null; readonly workspace: null }
  | { readonly project: string; readonly workspace: string; readonly overview?: boolean };

export interface RegisteredProject {
  /** Only the daemon's own checkout uses a null name. */
  readonly name: string | null;
  readonly path: string | null;
  readonly label: string;
}

/** Only a returned default row identifies the checkout the daemon starts in. */
export function registeredProjects(items: readonly string[]): RegisteredProject[] {
  const entries = items.map(parseProjectEntry).filter(({ id }) => id);
  const named = entries
    .filter(({ id }) => id !== "default")
    .map(({ id, root }) => ({ name: id, path: root, label: id }));
  const own = entries.find(({ id }) => id === "default");
  if (!own) return named;
  const folder = own.root?.split(/[\\/]/).findLast(Boolean) ?? "Default project";
  const label = named.some(({ name }) => name === folder) ? `${folder} (default)` : folder;
  return [{ name: null, path: own.root, label }, ...named];
}

export function workspaceLabel(workspace: Workspace, catalog: readonly Workspace[]): string {
  return catalog.some(({ id, name }) => id !== workspace.id && name === workspace.name)
    ? `${workspace.name} (${workspace.id})`
    : workspace.name;
}
