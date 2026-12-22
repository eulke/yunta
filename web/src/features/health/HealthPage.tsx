import { useNavigate } from "@tanstack/react-router";
import { BarChart3, Table2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
  PolicyDisabledNotice,
} from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { formatTokens } from "../../lib/format";
import { parseProjectEntry, useActiveProject } from "../../lib/project";
import { useTheme } from "../../lib/theme";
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
import { EChartsBox, type EChartsOption } from "./EChartsBox";
import {
  buildHealthData,
  computeCleanDeliveryPct,
  formatDurationMs,
  formatUsdFromCents,
  HEALTH_RANGE_DAYS,
  type HealthRange,
} from "./healthData";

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

export function HealthPage({ search }: { search: HealthSearchParams }) {
  const navigate = useNavigate();
  const { tokens } = useTheme();
  const { activeProject, activeWorkspace, setActiveProject } = useActiveProject();
  const [tableView, setTableView] = useState(false);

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
    () => nowMinuteMs - HEALTH_RANGE_DAYS[range] * 24 * 60 * 60 * 1000,
    [nowMinuteMs, range],
  );

  const { maintenanceReason, workspaceReady } = useMaintenanceState();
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

  const flakyQuery = useMetricsFlaky(workspaceReady && !metricsDisabled);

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

  const flowOption = useMemo<EChartsOption>(() => {
    const hasDaily = data.dailySeries.length > 0;
    const hasMultiDay = data.dailySeries.length >= 2;
    const xLabels = hasDaily
      ? data.dailySeries.map((d) => d.day.slice(5))
      : ["Delivered", "Waiting", "Running", "Stopped", "Failed"];
    const seriesValues = hasDaily
      ? data.dailySeries.map((d) => d.delivered)
      : [
          data.outcomes.delivered,
          data.outcomes.waiting,
          data.outcomes.running,
          data.outcomes.stopped,
          data.outcomes.failed,
        ];
    const totalValues = hasDaily ? data.dailySeries.map((d) => d.total) : [];

    return {
      animation: false,
      grid: { left: 42, right: 16, top: 32, bottom: 28 },
      legend: hasDaily
        ? {
            top: 0,
            right: 8,
            itemWidth: 12,
            itemHeight: 8,
            textStyle: { color: tokens.ink.muted, fontSize: 11 },
          }
        : { show: false },
      tooltip: {
        trigger: "axis",
        backgroundColor: tokens.surfaces.overlay,
        borderColor: tokens.borders.default,
        textStyle: { color: tokens.ink.primary, fontSize: 12 },
      },
      xAxis: {
        type: "category",
        data: xLabels,
        axisLine: { lineStyle: { color: tokens.borders.subtle } },
        axisTick: { show: false },
        axisLabel: { color: tokens.ink.muted, fontSize: 11 },
      },
      yAxis: {
        type: "value",
        minInterval: 1,
        splitLine: { lineStyle: { color: tokens.borders.subtle } },
        axisLabel: { color: tokens.ink.muted, fontSize: 11 },
      },
      series: hasMultiDay
        ? [
            {
              name: "Total runs",
              type: "line",
              smooth: false,
              symbolSize: 6,
              data: totalValues,
              lineStyle: { width: 1.5, color: tokens.ink.muted, type: "dashed" },
              itemStyle: { color: tokens.ink.muted },
            },
            {
              name: "Delivered",
              type: "line",
              smooth: false,
              symbolSize: 7,
              data: seriesValues,
              lineStyle: { width: 2, color: tokens.dataviz.series[0] },
              itemStyle: { color: tokens.dataviz.series[0] },
              areaStyle: { color: tokens.dataviz.series[0], opacity: 0.12 },
            },
          ]
        : hasDaily
          ? [
              {
                name: "Total runs",
                type: "bar",
                barMaxWidth: 28,
                data: totalValues,
                itemStyle: { color: tokens.ink.muted, borderRadius: [3, 3, 0, 0] },
              },
              {
                name: "Delivered",
                type: "bar",
                barMaxWidth: 28,
                data: seriesValues,
                itemStyle: { color: tokens.dataviz.series[0], borderRadius: [3, 3, 0, 0] },
              },
            ]
          : [
              {
                name: "Runs",
                type: "bar",
                barMaxWidth: 28,
                data: seriesValues,
                itemStyle: { color: tokens.dataviz.series[0], borderRadius: [3, 3, 0, 0] },
              },
            ],
    };
  }, [data, tokens]);

  const hasFinishedRuns = data.outcomes.finished > 0;
  const cleanPctVal = useMemo(() => {
    const pct = computeCleanDeliveryPct(data);
    return pct === null ? null : Number(pct.toFixed(1));
  }, [data]);
  const cleanPct = cleanPctVal !== null ? cleanPctVal.toFixed(1) : null;

  const qualityOption = useMemo<EChartsOption>(() => {
    const items: Array<{ label: string; value: number; color: string }> = [];
    if (cleanPctVal !== null) {
      items.push({
        label: "Clean delivery %",
        value: cleanPctVal,
        color: tokens.dataviz.series[0] ?? "#2563eb",
      });
    }
    items.push({
      label: "Reroutes",
      value: data.quality?.total_reroutes ?? data.byRepo.reduce((acc, r) => acc + r.reroutes, 0),
      color: tokens.dataviz.series[2] ?? "#d97706",
    });
    if (data.quality) {
      items.push({
        label: "Open findings",
        value: data.quality.open_findings,
        color: tokens.dataviz.series[3] ?? "#dc2626",
      });
    }
    items.push({
      label: "Quarantined flaky",
      value:
        data.quality?.quarantined_flaky_tests ??
        data.flakyTests.filter((t) => t.quarantined).length,
      color: tokens.dataviz.series[4] ?? "#7c3aed",
    });
    const categories = items.map((item) => item.label);
    const values = items.map((item) => item.value);
    const barColors = items.map((item) => item.color);
    return {
      animation: false,
      grid: { left: 132, right: 36, top: 12, bottom: 20 },
      tooltip: {
        trigger: "axis",
        axisPointer: { type: "shadow" },
        backgroundColor: tokens.surfaces.overlay,
        borderColor: tokens.borders.default,
        textStyle: { color: tokens.ink.primary, fontSize: 12 },
      },
      xAxis: {
        type: "value",
        splitLine: { lineStyle: { color: tokens.borders.subtle } },
        axisLabel: { color: tokens.ink.muted, fontSize: 11 },
      },
      yAxis: {
        type: "category",
        data: categories,
        inverse: true,
        axisLine: { show: false },
        axisTick: { show: false },
        axisLabel: { color: tokens.ink.body, fontSize: 12 },
      },
      series: [
        {
          name: "Quality",
          type: "bar",
          barMaxWidth: 18,
          data: values.map((val, idx) => ({
            value: val,
            itemStyle: {
              color: barColors[idx] ?? tokens.dataviz.series[0],
              borderRadius: [0, 3, 3, 0],
            },
          })),
          label: { show: true, position: "right", color: tokens.ink.muted, fontSize: 11 },
        },
      ],
    };
  }, [data, tokens, cleanPctVal]);

  const harnessOption = useMemo<EChartsOption>(() => {
    const categories = ["Confined runs", "Untrusted gated", "Policy refusals", "Engine faults"];
    const values = [
      data.harness?.confined_runs ?? 0,
      data.harness?.untrusted_gated_runs ?? 0,
      data.harness?.policy_refusals ?? 0,
      data.harness?.engine_faults ?? 0,
    ];
    const barColors = [
      tokens.dataviz.series[5],
      tokens.dataviz.series[6],
      tokens.dataviz.series[2],
      tokens.dataviz.series[3],
    ];
    return {
      animation: false,
      grid: { left: 120, right: 36, top: 12, bottom: 20 },
      tooltip: {
        trigger: "axis",
        axisPointer: { type: "shadow" },
        backgroundColor: tokens.surfaces.overlay,
        borderColor: tokens.borders.default,
        textStyle: { color: tokens.ink.primary, fontSize: 12 },
      },
      xAxis: {
        type: "value",
        minInterval: 1,
        splitLine: { lineStyle: { color: tokens.borders.subtle } },
        axisLabel: { color: tokens.ink.muted, fontSize: 11 },
      },
      yAxis: {
        type: "category",
        data: categories,
        inverse: true,
        axisLine: { show: false },
        axisTick: { show: false },
        axisLabel: { color: tokens.ink.body, fontSize: 12 },
      },
      series: [
        {
          name: "Harness",
          type: "bar",
          barMaxWidth: 18,
          data: values.map((val, idx) => ({
            value: val,
            itemStyle: {
              color: barColors[idx] ?? tokens.dataviz.series[6],
              borderRadius: [0, 3, 3, 0],
            },
          })),
          label: { show: true, position: "right", color: tokens.ink.muted, fontSize: 11 },
        },
      ],
    };
  }, [data, tokens]);

  const economicsOption = useMemo<EChartsOption>(() => {
    const repoBars = data.byRepo.filter((r) => r.weightedTokens > 0).slice(0, 8);
    const categories =
      repoBars.length > 0
        ? repoBars.map((r) => r.repo)
        : ["Weighted tokens", "Avg per run", "Cache read"];
    const values =
      repoBars.length > 0
        ? repoBars.map((r) => r.weightedTokens)
        : [
            data.economics?.total_weighted_tokens ?? 0,
            data.economics?.avg_weighted_tokens_per_run ?? 0,
            data.economics?.total_cache_read_tokens ?? 0,
          ];
    return {
      animation: false,
      grid: { left: 120, right: 48, top: 12, bottom: 20 },
      tooltip: {
        trigger: "axis",
        axisPointer: { type: "shadow" },
        backgroundColor: tokens.surfaces.overlay,
        borderColor: tokens.borders.default,
        textStyle: { color: tokens.ink.primary, fontSize: 12 },
      },
      xAxis: {
        type: "value",
        splitLine: { lineStyle: { color: tokens.borders.subtle } },
        axisLabel: {
          color: tokens.ink.muted,
          fontSize: 11,
          formatter: (v: number) => formatTokens(v),
        },
      },
      yAxis: {
        type: "category",
        data: categories,
        inverse: true,
        axisLine: { show: false },
        axisTick: { show: false },
        axisLabel: { color: tokens.ink.body, fontSize: 12 },
      },
      series: [
        {
          name: "Tokens",
          type: "bar",
          barMaxWidth: 18,
          data: values,
          itemStyle: { color: tokens.dataviz.series[0], borderRadius: [0, 3, 3, 0] },
          label: {
            show: true,
            position: "right",
            color: tokens.ink.muted,
            fontSize: 11,
            formatter: (p: { value?: unknown }) =>
              typeof p.value === "number" ? formatTokens(p.value) : "",
          },
        },
      ],
    };
  }, [data, tokens]);

  const hasRecordedQuality =
    hasFinishedRuns ||
    cleanPct !== null ||
    (data.quality?.total_reroutes ?? 0) > 0 ||
    (data.quality?.open_findings ?? 0) > 0 ||
    (data.quality?.quarantined_flaky_tests ?? 0) > 0 ||
    data.byRepo.some((r) => r.reroutes > 0) ||
    data.flakyTests.some((t) => t.quarantined);

  const hasRecordedCost =
    (data.economics?.total_weighted_tokens ?? 0) > 0 ||
    (data.economics?.estimated_cost_cents ?? 0) > 0 ||
    data.byRepo.some((r) => r.weightedTokens > 0);
  const runWeightedTokensTotal = data.byRepo.reduce((sum, r) => sum + r.weightedTokens, 0);

  const outcomeSegments = [
    {
      key: "delivered",
      label: "delivered",
      count: data.outcomes.delivered,
      status: "all" as const,
      colorClass: "bg-tone-success-solid",
    },
    {
      key: "waiting",
      label: "waiting",
      count: data.outcomes.waiting,
      status: "waiting" as const,
      colorClass: "bg-tone-warning-solid",
    },
    {
      key: "running",
      label: "running",
      count: data.outcomes.running,
      status: "active" as const,
      colorClass: "bg-tone-info-solid",
    },
    {
      key: "stopped",
      label: "stopped",
      count: data.outcomes.stopped,
      status: "stopped" as const,
      colorClass: "bg-border-strong",
    },
    {
      key: "failed",
      label: "failed",
      count: data.outcomes.failed,
      status: "all" as const,
      colorClass: "bg-tone-danger-solid",
    },
  ];

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-6">
      <div className="flex flex-wrap items-end justify-between gap-4 border-b border-border-subtle pb-4">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Run metrics
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Health</h1>
          {activeWorkspace ? (
            <p className="mt-1 max-w-md text-label text-ink-muted">
              Project metrics include all accessible workspaces. Opening a project in{" "}
              {access.workspace?.name ?? activeWorkspace} keeps Work filtered to that workspace.
            </p>
          ) : null}
        </div>

        {!metricsDisabled ? (
          <div className="flex flex-wrap items-center gap-2">
            <fieldset
              aria-label="Time window"
              className="m-0 inline-flex rounded-sm border border-border-default bg-surface-base p-0.5"
            >
              {RANGES.map((r) => (
                <button
                  key={r}
                  type="button"
                  aria-pressed={range === r}
                  onClick={() => setSearchParams({ range: r })}
                  className={`rounded-xs px-2.5 py-1 text-caption font-medium cursor-pointer ${
                    range === r
                      ? "bg-ctrl-selected text-ink-primary"
                      : "text-ink-muted hover:text-ink-primary"
                  }`}
                >
                  {r}
                </button>
              ))}
            </fieldset>

            {data.availableRepos.length > 0 ? (
              <label className="inline-flex items-center gap-1.5 text-caption text-ink-muted">
                <span className="sr-only">Project filter</span>
                <select
                  aria-label="Filter by project"
                  value={selectedProject ?? ""}
                  onChange={(e) => setSearchParams({ project: e.target.value || null })}
                  className="rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-label text-ink-primary"
                >
                  <option value="">All projects</option>
                  {data.availableRepos.map((proj) => (
                    <option key={proj} value={proj}>
                      {proj}
                    </option>
                  ))}
                </select>
              </label>
            ) : null}

            <Button
              variant="secondary"
              size="sm"
              onClick={() => setTableView((prev) => !prev)}
              aria-pressed={tableView}
            >
              {tableView ? (
                <BarChart3 className="h-3.5 w-3.5" />
              ) : (
                <Table2 className="h-3.5 w-3.5" />
              )}
              <span>{tableView ? "View charts" : "View as table"}</span>
            </Button>
          </div>
        ) : null}
      </div>

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : metricsDisabled ? (
        <div className="max-w-[72ch]">
          <PolicyDisabledNotice
            title="Metrics are disabled"
            reason={
              policyQuery.data?.policy.metrics_allowed === false
                ? "Organization policy turns telemetry collection off. Runs continue executing normally."
                : "Project settings disable telemetry collection. Update project settings to re-enable it."
            }
          />
        </div>
      ) : metricsQuery.isLoading || (runsQuery.isLoading && !metricsQuery.data) ? (
        <LoadingSkeleton rows={4} label="Loading health telemetry" />
      ) : metricsQuery.isError ? (
        <ErrorBanner error={metricsQuery.error} onRetry={() => void metricsQuery.refetch()} />
      ) : data.outcomes.total === 0 &&
        !data.flow &&
        !data.quality &&
        !data.harness &&
        !data.economics ? (
        runsQuery.isError ? (
          <ErrorBanner error={runsQuery.error} onRetry={() => void runsQuery.refetch()} />
        ) : (
          <EmptyState
            title="No telemetry recorded yet"
            description="Completed runs populate flow, rework, harness health, and token economics here."
            action={
              <button
                type="button"
                onClick={() => drillToWork("all", selectedProject)}
                className="text-label text-tone-accent-fg hover:underline cursor-pointer"
              >
                Open Work →
              </button>
            }
          />
        )
      ) : (
        <div className="space-y-7">
          {runsQuery.isError ? (
            <ErrorBanner error={runsQuery.error} onRetry={() => void runsQuery.refetch()} />
          ) : null}
          {metricsQuery.data && !data.denied.has("flow") ? (
            <PeriodComparison
              data={data}
              summary={metricsQuery.data}
              previous={previous.data}
              from={from}
              split={sinceMs}
              until={nowMinuteMs}
              loading={previous.isLoading}
              retry={previous.isError ? () => void previous.refetch() : undefined}
            />
          ) : null}
          {data.outcomesAvailable ? (
            <section aria-label="Outcome summary" className="space-y-3">
              <div className="flex flex-wrap items-baseline justify-between gap-2">
                <p className="text-title3 text-ink-primary">
                  <span className="tabular-nums">{data.outcomes.total}</span>{" "}
                  {data.outcomes.total === 1 ? "run" : "runs"} in the last {data.days} days.{" "}
                  <span className="tabular-nums">{data.outcomes.delivered}</span> delivered.
                </p>
                <span className="font-mono text-caption text-ink-muted tabular-nums">
                  n = {data.outcomes.total} {data.outcomes.total === 1 ? "run" : "runs"}
                  {selectedProject ? ` · ${selectedProject}` : ""}
                </span>
              </div>

              <div
                className="flex h-2.5 w-full overflow-hidden rounded-full bg-surface-subtle"
                role="presentation"
              >
                {data.outcomes.total > 0
                  ? outcomeSegments.map((seg) =>
                      seg.count > 0 ? (
                        <button
                          key={seg.key}
                          type="button"
                          aria-label={`${seg.count} ${seg.label} runs`}
                          style={{ width: `${(seg.count / data.outcomes.total) * 100}%` }}
                          onClick={() => drillToWork(seg.status, selectedProject ?? undefined)}
                          className={`${seg.colorClass} h-full transition-opacity hover:opacity-85 cursor-pointer`}
                        />
                      ) : null,
                    )
                  : null}
              </div>

              <div className="flex flex-wrap items-center gap-x-5 gap-y-1.5 text-label">
                {outcomeSegments.map((seg) => (
                  <button
                    key={seg.key}
                    type="button"
                    onClick={() => drillToWork(seg.status, selectedProject ?? undefined)}
                    className="inline-flex items-center gap-1.5 text-ink-body hover:text-tone-accent-fg cursor-pointer"
                  >
                    <span className={`h-2 w-2 rounded-full ${seg.colorClass}`} aria-hidden="true" />
                    <span className="font-mono tabular-nums font-medium text-ink-primary">
                      {seg.count}
                    </span>
                    <span className="text-ink-muted">{seg.label}</span>
                  </button>
                ))}
              </div>
            </section>
          ) : (
            <section aria-label="Outcome summary" className="space-y-1">
              <p className="text-title3 text-ink-primary">Run counts unavailable</p>
              <p className="text-caption text-ink-muted">
                Flow counts are unavailable or suppressed by policy for the last {data.days} days
                {selectedProject ? ` (${selectedProject})` : ""}. Available summary quadrants remain
                visible below.
              </p>
            </section>
          )}

          {/* 4 Editorial Quadrants separated by 1px hairlines */}
          <div className="grid grid-cols-1 gap-x-10 gap-y-8 border-t border-border-subtle pt-6 lg:grid-cols-2">
            {/* Quadrant 1: Flow */}
            <section className="space-y-2 lg:border-r lg:border-border-subtle lg:pr-8">
              <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
                Flow
              </p>
              <h2 className="text-title3 text-ink-primary">
                {!data.outcomesAvailable ? (
                  <span>Flow telemetry unavailable</span>
                ) : (
                  <>
                    {hasFinishedRuns ? (
                      <>
                        Median run duration{" "}
                        <span className="tabular-nums">
                          {data.flow ? formatDurationMs(data.flow.median_duration_ms) : "—"}
                        </span>
                      </>
                    ) : (
                      <span>No finished runs yet</span>
                    )}{" "}
                    · <span className="tabular-nums">{data.outcomes.delivered}</span> of{" "}
                    <span className="tabular-nums">{data.outcomes.total}</span> delivered
                  </>
                )}
              </h2>

              {!data.outcomesAvailable ? (
                tableView ? (
                  <DataTable
                    caption="Run flow breakdown"
                    headers={["Period / Status", "Runs", "Delivered"]}
                    rows={[["Unavailable", "—", "—"]]}
                  />
                ) : (
                  <p className="py-10 text-body text-ink-muted">
                    Flow metrics are unavailable or suppressed by policy.
                  </p>
                )
              ) : tableView ? (
                <DataTable
                  caption="Run flow breakdown"
                  headers={["Period / Status", "Runs", "Delivered"]}
                  rows={
                    data.dailySeries.length > 0
                      ? data.dailySeries.map((d) => [d.day, String(d.total), String(d.delivered)])
                      : outcomeSegments.map((s) => [
                          s.label,
                          String(s.count),
                          s.key === "delivered" ? String(s.count) : "0",
                        ])
                  }
                />
              ) : (
                <EChartsBox
                  option={flowOption}
                  ariaLabel="Flow chart of runs and deliveries over time"
                  onPointClick={() => drillToWork("all", selectedProject ?? undefined)}
                />
              )}
              <p className="text-caption text-ink-muted">
                {data.outcomesAvailable ? (
                  <>
                    Finished runs:{" "}
                    <span className="font-mono tabular-nums">{data.outcomes.finished}</span> · n ={" "}
                    <span className="font-mono tabular-nums">{data.outcomes.total}</span> runs
                  </>
                ) : (
                  <span>Run counts unavailable for this window</span>
                )}
              </p>
            </section>

            {/* Quadrant 2: Quality & Rework */}
            <section className="space-y-2">
              <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
                Quality & rework
              </p>
              <h2 className="text-title3 text-ink-primary">
                {cleanPct !== null ? (
                  <>
                    <span className="tabular-nums">{cleanPct}%</span> clean delivery
                  </>
                ) : data.outcomesAvailable ? (
                  <span>No finished runs yet</span>
                ) : (
                  <span>Quality telemetry unavailable</span>
                )}{" "}
                ·{" "}
                <span className="tabular-nums">
                  {data.quality ? data.quality.open_findings : "—"}
                </span>{" "}
                open findings
              </h2>

              {tableView ? (
                <DataTable
                  caption="Quality and rework metrics"
                  headers={["Metric", "Value"]}
                  rows={[
                    ["Clean delivery rate", cleanPct !== null ? `${cleanPct}%` : "—"],
                    [
                      "Total reroutes",
                      data.quality
                        ? String(data.quality.total_reroutes)
                        : data.usingRunFilter
                          ? String(data.byRepo.reduce((acc, r) => acc + r.reroutes, 0))
                          : "—",
                    ],
                    ["Open findings", data.quality ? String(data.quality.open_findings) : "—"],
                    [
                      "Quarantined flaky tests",
                      data.quality
                        ? String(data.quality.quarantined_flaky_tests)
                        : String(data.flakyTests.filter((t) => t.quarantined).length),
                    ],
                  ]}
                />
              ) : !hasRecordedQuality ? (
                <p className="py-10 text-body text-ink-muted">
                  {data.quality
                    ? "No quality or rework events recorded in this range."
                    : "Quality summary metrics are unavailable for this view."}
                </p>
              ) : (
                <EChartsBox
                  option={qualityOption}
                  ariaLabel="Quality and rework bar chart"
                  onPointClick={() => drillToWork("all", selectedProject ?? undefined)}
                />
              )}
              <p className="text-caption text-ink-muted">
                {data.outcomesAvailable ? (
                  <>
                    Clean rate over finished runs (n ={" "}
                    <span className="font-mono tabular-nums">{data.outcomes.finished}</span>)
                  </>
                ) : (
                  <span>Summary rate reported without run-count breakdown</span>
                )}
              </p>
            </section>

            {/* Quadrant 3: Harness Health */}
            <section className="space-y-2 border-t border-border-subtle pt-6 lg:border-r lg:pr-8">
              <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
                Harness health
              </p>
              <h2 className="text-title3 text-ink-primary">
                {data.harness ? (
                  <>
                    <span className="tabular-nums">{data.harness.confined_runs}</span> confined ·{" "}
                    <span className="tabular-nums">{data.harness.engine_faults}</span> engine faults
                  </>
                ) : (
                  <span>Harness telemetry unavailable</span>
                )}
              </h2>

              {tableView ? (
                <DataTable
                  caption="Harness health counters"
                  headers={["Signal", "Count"]}
                  rows={[
                    ["Confined runs", data.harness ? String(data.harness.confined_runs) : "—"],
                    [
                      "Untrusted gated runs",
                      data.harness ? String(data.harness.untrusted_gated_runs) : "—",
                    ],
                    ["Policy refusals", data.harness ? String(data.harness.policy_refusals) : "—"],
                    ["Engine faults", data.harness ? String(data.harness.engine_faults) : "—"],
                  ]}
                />
              ) : !data.harness ? (
                <p className="py-10 text-body text-ink-muted">
                  Harness health metrics are unavailable or suppressed by policy.
                </p>
              ) : (
                <EChartsBox
                  option={harnessOption}
                  ariaLabel="Harness health bar chart"
                  onPointClick={() => drillToWork("all", selectedProject ?? undefined)}
                />
              )}
              <p className="text-caption text-ink-muted">
                Flaky tests tracked (7d rolling):{" "}
                <span className="font-mono tabular-nums">{data.flakyTests.length}</span> ·
                quarantined:{" "}
                <span className="font-mono tabular-nums">
                  {data.flakyTests.filter((t) => t.quarantined).length}
                </span>
              </p>
            </section>

            {/* Quadrant 4: Cost / Economics */}
            <section className="space-y-2 border-t border-border-subtle pt-6">
              <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
                Cost & economics
              </p>
              <h2 className="text-title3 text-ink-primary">
                {data.economics ? (
                  <>
                    <span className="tabular-nums">
                      {formatUsdFromCents(data.economics.estimated_cost_cents)}
                    </span>{" "}
                    estimated ·{" "}
                    <span className="tabular-nums">
                      {formatTokens(data.economics.total_weighted_tokens)}
                    </span>{" "}
                    weighted tokens
                  </>
                ) : runWeightedTokensTotal > 0 ? (
                  <>
                    <span className="tabular-nums">{formatTokens(runWeightedTokensTotal)}</span>{" "}
                    weighted tokens · cost unavailable
                  </>
                ) : (
                  <span>Cost telemetry unavailable</span>
                )}
              </h2>

              {tableView ? (
                <DataTable
                  caption="Token and cost breakdown"
                  headers={["Project / Bucket", "Runs", "Delivered", "Weighted tokens"]}
                  rows={
                    data.byRepo.length > 0
                      ? data.byRepo.map((r) => [
                          r.repo,
                          String(r.runs),
                          String(r.delivered),
                          formatTokens(r.weightedTokens),
                        ])
                      : [
                          [
                            "Workspace total",
                            data.outcomesAvailable ? String(data.outcomes.total) : "—",
                            data.outcomesAvailable ? String(data.outcomes.delivered) : "—",
                            data.economics
                              ? formatTokens(data.economics.total_weighted_tokens)
                              : "—",
                          ],
                        ]
                  }
                />
              ) : !hasRecordedCost ? (
                <p className="py-10 text-body text-ink-muted">
                  {data.economics
                    ? "No token usage or cost recorded in this range."
                    : "Cost and token telemetry are unavailable or suppressed by policy."}
                </p>
              ) : (
                <EChartsBox
                  option={economicsOption}
                  ariaLabel="Weighted tokens and cost bar chart"
                  onPointClick={({ name }) =>
                    drillToWork(
                      "all",
                      data.availableRepos.includes(name) ? name : (selectedProject ?? undefined),
                    )
                  }
                />
              )}
              <p className="text-caption text-ink-muted">
                Avg per run:{" "}
                <span className="font-mono tabular-nums">
                  {data.economics ? formatTokens(data.economics.avg_weighted_tokens_per_run) : "—"}
                </span>{" "}
                · cache reads:{" "}
                <span className="font-mono tabular-nums">
                  {data.economics ? formatTokens(data.economics.total_cache_read_tokens) : "—"}
                </span>
              </p>
            </section>
          </div>

          {/* Per-project breakdown table ensuring sum(project.delivered) == summary.delivered is inspectable */}
          {data.byRepo.length > 0 ? (
            <section className="space-y-2 border-t border-border-subtle pt-6">
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-title3 text-ink-primary">By project</h2>
                <button
                  type="button"
                  onClick={() => drillToWork("all", null)}
                  className="text-label text-tone-accent-fg hover:underline cursor-pointer"
                >
                  Open all runs in Work →
                </button>
              </div>
              <div className="overflow-x-auto">
                <table className="w-full border-collapse text-left text-body">
                  <thead>
                    <tr className="border-b border-border-subtle text-caption text-ink-muted">
                      <th scope="col" className="py-2 pr-4 font-medium">
                        Project
                      </th>
                      <th scope="col" className="py-2 px-3 text-right font-medium">
                        Runs
                      </th>
                      <th scope="col" className="py-2 px-3 text-right font-medium">
                        Delivered
                      </th>
                      <th scope="col" className="py-2 px-3 text-right font-medium">
                        Waiting
                      </th>
                      <th scope="col" className="py-2 pl-3 text-right font-medium">
                        Weighted tokens
                      </th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-border-subtle">
                    {data.byRepo.map((row) => (
                      <tr
                        key={row.repo}
                        onClick={() => drillToWork("all", row.repo)}
                        className="hover:bg-ctrl-highlight cursor-pointer"
                      >
                        <td className="py-2.5 pr-4 font-mono text-code text-ink-primary">
                          {row.repo}
                        </td>
                        <td className="py-2.5 px-3 text-right font-mono tabular-nums">
                          {row.runs}
                        </td>
                        <td className="py-2.5 px-3 text-right font-mono tabular-nums text-tone-success-fg">
                          {row.delivered}
                        </td>
                        <td className="py-2.5 px-3 text-right font-mono tabular-nums text-tone-warning-fg">
                          {row.waiting}
                        </td>
                        <td className="py-2.5 pl-3 text-right font-mono tabular-nums text-ink-muted">
                          {data.denied.has("economics") ? "—" : formatTokens(row.weightedTokens)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </section>
          ) : null}
        </div>
      )}
    </main>
  );
}

function DataTable({
  caption,
  headers,
  rows,
}: {
  caption: string;
  headers: readonly string[];
  rows: readonly (readonly string[])[];
}) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-body">
        <caption className="sr-only">{caption}</caption>
        <thead>
          <tr className="border-b border-border-subtle text-caption text-ink-muted">
            {headers.map((h) => (
              <th key={h} scope="col" className="py-2 pr-4 font-medium">
                {h}
              </th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-border-subtle">
          {rows.map((cells, rIdx) => (
            <tr key={`${cells[0] ?? rIdx}`}>
              {cells.map((cell, cIdx) => {
                const colHeader = headers[cIdx] ?? `col-${cIdx}`;
                return (
                  <td
                    key={colHeader}
                    className={`py-2 pr-4 ${cIdx === 0 ? "text-ink-primary" : "font-mono tabular-nums text-ink-body"}`}
                  >
                    {cell}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
