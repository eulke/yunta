import { describe, expect, it } from "vitest";
import type { RunView } from "../../protocol/generated";
import {
  buildHealthData,
  comparePeriods,
  computeCleanDeliveryPct,
  decodeUlidTimestampMs,
} from "./healthData";

import {
  cacheSays,
  contributes,
  DAY_MS,
  delta,
  display,
  intervals,
  totals,
  unpricedNote,
} from "./healthHistory";

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

function ulidFromMs(ms: number, suffix: string): string {
  let rem = ms;
  const chars = new Array<string>(10);
  for (let i = 9; i >= 0; i--) {
    chars[i] = CROCKFORD[rem % 32] ?? "0";
    rem = Math.floor(rem / 32);
  }
  return `${chars.join("")}${suffix.padEnd(16, "0").slice(0, 16)}`;
}

/** What a run used, a fifth of its input read from a cache. */
function used(cost: string, tokens: number, unpriced = 0): RunView["usage"] {
  const nothing = { cost: "0", tokens: 0 };
  const spent = { cost, tokens, unpriced_tokens: unpriced };
  return {
    meter: {
      spent,
      in_progress: nothing,
      reserved: nothing,
      limit: {},
      measure: "cost",
      level: "clear",
      amount: `$${cost}`,
      reader: `$${cost}`,
    },
    models: [
      {
        provider: "claude",
        provider_name: "Claude Code",
        model_name: "Opus 5.6",
        sessions: 1,
        tokens: { uncached_input: 1000, output: tokens - 1250, cache_read: 250, cache_write: 0 },
        used: spent,
        in_progress: nothing,
        sources: [],
      },
    ],
    steps: [],
  };
}

function makeRun(partial: Partial<RunView> & { id: string; status: RunView["status"] }): RunView {
  return {
    base_sha: "abc123",
    head_commit: "def456",
    workflow: "fragua",
    revision: 1,
    route: { nodes: [] },
    decisions: [],
    delivery: [],
    findings: [],
    repeat_visits: { after_failure: 0, sent_back: 0 },
    sessions: [],
    tasks: [],
    trees: [],
    usage: used("0.51", 1700),
    ...partial,
  };
}

describe("buildHealthData arithmetic invariants", () => {
  const nowMs = 1_750_000_000_000;
  const recentMs = nowMs - 2 * 24 * 60 * 60 * 1000;
  const olderMs = nowMs - 20 * 24 * 60 * 60 * 1000;

  const runs: RunView[] = [
    makeRun({
      id: ulidFromMs(recentMs, "AAAAAAAAAAAAAAA1"),
      status: "finished",
      outcome: "delivered",
      workflow: "fragua",
      project: "payments-api",
    }),
    makeRun({
      id: ulidFromMs(recentMs, "AAAAAAAAAAAAAAA2"),
      status: "waiting",
      workflow: "fragua",
      project: "payments-api",
    }),
    makeRun({
      id: ulidFromMs(recentMs, "AAAAAAAAAAAAAAA3"),
      status: "closed",
      outcome: "delivered",
      workflow: "bugfix",
      project: "billing-ui",
    }),
    makeRun({
      id: ulidFromMs(recentMs, "AAAAAAAAAAAAAAA4"),
      status: "stopped",
      workflow: "bugfix",
      project: "billing-ui",
    }),
    makeRun({
      id: ulidFromMs(olderMs, "AAAAAAAAAAAAAAA5"),
      status: "finished",
      outcome: "no_changes",
      workflow: "release",
      project: "ops-infra",
    }),
  ];

  it("decodes ULID millisecond timestamps accurately", () => {
    expect(decodeUlidTimestampMs(ulidFromMs(recentMs, "ZZZZZZZZZZZZZZZZ"))).toBe(recentMs);
  });

  it("maintains exact sum(repo.delivered) == summary.delivered and delivered <= total across 7d, 30d, 90d", () => {
    for (const range of ["7d", "30d", "90d"] as const) {
      const data = buildHealthData({
        summary: undefined,
        runs,
        flakyTests: [],
        range,
        repo: null,
        nowMs,
      });

      const sumDelivered = data.byRepo.reduce((acc, r) => acc + r.delivered, 0);
      const sumRuns = data.byRepo.reduce((acc, r) => acc + r.runs, 0);
      expect(sumDelivered).toBe(data.outcomes.delivered);
      expect(sumRuns).toBe(data.outcomes.total);
      expect(data.outcomes.delivered).toBeLessThanOrEqual(data.outcomes.total);
      expect(
        data.outcomes.delivered +
          data.outcomes.noChanges +
          data.outcomes.waiting +
          data.outcomes.running +
          data.outcomes.stopped +
          data.outcomes.failed,
      ).toBe(data.outcomes.total);
    }
  });

  it("filters accurately by 7d window and RunView.project bucket (never unioning workflow names)", () => {
    const sevenDay = buildHealthData({
      summary: undefined,
      runs,
      flakyTests: [],
      range: "7d",
      repo: null,
      nowMs,
    });
    expect(sevenDay.outcomes.total).toBe(4);
    expect(sevenDay.outcomes.delivered).toBe(2);
    expect(sevenDay.availableRepos).toEqual(["billing-ui", "ops-infra", "payments-api"]);

    const billingOnly = buildHealthData({
      summary: undefined,
      runs,
      flakyTests: [],
      range: "30d",
      repo: "billing-ui",
      nowMs,
    });
    expect(billingOnly.outcomes.total).toBe(2);
    expect(billingOnly.outcomes.delivered).toBe(1);
    expect(billingOnly.outcomes.stopped).toBe(1);
  });

  it("uses summary outcomes without fabricating a default project row when run details are unavailable", () => {
    const data = buildHealthData({
      summary: {
        flow: {
          total_runs: 5,
          delivered_runs: 3,
          finished_runs: 4,
          running_runs: 1,
          waiting_runs: 0,
          median_duration_ms: 45_000,
        },
      },
      runs: [],
      runsAvailable: false,
      flakyTests: [],
      range: "30d",
      repo: "payments",
      nowMs,
    });
    expect(data.outcomes.total).toBe(5);
    expect(data.outcomes.delivered).toBe(3);
    expect(data.outcomesAvailable).toBe(true);
    expect(data.byRepo).toEqual([]);

    const qualityOnly = buildHealthData({
      summary: {
        quality_rework: {
          clean_delivery_rate_bps: 9250,
          repeat_visits: { after_failure: 2, sent_back: 0 },
          open_findings: 1,
          quarantined_flaky_tests: 0,
        },
      },
      runs: [],
      runsAvailable: false,
      flakyTests: [],
      range: "30d",
      repo: null,
      nowMs,
    });
    expect(qualityOnly.outcomesAvailable).toBe(false);
    expect(qualityOnly.quality?.open_findings).toBe(1);
    expect(computeCleanDeliveryPct(qualityOnly)).toBe(92.5);
  });

  it("reports zero runs (never all-time summary) when all runs fall outside the selected range and excludes stopped from finished", () => {
    const dayMs = 24 * 60 * 60 * 1000;
    const oldRun = makeRun({
      id: ulidFromMs(nowMs - 40 * dayMs, "OLD000"),
      status: "finished",
      outcome: "delivered",
    });
    const stoppedRun = makeRun({
      id: ulidFromMs(nowMs - 1 * dayMs, "STP000"),
      status: "stopped",
    });

    const sevenDayOldOnly = buildHealthData({
      summary: {
        flow: {
          total_runs: 9,
          delivered_runs: 7,
          finished_runs: 8,
          running_runs: 1,
          waiting_runs: 0,
          median_duration_ms: 12_000,
        },
      },
      runs: [oldRun],
      flakyTests: [],
      range: "7d",
      repo: null,
      nowMs,
    });
    expect(sevenDayOldOnly.outcomes.total).toBe(0);
    expect(sevenDayOldOnly.outcomes.delivered).toBe(0);
    expect(sevenDayOldOnly.outcomes.finished).toBe(0);
    expect(sevenDayOldOnly.flow).toBeNull();
    expect(sevenDayOldOnly.quality).toBeNull();
    expect(sevenDayOldOnly.harness).toBeNull();
    expect(sevenDayOldOnly.economics).toBeNull();

    const stoppedThenClosed = makeRun({
      id: ulidFromMs(nowMs - 1 * dayMs, "STC000"),
      status: "closed",
      stop_reason: { kind: "person" },
      project: "payments-api",
    });

    const withStopped = buildHealthData({
      summary: undefined,
      runs: [stoppedRun, stoppedThenClosed],
      flakyTests: [],
      range: "7d",
      repo: null,
      nowMs,
    });
    expect(withStopped.outcomes.stopped).toBe(2);
    expect(withStopped.outcomes.failed).toBe(0);
    expect(withStopped.outcomes.finished).toBe(0);
    expect(computeCleanDeliveryPct(withStopped)).toBeNull();
  });

  it("derives clean delivery rate from the same filtered population and never exceeds 100%", () => {
    const dayMs = 24 * 60 * 60 * 1000;
    const finishedDelivered = makeRun({
      id: ulidFromMs(nowMs - 1 * dayMs, "FIN001"),
      status: "finished",
      outcome: "delivered",
      project: "payments",
    });
    const closedDelivered = makeRun({
      id: ulidFromMs(nowMs - 2 * dayMs, "CLS002"),
      status: "closed",
      outcome: "delivered",
      project: "payments",
    });
    const data = buildHealthData({
      summary: {
        quality_rework: {
          clean_delivery_rate_bps: 20_000,
          repeat_visits: { after_failure: 0, sent_back: 0 },
          open_findings: 0,
          quarantined_flaky_tests: 0,
        },
      },
      runs: [finishedDelivered, closedDelivered],
      flakyTests: [],
      range: "7d",
      repo: "payments",
      nowMs,
    });
    expect(data.outcomes.finished).toBe(2);
    expect(data.outcomes.delivered).toBe(2);
    expect(computeCleanDeliveryPct(data)).toBe(100);
  });
});

describe("Health periods", () => {
  const sample = (start: number, ms: number, cost: string) => ({
    window: { since_ms: start, until_ms: start + 100 },
    flow: {
      total_runs: 8,
      finished_runs: 4,
      delivered_runs: 3,
      running_runs: 2,
      waiting_runs: 2,
      median_duration_ms: ms,
    },
    economics: {
      cost,
      avg_cost_per_run: String(Number(cost) / 8),
      tokens: 400,
      unpriced_tokens: 0,
      input_tokens: 300,
      cache_read_tokens: 100,
    },
  });
  it("separates duration, completion rate and cost per run across adjacent periods", () => {
    const result = comparePeriods(sample(100, 4000, "24"), sample(0, 8000, "16"), 0, 100);
    expect(result?.find((row) => row.name === "Median duration")).toMatchObject({
      change: "−50%",
      direction: "better",
    });
    expect(result?.find((row) => row.name === "Cost per run")).toMatchObject({
      change: "+50%",
      direction: "worse",
      current: "$3.00",
    });
    expect(result?.find((row) => row.name === "Delivery rate")?.current).toContain("3/4");
  });
  it("does not compare overlapping, shortened or unknown windows, hidden costs or missing finishes", () => {
    const current = sample(100, 4000, "24");
    for (const prev of [
      sample(50, 4000, "20"),
      { ...sample(0, 4000, "20"), window: { since_ms: 23, until_ms: 100 } },
      {},
    ]) {
      expect(comparePeriods(current, prev, 0, 100)).toBeNull();
    }
    const sparse = {
      ...current,
      flow: { ...current.flow, finished_runs: 0, delivered_runs: 0 },
      economics: null,
    };
    expect(comparePeriods(sparse, sample(0, 4000, "16"), 0, 100)?.map((row) => row.name)).toEqual([
      "Runs",
    ]);
  });
});

describe("Run history", () => {
  it("keeps the leading partial week and assigns boundary starts to exactly one interval", () => {
    const end = Date.UTC(2026, 0, 1, 15, 30);
    const starts = [-31, -30, -28, -7, -1, 0];
    const runs = starts.map((day) =>
      makeRun({
        id: ulidFromMs(end + day * DAY_MS, "A"),
        status: "running",
      }),
    );
    const weeks = intervals(runs, end, 30, 7, "total", new Set(), null);
    expect(weeks.map((row) => row.value)).toEqual([1, 1, 0, 0, 2]);
    expect(weeks.flatMap((week) => week.runs)).toEqual(runs.slice(1, -1));
    expect(weeks[0]?.start).toBe(end - 30 * DAY_MS);
    expect(weeks[0]?.end).toBe(weeks[1]?.start);
    expect(weeks.at(-1)?.end).toBe(end);
  });

  it("uses finished outcomes for delivery, all starts for spend and one run for multiple repeats", () => {
    const delivered = makeRun({ id: "done", status: "closed", outcome: "delivered" });
    const waiting = makeRun({
      id: "gate",
      status: "waiting",
      repeat_visits: { after_failure: 2, sent_back: 1 },
    });
    const rows = [
      delivered,
      waiting,
      makeRun({ id: "empty", status: "finished", outcome: "no_changes" }),
    ];
    const stats = totals(rows, new Set());
    expect(stats).toMatchObject({
      finished: 2,
      delivered: 1,
      rate: 50,
      tokens: 5100,
      repeated: 1,
      visits: 3,
      waiting: 1,
    });
    expect(stats.unit).toBe(1_530_000);
    expect(rows.filter((r) => contributes("rate", r)).map((r) => r.id)).toEqual(["done", "empty"]);
    expect(rows.filter((r) => contributes("visits", r))).toEqual([waiting]);
    expect(totals(rows, new Set(["quality_rework", "economics"]))).toMatchObject({
      repeat: null,
      visits: null,
      open: null,
      unit: null,
      cost: null,
      tokens: null,
      avg: null,
      used: null,
    });
    expect(totals([waiting], new Set())).toMatchObject({ rate: null, unit: null, median: null });
    expect(delta("rate", 75, 50)).toEqual({ label: "↑ 25.0 pp", direction: 25 });
    expect(delta("cost", 2, 0).direction).toBe(0);
  });

  it("keeps successful no-change outcomes separate from failures and respects hidden groups", () => {
    const nowMs = 1_750_000_000_000;
    const data = buildHealthData({
      summary: undefined,
      denied: ["economics", "quality_rework"],
      runs: [
        makeRun({ id: ulidFromMs(nowMs - 1, "A"), status: "finished", outcome: "no_changes" }),
      ],
      flakyTests: [],
      range: "7d",
      repo: null,
      nowMs,
    });
    expect(data.outcomes).toMatchObject({ total: 1, finished: 1, noChanges: 1, failed: 0 });
    expect(data.byRepo).toEqual([
      {
        repo: "default",
        runs: 1,
        delivered: 0,
        waiting: 0,
        running: 0,
        stopped: 0,
        noChanges: 1,
        failed: 0,
      },
    ]);
  });

  it("adds up what the runs used, and says what the cost leaves out", () => {
    const rows = ["0.1", "0.2"].map((cost, at) =>
      makeRun({ id: `run-${at}`, status: "finished", usage: used(cost, 2_000, at * 1_500) }),
    );
    const { used: sum } = totals(rows, new Set());
    expect(sum).toEqual({
      cost: 300_000,
      tokens: 4_000,
      unpriced: 1_500,
      input: 2_500,
      cached: 500,
    });
    expect(display("cost", sum?.cost ?? null)).toBe("$0.30");
    expect(unpricedNote(sum?.unpriced)).toBe(
      "1.50K tokens have no price, so the cost leaves them out.",
    );
    expect(unpricedNote(0)).toBeNull();
    expect(cacheSays(500, 2_500)).toBe("500, 20% of input");
    expect(cacheSays(0, 0)).toBe("0");
  });
});
