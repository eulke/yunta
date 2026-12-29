import { ArrowRight, ChevronRight } from "lucide-react";
import type { ReactNode } from "react";
import { formatCount, goesOnByItself } from "../../lib/format";
import { wordOf } from "../../lib/marks";
import { counted } from "../../lib/words";
import type { RunOutcome, RunStatus, RunView } from "../../protocol/generated";
import { capital } from "../models/words";
import type { Inspection } from "./HealthRuns";
import { Change, HealthTrends } from "./HealthTrends";
import { extractProjectName, type HealthDerivedData } from "./healthData";
import {
  cacheSays,
  cards,
  display,
  type Metric,
  metrics,
  type Report,
  type Totals,
  totals,
  unpricedNote,
} from "./healthHistory";
import { RepeatVisits, repeatVisitsOf, totalRepeats } from "./RepeatVisits";

type Inspect = (selection: Inspection) => void;
export function Breakdown({ title, rows }: { title: string; rows: Record<string, ReactNode> }) {
  return (
    <section>
      <h3>{title}</h3>
      <dl>
        {Object.entries(rows).map(([name, value]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>{value ?? "—"}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}

function groupRuns(runs: RunView[], key: (run: RunView) => string) {
  const groups: Record<string, RunView[]> = Object.create(null);
  for (const run of runs) {
    const id = key(run);
    groups[id] ??= [];
    groups[id].push(run);
  }
  return groups;
}

function OutcomeBar({ runs, inspect }: { runs: RunView[]; inspect: Inspect }) {
  const grouping = groupRuns(
    runs,
    (r) => r.outcome ?? (goesOnByItself(r.status) ? "running" : r.status),
  );
  const ended = (it: RunOutcome) => [it, wordOf("RunOutcome", it)] as const;
  // Nobody knows who reads these, so a run waits for an answer and not for the reader.
  const stands = (it: RunStatus) => [it, wordOf("RunStatus", it, "unknown")] as const;
  const kinds = [
    ended("delivered"),
    ended("no_changes"),
    stands("closed"),
    stands("waiting"),
    stands("running"),
    stands("stopped"),
    stands("finished"),
  ];
  const groups = kinds.flatMap(([key, word], index) => {
    const items = grouping[key];
    const color = `var(--s-dataviz-${[1, 0, 3, 2, 4, 6, 5][index]})`;
    return items ? [{ label: capital(word), items, color }] : [];
  });
  return (
    <section className="health-results" aria-label="Outcome summary">
      <div className="health-row">
        <h2>Run outcomes</h2>
        <strong>
          n = {runs.length} {runs.length === 1 ? "run" : "runs"}
        </strong>
      </div>
      <div className="health-bar" aria-hidden="true">
        {groups.map((g) => (
          <div key={g.label} style={{ flex: g.items.length, background: g.color }} />
        ))}
      </div>
      <div className="health-actions">
        {groups.map((g) => (
          <button
            type="button"
            key={g.label}
            onClick={() => inspect({ title: g.label, runs: g.items })}
          >
            <i style={{ background: g.color }} />
            {g.label} <b>{g.items.length}</b>
          </button>
        ))}
      </div>
    </section>
  );
}

function Detail({
  report,
  stats,
  runs,
  inspect,
  denied,
}: {
  report: Report;
  stats: Totals;
  runs: RunView[];
  inspect: Inspect;
  denied: Set<string>;
}) {
  const quality = report === "Quality";
  const unpriced = unpricedNote(stats.used?.unpriced);
  const metricLink = (title: string, value: number | null, match: (run: RunView) => boolean) =>
    value ? (
      <button
        type="button"
        aria-label={`${value} ${title} · Inspect runs`}
        onClick={() => inspect({ title, runs: runs.filter(match) })}
      >
        {value} <ChevronRight size={12} />
      </button>
    ) : (
      value
    );
  return (
    <>
      {quality ? (
        <>
          <div className="health-grid">
            <Breakdown
              title="Rework"
              rows={{
                "Repeat visits":
                  stats.visits === null ? null : <RepeatVisits of={repeatVisitsOf(runs)} />,
                "Open findings": metricLink("Open findings", stats.open, (r) =>
                  r.findings.some((f) => !f.settled),
                ),
                "Runs with rework": metricLink(
                  "Runs with rework",
                  stats.repeated,
                  (r) => totalRepeats(r.repeat_visits) > 0,
                ),
              }}
            />
            <Breakdown
              title="Delivery"
              rows={{
                Delivered: stats.delivered,
                Finished: stats.finished,
                "No changes": stats.noChanges,
              }}
            />
          </div>
          <p>Repeat visits can be intentional. Inspect the route before changing the workflow.</p>
        </>
      ) : (
        <>
          <div className="health-grid">
            <Breakdown
              title="Token use"
              rows={{
                Total: stats.used && formatCount(stats.used.tokens),
                "Cache reads": stats.used && cacheSays(stats.used.cached, stats.used.input),
                "Average per run": stats.avg == null ? null : formatCount(stats.avg),
              }}
            />
            <Breakdown
              title="Cost"
              rows={{
                Total: display("cost", stats.cost),
                Deliveries: stats.delivered,
                "Cost per delivery": display("unit", stats.unit),
              }}
            />
          </div>
          {unpriced ? <p>{unpriced}</p> : null}
        </>
      )}
      {!denied.has("quality_rework") && (
        <>
          <h2>Runs with and without repeat visits</h2>
          <div className="health-table">
            <table>
              <thead>
                <tr>
                  <th scope="col">Route</th>
                  <th scope="col">Runs</th>
                  <th scope="col">Delivery</th>
                  {!denied.has("economics") && <th scope="col">Cost / delivery</th>}
                </tr>
              </thead>
              <tbody>
                {["Single pass", "Repeat visits"].map((title, i) => {
                  const items = runs.filter(
                    (r) => totalRepeats(r.repeat_visits) > 0 === Boolean(i),
                  );
                  const row = totals(items, denied);
                  return (
                    <tr key={title}>
                      <th scope="row">
                        <button type="button" onClick={() => inspect({ title, runs: items })}>
                          {title}
                        </button>
                      </th>
                      <td>{row.total}</td>
                      <td>{display("rate", row.rate)}</td>
                      {!denied.has("economics") && <td>{display("unit", row.unit)}</td>}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
          <p>These groups can differ in complexity. Compare one workflow at a time.</p>
        </>
      )}
    </>
  );
}

export function HealthOverview({
  report,
  selected,
  onMetric,
  workflow,
  onWorkflow,
  data,
  previous,
  end,
  inspect,
  openWork,
}: {
  report: Report;
  selected: Metric;
  onMetric: (key: Metric) => void;
  workflow: string;
  onWorkflow: (name: string) => void;
  data: HealthDerivedData;
  previous: HealthDerivedData | null;
  end: number;
  inspect: Inspect;
  openWork: (status: "active" | "waiting" | "stopped" | "all", project: string | null) => void;
}) {
  const { denied, days } = data;
  const collect = (period: HealthDerivedData) => {
    const rows = period.contributors;
    const filtered = workflow ? rows.filter((r) => r.workflow === workflow) : rows;
    const median =
      !workflow && period.flow?.finished_runs && period.flow.total_runs === filtered.length
        ? period.flow.median_duration_ms
        : null;
    return { runs: filtered, stats: totals(filtered, denied, median) };
  };
  const { runs, stats } = collect(data);
  const prior = previous ? collect(previous) : null;
  const keys = cards[report]
    .map((k) => (k === "median" && workflow ? "total" : k))
    .filter(
      (k) =>
        !(denied.has("quality_rework") && (k === "repeat" || k === "visits")) &&
        !(
          denied.has("economics") &&
          (k === "cost" || k === "unit" || k === "avg" || k === "tokens")
        ),
    );
  const metric = keys.includes(selected) ? selected : (keys[0] ?? "total");
  const groups = groupRuns(runs, (r) => r.workflow);
  const priorGroups = groupRuns(prior?.runs ?? [], (r) => r.workflow);
  const projects = groupRuns(runs, extractProjectName);
  const columns = keys.filter((k) => k !== "median");
  const names = Array.from(new Set([...Object.keys(groups), ...Object.keys(priorGroups)])).sort();
  return (
    <>
      <div className="health-cards">
        {keys.map((key) => {
          const base = prior?.stats[key] ?? null;
          return (
            <button
              type="button"
              key={key}
              aria-pressed={key === metric}
              onClick={() => onMetric(key)}
            >
              <span>{metrics[key][0]}</span>
              <strong>{display(key, stats[key])}</strong>
              <Change metric={key} value={stats[key]} previous={base} />
              <small>{metrics[key][1]}</small>
            </button>
          );
        })}
      </div>
      {runs.length === 0 && <p role="status">No runs start in this selection.</p>}
      <HealthTrends
        key={days}
        report={report}
        runs={runs}
        prior={prior?.runs ?? null}
        end={end}
        days={days}
        denied={denied}
        metric={metric}
        median={stats.median}
        previousMedian={prior?.stats.median ?? null}
        inspect={inspect}
      />
      {(report === "Quality" || report === "Cost") && (
        <Detail report={report} stats={stats} runs={runs} denied={denied} inspect={inspect} />
      )}
      {names.length > 0 && (
        <>
          <div className="health-row">
            <h2>By workflow</h2>
            {metric !== "median" && prior && (
              <span>Change in {metrics[metric][0].toLowerCase()}</span>
            )}
          </div>
          <div className="health-table">
            <table>
              <thead>
                <tr>
                  <th scope="col">Workflow</th>
                  {metric !== "median" && prior && <th scope="col">Change</th>}
                  {columns.map((k) => (
                    <th key={k} scope="col">
                      {metrics[k][0]}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {names.map((name) => {
                  const row = totals(groups[name] ?? [], denied);
                  const baseline = prior ? totals(priorGroups[name] ?? [], denied) : null;
                  return (
                    <tr key={name}>
                      <th scope="row">
                        <button
                          type="button"
                          onClick={() =>
                            workflow ? inspect({ title: name, runs }) : onWorkflow(name)
                          }
                        >
                          {name}
                          <ChevronRight size={12} />
                        </button>
                      </th>
                      {metric !== "median" && baseline && (
                        <td>
                          <details>
                            <summary>
                              <Change
                                metric={metric}
                                value={row[metric]}
                                previous={baseline[metric]}
                              />
                            </summary>
                            Previous · {display(metric, baseline[metric])}
                          </details>
                        </td>
                      )}
                      {columns.map((k) => (
                        <td key={k}>{display(k, row[k])}</td>
                      ))}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </>
      )}
      <OutcomeBar runs={runs} inspect={inspect} />
      <div className="health-row">
        <button type="button" onClick={() => inspect({ title: "Contributing runs", runs })}>
          Inspect {counted(runs.length, "run", "runs")} · {counted(days, "day", "days")}{" "}
          <ArrowRight size={14} />
        </button>
        <div className="health-actions health-work">
          {stats.running > 0 && (
            <button type="button" onClick={() => openWork("active", data.selectedRepo)}>
              Active in Work
            </button>
          )}
          {stats.waiting > 0 && (
            <button type="button" onClick={() => openWork("waiting", data.selectedRepo)}>
              Waiting for an answer in Work
            </button>
          )}
          {stats.stopped > 0 && (
            <button type="button" onClick={() => openWork("stopped", data.selectedRepo)}>
              Stopped in Work
            </button>
          )}
          <button type="button" onClick={() => openWork("all", data.selectedRepo)}>
            All runs in Work <ArrowRight size={14} />
          </button>
        </div>
      </div>
      {runs.length > 0 && (
        <>
          <h2>By project</h2>
          <div className="health-table">
            <table>
              <thead>
                <tr>
                  <th scope="col">Project</th>
                  <th scope="col">Runs</th>
                  <th scope="col">Delivered</th>
                  <th scope="col">Waiting for an answer</th>
                  {!denied.has("economics") && <th scope="col">Tokens</th>}
                </tr>
              </thead>
              <tbody>
                {Object.entries(projects).map(([name, list]) => {
                  const row = totals(list ?? [], denied);
                  return (
                    <tr key={name}>
                      <th scope="row">
                        <button type="button" onClick={() => openWork("all", name)}>
                          {name}
                          <ChevronRight size={12} />
                        </button>
                      </th>
                      <td>{row.total}</td>
                      <td>{row.delivered}</td>
                      <td>
                        <button
                          type="button"
                          aria-label={`${counted(row.waiting, "run", "runs")} waiting for an answer in ${name}`}
                          onClick={() => openWork("waiting", name)}
                        >
                          {row.waiting}
                        </button>
                      </td>
                      {!denied.has("economics") && <td>{display("tokens", row.tokens)}</td>}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </>
      )}
    </>
  );
}
