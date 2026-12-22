import { ChevronRight } from "lucide-react";
import { useState } from "react";
import type { RunView } from "../../protocol/generated";
import { Breakdown } from "./HealthOverview";
import type { Inspection } from "./HealthRuns";
import { TableButton } from "./HealthTrends";
import {
  formatDurationMs,
  formatUsdFromCents,
  type HealthDerivedData,
  isDeliveredRun,
  isFinishedRun,
} from "./healthData";
import { extraVisits } from "./healthHistory";

export function HealthSnapshot({
  data,
  inspect,
  flakyAvailable,
}: {
  data: HealthDerivedData;
  inspect: (v: Inspection) => void;
  flakyAvailable: boolean;
}) {
  const [table, setTable] = useState(false);
  const { flow, quality, harness, economics, denied, contributors, flakyTests } = data;
  const count = (title: string, value: number | undefined, match: (r: RunView) => boolean) => {
    if (!value) return value;
    const rows = contributors.filter(match);
    return rows.length === value ? (
      <button
        type="button"
        onClick={() => inspect({ title, runs: rows })}
        aria-label={`${value} ${title} · Inspect runs`}
      >
        {value}
        <ChevronRight size={12} />
      </button>
    ) : (
      value
    );
  };
  const groups = {
    Flow: {
      "Total runs": count("Total runs", flow?.total_runs, () => true),
      Running: count("Running", flow?.running_runs, (r) => r.status === "running"),
      Waiting: count("Waiting", flow?.waiting_runs, (r) => r.status === "waiting"),
      Finished: count("Finished", flow?.finished_runs, isFinishedRun),
      Delivered: count("Delivered", flow?.delivered_runs, isDeliveredRun),
      "Median duration": flow?.finished_runs ? formatDurationMs(flow.median_duration_ms) : null,
    },
    "Quality & rework": {
      "Clean delivery":
        quality && flow?.finished_runs !== 0
          ? `${(quality.clean_delivery_rate_bps / 100).toFixed(1)}%`
          : null,
      Reroutes: count("Reroutes", quality?.total_reroutes, (r) => extraVisits(r) > 0),
      "Open findings": count("Open findings", quality?.open_findings, (r) =>
        r.findings.some((f) => !f.settled),
      ),
      "Quarantined flaky tests": quality?.quarantined_flaky_tests,
    },
    "Harness health": {
      "Confined runs": harness?.confined_runs,
      "Untrusted runs gated": harness?.untrusted_gated_runs,
      "Policy refusals": data.selectedRepo ? null : harness?.policy_refusals,
      "Engine faults": count(
        "Engine faults",
        harness?.engine_faults,
        (r) => r.stop_reason?.kind === "engine_fault",
      ),
    },
    "Cost & economics": {
      "Weighted tokens": economics?.total_weighted_tokens.toLocaleString(),
      "Cache reads": economics?.total_cache_read_tokens.toLocaleString(),
      "Tokens / run": economics?.avg_weighted_tokens_per_run.toLocaleString(),
      "Estimated cost": economics ? formatUsdFromCents(economics.estimated_cost_cents) : null,
    },
  };
  const available = Object.entries(groups).filter(([, group]) =>
    Object.values(group).some((v) => v != null),
  );
  return (
    <>
      <div className="health-row">
        <h2>System snapshot · {data.selectedRepo ?? "All projects"}</h2>
        <TableButton table={table} onToggle={() => setTable(!table)} />
      </div>
      {!flow && (
        <div>
          <h3>Run counts unavailable</h3>
          <p>Flow telemetry unavailable</p>
        </div>
      )}
      {table ? (
        <div className="health-table">
          <table>
            <thead>
              <tr>
                <th scope="col">Scope</th>
                <th scope="col">Runs</th>
                <th scope="col">Delivered</th>
                <th scope="col">Weighted tokens</th>
              </tr>
            </thead>
            <tbody>
              <tr>
                <th scope="row">{data.selectedRepo ?? "Workspace total"}</th>
                <td>{flow?.total_runs ?? "—"}</td>
                <td>{flow?.delivered_runs ?? "—"}</td>
                <td>{economics?.total_weighted_tokens.toLocaleString() ?? "—"}</td>
              </tr>
            </tbody>
          </table>
          {available.map(([title, group]) => (
            <table key={title}>
              <thead>
                <tr>
                  <th scope="col">{title}</th>
                  <th scope="col">Value</th>
                </tr>
              </thead>
              <tbody>
                {Object.entries(group).map(([name, value]) => (
                  <tr key={name}>
                    <th scope="row">{name}</th>
                    <td>{value ?? "—"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          ))}
        </div>
      ) : (
        <div className="health-grid">
          {available.map(([title, rows]) => (
            <Breakdown key={title} rows={rows} title={title} />
          ))}
        </div>
      )}
      {!denied.has("quality_rework") && (
        <>
          <h2>Flaky tests · last 7 days</h2>
          {flakyTests.length ? (
            <div className="health-table">
              <table>
                <thead>
                  <tr>
                    {["Test", "Project", "Failures", "Failure rate", "State"].map((name) => (
                      <th scope="col" key={name}>
                        {name}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {flakyTests.map((t) => (
                    <tr key={`${t.project_id}:${t.test_id}`}>
                      <th scope="row">{t.test_id}</th>
                      <td>{t.project_id}</td>
                      <td>
                        {t.failures} / {t.total_runs}
                      </td>
                      <td>{(t.failure_rate_bps / 100).toFixed(1)}%</td>
                      <td>{t.quarantined ? "Quarantined" : "Tracked"}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ) : (
            <p>{flakyAvailable ? "No flaky tests tracked." : "Flaky test details unavailable."}</p>
          )}
        </>
      )}
    </>
  );
}
