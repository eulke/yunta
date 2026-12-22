import { Link } from "@tanstack/react-router";
import { OctagonX, Pause, Play } from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, type SemanticTone, TonePill } from "../../components/ui";
import { formatRelativeAge, shortRunId } from "../../lib/format";
import { hasMinimumRole } from "../../protocol/client";
import type { InitiativeStageStatus, InitiativeState } from "../../protocol/generated";
import {
  useInitiativeMutations,
  useInitiatives,
  useMaintenanceState,
} from "../../protocol/queries";

function initiativeTone(state: InitiativeState | InitiativeStageStatus): SemanticTone {
  switch (state) {
    case "completed":
    case "succeeded":
      return "success";
    case "running":
      return "info";
    case "paused":
    case "merged_needs_compensation":
      return "warning";
    case "failed":
    case "aborted":
      return "danger";
    case "defined":
    case "pending":
    case "no_changes":
    case "skipped":
      return "neutral";
  }
}

export function InitiativesTab({ initiativeId }: { initiativeId?: string | undefined }) {
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const listQuery = useInitiatives(workspaceReady);
  const mutations = useInitiativeMutations();
  const [abortId, setAbortId] = useState<string | null>(null);

  const canMutate = hasMinimumRole(initQuery.data?.role, "runner");

  if (maintenanceReason) {
    return <MaintenanceNotice reason={maintenanceReason} />;
  }
  if (!workspaceReady || listQuery.isLoading) {
    return <LoadingSkeleton rows={2} label="Loading initiatives" />;
  }
  if (listQuery.isError) {
    return <ErrorBanner error={listQuery.error} onRetry={() => void listQuery.refetch()} />;
  }

  const initiatives = (listQuery.data?.initiatives ?? []).filter(
    (item) => !initiativeId || item.id === initiativeId,
  );
  const back = initiativeId ? (
    <Link
      to="/work"
      search={{ tab: "initiatives" }}
      className="text-label text-tone-accent-fg hover:underline"
    >
      All initiatives
    </Link>
  ) : null;
  if (initiatives.length === 0) {
    return (
      <EmptyState
        title={initiativeId ? "Initiative unavailable" : "No initiatives defined"}
        description={
          initiativeId
            ? "This initiative is unavailable to your account."
            : "Multi-repository initiatives coordinate cross-project stages and appear here once defined."
        }
        action={back}
      />
    );
  }

  return (
    <div className="space-y-4">
      {back}
      {mutations.start.isError ? <ErrorBanner error={mutations.start.error} /> : null}
      {mutations.pause.isError ? <ErrorBanner error={mutations.pause.error} /> : null}
      {mutations.resume.isError ? <ErrorBanner error={mutations.resume.error} /> : null}
      {!abortId && mutations.abort.isError ? <ErrorBanner error={mutations.abort.error} /> : null}

      {initiatives.map((init) => (
        <section
          key={init.id}
          className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
        >
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div>
              <div className="flex flex-wrap items-center gap-2">
                <h2 className="text-title3 text-ink-primary">{init.id}</h2>
                <TonePill tone={initiativeTone(init.state)}>
                  {init.state.replaceAll("_", " ")}
                </TonePill>
                <span className="text-caption text-ink-muted">
                  Updated {formatRelativeAge(init.updated_at_ms)}
                </span>
              </div>
              {init.description ? (
                <p className="mt-1 text-body text-ink-muted">{init.description}</p>
              ) : null}
            </div>

            {canMutate ? (
              <div className="flex items-center gap-1.5">
                {init.state === "defined" ? (
                  <Button
                    variant="primary"
                    size="sm"
                    onClick={() => mutations.start.mutate(init.id)}
                  >
                    <Play className="h-3.5 w-3.5" />
                    Start
                  </Button>
                ) : null}
                {init.state === "running" ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => mutations.pause.mutate(init.id)}
                  >
                    <Pause className="h-3.5 w-3.5" />
                    Pause
                  </Button>
                ) : null}
                {init.state === "paused" ? (
                  <Button
                    variant="primary"
                    size="sm"
                    onClick={() => mutations.resume.mutate(init.id)}
                  >
                    <Play className="h-3.5 w-3.5" />
                    Resume
                  </Button>
                ) : null}
                {init.state === "running" || init.state === "paused" ? (
                  <Button variant="ghost" size="sm" onClick={() => setAbortId(init.id)}>
                    <OctagonX className="h-3.5 w-3.5 text-tone-danger-fg" />
                    Abort
                  </Button>
                ) : null}
              </div>
            ) : null}
          </div>

          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-3">
            {init.stages.map((stage) => (
              <div
                key={stage.id}
                className="rounded-sm border border-border-subtle bg-surface-subtle p-3 space-y-1"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="text-label text-ink-primary truncate">{stage.id}</span>
                  <TonePill tone={initiativeTone(stage.status)}>
                    {stage.status.replaceAll("_", " ")}
                  </TonePill>
                </div>
                <p className="text-caption text-ink-muted">
                  {stage.project_id} · {stage.workflow}
                </p>
                {stage.run_id ? (
                  <Link
                    to="/runs/$runId"
                    params={{ runId: stage.run_id }}
                    className="inline-block font-mono text-caption text-tone-accent-fg hover:underline"
                  >
                    Run {shortRunId(stage.run_id)} →
                  </Link>
                ) : null}
                {stage.pr_url ? (
                  <p className="truncate font-mono text-caption text-ink-muted">{stage.pr_url}</p>
                ) : null}
              </div>
            ))}
          </div>
        </section>
      ))}

      <ConfirmModal
        open={Boolean(abortId)}
        onOpenChange={(open) => {
          if (!open) {
            setAbortId(null);
            mutations.abort.reset();
          }
        }}
        title={`Abort initiative ${abortId ?? ""}`}
        description="Aborts active stages and prepares compensation reverts for already-delivered stages."
        confirmLabel="Abort initiative"
        confirmTone="danger"
        busy={mutations.abort.isPending}
        onConfirm={() => {
          if (!abortId) return;
          mutations.abort.mutate(abortId, { onSuccess: () => setAbortId(null) });
        }}
      >
        {mutations.abort.isError ? <ErrorBanner error={mutations.abort.error} /> : null}
        <p>This action stops every in-flight stage under this initiative.</p>
      </ConfirmModal>
    </div>
  );
}
