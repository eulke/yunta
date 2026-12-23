import { useQueryClient } from "@tanstack/react-query";
import { useActiveProject } from "../../lib/project";
import type { WorkflowPlace, WorkflowSummaryView } from "../../protocol/generated";
import { useMaintenanceState, useWorkflows, useWorkspaceAccess } from "../../protocol/queries";

export function encodeSavePlace(place: WorkflowPlace): string {
  if (place.kind === "other_project") return `other:${place.project}`;
  return place.kind;
}

export function workflowId(name: string, place?: WorkflowPlace) {
  return [place && !name.includes("/") ? encodeSavePlace(place) : "pack", name].join(":");
}

// Only identifiers of successfully opened definitions enter the local query cache.
// Reconcile them with the current catalog before exposing a name or link.
export function workflowScope(
  actor?: string | null,
  workspace?: string | null,
  project?: string | null,
) {
  return [actor, workspace, project === "default" ? null : project] as const;
}

function catalogEntry(wf: WorkflowSummaryView, project: string | null) {
  const pack = wf.name.includes("/");
  const place = pack
    ? undefined
    : wf.place.kind === "project" && project
      ? { kind: "other_project" as const, project }
      : wf.place;
  const group = pack ? "Pack" : place?.kind === "person" ? "Personal" : "Project";
  return {
    ...wf,
    place,
    group,
    id: workflowId(wf.name, place),
    search: place ? { place: encodeSavePlace(place) } : {},
    unavailable: pack && !!project,
  };
}

export function useWorkflowCatalog(open = true) {
  const client = useQueryClient();
  const { activeProject: project, activeWorkspace } = useActiveProject();
  const activeProject = project === "default" ? null : project;
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState(open);
  const access = useWorkspaceAccess(workspaceReady);
  const unavailable =
    activeWorkspace !== null && (!project || !access.readableProjects.includes(project));
  const enabled = open && workspaceReady && !unavailable;
  const workflowsQuery = useWorkflows(enabled, project);
  const scope = workflowScope(initQuery.data?.actor_id, activeWorkspace, activeProject);
  const recent = client.getQueryData<string[]>(["recentWorkflows", ...scope]) ?? [];
  const items = (!enabled || workflowsQuery.isError ? [] : (workflowsQuery.data?.items ?? []))
    .filter((wf) => wf.place.kind !== "other_project" || wf.place.project === activeProject)
    .map((wf) => catalogEntry(wf, activeProject));
  const byId = new Map(items.filter((i) => !i.unavailable).map((i) => [i.id, i]));
  const recentItems = recent.flatMap((id) => byId.get(id) ?? []);
  return {
    items,
    recentItems,
    scope,
    workflowsQuery,
    access,
    unavailable,
    activeProject,
    maintenanceReason,
    initQuery,
  };
}
