import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import type { ProjectTarget } from "../../components/projectTargets";
import type { RemediationAction, WorkflowSummaryView } from "../../protocol/generated";
import { useInitialize } from "../../protocol/queries";
import { type PausedSetup, setupKey } from "../work/SetupReturn";

/**
 * Takes a person where what stops the start is settled, and leaves behind the way back: the
 * screen as it was, which asks again.
 */
export function useWayElsewhere(selected: ProjectTarget, paused: PausedSetup) {
  const navigate = useNavigate();
  const queries = useQueryClient();
  const actor = useInitialize().data?.actor_id;
  return (action: RemediationAction, workflows: readonly WorkflowSummaryView[]) => {
    queries.setQueryData<PausedSetup>(
      setupKey(actor, selected.project, selected.workspace),
      paused,
    );
    const project = selected.project ?? "default";
    switch (action.kind) {
      case "init_project":
        return navigate({
          to: "/settings/$scope",
          params: { scope: "project" },
          search: { project },
        });
      case "edit_config":
        return navigate({
          to: "/settings/$scope",
          params: { scope: action.scope },
          search: action.scope === "project" ? { project } : {},
        });
      case "edit_execution":
        return navigate({
          to: "/settings/$scope",
          params: { scope: action.scope },
          search: action.scope === "project" ? { project } : {},
          hash: "profiles",
        });
      case "check_providers":
        return navigate({ to: "/providers" });
      case "run_migrate":
        return navigate({ to: "/daemon" });
      case "inspect_workflow":
        return navigate(studioLink(action.workflow, workflows, selected.project));
    }
  };
}

/** Where the studio shows `workflow`: its list when it is not one the project offers. */
function studioLink(
  workflow: string,
  workflows: readonly WorkflowSummaryView[],
  selected: string | null,
) {
  const summary = workflows.find(({ name }) => name === workflow);
  const project = selected === "default" ? null : selected;
  const installed = workflow.includes("/");
  // The studio opens what a pack installed from the default project alone.
  if (!summary || (installed && project)) return { to: "/editor" } as const;
  const at = { to: "/editor/$workflow", params: { workflow } } as const;
  if (installed) return { ...at, search: {} };
  switch (summary.place.kind) {
    case "other_project":
      return { ...at, search: { place: `other:${summary.place.project}` } };
    case "person":
      return { ...at, search: { place: "person" } };
    default:
      return { ...at, search: { place: project ? `other:${project}` : "project" } };
  }
}
