import {
  decodeUlidTimestampMs,
  formatDollars,
  formatTokens,
  goesOnByItself,
  microsOf,
} from "../../lib/format";
import type { RunView } from "../../protocol/generated";
import { formatDurationMs, isDeliveredRun, isFinishedRun } from "./healthData";
import { totalRepeats } from "./RepeatVisits";

/** Keep each rolling interval exactly 24 hours even at a daylight saving boundary. */
export const DAY_MS = 86_400_000;
export const views = ["Overview", "Volume", "Quality", "Cost", "System snapshot"] as const;
export type View = (typeof views)[number];
export type Report = Exclude<View, "System snapshot">;

// by hand: the names of the metrics, one of which is a state too
export const metrics = {
  rate: ["Delivery rate", "Delivered ÷ finished", 1],
  median: ["Median duration", "Finished runs only", -1],
  unit: ["Cost / delivery", "Cost ÷ deliveries", -1],
  repeat: ["Runs with rework", "One or more repeat visits", -1],
  total: ["Runs", "Runs started", 0],
  delivered: ["Deliveries", "Delivered runs", 0],
  closed: ["Closed runs", "Closed without outcome", 0],
  tokens: ["Tokens", "All runs", 0],
  cost: ["Cost", "All runs", 0],
  avg: ["Tokens / run", "Tokens ÷ runs", -1],
  visits: ["Repeat visits", "After a failure or sent back", -1],
} as const;

export type Metric = keyof typeof metrics;
export const cards: Record<Report, Metric[]> = {
  Overview: ["rate", "median", "unit", "repeat"],
  Volume: ["total", "delivered", "closed", "tokens"],
  Quality: ["rate", "repeat", "visits", "total"],
  Cost: ["unit", "cost", "avg", "tokens"],
};

/** What some runs used. The cost is in millionths of a dollar and leaves `unpriced` tokens out. */
interface UsedByRuns {
  cost: number;
  tokens: number;
  unpriced: number;
  /** Every kind of input, what came from a cache included. */
  input: number;
  cached: number;
}

export function usedBy(runs: readonly RunView[]): UsedByRuns {
  const used = { cost: 0, tokens: 0, unpriced: 0, input: 0, cached: 0 };
  for (const { usage } of runs) {
    for (const part of usage.meter ? [usage.meter.spent, usage.meter.in_progress] : []) {
      used.cost += microsOf(part.cost);
      used.tokens += part.tokens;
      used.unpriced += part.unpriced_tokens ?? 0;
    }
    for (const { tokens } of usage.models) {
      used.input += tokens.uncached_input + tokens.cache_write + tokens.cache_read;
      used.cached += tokens.cache_read;
    }
  }
  return used;
}

/** Why a cost says less than the tokens beside it. `null` when every token has a price. */
export function unpricedNote(tokens: number | null | undefined): string | null {
  return tokens
    ? `${formatTokens(tokens)} tokens have no price, so the cost leaves them out.`
    : null;
}

/** `8.68M, 88% of input`. */
export function cacheSays(cached: number, input: number): string {
  const share = input > 0 ? `, ${Math.round((100 * cached) / input)}% of input` : "";
  return `${formatTokens(cached)}${share}`;
}

export function totals(
  runs: readonly RunView[],
  denied: Set<string>,
  median: number | null = null,
) {
  const total = runs.length;
  const count = (match: (r: RunView) => boolean) => runs.filter(match).length;
  const finished = count(isFinishedRun);
  const delivered = count(isDeliveredRun);
  const quality = !denied.has("quality_rework");
  const visits = quality ? runs.map((run) => totalRepeats(run.repeat_visits)) : [];
  const repeated = quality ? visits.filter(Boolean).length : null;
  const used = denied.has("economics") ? null : usedBy(runs);
  const tokens = used?.tokens ?? null;
  const cost = used?.cost ?? null;
  return {
    total,
    finished,
    delivered,
    tokens,
    cost,
    repeated,
    median,
    closed: count((r) => r.status === "closed" && !r.outcome),
    waiting: count((r) => r.status === "waiting"),
    stopped: count((r) => r.status === "stopped"),
    running: count((r) => goesOnByItself(r.status)),
    noChanges: count((r) => r.outcome === "no_changes"),
    rate: finished ? (100 * delivered) / finished : null,
    repeat: total && repeated !== null ? (100 * repeated) / total : null,
    visits: quality ? visits.reduce((sum, v) => sum + v, 0) : null,
    open: quality
      ? runs.reduce((sum, r) => sum + r.findings.filter((f) => !f.settled).length, 0)
      : null,
    avg: tokens !== null && total ? tokens / total : null,
    unit: cost !== null && delivered ? cost / delivered : null,
    used,
  };
}
export type Totals = ReturnType<typeof totals>;

export function display(key: Metric, n: number | null) {
  if (n == null) return "—";
  if (key === "rate" || key === "repeat") return `${n.toFixed(1)}%`;
  if (key === "median") return formatDurationMs(n);
  if (key === "unit" || key === "cost") return formatDollars(n);
  return key === "avg" || key === "tokens" ? formatTokens(n) : n.toLocaleString();
}

export function delta(metric: Metric, value: number | null, previous: number | null) {
  if (value == null || previous == null) return { label: "Insufficient data", direction: 0 };
  const points = metric === "rate" || metric === "repeat";
  if (!points && !previous)
    return { label: value ? "Previous value 0" : "No change", direction: 0 };
  const change = points ? value - previous : (100 * (value - previous)) / previous;
  const rounded = Math.abs(change) < 0.1 && change !== 0 ? "<0.1" : Math.abs(change).toFixed(1);
  return {
    label: (change > 0 ? "↑ " : change < 0 ? "↓ " : "→ ") + rounded + (points ? " pp" : "%"),
    direction: change * metrics[metric][2],
  };
}

export function dateLabel(ms: number) {
  return new Date(ms).toLocaleDateString("en-US", {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });
}

export interface Interval {
  date: string;
  start: number;
  end: number;
  runs: RunView[];
  value: number | null;
}

export function intervals(
  runs: RunView[],
  end: number,
  days: number,
  size: number,
  metric: Metric,
  denied: Set<string>,
  median: number | null,
): Interval[] {
  const start = end - days * DAY_MS;
  const count = Math.ceil(days / size);
  const groups = Array.from({ length: count }, () => [] as RunView[]);
  for (const run of runs) {
    const timestamp = decodeUlidTimestampMs(run.id);
    if (timestamp === null || timestamp < start || timestamp >= end) continue;
    const index = count - Math.ceil((end - timestamp) / (size * DAY_MS));
    groups[index]?.push(run);
  }
  return groups.map((rows, index) => {
    const right = end - (count - 1 - index) * size * DAY_MS;
    const left = Math.max(start, right - size * DAY_MS);
    const date =
      right - left === DAY_MS
        ? dateLabel(right)
        : `${dateLabel(left + DAY_MS)} – ${dateLabel(right)}`;
    return {
      date,
      start: left,
      end: right,
      runs: rows,
      value: totals(rows, denied, median)[metric],
    };
  });
}

export function contributes(metric: Metric, run: RunView) {
  switch (metric) {
    case "rate":
    case "median":
      return isFinishedRun(run);
    case "delivered":
      return isDeliveredRun(run);
    case "closed":
      return run.status === "closed" && !run.outcome;
    case "visits":
      return totalRepeats(run.repeat_visits) > 0;
    default:
      return true;
  }
}
