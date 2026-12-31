import { useProjectChoices } from "../../components/projectChoices";
import { hasMinimumRole } from "../../protocol/client";
import type { RunView } from "../../protocol/generated";
import { useMaintenanceState, useWorkspaceAccess } from "../../protocol/queries";
import type { Notice } from "./newRun";

/** Where a draft starts its run, and what the person on the screen may do there. */
export interface StartAccess {
  /** Why they may not start, or `null` when they may or nothing says it yet. */
  readonly refusal: Notice | null;
  /** Whether the daemon answers what they ask to read. */
  readonly mayRead: boolean;
  readonly mayStart: boolean;
  readonly isAdmin: boolean;
}

/** The access to the place selected, or to the one of the run the next one follows. */
export function useStartAccess(earlier: RunView | undefined): StartAccess {
  const { initQuery, maintenanceReason } = useMaintenanceState();
  const access = useWorkspaceAccess(!maintenanceReason, { run: earlier });
  const { status } = useProjectChoices();
  const role = initQuery.data?.role;
  const reading = initQuery.isLoading || (earlier ? access.isLoading : status === "loading");
  const canStart = access.canStart && (earlier !== undefined || status === "ready");
  const mayRead = !maintenanceReason && !reading && canStart;
  const mayStart = mayRead && hasMinimumRole(role, "runner");
  return {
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
