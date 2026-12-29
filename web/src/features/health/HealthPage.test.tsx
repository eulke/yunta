// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { meterOf } from "../../components/usageCases";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { DaemonStatusView, InitializeResult } from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { HealthPage } from "./HealthPage";
import { decodeUlidTimestampMs } from "./healthData";
import { DAY_MS } from "./healthHistory";

vi.mock("./EChartsBox", () => ({
  EChartsBox: ({ ariaLabel }: { ariaLabel: string }) => <div role="img" aria-label={ariaLabel} />,
}));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const INIT_OK: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 10,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

function renderHealth(queryClient: QueryClient) {
  const rootRoute = createRootRoute({
    component: () => <HealthPage search={{ range: "30d" }} />,
  });
  const workRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/work",
    component: () => <div>Work</div>,
  });
  const healthRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/health",
    component: () => null,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([workRoute, healthRoute]),
    history: createMemoryHistory({ initialEntries: ["/health"] }),
  });

  return render(
    <ThemeProvider>
      <ActiveProjectProvider>
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      </ActiveProjectProvider>
    </ThemeProvider>,
  );
}

function renderHistory(denied: string[] = [], retained = true) {
  const id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
  const now = Number(decodeUlidTimestampMs(id)) + DAY_MS / 2;
  vi.spyOn(Date, "now").mockReturnValue(now);
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "policy.status")
      return { policy: { metrics_allowed: true, metrics_groups_deny: denied } } as never;
    if (method === "metrics.flaky") return { tests: [] } as never;
    if (method === "run.list") {
      const shared = {
        project: "api",
        usage: { meter: meterOf("no_limit"), models: [], steps: [] },
        route: { nodes: [] },
        decisions: [],
        findings: [],
        repeat_visits: { after_failure: 0, sent_back: 0 },
      };
      const cameBack = { repeat_visits: { after_failure: 2, sent_back: 1 } };
      return {
        items: [
          { ...shared, id, workflow: "fragua", status: "finished", outcome: "delivered" },
          {
            ...shared,
            ...cameBack,
            id: `${id.slice(0, -1)}A`,
            workflow: "checks",
            status: "waiting",
          },
        ],
      } as never;
    }
    if (method === "metrics.summary") {
      const { since_ms, until_ms } = params as { since_ms: number; until_ms: number };
      const current = until_ms === now;
      return {
        window: { since_ms: retained ? since_ms : since_ms + DAY_MS, until_ms },
        flow: {
          total_runs: current ? 2 : 0,
          delivered_runs: current ? 1 : 0,
          finished_runs: current ? 1 : 0,
          running_runs: 0,
          waiting_runs: current ? 1 : 0,
          median_duration_ms: 1500,
        },
        economics: {
          cost: "7.89",
          avg_cost_per_run: "3.945",
          tokens: 4_406_014,
          unpriced_tokens: 0,
          input_tokens: 4_000_000,
          cache_read_tokens: 3_520_000,
        },
        quality_rework: {
          clean_delivery_rate_bps: 10000,
          repeat_visits: { after_failure: 0, sent_back: 0 },
          open_findings: 0,
          quarantined_flaky_tests: 0,
        },
      } as never;
    }
    return { items: [] } as never;
  });
  renderHealth(new QueryClient({ defaultOptions: { queries: { retry: false } } }));
}

describe("HealthPage", () => {
  it("filters the weekly table and inspects only the selected workflow's runs", async () => {
    renderHistory();
    fireEvent.click(await screen.findByRole("button", { name: "Volume" }));
    fireEvent.change(screen.getByLabelText("Filter by workflow"), { target: { value: "checks" } });
    fireEvent.click(screen.getByRole("button", { name: "Weekly" }));
    fireEvent.click(await screen.findByRole("button", { name: "Toggle previous period" }));
    fireEvent.click(screen.getByRole("button", { name: "View as table" }));
    const table = within(screen.getByRole("table", { name: "Weekly Runs" }));
    expect(table.queryByText("Previous")).toBeNull();
    const dates = table.getAllByRole("button", { name: /Runs for/ });
    expect(dates).toHaveLength(5);
    const last = dates.at(-1);
    if (!last) throw new Error("Missing weekly rows");
    fireEvent.click(last);
    const dialog = within(await screen.findByRole("dialog"));
    expect(dialog.getByText("1 matching run")).toBeTruthy();
    expect(dialog.getByRole("link").textContent).toContain("checks");
    expect(dialog.getByRole("link").textContent).toContain("3 repeat visits");
    expect(dialog.queryByText(/fragua/)).toBeNull();
  });

  it("counts the visits a run repeated once, with what brought it back", async () => {
    renderHistory();
    fireEvent.click(await screen.findByRole("button", { name: "Quality" }));
    const rework = within(
      (await screen.findByRole("heading", { name: "Rework" })).parentElement as HTMLElement,
    );
    const said = (term: string) => rework.getByText(term).nextElementSibling?.textContent?.trim();
    expect(said("Repeat visits")).toBe("3 · 2 after a failure · 1 sent back");
    expect(said("Runs with rework")).toBe("1");
  });

  it("omits denied groups even if the summary and the run list include them", async () => {
    renderHistory(["economics", "quality_rework"]);
    await screen.findByRole("button", { name: "Volume" });
    expect(screen.queryByRole("button", { name: /Quality|Cost|Runs with rework/ })).toBeNull();
    expect(screen.queryByText(/tokens|\$/i)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "System snapshot" }));
    expect(screen.queryByText(/flaky tests|tokens|\$|clean delivery/i)).toBeNull();
    expect(screen.getByText("Total runs")).toBeTruthy();
  });

  it("says dollars, tokens and how much of the input came from a cache", async () => {
    renderHistory();
    fireEvent.click(await screen.findByRole("button", { name: "System snapshot" }));
    expect(await screen.findByText("3.52M, 88% of input")).toBeTruthy();
    expect(screen.getByText("$7.89")).toBeTruthy();
    expect(screen.getByText("4.41M")).toBeTruthy();
  });

  it("limits a shortened current window to the daemon snapshot", async () => {
    renderHistory([], false);
    await screen.findByText(/The snapshot covers the available period/);
    expect(screen.queryByRole("button", { name: "Volume" })).toBeNull();
    expect(screen.queryByLabelText("Filter by workflow")).toBeNull();
    expect(screen.getByText("Total runs")).toBeTruthy();
  });

  it("renders unavailable outcome states without fabricating zero counts when flow and run.list are unavailable", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return {
          active: false,
          gateway_enabled: false,
          policy: { metrics_allowed: true },
        } as never;
      }
      if (method === "project.list") return { items: [] } as never;
      if (method === "metrics.flaky") return { tests: [] } as never;
      if (method === "run.list") {
        throw new YuntaRpcError({
          code: "unavailable",
          problem: "Run list temporarily unavailable.",
        });
      }
      if (method === "metrics.summary") {
        return {
          quality_rework: {
            clean_delivery_rate_bps: 9250,
            repeat_visits: { after_failure: 25, sent_back: 5 },
            open_findings: 1,
            quarantined_flaky_tests: 0,
          },
          economics: {
            cost: "4.5",
            avg_cost_per_run: "1.125",
            tokens: 120_000,
            unpriced_tokens: 0,
            input_tokens: 100_000,
            cache_read_tokens: 20_000,
          },
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderHealth(qc);

    await waitFor(() => {
      expect(screen.getByText("Run counts unavailable")).toBeTruthy();
    });
    expect(screen.getByText("Flow telemetry unavailable")).toBeTruthy();
    expect(screen.getByText(/92\.5%/)).toBeTruthy();
    const repeats = screen.getByText("Repeat visits").parentElement;
    expect(repeats?.textContent).toBe("Repeat visits30 · 25 after a failure · 5 sent back");
    expect(screen.queryByText(/finished runs:\s*0/i)).toBeNull();
    expect(screen.queryByLabelText("Flow chart of runs and deliveries over time")).toBeNull();

    // Switching to table view must display dashes instead of fabricated zeros.
    fireEvent.click(screen.getByRole("button", { name: /view as table/i }));
    await waitFor(() => {
      expect(screen.getByText("Workspace total")).toBeTruthy();
    });
    const totalRow = screen.getByText("Workspace total").closest("tr");
    expect(totalRow?.textContent).toContain("—");
    expect(totalRow?.textContent).not.toMatch(/Workspace total\s*0\s*0/);
  });
});
