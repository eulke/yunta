import { hasMinimumRole } from "../../protocol/client";
import type { RunView } from "../../protocol/generated";
import { useMaintenanceState, useWorkspaceAccess } from "../../protocol/queries";
import type { Notice, Target } from "./newRun";

/** Where a draft starts its run, and what the person on the screen may do there. */
export interface StartAccess {
  readonly target: Target;
  /** Why they may not start, or `null` when they may or nothing says it yet. */
  readonly refusal: Notice | null;
  /** Whether the daemon answers what they ask to read. */
  readonly mayRead: boolean;
  readonly mayStart: boolean;
  readonly isAdmin: boolean;
}

/** The access to the place selected, or to the one of the run a correction corrects. */
export function useStartAccess(stopped: RunView | undefined): StartAccess {
  const { initQuery, maintenanceReason } = useMaintenanceState();
  const access = useWorkspaceAccess(!maintenanceReason, { run: stopped });
  const { activeProject: project, activeWorkspace: workspace, canStart } = access;
  const role = initQuery.data?.role;
  const reading = initQuery.isLoading || (workspace !== null && access.isLoading);
  const mayRead = !maintenanceReason && !reading && canStart;
  const mayStart = mayRead && hasMinimumRole(role, "runner");
  return {
    target: { project, workspace },
    refusal: mayStart || reading ? null : refusal(Boolean(maintenanceReason), canStart),
    mayRead,
    mayStart,
    isAdmin: hasMinimumRole(role, "admin"),
  };
}

function refusal(maintenance: boolean, reachable: boolean): Notice {
  if (maintenance) {
    return {
      says: [{ lead: "The daemon is in maintenance mode.", text: "" }],
      waysOut: [{ at: "elsewhere", action: { kind: "run_migrate" } }],
    };
  }
  const lead = reachable
    ? "Read-only session; runner role required to start a run."
    : "Run access is unavailable for the selected workspace and project.";
  return { says: [{ lead, text: "" }], waysOut: [] };
}
