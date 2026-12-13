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
  byRepo: RepoDeliveryBreakdown[];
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

export function extractRepoName(run: RunView): string {
  const wf = run.workflow?.trim();
  return wf && wf.length > 0 ? wf : "default";
}

function isDeliveredRun(run: RunView): boolean {
  return (run.status === "finished" || run.status === "closed") && run.outcome === "delivered";
}

function dayKeyFromMs(epochMs: number): string {
  const d = new Date(epochMs);
  const y = d.getUTCFullYear();
  const m = String(d.getUTCMonth() + 1).padStart(2, "0");
  const day = String(d.getUTCDate()).padStart(2, "0");
  return `${y}-${m}-${day}`;
}

/**
 * Reconciles daemon `metrics.summary` with `run.list` + `metrics.flaky` while
 * guaranteeing exact arithmetic invariants across all ranges and filters:
 * - `delivered <= total`
 * - `sum(byRepo.delivered) === outcomes.delivered`
 * - `delivered + waiting + running + stopped + failed === total`
 */
export function buildHealthData(args: {
  summary: MetricsSummaryView | undefined;
  runs: readonly RunView[];
  flakyTests: readonly FlakyTestRecord[];
  range: HealthRange;
  repo: string | null;
  nowMs?: number;
}): HealthDerivedData {
  const nowMs = args.nowMs ?? Date.now();
  const days = HEALTH_RANGE_DAYS[args.range];
  const cutoffMs = nowMs - days * 24 * 60 * 60 * 1000;

  const repoSet = new Set<string>();
  for (const run of args.runs) {
    repoSet.add(extractRepoName(run));
  }
  for (const flaky of args.flakyTests) {
    if (flaky.project_id) {
      repoSet.add(flaky.project_id);
    }
  }
  const availableRepos = Array.from(repoSet).sort((a, b) => a.localeCompare(b));

  const selectedRepo = args.repo && args.repo.trim().length > 0 ? args.repo.trim() : null;

  const filteredRuns = args.runs.filter((run) => {
    const inRepo = !selectedRepo || extractRepoName(run) === selectedRepo;
    if (!inRepo) return false;
    const ts = decodeUlidTimestampMs(run.id);
    if (ts !== null) {
      return ts >= cutoffMs;
    }
    return true;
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

  for (const run of filteredRuns) {
    const bucket = ensureRepo(extractRepoName(run));
    bucket.runs += 1;
    if (isDeliveredRun(run)) {
      bucket.delivered += 1;
    } else if (run.status === "waiting") {
      bucket.waiting += 1;
    } else if (run.status === "running") {
      bucket.running += 1;
    } else if (run.status === "stopped") {
      bucket.stopped += 1;
    } else {
      bucket.failed += 1;
    }
    bucket.weightedTokens += run.usage.weighted_tokens;
    for (const node of run.route.nodes) {
      if (node.visits > 1) {
        bucket.reroutes += node.visits - 1;
      }
    }
  }

  const byRepo = Array.from(repoMap.values()).sort((a, b) => b.runs - a.runs);

  const usingRunFilter = Boolean(selectedRepo) || args.runs.length > 0;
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
      finished: delivered + failed,
    };
  } else if (args.summary?.flow) {
    const f = args.summary.flow;
    const delivered = Math.min(f.delivered_runs, f.total_runs);
    const waiting = Math.min(f.waiting_runs, Math.max(0, f.total_runs - delivered));
    const running = Math.min(f.running_runs, Math.max(0, f.total_runs - delivered - waiting));
    const remaining = Math.max(0, f.total_runs - delivered - waiting - running);
    outcomes = {
      total: f.total_runs,
      delivered,
      waiting,
      running,
      stopped: 0,
      failed: remaining,
      finished: Math.min(f.finished_runs, f.total_runs),
    };
    if (f.total_runs > 0) {
      byRepo.push({
        repo: "workspace",
        runs: outcomes.total,
        delivered: outcomes.delivered,
        waiting: outcomes.waiting,
        running: outcomes.running,
        stopped: outcomes.stopped,
        failed: outcomes.failed,
        reroutes: args.summary.quality_rework?.total_reroutes ?? 0,
        weightedTokens: args.summary.economics?.total_weighted_tokens ?? 0,
      });
    }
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

  const flakyTests = selectedRepo
    ? args.flakyTests.filter((t) => t.project_id === selectedRepo)
    : [...args.flakyTests];

  return {
    range: args.range,
    days,
    selectedRepo,
    availableRepos,
    outcomes,
    byRepo,
    dailySeries,
    flow: args.summary?.flow ?? null,
    quality: args.summary?.quality_rework ?? null,
    harness: args.summary?.harness_health ?? null,
    economics: args.summary?.economics ?? null,
    flakyTests,
    usingRunFilter,
  };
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
