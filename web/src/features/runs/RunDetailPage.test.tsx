// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ThemeProvider } from "../../lib/theme";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { DaemonStatusView, InitializeResult, RunView } from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { RunDetailPage } from "./RunDetailPage";

class IdleMockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  readyState = IdleMockWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;
  send(): void {}
  close(): void {
    this.readyState = IdleMockWebSocket.CLOSED;
  }
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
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
  uptime_secs: 20,
  sandbox_backend: "seatbelt",
  live_runs: 1,
  waiting_runs: 1,
  socket_path: "/tmp/yunta.sock",
};

const LOOPBACK_RUN: RunView = {
  id: "01JTESTRUN0000000000000010",
  base_sha: "abc123",
  head_commit: "def456",
  workflow: "fragua",
  revision: 4,
  status: "waiting",
  route: {
    nodes: [{ path: "review", kind: "gate", status: "waiting", visits: 2, in_walk: true }],
  },
  decisions: [
    {
      id: "DEC-ROUND-1",
      kind: "gate",
      node: "review",
      open: false,
      note_count: 1,
      resolved_option: "adjust",
    },
    {
      id: "DEC-ROUND-2",
      kind: "gate",
      node: "review",
      open: true,
      note_count: 0,
    },
  ],
  delivery: [],
  findings: [],
  sessions: [
    {
      id: "session",
      node: "draft",
      model: "small",
      runner: "writer",
      provider: "test",
      visit: 1,
      backend: "external",
      active: false,
      parked: false,
      accounting: {
        task: "abstract",
        turns: 1,
        repair_turns: 0,
        prompt_bytes: 1400,
        tool_calls: 2,
        tool_errors: 1,
        reasoning: 53,
        tokens: {
          uncached_input: 500,
          output: 100,
          cache_read: 0,
          cache_write: 0,
          weighted_tokens: 1000,
        },
        in_flight_weighted: 0,
      },
    },
  ],
  tasks: [],
  trees: [],
  usage: {
    cache_hit_rate: 0,
    cap: 100_000,
    weighted_tokens: 1_000,
    tokens: {
      uncached_input: 500,
      output: 500,
      cache_read: 0,
      cache_write: 0,
      weighted_tokens: 1_000,
    },
  },
};

describe("RunDetailPage", () => {
  it("opens the active Round 2 decision when clicking a loop-back DAG node and surfaces action errors", async () => {
    (globalThis as unknown as { WebSocket: typeof IdleMockWebSocket }).WebSocket =
      IdleMockWebSocket;
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "run.get") return LOOPBACK_RUN as never;
      if (method === "workflow.graph") {
        return {
          workflow: "fragua",
          nodes: [{ id: "review", kind: "gate", status: "waiting", visits: 2 }],
          edges: [],
        } as never;
      }
      if (method === "run.stop") {
        throw new YuntaRpcError({ code: "conflict", fix: "Cannot stop run while finalizing." });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const rootRoute = createRootRoute({
      component: () => <RunDetailPage runId={LOOPBACK_RUN.id} tab="map" />,
    });
    const decisionRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/runs/$runId/decisions/$decisionId",
      component: () => null,
    });
    const router = createRouter({
      routeTree: rootRoute.addChildren([decisionRoute]),
      history: createMemoryHistory({ initialEntries: [`/runs/${LOOPBACK_RUN.id}`] }),
    });

    render(
      <ThemeProvider>
        <QueryClientProvider client={qc}>
          <RealtimeProvider wsFactory={() => new IdleMockWebSocket() as unknown as WebSocket}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </QueryClientProvider>
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^stop$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByText("Token usage by session"));
    expect(screen.getByText("abstract")).toBeTruthy();
    expect(screen.getByText("53")).toBeTruthy();
    expect(screen.getByText("2 / 1")).toBeTruthy();

    // Triggering a failing Stop surfaces ErrorBanner cleanly instead of swallowing the error.
    fireEvent.click(screen.getByRole("button", { name: /^stop$/i }));
    const stop = screen.getByRole("button", { name: "Stop run" }) as HTMLButtonElement;
    expect(stop.disabled).toBe(true);
    await waitFor(() => expect(stop.disabled).toBe(false));
    fireEvent.click(stop);
    await waitFor(() => {
      expect(screen.getByText("Cannot stop run while finalizing.")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    // Clicking the loop-back DAG node navigates to active DEC-ROUND-2 (not closed DEC-ROUND-1).
    const dagNodeBtn = screen.getByRole("link", { name: /review changes/i });
    await act(async () => {
      fireEvent.click(dagNodeBtn);
    });
    await waitFor(() => {
      expect(router.state.location.pathname).toBe(`/runs/${LOOPBACK_RUN.id}/decisions/DEC-ROUND-2`);
    });
  });
});
