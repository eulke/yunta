import { decodeUlidTimestampMs } from "../../lib/format";
import type {
  EconomicsMetrics,
  FlakyTestRecord,
  FlowMetrics,
  HarnessHealthMetrics,
  MetricsSummaryView,
  QualityReworkMetrics,
  RunView,
} from "../../protocol/generated";

export { decodeUlidTimestampMs };

export type HealthRange = "7d" | "30d" | "90d";

export const HEALTH_RANGE_DAYS: Record<HealthRange, number> = {
  "7d": 7,
  "30d": 30,
  "90d": 90,
};

export interface RepoDeliveryBreakdown {
  repo: string;
  runs: number;
  delivered: number;
  waiting: number;
  running: number;
  stopped: number;
  failed: number;
  reroutes: number;
  weightedTokens: number;
}

export interface OutcomeCounts {
  total: number;
  delivered: number;
  waiting: number;
  running: number;
  stopped: number;
  failed: number;
  finished: number;
}

export interface HealthDerivedData {
  range: HealthRange;
  days: number;
  selectedRepo: string | null;
  availableRepos: string[];
  outcomes: OutcomeCounts;
  outcomesAvailable: boolean;
  byRepo: RepoDeliveryBreakdown[];
  contributors: RunView[];
  denied: Set<string>;
  dailySeries: Array<{
    day: string;
    total: number;
    delivered: number;
  }>;
  flow: FlowMetrics | null;
  quality: QualityReworkMetrics | null;
  harness: HarnessHealthMetrics | null;
  economics: EconomicsMetrics | null;
  flakyTests: FlakyTestRecord[];
  usingRunFilter: boolean;
}

export function extractProjectName(run: RunView): string {
  const proj = run.project?.trim();
  return proj && proj.length > 0 ? proj : "default";
}

function isDeliveredRun(run: RunView): boolean {
  return (run.status === "finished" || run.status === "closed") && run.outcome === "delivered";
}

function isStoppedOrCancelledRun(run: RunView): boolean {
  if (run.status === "stopped") {
    return true;
  }
  if (run.status === "closed" && !run.outcome && run.stop_reason?.kind !== "engine_fault") {
    return true;
  }
  return false;
}

function isFinishedRun(run: RunView): boolean {
  return run.status === "finished" || Boolean(run.outcome);
}

function dayKeyFromMs(epochMs: number): string {
  const d = new Date(epochMs);
  const y = d.getUTCFullYear();
  const m = String(d.getUTCMonth() + 1).padStart(2, "0");
  const day = String(d.getUTCDate()).padStart(2, "0");
  return `${y}-${m}-${day}`;
}

/**
 * Reconciles filtered daemon `metrics.summary` with `run.list` + `metrics.flaky` while
 * guaranteeing exact arithmetic invariants across all ranges and project filters:
 * - `delivered <= total`
 * - `sum(byRepo.delivered) === outcomes.delivered`
 * - `delivered + waiting + running + stopped + failed === total`
 */
export function buildHealthData(args: {
  summary: MetricsSummaryView | undefined;
  runs: readonly RunView[];
  runsAvailable?: boolean;
  denied?: readonly string[];
  flakyTests: readonly FlakyTestRecord[];
  knownProjects?: readonly string[];
  range: HealthRange;
  repo: string | null;
  nowMs?: number;
}): HealthDerivedData {
  const nowMs = args.nowMs ?? Date.now();
  const days = HEALTH_RANGE_DAYS[args.range];
  const cutoffMs = Math.max(
    nowMs - days * 24 * 60 * 60 * 1000,
    args.summary?.window?.since_ms ?? 0,
  );
  const end = args.summary?.window?.until_ms ?? Infinity;
  const denied = new Set(args.denied);
  if (args.summary?.window) {
    if (!args.summary.flow) denied.add("flow");
    if (!args.summary.economics) denied.add("economics");
    if (!args.summary.quality_rework) denied.add("quality_rework");
  }

  const projectSet = new Set<string>();
  for (const projectId of args.knownProjects ?? []) {
    const trimmed = projectId.trim();
    if (trimmed.length > 0) {
      projectSet.add(trimmed);
    }
  }
  for (const run of args.runs) {
    projectSet.add(extractProjectName(run));
  }
  for (const flaky of args.flakyTests) {
    if (flaky.project_id) {
      projectSet.add(flaky.project_id);
    }
  }
  const availableRepos = Array.from(projectSet).sort((a, b) => a.localeCompare(b));

  const selectedRepo = args.repo && args.repo.trim().length > 0 ? args.repo.trim() : null;

  const filteredRuns = args.runs.filter((run) => {
    if (denied.has("flow")) return false;
    const inProject = !selectedRepo || extractProjectName(run) === selectedRepo;
    if (!inProject) return false;
    const ts = decodeUlidTimestampMs(run.id);
    if (ts !== null) {
      return ts >= cutoffMs && ts < end;
    }
    return !args.summary?.window;
  });

  const repoMap = new Map<string, RepoDeliveryBreakdown>();
  const ensureRepo = (name: string): RepoDeliveryBreakdown => {
    let entry = repoMap.get(name);
    if (!entry) {
      entry = {
        repo: name,
        runs: 0,
        delivered: 0,
        waiting: 0,
        running: 0,
        stopped: 0,
        failed: 0,
        reroutes: 0,
        weightedTokens: 0,
      };
      repoMap.set(name, entry);
    }
    return entry;
  };

  let finishedCount = 0;
  for (const run of filteredRuns) {
    const bucket = ensureRepo(extractProjectName(run));
    bucket.runs += 1;
    if (isFinishedRun(run)) {
      finishedCount += 1;
    }
    if (isDeliveredRun(run)) {
      bucket.delivered += 1;
    } else if (run.status === "waiting") {
      bucket.waiting += 1;
    } else if (run.status === "running") {
      bucket.running += 1;
    } else if (isStoppedOrCancelledRun(run)) {
      bucket.stopped += 1;
    } else {
      bucket.failed += 1;
    }
    if (!denied.has("economics")) bucket.weightedTokens += run.usage.weighted_tokens;
    if (denied.has("quality_rework")) continue;
    for (const node of run.route.nodes) {
      if (node.visits > 1) {
        bucket.reroutes += node.visits - 1;
      }
    }
  }

  const byRepo = Array.from(repoMap.values()).sort((a, b) => b.runs - a.runs);

  const runsAvailable = args.runsAvailable ?? true;
  const usingRunFilter =
    !denied.has("flow") && runsAvailable && (Boolean(selectedRepo) || args.runs.length > 0);
  let outcomes: OutcomeCounts;
  if (usingRunFilter) {
    let delivered = 0;
    let waiting = 0;
    let running = 0;
    let stopped = 0;
    let failed = 0;
    for (const row of byRepo) {
      delivered += row.delivered;
      waiting += row.waiting;
      running += row.running;
      stopped += row.stopped;
      failed += row.failed;
    }
    const total = delivered + waiting + running + stopped + failed;
    outcomes = {
      total,
      delivered: Math.min(delivered, total),
      waiting,
      running,
      stopped,
      failed,
      finished: Math.min(finishedCount, total),
    };
  } else if (args.summary?.flow) {
    const f = args.summary.flow;
    const delivered = Math.min(f.delivered_runs, f.total_runs);
    const waiting = Math.min(f.waiting_runs, Math.max(0, f.total_runs - delivered));
    const running = Math.min(f.running_runs, Math.max(0, f.total_runs - delivered - waiting));
    const finished = Math.min(f.finished_runs, f.total_runs);
    const failedFinished = Math.max(
      0,
      Math.min(finished - delivered, f.total_runs - delivered - waiting - running),
    );
    const stopped = Math.max(0, f.total_runs - delivered - waiting - running - failedFinished);
    outcomes = {
      total: f.total_runs,
      delivered,
      waiting,
      running,
      stopped,
      failed: failedFinished,
      finished,
    };
    // Omit per-project breakdown when run details are unavailable rather than fabricating a project bucket.
  } else {
    outcomes = {
      total: 0,
      delivered: 0,
      waiting: 0,
      running: 0,
      stopped: 0,
      failed: 0,
      finished: 0,
    };
  }

  const dayBuckets = new Map<string, { total: number; delivered: number }>();
  for (const run of filteredRuns) {
    const ts = decodeUlidTimestampMs(run.id) ?? nowMs;
    const key = dayKeyFromMs(ts);
    let bucket = dayBuckets.get(key);
    if (!bucket) {
      bucket = { total: 0, delivered: 0 };
      dayBuckets.set(key, bucket);
    }
    bucket.total += 1;
    if (isDeliveredRun(run)) {
      bucket.delivered += 1;
    }
  }

  const dailySeries = Array.from(dayBuckets.entries())
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([day, entry]) => ({
      day,
      total: entry.total,
      delivered: entry.delivered,
    }));

  const flakyTests = denied.has("quality_rework")
    ? []
    : selectedRepo
      ? args.flakyTests.filter((t) => t.project_id === selectedRepo)
      : [...args.flakyTests];

  const outcomesAvailable = usingRunFilter || Boolean(args.summary?.flow);
  // Preserve populated summary quadrants whenever runs exist in the window OR run details are unavailable.
  const includeSummaryQuadrants = outcomes.total > 0 || !runsAvailable;
  return {
    range: args.range,
    days,
    selectedRepo,
    availableRepos,
    outcomes,
    outcomesAvailable,
    byRepo,
    contributors: filteredRuns,
    denied,
    dailySeries,
    flow: includeSummaryQuadrants ? (args.summary?.flow ?? null) : null,
    quality: includeSummaryQuadrants ? (args.summary?.quality_rework ?? null) : null,
    harness: includeSummaryQuadrants ? (args.summary?.harness_health ?? null) : null,
    economics: includeSummaryQuadrants ? (args.summary?.economics ?? null) : null,
    flakyTests,
    usingRunFilter,
  };
}

export function computeCleanDeliveryPct(data: HealthDerivedData): number | null {
  if (data.denied.has("quality_rework")) return null;
  if (data.usingRunFilter) {
    if (data.outcomes.finished <= 0) {
      return null;
    }
    return Math.min(100, (data.outcomes.delivered / data.outcomes.finished) * 100);
  }
  if (data.quality && (data.outcomes.finished > 0 || !data.outcomesAvailable)) {
    return Math.min(100, data.quality.clean_delivery_rate_bps / 100);
  }
  if (data.outcomes.finished <= 0) {
    return null;
  }
  return Math.min(100, (data.outcomes.delivered / data.outcomes.finished) * 100);
}

export function formatDurationMs(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) {
    return "0 s";
  }
  if (ms < 60_000) {
    return `${(ms / 1_000).toFixed(1)} s`;
  }
  const mins = ms / 60_000;
  if (mins < 60) {
    return `${mins.toFixed(1)} min`;
  }
  return `${(mins / 60).toFixed(1)} h`;
}

export function formatUsdFromCents(cents: number): string {
  return `$${(cents / 100).toFixed(2)}`;
}

interface PeriodRow {
  name: string;
  current: string;
  previous: string;
  change: string;
  direction: "better" | "worse" | "neutral";
}

export function comparePeriods(
  current: MetricsSummaryView,
  previous: MetricsSummaryView,
  start: number,
  split: number,
): PeriodRow[] | null {
  if (
    previous.window?.since_ms !== start ||
    previous.window.until_ms !== split ||
    current.window?.since_ms !== split ||
    current.window.until_ms !== split + (split - start)
  )
    return null;
  const a = current.flow,
    b = previous.flow;
  if (!a || !b || !a.total_runs || !b.total_runs) return null;
  const rows: PeriodRow[] = [];
  const number = (v: number) => v.toLocaleString(undefined, { maximumFractionDigits: 2 });
  const add = (name: string, now: number, prior: number, format = number, preference = -1) => {
    const delta = now - prior;
    const relative = prior ? Math.abs((delta / prior) * 100) : null;
    const change =
      delta === 0
        ? "Same"
        : relative == null
          ? "No baseline"
          : `${delta < 0 ? "−" : "+"}${relative < 0.1 ? "<0.1" : number(relative)}%`;
    rows.push({
      name,
      current: format(now),
      previous: format(prior),
      change,
      direction:
        !preference || !prior || !delta ? "neutral" : delta * preference > 0 ? "better" : "worse",
    });
  };
  add("Runs", a.total_runs, b.total_runs, number, 0);
  if (a.finished_runs && b.finished_runs) {
    const rate = (x: FlowMetrics) => (x.delivered_runs / x.finished_runs) * 100;
    const display = (x: FlowMetrics) =>
      `${number(rate(x))}% (${x.delivered_runs}/${x.finished_runs})`;
    const delta = rate(a) - rate(b);
    rows.push({
      name: "Delivery rate",
      current: display(a),
      previous: display(b),
      change: delta ? `${delta > 0 ? "+" : ""}${number(delta)} pp` : "Same",
      direction: delta > 0 ? "better" : delta < 0 ? "worse" : "neutral",
    });
    add("Median duration", a.median_duration_ms, b.median_duration_ms, formatDurationMs);
  }
  if (current.quality_rework && previous.quality_rework)
    add(
      "Reroutes per run",
      current.quality_rework.total_reroutes / a.total_runs,
      previous.quality_rework.total_reroutes / b.total_runs,
    );
  const x = current.economics,
    y = previous.economics;
  if (x && y) {
    add("Weighted tokens per run", x.avg_weighted_tokens_per_run, y.avg_weighted_tokens_per_run);
    if (
      x.cost_basis &&
      x.cost_basis === y.cost_basis &&
      x.estimated_cost_cents > 0 &&
      y.estimated_cost_cents > 0
    )
      add(
        "Cost per run",
        x.estimated_cost_cents / a.total_runs,
        y.estimated_cost_cents / b.total_runs,
        formatUsdFromCents,
      );
  }
  return rows;
}
