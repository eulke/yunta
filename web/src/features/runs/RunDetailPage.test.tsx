// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
  useSearch,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ThemeProvider } from "../../lib/theme";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  RouteStop,
  RunView,
  SessionView,
  StandInView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import * as queries from "../../protocol/queries";
import { RealtimeProvider } from "../../protocol/queries";
import { LISTS_OUT_OF_QUOTA, STOPPED_ON } from "../decision/stoppedFailure";
import { statusesOf } from "../models/pickerScript";
import { RunDetailPage, type RunDetailTab } from "./RunDetailPage";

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
      model: "claude-opus-5-6",
      model_name: "Opus 5.6",
      effort: "high",
      cli: "claude",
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

/** What a run asks the daemon to do, in order. */
let asked: { method: string; params: unknown }[] = [];
const resumes = () =>
  asked.filter(({ method }) => method === "run.resume").map((ask) => ask.params);
/** A resume the page asks for answers once it is recorded: the person sees the run go on. */
const EARLY = { return_after_commit: true };

/** Opens the page of `run`, on `tab` when the address names one. */
function renderRun(
  run: RunView,
  tab?: RunDetailTab,
  answers: Record<string, () => unknown> = {},
  person: InitializeResult = ADMIN_INIT,
) {
  asked = [];
  (globalThis as unknown as { WebSocket: typeof IdleMockWebSocket }).WebSocket = IdleMockWebSocket;
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(person);
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    asked.push({ method, params });
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "run.get" && !answers[method]) return run as never;
    if (method === "workflow.graph" && !answers[method]) {
      return { workflow: run.workflow, nodes: [], edges: [] } as never;
    }
    return (answers[method]?.() ?? {}) as never;
  });
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({ component: Outlet });
  const page = (path: string, component: () => React.ReactNode) =>
    createRoute({ getParentRoute: () => rootRoute, path, component });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      page("/runs/$runId", () => (
        <RunDetailPage runId={run.id} tab={useSearch({ strict: false }).tab as RunDetailTab} />
      )),
      page("/runs/$runId/decisions/$decisionId", () => null),
      page("/settings/$scope", () => <p>Settings</p>),
    ]),
    history: createMemoryHistory({
      initialEntries: [`/runs/${run.id}${tab ? `?tab=${tab}` : ""}`],
    }),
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
  return router;
}

/** A run that just started and has no session, on a route with these stops. */
function justStarted(stops: RouteStop[]): RunView {
  return {
    ...LOOPBACK_RUN,
    status: "running",
    decisions: [],
    sessions: [],
    route: { nodes: [], stops },
  };
}

async function openTab(): Promise<string | null> {
  return (await screen.findByRole("tab", { selected: true })).textContent;
}

describe("where a run opens", () => {
  it("waits for the agent of a run that has one", async () => {
    renderRun(
      justStarted([
        { kind: "command", label: "check", mark: "running" },
        { kind: "agent", label: "sort", mark: "ahead" },
      ]),
    );
    expect(await openTab()).toBe("Live");
    expect(screen.getByRole("textbox", { name: "Message to agent" })).toBeTruthy();
  });

  it("shows the steps of a run that has none", async () => {
    renderRun(
      justStarted([
        { kind: "command", label: "check", mark: "running" },
        { kind: "gate", label: "review", mark: "asks" },
      ]),
    );
    expect(await openTab()).toBe("Steps");
  });

  it("shows the steps of one that waits for a decision", async () => {
    renderRun(LOOPBACK_RUN);
    expect(await openTab()).toBe("Steps");
  });
});

describe("RunDetailPage", () => {
  it("opens the active Round 2 decision when clicking a loop-back DAG node and surfaces action errors", async () => {
    const router = renderRun(LOOPBACK_RUN, "map", {
      "workflow.graph": () => ({
        workflow: "fragua",
        nodes: [{ id: "review", kind: "gate", status: "waiting", visits: 2 }],
        edges: [],
      }),
      "run.stop": () => {
        throw new YuntaRpcError({ code: "conflict", fix: "Cannot stop run while finalizing." });
      },
    });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^stop$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByText("Token usage by session"));
    expect(screen.getByText("abstract")).toBeTruthy();
    expect(screen.getByText("53")).toBeTruthy();
    expect(screen.getByText("2 / 1")).toBeTruthy();
    expect(screen.getByRole("cell", { name: "Opus 5.6 · High" })).toBeTruthy();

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

it("comes back from who takes over to the same place of the conversation", async () => {
  const [session] = LOOPBACK_RUN.sessions;
  const because = "flagged";
  const router = renderRun({
    ...LOOPBACK_RUN,
    sessions: [
      { ...session, id: "first", active: true },
      {
        ...session,
        id: "other",
        node: "implement",
        active: true,
        stand_in: { model_name: "Opus 4.8", from: "Opus 5.6", because },
      },
    ] as SessionView[],
  });
  expect(await openTab()).toBe("Steps");
  fireEvent.click(screen.getByRole("tab", { name: "Live" }));
  const chooser = () => screen.findByRole<HTMLSelectElement>("combobox");
  const draft = () => screen.getByRole<HTMLTextAreaElement>("textbox", { name: /^Message/ });
  const link = () => screen.getByRole("link", { name: "Choose who takes over" });
  fireEvent.change(await chooser(), { target: { value: "other" } });
  fireEvent.change(draft(), { target: { value: "Keep the audit log" } });
  fireEvent.click(screen.getByRole("button", { name: /Opus 4.8, flagged request$/ }));
  fireEvent.click(link());
  expect(await screen.findByText("Settings")).toBeTruthy();
  expect(router.state.location.search).toEqual({ takes_over_from: "writer" });

  act(() => router.history.back());
  expect((await chooser()).value).toBe("other");
  expect(await openTab()).toBe("Live");
  expect(draft().value).toBe("Keep the audit log");
  expect(document.activeElement).toBe(link());
});

/** The run stopped because the account of the model of `sort` ran out of quota. */
const OUT_OF_QUOTA: RunView = {
  ...LOOPBACK_RUN,
  status: "stopped",
  stop_reason: { kind: "provider_limit", come_back_at: Date.parse("2026-03-04T15:20:00Z") },
  decisions: [],
  sessions: [],
  stopped_on: STOPPED_ON,
};
const LISTS = {
  "provider.models": () => LISTS_OUT_OF_QUOTA,
  "provider.status": () => statusesOf(),
};

describe("the way on from a stopped run", () => {
  beforeEach(() => {
    vi.spyOn(queries, "useOptionalRealtimeConnectionState").mockReturnValue("connected");
  });

  it("goes on with another model in one press", async () => {
    renderRun(OUT_OF_QUOTA, "map", LISTS);
    await screen.findByRole("button", {
      name: "Continue with GPT 6.3 Astra, Low effort, Codex",
    });
    expect(screen.getByText(/The sort step was using Haiku 5.5/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await waitFor(() => expect(resumes()).toHaveLength(1));
    expect(resumes()).toEqual([
      {
        ...EARLY,
        run_id: OUT_OF_QUOTA.id,
        model: { runner: "triage", provider: "codex", model: "gpt-6.3-astra", effort: "low" },
      },
    ]);
  });

  it("says what the run goes on with, and what to know of it, while the run goes on", async () => {
    const warning =
      "Claude Code does not list `claude-haiku-9-9`. Yunta passes it as you wrote it.";
    const goesOn = { ...OUT_OF_QUOTA, status: "running", stopped_on: null, stop_reason: null };
    let shown: RunView = OUT_OF_QUOTA;
    renderRun(OUT_OF_QUOTA, "map", {
      ...LISTS,
      "run.get": () => shown,
      "run.resume": () => {
        shown = goesOn as RunView;
        return {
          run: goesOn,
          picked: {
            provider: "claude",
            cli: "claude",
            id: "claude-haiku-9-9",
            name: "Haiku 9.9",
            effort: "high",
          },
          warnings: [warning],
        };
      },
    });
    await screen.findByRole("button", { name: /^Continue with GPT 6.3 Astra/ });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByText("Goes on with Haiku 9.9 · High")).toBeTruthy();
    const id = screen.getByText("claude-haiku-9-9", { selector: "code" });
    expect(id.parentElement?.textContent).toBe(warning.replaceAll("`", ""));
    expect(await screen.findByRole("button", { name: /^stop$/i })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Continue" })).toBeNull();
  });

  it("retries on what it has without naming a model", async () => {
    renderRun(OUT_OF_QUOTA, "map", LISTS);
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await waitFor(() => expect(resumes()).toEqual([{ ...EARLY, run_id: OUT_OF_QUOTA.id }]));
  });

  it.each([
    ["resumes a second try that a person stopped", [1], "Resume"],
    ["retries a second try that failed", [1, 2], "Retry"],
  ])("%s", async (_, failed, button) => {
    const sort = { path: "sort", kind: "agent", visits: 2, in_walk: true, status: "running" };
    const run: RunView = {
      ...OUT_OF_QUOTA,
      stop_reason: { kind: "person" },
      route: { ...OUT_OF_QUOTA.route, nodes: [sort] },
      failures: failed.map((visit) => ({ node: "sort", visit, at: 0, kind: "session" })),
    };
    renderRun(run, "map", LISTS);
    fireEvent.click(await screen.findByRole("button", { name: button }));
    expect(screen.getByText(new RegExp(`${button}, or go on with another model`))).toBeTruthy();
    await waitFor(() => expect(resumes()).toEqual([{ ...EARLY, run_id: run.id }]));
  });

  it("says why the run did not go on, and keeps the model picked", async () => {
    const fix = "This step asks for different models. Pick one no other reviewer uses.";
    renderRun(OUT_OF_QUOTA, "map", {
      ...LISTS,
      "run.resume": () => {
        throw new YuntaRpcError({ code: "invalid", fix });
      },
    });
    await screen.findByRole("button", { name: /^Continue with GPT 6.3 Astra/ });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByText(fix)).toBeTruthy();
    expect(screen.getByRole("button", { name: /^Continue with GPT 6.3 Astra/ })).toBeTruthy();
  });

  it("waits for the connection, and says so", async () => {
    vi.spyOn(queries, "useOptionalRealtimeConnectionState").mockReturnValue("reconnecting");
    renderRun(OUT_OF_QUOTA, "map", LISTS);
    expect(await screen.findByText("Reconnect before going on.")).toBeTruthy();
    for (const name of ["Retry", "Continue"]) {
      expect(screen.getByRole<HTMLButtonElement>("button", { name }).disabled).toBe(true);
    }
  });

  it("shows no model to a person who may not resume", async () => {
    renderRun(OUT_OF_QUOTA, "map", LISTS, { ...ADMIN_INIT, role: "viewer" });
    await screen.findByText(/The sort step was using Haiku 5.5/);
    expect(screen.queryByRole("button", { name: /Continue|Retry/ })).toBeNull();
  });

  it("asks before it resumes a run that stopped on no session", async () => {
    const { stopped_on: _none, ...run } = OUT_OF_QUOTA;
    renderRun(run, "map", LISTS);
    fireEvent.click(await screen.findByRole("button", { name: "Resume" }));
    expect(screen.getByRole("dialog", { name: "Resume on this commit?" })).toBeTruthy();
    expect(resumes()).toEqual([]);
  });
});

describe("the model of a step", () => {
  const step = { kind: "agent", visits: 0, in_walk: true };
  const seat = { runner: "builder", picked: false };

  it("is the one it starts with, and then the one of its session", async () => {
    const [ran] = LOOPBACK_RUN.sessions;
    if (!ran) throw new Error("the run has a session");
    renderRun(
      {
        ...LOOPBACK_RUN,
        status: "running",
        decisions: [],
        route: {
          nodes: [
            {
              ...step,
              path: "draft",
              status: "running",
              visits: 1,
              seats: [{ ...seat, role: "builder", cli: "claude", model: "Haiku 5.5 · Medium" }],
            },
            {
              ...step,
              path: "review",
              status: "pending",
              seats: [
                { ...seat, role: "reviewer", cli: "claude", model: "Opus 5.6 · High" },
                { ...seat, role: "reviewer-2", cli: null, model: "Antigravity default" },
              ],
            },
          ],
        },
        sessions: [
          { ...ran, model_name: "Haiku 5.5", effort: "medium" },
          {
            ...ran,
            id: "next",
            cli: "codex",
            model_name: "GPT 6.2 Sol",
            effort: "medium",
            goes_on_from: ran.id,
            took_over: { from: "Haiku 5.5", because: "out_of_quota" },
            stand_in: { model_name: "GPT 6.2 Mini", from: "GPT 6.2 Sol" },
          },
        ],
      },
      "map",
    );
    const steps = within(await screen.findByRole("region", { name: "Steps" }));
    const [draft, review] = steps.getAllByRole("listitem").map((item) => item.textContent);
    expect(draft).toContain("Haiku 5.5 then GPT 6.2 Mini");
    expect(draft).not.toContain("GPT 6.2 Sol");
    expect(review).toContain("reviewer Opus 5.6 · High");
    expect(review).toContain("reviewer-2 Antigravity default");
  });

  it("is the figure of its own session in the usage table, with nothing below", async () => {
    const [one] = LOOPBACK_RUN.sessions;
    const stand_in: StandInView = {
      model_name: "Haiku 5.5",
      from: "Opus 5.6",
      because: "unavailable",
    };
    const session = (id: string, more: Partial<SessionView>) => ({ ...one, id, ...more });
    const alike = { stand_in, model_name: "Opus 5.6", effort: "high" };
    renderRun({
      ...LOOPBACK_RUN,
      sessions: [session("a", { effort: "high" }), session("b", alike)] as SessionView[],
    });
    fireEvent.click(await screen.findByText("Token usage by session"));
    expect(screen.getAllByRole("cell", { name: "Opus 5.6 · High" })).toHaveLength(1);
    expect(screen.getAllByRole("cell", { name: "Opus 5.6 then Haiku 5.5" })).toHaveLength(1);
    expect(screen.queryByText(/not available/)).toBeNull();
  });
});
