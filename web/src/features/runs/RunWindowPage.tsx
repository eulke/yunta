import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { hasMinimumRole } from "../../protocol/client";
import type { Role } from "../../protocol/generated";
import { useMaintenanceState, useRun, useWorkspaceAccess } from "../../protocol/queries";
import type { EvidenceSearch } from "./evidence/evidence";
import type { LiveRun } from "./liveRun";
import { type LiveRuns, liveRunsOf } from "./liveRuns";
import { RunWindowScreen } from "./RunWindowScreen";
import "./run-window.css";
import "./usage.css";

/**
 * The window of one run. It finds who looks at it and what they may do here, and holds the window
 * that belongs to them: from then on the window reads the run by itself.
 */
export function RunWindowPage({
  runId,
  decisionId = null,
  search,
  raisesLimit = false,
}: {
  runId: string;
  /** The decision the address names. */
  decisionId?: string | null;
  search: EvidenceSearch;
  /** Whether the address asks for the form that raises the limit of the run. */
  raisesLimit?: boolean;
}) {
  const queries = useQueryClient();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const [held, setHeld] = useState<{ live: LiveRun; runs: LiveRuns } | null>(null);
  const first = useRun(runId, workspaceReady && held === null);
  const role = useRoleHere(workspaceReady, first.data);
  const actor = initQuery.data?.actor_id;
  if (actor && role && first.data && !maintenanceReason) {
    const runs = liveRunsOf(queries, actor);
    // The same person with another role gets another window, with what they wrote in it.
    const live = runs.of(runId, role);
    if (held?.live !== live) {
      if (live.model.run === null) live.runChanged(first.data);
      setHeld({ live, runs });
    }
  }
  if (held) {
    return (
      <RunWindowScreen
        key={held.live.model.id}
        live={held.live}
        runs={held.runs}
        decision={decisionId}
        search={search}
        raisesLimit={raisesLimit}
      />
    );
  }
  const unread = [initQuery, first].find((query) => query.isLoadingError);
  return (
    <main className="run-waits">
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : unread ? (
        <ErrorBanner error={unread.error} onRetry={() => void unread.refetch()} />
      ) : (
        <LoadingSkeleton rows={4} label="Loading run" />
      )}
    </main>
  );
}

/** What the person may do in the project of the run, which can be less than their role says. */
function useRoleHere(enabled: boolean, run: ReturnType<typeof useRun>["data"]): Role | null {
  const access = useWorkspaceAccess(enabled, { run });
  const { role } = access;
  if (!role || !run || access.isLoading) return null;
  if (!access.canStart) return "viewer";
  if (!access.canApproveActiveProject && hasMinimumRole(role, "approver")) return "runner";
  return role;
}
