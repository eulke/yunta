import { decodeUlidTimestampMs, formatTokens } from "../../lib/format";
import type { RunView } from "../../protocol/generated";
import { formatDurationMs, isDeliveredRun, isFinishedRun } from "./healthData";

/** Keep each rolling interval exactly 24 hours even at a daylight saving boundary. */
export const DAY_MS = 86_400_000;
export const views = ["Overview", "Volume", "Quality", "Cost", "System snapshot"] as const;
export type View = (typeof views)[number];
export type Report = Exclude<View, "System snapshot">;

export const metrics = {
  rate: ["Delivery rate", "Delivered ÷ finished", 1],
  median: ["Median duration", "Finished runs only", -1],
  unit: ["Est. cost / delivery", "Token baseline ÷ deliveries", -1],
  repeat: ["Runs with rework", "Extra node visits", -1],
  total: ["Runs", "Runs started", 0],
  delivered: ["Deliveries", "Delivered runs", 0],
  closed: ["Closed runs", "Closed without outcome", 0],
  tokens: ["Weighted tokens", "All runs", 0],
  cost: ["Estimated cost", "Token baseline", 0],
  avg: ["Tokens / run", "Weighted tokens", -1],
  extra: ["Extra visits", "Visits beyond the first", -1],
} as const;

export type Metric = keyof typeof metrics;
export const cards: Record<Report, Metric[]> = {
  Overview: ["rate", "median", "unit", "repeat"],
  Volume: ["total", "delivered", "closed", "tokens"],
  Quality: ["rate", "repeat", "extra", "total"],
  Cost: ["unit", "cost", "avg", "tokens"],
};

export function extraVisits(run: RunView) {
  return run.route.nodes.reduce((sum, node) => sum + Math.max(0, node.visits - 1), 0);
}

// Run views expose token totals but no invoice. Keep a single baseline across all dates.
export function baselineCents(tokens: number) {
  return (tokens * 300) / 1_000_000;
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
  const visits = quality ? runs.map(extraVisits) : [];
  const repeated = quality ? visits.filter(Boolean).length : null;
  const tokens = denied.has("economics")
    ? null
    : runs.reduce((sum, r) => sum + r.usage.weighted_tokens, 0);
  const cost = tokens === null ? null : baselineCents(tokens);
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
    running: count((r) => r.status === "running"),
    noChanges: count((r) => r.outcome === "no_changes"),
    rate: finished ? (100 * delivered) / finished : null,
    repeat: total && repeated !== null ? (100 * repeated) / total : null,
    extra: quality ? visits.reduce((sum, v) => sum + v, 0) : null,
    open: quality
      ? runs.reduce((sum, r) => sum + r.findings.filter((f) => !f.settled).length, 0)
      : null,
    avg: tokens !== null && total ? tokens / total : null,
    unit: cost !== null && delivered ? cost / delivered : null,
    cache: tokens !== null ? runs.reduce((sum, r) => sum + r.usage.tokens.cache_read, 0) : null,
  };
}
export type Totals = ReturnType<typeof totals>;

export function display(key: Metric, n: number | null, other?: number | null) {
  if (n == null) return "—";
  if (key === "rate" || key === "repeat") return `${n.toFixed(1)}%`;
  if (key === "median") return formatDurationMs(n);
  if (key === "unit" || key === "cost") {
    let digits = 2;
    while (
      digits < 6 &&
      n > 0 &&
      ((n / 100).toFixed(digits) === (0).toFixed(digits) ||
        (other != null &&
          n !== other &&
          (n / 100).toFixed(digits) === (other / 100).toFixed(digits)))
    )
      digits++;
    return `$${(n / 100).toFixed(digits)}`;
  }
  return key === "avg" || key === "tokens" ? formatTokens(Math.round(n)) : n.toLocaleString();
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
    case "extra":
      return extraVisits(run) > 0;
    default:
      return true;
  }
}
