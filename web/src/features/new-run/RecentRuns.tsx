import type { Draft } from "./draft";
import { RECENT_RUNS } from "./newRun";

/** Requests of this project's last runs, to start one like them. */
export function RecentRuns({ draft }: { draft: Draft }) {
  const runs = draft.model.recentRuns();
  if (runs.length === 0) return null;
  return (
    <section className="recent-runs" aria-labelledby="recent-runs">
      <h2 id="recent-runs">{RECENT_RUNS}</h2>
      {runs.map((run) => (
        <button
          type="button"
          key={`${run.workflow}:${run.request}`}
          onClick={() => draft.act({ kind: "pick_recent", run })}
        >
          <span>{run.request}</span> <span>{run.workflow}</span>
        </button>
      ))}
    </section>
  );
}
