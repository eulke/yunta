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
import { yuntaClient } from "../../protocol/client";
import type { DaemonStatusView, InitializeResult } from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { KnowledgePage } from "./KnowledgePage";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

const ADMIN_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 15,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

describe("KnowledgePage", () => {
  it("loads beyond 200 lines and offers Load all when a document exceeds the initial window", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") return { active: false, policy: {} } as never;
      if (method === "knowledge.sources") return { sources: [] } as never;
      if (method === "learning.proposals") return { proposals: [] } as never;
      if (method === "learning.signals") return { clusters: [] } as never;
      if (method === "knowledge.search") {
        return {
          hits: [
            {
              source_id: "docs",
              path: "architecture.md",
              score: 0.95,
              snippet: "Architecture overview",
            },
          ],
        } as never;
      }
      if (method === "knowledge.get") {
        const p = params as { max_lines?: number };
        const end = Math.min(820, p.max_lines ?? 500);
        return {
          source_id: "docs",
          path: "architecture.md",
          start_line: 1,
          end_line: end,
          total_lines: 820,
          content: `Loaded ${end} lines`,
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const rootRoute = createRootRoute({
      component: () => <KnowledgePage search={{ tab: "search", q: "architecture" }} />,
    });
    const knowledgeRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/knowledge",
      component: () => null,
    });
    const router = createRouter({
      routeTree: rootRoute.addChildren([knowledgeRoute]),
      history: createMemoryHistory({ initialEntries: ["/knowledge?tab=search&q=architecture"] }),
    });

    window.localStorage.setItem("yunta.web.activeProject", "api");
    render(
      <ActiveProjectProvider>
        <ThemeProvider>
          <QueryClientProvider client={qc}>
            <RouterProvider router={router} />
          </QueryClientProvider>
        </ThemeProvider>
      </ActiveProjectProvider>,
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /architecture\.md/i })).toBeTruthy();
    });

    expect(callSpy).toHaveBeenCalledWith("knowledge.sources", { project_id: "api" });
    expect(callSpy).toHaveBeenCalledWith(
      "knowledge.search",
      expect.objectContaining({ project_id: "api" }),
    );
    fireEvent.click(screen.getByRole("button", { name: /architecture\.md/i }));
    await waitFor(() => {
      expect(screen.getByText(/lines 1–500 of 820/i)).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith(
      "knowledge.get",
      expect.objectContaining({ project_id: "api", max_lines: 500 }),
    );

    fireEvent.click(screen.getByRole("button", { name: /load all \(820 lines\)/i }));
    await waitFor(() => {
      expect(screen.getByText(/lines 1–820 of 820/i)).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith(
      "knowledge.get",
      expect.objectContaining({ max_lines: 820 }),
    );
  });
});
