import { totalOf } from "../../lib/breakdown";
import { hasMinimumRole } from "../../protocol/client";
import { useRuns, useWorkItems, useWorkspaceAccess } from "../../protocol/queries";
import { inboxFor, needsYou } from "./inbox";

export function useInbox(ready: boolean, includeHistory: boolean) {
  const access = useWorkspaceAccess(ready);
  const { activeProject, activeWorkspace, role, canStart, readableProjects } = access;
  const unavailable =
    activeWorkspace !== null && (!activeProject || !readableProjects.includes(activeProject));
  const enabled = ready && !unavailable;
  const runs = useRuns(includeHistory, enabled, activeProject, activeWorkspace);
  const data = enabled ? (runs.data?.items ?? []) : [];
  const mayRun = enabled && canStart && hasMinimumRole(role, "runner");
  const checkRequests = mayRun && Boolean(activeWorkspace);
  const work = useWorkItems(activeWorkspace, checkRequests);
  const requests =
    checkRequests && !work.isError
      ? (work.data?.items ?? []).filter((item) => {
          if (!item.can_respond || item.workspace !== activeWorkspace) return false;
          if (item.status === "needs_selection")
            return !!activeProject && item.choices.includes(activeProject);
          return (
            item.project === activeProject &&
            (item.status === "requested" || item.status === "ready")
          );
        })
      : [];
  const cases = inboxFor(data, role, access);
  const needs = needsYou(cases.actionable, requests);
  return {
    ...cases,
    access,
    unavailable,
    runs,
    data,
    mayRun,
    requests,
    requestQuery: checkRequests ? work : null,
    needs,
    count: totalOf(needs),
  };
}
