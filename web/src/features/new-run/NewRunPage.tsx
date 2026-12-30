import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useLayoutEffect, useState } from "react";
import { useProjectChoices } from "../../components/projectChoices";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import type { RunView } from "../../protocol/generated";
import { useMaintenanceState, useRun } from "../../protocol/queries";
import { draftsOf } from "./drafts";
import { NewRunScreen } from "./NewRunScreen";
import { ProjectInTitle } from "./ScreenTitle";
import { useStartAccess } from "./startAccess";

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
  const actor = initQuery.data?.actor_id;
  const { project, workspace } = useProjectChoices().selected;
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
  return (
    <DraftOnScreen
      key={JSON.stringify(follows ? [actor, follows] : [actor, workspace, project])}
      actor={actor}
      earlier={earlier.data}
      workflow={workflow}
      workspaceReady={workspaceReady}
    />
  );
}

function DraftOnScreen({
  actor,
  earlier,
  workflow,
  workspaceReady,
}: {
  actor: string;
  earlier: RunView | undefined;
  workflow: string | undefined;
  workspaceReady: boolean;
}) {
  const queries = useQueryClient();
  const projects = useProjectChoices();
  const access = useStartAccess(earlier);
  const navigate = useNavigate();
  // Held, since a draft that follows a run leaves the others as its own starts, while it is still
  // on screen.
  const [draft] = useState(() => {
    const drafts = draftsOf(queries, actor);
    return earlier ? drafts.following(earlier) : drafts.of(projects.selected);
  });
  // A workflow link belongs to the draft it opens, even if the project list is still loading.
  useLayoutEffect(() => {
    if (!workflow || earlier || !workspaceReady) return;
    draft.pickFromLink(workflow);
    void navigate({ to: "/new", search: {}, replace: true });
  }, [workflow, earlier, workspaceReady, draft, navigate]);

  // Disabled queries may still have the last authorized response. Keep that draft off screen.
  if (!access.mayRead && workspaceReady) {
    const { lead } = draft.model.title();
    return (
      <main className="new-run">
        <header className="screen-title">
          <h1>
            {earlier ? (
              lead
            ) : (
              <span>
                {lead}
                <ProjectInTitle projects={projects} />
              </span>
            )}
          </h1>
        </header>
        {access.refusal ? (
          <p role="alert" className="text-body text-ink-muted">
            {!earlier && projects.status === "unavailable" && !projects.selected.project
              ? "Choose a project to see its workflows and branches."
              : access.refusal.says[0]?.lead}
          </p>
        ) : (
          <LoadingSkeleton rows={2} label="Checking access" />
        )}
      </main>
    );
  }
  return <NewRunScreen draft={draft} access={access} follows={earlier?.id ?? null} />;
}
