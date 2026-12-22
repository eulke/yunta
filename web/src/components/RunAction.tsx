import { Link } from "@tanstack/react-router";
import { ArrowRight } from "lucide-react";
import { reviewLabel } from "../features/runs/runView";
import { useDecisionDraft } from "../lib/drafts";
import type { DecisionSummaryView, RunView } from "../protocol/generated";

export const primaryAction =
  "inline-flex cursor-pointer min-h-11 sm:min-h-10 items-center justify-center gap-2 rounded-md bg-ctrl-primary-bg px-3 text-label font-semibold text-ctrl-primary-ink hover:bg-ctrl-primary-highlight focus-visible:outline-2 focus-visible:outline-border-focus";
export const rowAction =
  "inline-flex cursor-pointer min-h-11 sm:min-h-10 items-center gap-2 rounded-md px-2 text-label font-medium text-tone-accent-fg hover:bg-ctrl-highlight focus-visible:outline-2 focus-visible:outline-border-focus";
export function RunAction({
  run,
  decision,
  canApprove,
  primary,
  actorId,
}: {
  run: RunView;
  decision: DecisionSummaryView;
  canApprove: boolean;
  primary?: boolean;
  actorId?: string | undefined;
}) {
  const {
    state: { anchor },
  } = useDecisionDraft(actorId, run.id, decision.id);
  const resume = anchor && canApprove && decision.can_resolve !== false;
  return (
    <Link
      to="/runs/$runId/decisions/$decisionId"
      params={{ runId: run.id, decisionId: decision.id }}
      search={resume ? { place: anchor.place, lines: anchor.lines } : {}}
      className={primary ? primaryAction : rowAction}
    >
      {resume ? "Resume private note" : reviewLabel(decision, canApprove)}
      <ArrowRight aria-hidden="true" className="size-4" />
    </Link>
  );
}
export function RunTabs<T extends string>({
  tabs,
  active,
  select,
  name,
}: {
  tabs: readonly (readonly [T, string])[];
  active: T;
  select: (key: T) => void;
  name: string;
}) {
  return (
    <div
      role="tablist"
      aria-label={name}
      className="flex items-stretch gap-3 sm:gap-6 border-b border-border-subtle"
    >
      {tabs.map(([key, label], index) => (
        <button
          type="button"
          key={key}
          id={`run-tab-${key}`}
          role="tab"
          aria-controls="run-panel"
          aria-selected={active === key}
          tabIndex={active === key ? 0 : -1}
          onClick={() => select(key)}
          onKeyDown={(e) => {
            const next = (
              {
                ArrowRight: (index + 1) % tabs.length,
                ArrowLeft: (index + tabs.length - 1) % tabs.length,
                Home: 0,
                End: tabs.length - 1,
              } as Record<string, number>
            )[e.key];
            if (next === undefined || e.altKey || e.metaKey || e.ctrlKey) return;
            const entry = tabs[next];
            if (!entry) return;
            e.preventDefault();
            select(entry[0]);
            document.getElementById(`run-tab-${entry[0]}`)?.focus();
          }}
          className={`cursor-pointer min-w-0 text-center min-h-11 border-b-2 text-label font-medium ${active === key ? "border-tone-accent-solid text-ink-primary" : "border-transparent text-ink-muted hover:text-ink-primary"}`}
        >
          {label}
        </button>
      ))}
    </div>
  );
}
