// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { DaemonStatusView, InitializeResult } from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { HealthPage } from "./HealthPage";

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

describe("HealthPage", () => {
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
        throw new YuntaRpcError({ code: "unavailable", fix: "Run list temporarily unavailable." });
      }
      if (method === "metrics.summary") {
        return {
          quality_rework: {
            clean_delivery_rate_bps: 9250,
            total_reroutes: 3,
            open_findings: 1,
            quarantined_flaky_tests: 0,
          },
          economics: {
            total_weighted_tokens: 120_000,
            avg_weighted_tokens_per_run: 30_000,
            total_cache_read_tokens: 20_000,
            estimated_cost_cents: 450,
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
