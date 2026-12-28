import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useEffect, useRef } from "react";
import { isMotionReduced } from "../../lib/ui-helpers";
import {
  runDestination,
  useInitialize,
  useMaintenanceState,
  useWorkflows,
} from "../../protocol/queries";
import { draftsOf } from "../new-run/drafts";
import { TEXT } from "../new-run/newRun";
import type { LiveRun } from "./liveRun";
import type { LiveRuns } from "./liveRuns";
import type { RunScreen } from "./runScreen";
import type { MenuAct, Opens } from "./runWindow";

/**
 * Where the window leads: another run, New run with what the person wrote, the list, the editor,
 * the record beside its thread.
 */
export function useWaysOut({ live, open }: RunScreen, runs: LiveRuns) {
  const navigate = useNavigate();
  const queries = useQueryClient();
  const actor = useInitialize().data?.actor_id;
  const editor = useEditorAddress(live);

  const go = (opens: Opens) => {
    switch (opens.kind) {
      case "runs":
        void navigate({ to: "/work" });
        return;
      case "run":
        runs.began(opens.run, opens.warnings);
        void navigate({
          to: "/runs/$runId",
          params: { runId: opens.run },
          viewTransition: !isMotionReduced(),
        });
        return;
      case "usage":
        open({ kind: "record", section: "usage" });
        return;
      case "new_run": {
        const { run } = live.model;
        if (actor && run) {
          const { activeProject: project, activeWorkspace: workspace } = runDestination(run);
          draftsOf(queries, actor)
            .following(run, { project, workspace })
            .act({ kind: "type", field: TEXT, text: opens.request });
        }
        void navigate({ to: "/new", search: { follows: opens.follows } });
      }
    }
  };
  const now = useRef(go);
  now.current = go;
  useEffect(() => live.onOpens((opens) => now.current(opens)), [live]);

  const leads = (item: MenuAct): boolean => item !== "open_workflow" || editor !== null;
  /** Does an item of the menu that is the screen's own. `false` for one of the run. */
  const pickHere = (item: MenuAct): boolean => {
    switch (item) {
      case "open_workflow":
        if (editor) void navigate({ to: "/editor/$workflow", ...editor });
        return true;
      case "compare_in_health":
        void navigate({ to: "/health" });
        return true;
      default:
        return false;
    }
  };
  return { leads, pickHere };
}

/**
 * Where the workflow of the run opens in the editor, or `null` when it cannot: a pack belongs to
 * the default project, and another project has to say whether the workflow is its own or the
 * person's.
 */
function useEditorAddress({ model: { id, run } }: LiveRun) {
  const { workspaceReady } = useMaintenanceState();
  const project = run?.project && run.project !== "default" ? run.project : null;
  const isOfAPack = run?.workflow.includes("/") ?? false;
  const { data } = useWorkflows(workspaceReady && run !== null && !isOfAPack, project);
  if (!run || (isOfAPack && project)) return null;
  const at = (place?: string) => ({
    params: { workflow: run.workflow },
    search: { run: id, ...(place ? { place } : {}) },
  });
  if (isOfAPack) return at();
  const place = data?.items.find(({ name }) => name === run.workflow)?.place;
  if (!place) return project ? null : at();
  if (place.kind === "other_project") return at(`other:${place.project}`);
  if (place.kind === "person") return at("person");
  return at(project ? `other:${project}` : "project");
}
