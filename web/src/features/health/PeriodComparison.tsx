import type { MetricsSummaryView } from "../../protocol/generated";
import { comparePeriods, type HealthDerivedData } from "./healthData";
import { unpricedNote } from "./healthHistory";

export function PeriodComparison({
  data,
  summary,
  previous,
  from,
  split,
  until,
  loading,
  retry,
}: {
  data: HealthDerivedData;
  summary: MetricsSummaryView;
  previous: MetricsSummaryView | undefined;
  from: number;
  split: number;
  until: number;
  loading: boolean;
  retry: (() => void) | undefined;
}) {
  const rows = previous ? comparePeriods(summary, previous, from, split) : null;
  const dt = (value: number) =>
    new Date(value).toLocaleDateString(undefined, {
      timeZone: "UTC",
      month: "short",
      day: "numeric",
      year: "numeric",
    });
  const unpriced = unpricedNote(
    Math.max(summary.economics?.unpriced_tokens ?? 0, previous?.economics?.unpriced_tokens ?? 0),
  );
  const partial = summary.window?.since_ms != null && summary.window.since_ms > split;
  const limited = previous?.window?.since_ms != null && previous.window.since_ms > from;
  const metricsOnly = !summary.window || !previous?.window;
  return (
    <section aria-labelledby="periods" className="min-w-0 border-y border-border-subtle py-5">
      <h2 id="periods" className="text-title3 text-ink-primary">
        Compared with the previous {data.days} days
      </h2>
      <p className="mt-1 text-label text-ink-muted">
        Runs started {dt(summary.window?.since_ms ?? split)} – {dt(until)} · Through{" "}
        {new Date(until).toLocaleTimeString(undefined, { timeZone: "UTC" })} UTC
      </p>
      {rows ? (
        <>
          <table className="mt-4 w-full table-fixed text-right text-caption tabular-nums sm:text-label">
            <caption className="sr-only">
              Comparison with runs started {dt(from)} through {dt(split)}
            </caption>
            <thead className="text-ink-muted">
              <tr>
                <th scope="col" className="w-[31%] text-left font-medium">
                  Measure
                </th>
                <th scope="col" className="font-medium">
                  Current
                </th>
                <th scope="col" className="font-medium">
                  Previous
                </th>
                <th scope="col" className="font-medium">
                  Change
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle [overflow-wrap:anywhere]">
              {rows.map((row) => (
                <tr key={row.name}>
                  <th scope="row" className="py-2 pr-1 text-left font-medium text-ink-primary">
                    {row.name}
                  </th>
                  <td className="font-medium">{row.current}</td>
                  <td className="text-ink-muted">{row.previous}</td>
                  <td
                    className={
                      row.direction === "better"
                        ? "text-tone-success-fg"
                        : row.direction === "worse"
                          ? "text-tone-warning-fg"
                          : "text-ink-muted"
                    }
                  >
                    {row.change}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <p className="mt-2 text-caption text-ink-muted">
            Previous period starts {dt(from)}. Delivery and duration use finished runs. Rate changes
            use percentage points (pp). Per-run figures include all starts.
          </p>
        </>
      ) : (
        <p role="status" className="py-2 text-label text-ink-muted">
          {loading
            ? "Loading the previous period…"
            : retry
              ? "Could not load the previous period."
              : partial || limited
                ? "Retention limits the available history. Changes need two complete periods."
                : metricsOnly
                  ? "This daemon does not report comparable periods."
                  : "Both periods need visible runs to show changes."}{" "}
          {retry ? (
            <button type="button" className="underline text-tone-accent-fg" onClick={retry}>
              Retry comparison
            </button>
          ) : null}
        </p>
      )}
      {unpriced ? <p className="mt-1 text-caption text-ink-muted">{unpriced}</p> : null}
    </section>
  );
}
