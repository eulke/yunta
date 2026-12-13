import { Link } from "@tanstack/react-router";
import { ArrowRight, MessageSquare, Play } from "lucide-react";
import { useState } from "react";
import { EmptyState, ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { formatRelativeExpiry, shortRunId } from "../../lib/format";
import { hasMinimumRole } from "../../protocol/client";
import type { DecisionSummaryView, RunView } from "../../protocol/generated";
import { useInitialize, useRuns } from "../../protocol/queries";
import { StartRunDialog } from "../work/StartRunDialog";

interface WaitingDecisionCard {
  run: RunView;
  decision: DecisionSummaryView;
}

const MAX_TODAY_DECISIONS = 3;

export function TodayPage() {
  const initQuery = useInitialize();
  const runsQuery = useRuns(true);
  const [startOpen, setStartOpen] = useState(false);

  const canStart = hasMinimumRole(initQuery.data?.role, "runner");
  const allRuns = runsQuery.data?.items ?? [];
  const activeRuns = allRuns.filter(
    (r) => r.status === "waiting" || r.status === "running" || r.status === "stopped",
  );

  const waitingCards: WaitingDecisionCard[] = [];
  for (const run of activeRuns) {
    for (const decision of run.decisions) {
      if (decision.open) {
        waitingCards.push({ run, decision });
      }
    }
  }

  const visibleWaiting = waitingCards.slice(0, MAX_TODAY_DECISIONS);
  const overflowCount = Math.max(0, waitingCards.length - MAX_TODAY_DECISIONS);
  const runningCount = activeRuns.filter((r) => r.status === "running").length;
  const stoppedCount = activeRuns.filter((r) => r.status === "stopped").length;
  const recentDelivered = allRuns
    .filter((r) => r.status === "finished" && r.outcome === "delivered")
    .slice(0, 4);

  return (
    <main className="mx-auto w-full max-w-3xl px-4 py-7 md:px-9 md:py-9">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">Today</p>
          <h1 className="mt-1 text-title1 text-ink-primary">
            {waitingCards.length === 0
              ? "All caught up"
              : waitingCards.length === 1
                ? "1 decision waits on you"
                : `${waitingCards.length} decisions wait on you`}
          </h1>
          <p className="mt-1.5 text-body text-ink-muted">
            {waitingCards.length === 0
              ? "No runs are blocked waiting for approval or answers."
              : "Review each waiting decision directly or open it in a separate tab."}
          </p>
        </div>
        {canStart ? (
          <Button variant="primary" onClick={() => setStartOpen(true)}>
            <Play className="h-3.5 w-3.5" />
            Start run
          </Button>
        ) : null}
      </div>

      {runsQuery.isError ? (
        <div className="mt-6">
          <ErrorBanner error={runsQuery.error} onRetry={() => void runsQuery.refetch()} />
        </div>
      ) : null}

      <section aria-label="Waiting decisions" className="mt-6 space-y-3">
        {runsQuery.isLoading ? (
          <LoadingSkeleton rows={2} label="Loading waiting decisions" />
        ) : visibleWaiting.length > 0 ? (
          <>
            {visibleWaiting.map(({ run, decision }) => {
              const openFindings = run.findings.filter((f) => !f.settled);
              const majorFindings = openFindings.filter(
                (f) => f.severity === "major" || f.severity === "blocking",
              );
              return (
                <article
                  key={`${run.id}:${decision.id}`}
                  className="rounded-md border border-tone-warning-border bg-surface-base p-4 shadow-sm transition-colors hover:border-border-strong"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <TonePill tone="warning">{decision.kind.replaceAll("_", " ")}</TonePill>
                      <span className="font-mono text-code text-ink-primary">
                        {shortRunId(run.id)}
                      </span>
                      <span className="text-caption text-ink-muted">·</span>
                      <span className="text-label text-ink-body">{run.workflow}</span>
                      <span className="text-caption text-ink-muted">·</span>
                      <span className="font-mono text-caption text-ink-muted">{decision.node}</span>
                    </div>
                    {decision.expires_at ? (
                      <span className="text-caption text-ink-muted">
                        {formatRelativeExpiry(decision.expires_at)}
                      </span>
                    ) : null}
                  </div>

                  <h2 className="mt-2 text-title3 text-ink-primary">
                    {run.request?.trim() || `Decision at ${decision.node}`}
                  </h2>

                  <div className="mt-2 flex flex-wrap items-center justify-between gap-3">
                    <div className="flex flex-wrap items-center gap-3 text-caption text-ink-muted">
                      <span>{run.tasks.length} tasks</span>
                      {majorFindings.length > 0 ? (
                        <TonePill tone="danger">{majorFindings.length} major findings</TonePill>
                      ) : openFindings.length > 0 ? (
                        <span>{openFindings.length} findings</span>
                      ) : null}
                      {decision.note_count > 0 ? (
                        <span className="inline-flex items-center gap-1">
                          <MessageSquare className="h-3.5 w-3.5" />
                          {decision.note_count} {decision.note_count === 1 ? "note" : "notes"}
                        </span>
                      ) : null}
                    </div>

                    <Link
                      to="/runs/$runId/decisions/$decisionId"
                      params={{ runId: run.id, decisionId: decision.id }}
                      className="inline-flex items-center gap-1.5 rounded-sm bg-ctrl-primary-bg px-3 py-1.5 text-label font-medium text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
                    >
                      Open decision
                      <ArrowRight className="h-3.5 w-3.5" />
                    </Link>
                  </div>
                </article>
              );
            })}

            {overflowCount > 0 ? (
              <div className="pt-1">
                <Link
                  to="/work"
                  search={{ status: "waiting" }}
                  className="inline-flex items-center gap-1 text-label text-tone-accent-fg hover:underline"
                >
                  View all {waitingCards.length} waiting decisions in Work
                  <ArrowRight className="h-3.5 w-3.5" />
                </Link>
              </div>
            ) : null}
          </>
        ) : (
          <EmptyState
            title="All caught up"
            description="Every active run is moving smoothly or already settled. Start a new run or inspect recent deliveries below."
            action={
              <div className="flex flex-wrap items-center gap-2">
                {canStart ? (
                  <Button variant="primary" size="sm" onClick={() => setStartOpen(true)}>
                    <Play className="h-3.5 w-3.5" />
                    Start run
                  </Button>
                ) : null}
                <Link
                  to="/work"
                  className="inline-flex items-center gap-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-label text-ink-primary hover:bg-ctrl-highlight"
                >
                  Open Work
                  <ArrowRight className="h-3.5 w-3.5" />
                </Link>
              </div>
            }
          />
        )}
      </section>

      {/* Quiet background factory activity bar */}
      <section
        aria-label="Background activity"
        className="mt-8 flex flex-wrap items-center justify-between gap-3 border-y border-dashed border-border-default py-3 text-label text-ink-muted"
      >
        <div className="flex flex-wrap items-center gap-3 tabular-nums">
          <span>
            <strong className="font-medium text-ink-primary">{runningCount}</strong> running
          </span>
          {stoppedCount > 0 ? (
            <>
              <span>·</span>
              <span>
                <strong className="font-medium text-ink-primary">{stoppedCount}</strong> stopped
              </span>
            </>
          ) : null}
          <span>·</span>
          <span>
            <strong className="font-medium text-ink-primary">{recentDelivered.length}</strong>{" "}
            recent deliveries
          </span>
        </div>
        <div className="flex items-center gap-4">
          <Link to="/work" className="text-tone-accent-fg hover:underline">
            View Work →
          </Link>
          <Link to="/health" className="text-ink-muted hover:text-ink-primary hover:underline">
            Health →
          </Link>
        </div>
      </section>

      {recentDelivered.length > 0 ? (
        <section aria-label="Recent receipts" className="mt-7">
          <h2 className="text-label font-medium text-ink-muted">Recent deliveries</h2>
          <ul className="mt-2.5 divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
            {recentDelivered.map((run) => (
              <li key={run.id} className="flex items-center justify-between gap-3 px-4 py-3">
                <div className="min-w-0">
                  <div className="flex items-center gap-2">
                    <span className="font-mono text-code text-ink-primary">
                      {shortRunId(run.id)}
                    </span>
                    <TonePill tone="success">delivered</TonePill>
                    <span className="text-caption text-ink-muted">{run.workflow}</span>
                  </div>
                  {run.request ? (
                    <p className="mt-0.5 truncate text-body text-ink-body">{run.request}</p>
                  ) : null}
                </div>
                <Link
                  to="/runs/$runId"
                  params={{ runId: run.id }}
                  search={{ tab: "receipt" }}
                  className="shrink-0 text-label text-tone-accent-fg hover:underline"
                >
                  Receipt →
                </Link>
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      <StartRunDialog open={startOpen} onOpenChange={setStartOpen} />
    </main>
  );
}
