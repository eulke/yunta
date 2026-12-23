import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import type { RunView } from "../../protocol/generated";
import { useMaintenanceState, useRun } from "../../protocol/queries";
import { draftsOf } from "./drafts";
import { NewRunScreen } from "./NewRunScreen";
import { type StartAccess, useStartAccess } from "./startAccess";

export interface NewRunSearch {
  /** The workflow to pick on arrival. */
  workflow?: string;
  /** The id of the stopped run to correct. */
  corrects?: string;
}

/** The screen a run begins on. It finds whose draft it shows, and of what. */
export function NewRunPage({ workflow, corrects }: NewRunSearch) {
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const stopped = useRun(corrects ?? "", workspaceReady);
  const access = useStartAccess(stopped.data);
  const actor = initQuery.data?.actor_id;
  const unread = [initQuery, stopped].find((query) => query.isLoadingError);
  if (unread) {
    return (
      <main className="new-run">
        <ErrorBanner error={unread.error} onRetry={() => void unread.refetch()} />
      </main>
    );
  }
  if (!actor || (corrects && !stopped.data)) {
    return (
      <main className="new-run">
        {maintenanceReason ? (
          <MaintenanceNotice reason={maintenanceReason} />
        ) : (
          <LoadingSkeleton rows={2} label={actor ? "Loading run" : "Checking access"} />
        )}
      </main>
    );
  }
  const { project, workspace } = access.target;
  return (
    <DraftOnScreen
      key={JSON.stringify([actor, workspace, project, corrects])}
      actor={actor}
      access={access}
      stopped={stopped.data}
      workflow={workflow}
    />
  );
}

function DraftOnScreen({
  actor,
  access,
  stopped,
  workflow,
}: {
  actor: string;
  access: StartAccess;
  stopped: RunView | undefined;
  workflow: string | undefined;
}) {
  const queries = useQueryClient();
  // Held, since a correction leaves the drafts as its run starts, while it is still on screen.
  const [draft] = useState(() => {
    const drafts = draftsOf(queries, actor);
    return stopped ? drafts.correcting(stopped, access.target) : drafts.of(access.target);
  });
  return (
    <NewRunScreen
      draft={draft}
      access={access}
      corrects={stopped?.id ?? null}
      workflow={workflow}
    />
  );
}
