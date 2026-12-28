import "./health.css";
import { Link, useNavigate } from "@tanstack/react-router";
import { ArrowUpRight, ChevronRight, Info } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import {
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
  PolicyDisabledNotice,
} from "../../components/StateNotice";
import { ModalDialog } from "../../components/ui";

import { parseProjectEntry, useActiveProject } from "../../lib/project";
import { counted } from "../../lib/words";

import { isFeatureDisabledError } from "../../protocol/client";
import {
  useMaintenanceState,
  useMetricsFlaky,
  useMetricsSummary,
  usePolicyStatus,
  useProjects,
  useRuns,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { HealthOverview } from "./HealthOverview";
import { HealthRuns, type Inspection, type InspectionPosition } from "./HealthRuns";
import { HealthSnapshot } from "./HealthSnapshot";
import {
  buildHealthData,
  HEALTH_RANGE_DAYS,
  type HealthDerivedData,
  type HealthRange,
} from "./healthData";
import { cards, DAY_MS, dateLabel, type Metric, type View, views } from "./healthHistory";

import { PeriodComparison } from "./PeriodComparison";

export interface HealthSearchParams {
  range?: HealthRange;
  project?: string;
  repo?: string;
}

const RANGES: readonly HealthRange[] = ["7d", "30d", "90d"];
/** Minute bucket duration in milliseconds so rolling Health query keys stay stable across renders. */
const MINUTE_MS = 60_000;
const ALL_PROJECTS_SENTINEL = "*";

function visibleRuns(selected: string[], current: Inspection["runs"]) {
  const ids = new Set(selected);
  return current.filter((run) => ids.has(run.id));
}

type SavedInspection = Omit<Inspection, "runs"> & {
  scope: string;
  ids: string[];
  position: InspectionPosition;
};
type SavedHealth = {
  workspace: string | null;
  project: string | null;
  range: HealthRange;
  actor?: string | undefined;
  view: View;
  metric: Metric;
  workflow: string;
  selection: SavedInspection;
};

export function HealthPage({ search }: { search: HealthSearchParams }) {
  const navigate = useNavigate();

  const { activeProject, activeWorkspace, setActiveProject } = useActiveProject();

  const range: HealthRange = search.range ?? "30d";
  const rawProjectParam = search.project ?? search.repo;
  const selectedProject =
    rawProjectParam === ALL_PROJECTS_SENTINEL ? null : (rawProjectParam ?? activeProject ?? null);

  const [nowMinuteMs, setNowMinuteMs] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => {
      setNowMinuteMs(Date.now());
    }, MINUTE_MS);
    return () => clearInterval(timer);
  }, []);
  const sinceMs = useMemo(
    () => nowMinuteMs - HEALTH_RANGE_DAYS[range] * DAY_MS,
    [nowMinuteMs, range],
  );

  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const access = useWorkspaceAccess(workspaceReady);
  const policyQuery = usePolicyStatus(workspaceReady);
  const projectsQuery = useProjects(workspaceReady);
  const metricsParams = useMemo(
    () => ({
      since_ms: sinceMs,
      until_ms: nowMinuteMs,
      ...(selectedProject ? { project: selectedProject } : {}),
    }),
    [sinceMs, nowMinuteMs, selectedProject],
  );
  const metricsQuery = useMetricsSummary(workspaceReady, metricsParams);
  const from = sinceMs - (nowMinuteMs - sinceMs);
  const previous = useMetricsSummary(workspaceReady && !!metricsQuery.data?.window, {
    ...metricsParams,
    since_ms: from,
    until_ms: sinceMs,
  });
  const runsQuery = useRuns(true, workspaceReady, selectedProject);

  const metricsDisabled =
    policyQuery.data?.policy.metrics_allowed === false ||
    isFeatureDisabledError(metricsQuery.error);

  const flakyQuery = useMetricsFlaky(
    workspaceReady &&
      !metricsDisabled &&
      !policyQuery.data?.policy.metrics_groups_deny?.includes("quality_rework"),
  );

  const knownProjects = useMemo(
    () =>
      (projectsQuery.data?.items ?? [])
        .map((entry) => parseProjectEntry(entry).id)
        .filter((id) => id.length > 0),
    [projectsQuery.data?.items],
  );

  const data = useMemo(
    () =>
      buildHealthData({
        summary: metricsQuery.data,
        denied: policyQuery.data?.policy.metrics_groups_deny ?? [],
        runs: runsQuery.data?.items ?? [],
        runsAvailable: runsQuery.isSuccess,
        flakyTests: flakyQuery.data?.tests ?? [],
        knownProjects,
        range,
        repo: selectedProject,
        nowMs: nowMinuteMs,
      }),
    [
      metricsQuery.data,
      policyQuery.data?.policy.metrics_groups_deny,
      runsQuery.data?.items,
      runsQuery.isSuccess,
      flakyQuery.data?.tests,
      knownProjects,
      range,
      selectedProject,
      nowMinuteMs,
    ],
  );

  const setSearchParams = (next: { range?: HealthRange; project?: string | null }) => {
    const resolvedRange = next.range ?? range;
    let projectSearch: string | undefined;
    if (next.project === undefined) {
      projectSearch =
        rawProjectParam === ALL_PROJECTS_SENTINEL
          ? ALL_PROJECTS_SENTINEL
          : (selectedProject ?? undefined);
    } else if (next.project === null) {
      projectSearch = activeProject ? ALL_PROJECTS_SENTINEL : undefined;
    } else {
      projectSearch = next.project;
    }
    void navigate({
      to: "/health",
      search: {
        range: resolvedRange,
        ...(projectSearch ? { project: projectSearch } : {}),
      },
      replace: true,
    });
  };

  const drillToWork = (
    status: "active" | "waiting" | "stopped" | "all",
    project?: string | null,
  ) => {
    if (project !== activeProject) {
      const workspace =
        project && access.readableProjects.includes(project) ? activeWorkspace : null;
      setActiveProject(project ?? null, workspace);
    }
    void navigate({
      to: "/work",
      search: {
        tab: "runs",
        status,
      },
    });
  };

  const [saved] = useState<SavedHealth | undefined>(() => {
    const entry = window.history.state?.healthInspection as SavedHealth | undefined;
    return entry &&
      entry.workspace === (activeWorkspace ?? null) &&
      entry.project === selectedProject &&
      entry.range === range &&
      entry.actor === initQuery?.data?.actor_id
      ? entry
      : undefined;
  });
  const [view, setView] = useState<View>(saved?.view ?? "Overview");
  const [metric, setMetric] = useState<Metric>(saved?.metric ?? "rate");
  const [workflow, setWorkflow] = useState(saved?.workflow ?? "");
  const [help, setHelp] = useState(false);
  const scope = JSON.stringify([
    activeWorkspace,
    selectedProject,
    range,
    ...Array.from(data.denied).sort(),
  ]);
  const [selection, setSelection] = useState<SavedInspection | null>(saved?.selection ?? null);
  const inspect = ({ runs, ...target }: Inspection) =>
    setSelection({
      ...target,
      ids: runs.map((r) => r.id),
      scope,
      position: { page: 0, all: false, pending: false, costOrder: false, id: "" },
    });
  const remember = (position: InspectionPosition | null) => {
    const healthInspection: SavedHealth | undefined =
      selection && position
        ? {
            workspace: activeWorkspace ?? null,
            project: selectedProject,
            actor: initQuery?.data?.actor_id,
            range,
            view,
            metric,
            workflow,
            selection: { ...selection, position },
          }
        : undefined;
    window.history.replaceState({ ...window.history.state, healthInspection }, "");
  };
  const summary = metricsQuery.data;
  const fullWindow =
    summary?.window?.since_ms === sinceMs && summary.window.until_ms === nowMinuteMs;
  const comparable =
    fullWindow &&
    previous.data?.window?.since_ms === from &&
    previous.data.window.until_ms === sinceMs;
  const prior = useMemo(
    () =>
      comparable
        ? buildHealthData({
            summary: previous.data,
            denied: [...data.denied],
            range,
            repo: selectedProject,
            nowMs: sinceMs,
            runs: runsQuery.data?.items ?? [],
            runsAvailable: runsQuery.isSuccess,
            flakyTests: [],
          })
        : null,
    [
      comparable,
      data.denied,
      previous.data,
      range,
      selectedProject,
      sinceMs,
      runsQuery.data?.items,
      runsQuery.isSuccess,
    ],
  );
  const historical =
    data.usingRunFilter &&
    fullWindow &&
    (data.contributors.length > 0 || data.flow?.total_runs === 0);
  const complete = (period: HealthDerivedData) =>
    period.usingRunFilter && period.flow?.total_runs === period.contributors.length;
  const baseline =
    prior && complete(data) && complete(prior) && prior.denied.size === data.denied.size
      ? prior
      : null;
  const workflows = Array.from(
    new Set([...data.contributors, ...(baseline?.contributors ?? [])].map((r) => r.workflow)),
  ).sort();
  const filter = workflows.includes(workflow) ? workflow : "";
  const reports = views.filter(
    (v) =>
      !(v === "Quality" && data.denied.has("quality_rework")) &&
      !(v === "Cost" && data.denied.has("economics")),
  );
  const page = historical && reports.includes(view) ? view : "System snapshot";
  const year = (time: number) =>
    new Date(time).toLocaleString(undefined, {
      timeZone: "UTC",
      dateStyle: "medium",
      timeStyle: "short",
    });
  const showControls = workspaceReady && !metricsDisabled;
  const projects =
    selectedProject && !data.availableRepos.includes(selectedProject)
      ? [selectedProject, ...data.availableRepos]
      : data.availableRepos;
  return (
    <main className="health-report">
      <div className="health-row health-header">
        <h1>Health</h1>
        {showControls && (
          <>
            <select
              aria-label="Filter by project"
              value={selectedProject ?? ""}
              onChange={(event) => {
                setWorkflow("");
                setSearchParams({ project: event.target.value || null });
              }}
            >
              <option value="">All projects</option>
              {projects.map((name) => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </select>
            <button type="button" onClick={() => setHelp(true)}>
              <Info size={14} />
              How it works
            </button>
          </>
        )}
      </div>
      {showControls && (
        <>
          {historical && (
            <fieldset className="health-tabs" aria-label="Health views">
              {reports.map((name) => (
                <button
                  type="button"
                  key={name}
                  aria-pressed={page === name}
                  onClick={() => {
                    setView(name);
                    if (name !== "System snapshot")
                      setMetric(name === "Quality" ? "repeat" : (cards[name][0] ?? "total"));
                  }}
                >
                  {name}
                </button>
              ))}
            </fieldset>
          )}
          <div className="health-row health-filter">
            <div className="health-actions">
              <fieldset aria-label="Time window" className="health-segment">
                {RANGES.map((r) => (
                  <button
                    type="button"
                    key={r}
                    aria-pressed={range === r}
                    onClick={() => setSearchParams({ range: r })}
                  >
                    {r}
                  </button>
                ))}
              </fieldset>
              {page !== "System snapshot" && (
                <select
                  aria-label="Filter by workflow"
                  value={filter}
                  onChange={(event) => setWorkflow(event.target.value)}
                >
                  <option value="">All workflows</option>
                  {workflows.map((name) => (
                    <option key={name}>{name}</option>
                  ))}
                </select>
              )}
            </div>
            <span
              title={`${year(summary?.window?.since_ms ?? sinceMs)} – ${year(nowMinuteMs)} UTC`}
            >
              {summary?.window
                ? dateLabel((summary.window.since_ms ?? sinceMs) + DAY_MS) +
                  " – " +
                  dateLabel(nowMinuteMs)
                : "Daemon summary"}
              {baseline && ` · vs ${dateLabel(from + DAY_MS)} – ${dateLabel(sinceMs)}`}
            </span>
          </div>
        </>
      )}
      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : metricsDisabled ? (
        <PolicyDisabledNotice
          title="Metrics are disabled"
          reason={
            policyQuery.data?.policy.metrics_allowed === false
              ? "Organization policy turns telemetry collection off. Runs continue executing normally."
              : "Project settings disable telemetry collection. Update project settings to re-enable it."
          }
        />
      ) : !workspaceReady ||
        metricsQuery.isLoading ||
        runsQuery.isLoading ||
        policyQuery.isLoading ? (
        <LoadingSkeleton rows={4} label="Loading health telemetry" />
      ) : metricsQuery.isError ? (
        <ErrorBanner error={metricsQuery.error} onRetry={() => void metricsQuery.refetch()} />
      ) : (
        <>
          {runsQuery.isError && (
            <ErrorBanner error={runsQuery.error} onRetry={() => void runsQuery.refetch()} />
          )}
          {activeWorkspace && (
            <p>
              Project metrics cover all accessible workspaces. Work keeps projects in{" "}
              {access.workspace?.name ?? activeWorkspace} filtered to that workspace.
            </p>
          )}
          {summary?.window && !fullWindow && (
            <p role="status">
              Retention limits the available history. The snapshot covers the available period.
            </p>
          )}
          {fullWindow && data.usingRunFilter && !historical && (
            <p role="status">
              Run details are unavailable for these starts. The snapshot shows project totals.
            </p>
          )}
          {historical && !complete(data) && (
            <p role="status">
              Trends cover {counted(data.contributors.length, "visible run", "visible runs")}. The
              system snapshot covers {counted(data.flow?.total_runs ?? 0, "start", "starts")}.
              Changes require matching totals.
            </p>
          )}
          {page === "System snapshot" ? (
            <>
              <HealthSnapshot data={data} inspect={inspect} flakyAvailable={flakyQuery.isSuccess} />
              {data.flow && (
                <p>n = {counted(data.flow.total_runs, "run", "runs")} · All workflows</p>
              )}
              {flakyQuery.isError && !data.denied.has("quality_rework") && (
                <ErrorBanner error={flakyQuery.error} onRetry={() => void flakyQuery.refetch()} />
              )}
            </>
          ) : (
            <>
              <HealthOverview
                report={page}
                selected={metric}
                onMetric={setMetric}
                workflow={filter}
                onWorkflow={setWorkflow}
                data={data}
                previous={baseline}
                end={nowMinuteMs}
                inspect={inspect}
                openWork={drillToWork}
              />
              <div className="health-row">
                <button type="button" onClick={() => setView("System snapshot")}>
                  Safety, flaky tests and project totals <ChevronRight size={14} />
                </button>
                {filter &&
                  selectedProject &&
                  (!activeWorkspace || access.readableProjects.includes(selectedProject)) &&
                  (!filter.includes("/") || selectedProject === "default") && (
                    <Link
                      to="/editor/$workflow"
                      params={{ workflow: filter }}
                      search={
                        filter.includes("/")
                          ? {}
                          : {
                              place:
                                selectedProject === "default"
                                  ? "project"
                                  : `other:${selectedProject}`,
                            }
                      }
                    >
                      Open {filter} in Studio <ArrowUpRight size={13} />
                    </Link>
                  )}
              </div>
            </>
          )}
          {summary && !data.denied.has("flow") && (!filter || page === "System snapshot") && (
            <PeriodComparison
              data={data}
              summary={{
                ...summary,
                flow: data.flow,
                quality_rework: data.quality,
                economics: data.economics,
              }}
              previous={previous.data}
              from={from}
              split={sinceMs}
              until={nowMinuteMs}
              loading={previous.isLoading}
              retry={previous.isError ? () => void previous.refetch() : undefined}
            />
          )}
          {selection?.scope === scope && runsQuery.isSuccess && !data.denied.has("flow") && (
            <HealthRuns
              selection={{ ...selection, runs: visibleRuns(selection.ids, data.contributors) }}
              denied={data.denied}
              position={selection.position.id ? selection.position : undefined}
              remember={remember}
              close={() => {
                remember(null);
                setSelection(null);
              }}
            />
          )}
        </>
      )}
      <ModalDialog open={help} onOpenChange={setHelp} title="How to read Health">
        <div className="space-y-3 text-body">
          <p>
            Choose a project, a workflow and a metric. Trends compare equal rolling periods. Dates
            label the end of each 24-hour interval. The current period runs from {year(sinceMs)} to{" "}
            {year(nowMinuteMs)} UTC, excluding the end.
          </p>
          <p>
            Select a chart point with the arrow keys or use Table to inspect contributing runs.
            Volume groups days or weeks. Longer periods in other views group three or six days.
          </p>
          <p>
            Delivery rate divides deliveries by finished runs. A successful run can finish without
            changes. Changes in rates use percentage points (pp).
          </p>
          <p>
            Repeat visits count the times that a run came back to a step or to a delivery check,
            after a failure or because the work was sent back. Runs with rework have one or more.
          </p>
          <p>
            Cost is what the tokens of a run are worth at API prices. It leaves out the tokens of a
            model with no price. Cost per delivery includes all runs. The system snapshot includes
            all workflows in the selected project and period. Median duration comes from the daemon
            for finished runs only.
          </p>
        </div>
      </ModalDialog>
    </main>
  );
}
