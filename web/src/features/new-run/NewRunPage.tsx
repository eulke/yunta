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
  /** The id of the stopped or finished run to follow. */
  follows?: string;
}

/** The screen a run begins on. It finds whose draft it shows, and of what. */
export function NewRunPage({ workflow, follows }: NewRunSearch) {
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const earlier = useRun(follows ?? "", workspaceReady);
  const access = useStartAccess(earlier.data);
  const actor = initQuery.data?.actor_id;
  const unread = [initQuery, earlier].find((query) => query.isLoadingError);
  if (unread) {
    return (
      <main className="new-run">
        <ErrorBanner error={unread.error} onRetry={() => void unread.refetch()} />
      </main>
    );
  }
  if (!actor || (follows && !earlier.data)) {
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
      key={JSON.stringify([actor, workspace, project, follows])}
      actor={actor}
      access={access}
      earlier={earlier.data}
      workflow={workflow}
    />
  );
}

function DraftOnScreen({
  actor,
  access,
  earlier,
  workflow,
}: {
  actor: string;
  access: StartAccess;
  earlier: RunView | undefined;
  workflow: string | undefined;
}) {
  const queries = useQueryClient();
  // Held, since a draft that follows a run leaves the others as its own starts, while it is still
  // on screen.
  const [draft] = useState(() => {
    const drafts = draftsOf(queries, actor);
    return earlier ? drafts.following(earlier, access.target) : drafts.of(access.target);
  });
  return (
    <NewRunScreen draft={draft} access={access} follows={earlier?.id ?? null} workflow={workflow} />
  );
}
