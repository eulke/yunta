// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, cleanup, render, waitFor } from "@testing-library/react";
import { useEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { meterOf } from "../components/usageCases";
import { yuntaClient } from "./client";
import type { InitializeResult, RunView } from "./generated";
import { PROTOCOL_VERSION } from "./generated";
import { queryKeys, RealtimeProvider, useRealtime, useRun, useRuns } from "./queries";

class MockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;

  readyState = MockWebSocket.CONNECTING;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;

  send(payload: string): void {
    this.sent.push(payload);
  }

  close(code = 1000): void {
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({ code });
  }

  open(): void {
    this.readyState = MockWebSocket.OPEN;
    this.onopen?.();
  }

  receive(obj: unknown): void {
    this.onmessage?.({ data: JSON.stringify(obj) });
  }
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const INIT_OK: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: [],
  role: "admin",
  actor_id: "alice",
};

const RUN = "01JTEST000000000000000099";

const RUN_A = {
  id: "01JTESTRUN0000000000000001",
  base_sha: "a",
  head_commit: "b",
  workflow: "fragua",
  project: "proj-a",
  revision: 1,
  status: "running",
  route: { nodes: [] },
  decisions: [],
  delivery: [],
  findings: [],
  sessions: [],
  tasks: [],
  trees: [],
  usage: { models: [], steps: [] },
};

/** A page that shows a run at `revision`, as the run's window hears it. */
function RunListener({ revision }: { revision: number }) {
  const { subscribeTopic } = useRealtime();
  // biome-ignore lint/correctness/useExhaustiveDependencies: a later revision is no other topic
  useEffect(() => {
    const leaves = [subscribeTopic(`run:${RUN}`, revision), subscribeTopic(`run:${RUN}/voice`)];
    return () => {
      for (const leave of leaves) leave();
    };
  }, [subscribeTopic]);
  return null;
}

/** A page that asks for the active runs and for one of them. */
function RunReader() {
  useRuns(false);
  useRun(RUN_A.id);
  return null;
}

function WsErrorProbe({ onValue }: { onValue: (rt: ReturnType<typeof useRealtime>) => void }) {
  const rt = useRealtime();
  onValue(rt);
  return <p>{rt.wsError?.problem ?? "ok"}</p>;
}

/** `RunReader` on screen, before the daemon answers its two questions, and what is said to it. */
async function aPageThatWaits() {
  (globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
  const asked: { method: string; answer: (held: unknown) => void }[] = [];
  vi.spyOn(yuntaClient, "call").mockImplementation(
    (method) =>
      new Promise((resolve) => {
        asked.push({ method, answer: resolve as (held: unknown) => void });
      }),
  );
  const sockets: MockWebSocket[] = [];
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={queryClient}>
      <RealtimeProvider
        wsFactory={() => {
          const sock = new MockWebSocket();
          sockets.push(sock);
          return sock as unknown as WebSocket;
        }}
      >
        <RunReader />
      </RealtimeProvider>
    </QueryClientProvider>,
  );
  await waitFor(() => expect(sockets).toHaveLength(1));
  const tells = (params: unknown) =>
    act(() => {
      sockets[0]?.receive({ jsonrpc: "2.0", method: "subscription.event", params });
    });
  act(() => {
    sockets[0]?.open();
    const { id } = JSON.parse(sockets[0]?.sent[0] ?? "{}") as { id: number };
    sockets[0]?.receive({
      jsonrpc: "2.0",
      id,
      result: { protocol_version: PROTOCOL_VERSION },
    });
  });
  await waitFor(() => expect(asked).toHaveLength(2));
  return {
    queryClient,
    asked,
    deletes: (id: string) => tells({ kind: "run_deleted", topic: "runs", run_id: id }),
    moves: (run: { id: string; revision: number }) =>
      tells({
        kind: "run_changed",
        topic: "runs",
        change: { run_id: run.id, revision: run.revision, snapshot: run },
      }),
    answers: async (list: unknown[], run: unknown) => {
      for (const { method, answer } of asked.splice(0)) {
        answer(method === "run.list" ? { items: list } : run);
      }
      await waitFor(() => expect(queryClient.isFetching()).toBe(0));
    },
    shown: () => {
      const says = (run: RunView) =>
        [`${run.id.slice(-1)} at ${run.revision}`, run.pull_request?.state]
          .filter(Boolean)
          .join(", ");
      const page = queryClient.getQueryData<{ items: RunView[] }>(queryKeys.runs(false));
      const run = queryClient.getQueryData<RunView>(queryKeys.run(RUN_A.id));
      return { list: page?.items.map(says), run: run && says(run) };
    },
  };
}

describe("RealtimeProvider", () => {
  it("subscribes per-run and voice topics mounted before initialize resolves without resubscribe churn on revision bumps", async () => {
    (globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;

    let resolveInit!: (val: InitializeResult) => void;
    const initPromise = new Promise<InitializeResult>((resolve) => {
      resolveInit = resolve;
    });
    vi.spyOn(yuntaClient, "initialize").mockReturnValue(initPromise);

    const sockets: MockWebSocket[] = [];
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });

    const { rerender } = render(
      <QueryClientProvider client={queryClient}>
        <RealtimeProvider
          wsFactory={() => {
            const sock = new MockWebSocket();
            sockets.push(sock);
            return sock as unknown as WebSocket;
          }}
        >
          <RunListener revision={1} />
        </RealtimeProvider>
      </QueryClientProvider>,
    );

    // Before initialize resolves, no doomed WS upgrade attempt is made.
    expect(sockets).toHaveLength(0);

    // Resolve initialize -> stream connects and sends WS initialize handshake.
    await act(async () => {
      resolveInit(INIT_OK);
      await initPromise;
    });

    await waitFor(() => {
      expect(sockets).toHaveLength(1);
    });

    const sock = sockets[0];
    expect(sock).toBeDefined();
    act(() => {
      sock?.open();
    });
    const initFrame = JSON.parse(sock?.sent[0] ?? "{}") as { id: number; method: string };
    expect(initFrame.method).toBe("initialize");

    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        id: initFrame.id,
        result: { protocol_version: PROTOCOL_VERSION },
      });
    });

    const subscribedTopics = (sock?.sent ?? [])
      .slice(1)
      .map((s) => JSON.parse(s) as { method: string; params: { topic: string } })
      .filter((f) => f.method === "subscribe")
      .map((f) => f.params.topic);
    expect(subscribedTopics).toContain("run:01JTEST000000000000000099");
    expect(subscribedTopics).toContain("run:01JTEST000000000000000099/voice");

    const sentBeforeBumps = sock?.sent.length ?? 0;

    // Live run revisions increment -> must NOT unsubscribe/resubscribe on the socket!
    for (const rev of [2, 3, 4]) {
      rerender(
        <QueryClientProvider client={queryClient}>
          <RealtimeProvider
            wsFactory={() => {
              const nextSock = new MockWebSocket();
              sockets.push(nextSock);
              return nextSock as unknown as WebSocket;
            }}
          >
            <RunListener revision={rev} />
          </RealtimeProvider>
        </QueryClientProvider>,
      );
    }

    expect(sock?.sent.length).toBe(sentBeforeBumps);
  });

  it("triggers an auth re-probe when repeated WebSocket handshakes fail before opening", async () => {
    (globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;

    const initSpy = vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    const sockets: MockWebSocket[] = [];
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });

    render(
      <QueryClientProvider client={queryClient}>
        <RealtimeProvider
          wsFactory={() => {
            const sock = new MockWebSocket();
            sockets.push(sock);
            return sock as unknown as WebSocket;
          }}
        >
          <div />
        </RealtimeProvider>
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(sockets).toHaveLength(1);
    });
    vi.useFakeTimers();
    const initialCalls = initSpy.mock.calls.length;

    // Fail socket #1 before open (simulating HTTP 401 upgrade rejection).
    act(() => {
      sockets[0]?.close(1006);
      vi.advanceTimersByTime(1_000);
    });
    expect(sockets).toHaveLength(2);

    // Fail socket #2 before open -> triggers onAuthProbeNeeded -> invalidates initialize!
    await act(async () => {
      sockets[1]?.close(1006);
      await vi.advanceTimersByTimeAsync(10);
    });

    expect(initSpy.mock.calls.length).toBeGreaterThan(initialCalls);
    vi.useRealTimers();
  });

  it("preserves other projects on project-scoped merge_queue_changed, invalidates receipt/metrics on run_changed, and evicts run_deleted immediately", async () => {
    (globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    const sockets: MockWebSocket[] = [];
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });

    queryClient.setQueryData(queryKeys.runs(false), { items: [RUN_A] });
    queryClient.setQueryData(queryKeys.mergeQueue(undefined), {
      mode: "pr_api_strict",
      paused: false,
      items: [
        { item_id: "mq-a", project_id: "proj-a", pr_number: 1, state: "queued" },
        { item_id: "mq-b", project_id: "proj-b", pr_number: 2, state: "queued" },
      ],
    });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    render(
      <QueryClientProvider client={queryClient}>
        <RealtimeProvider
          wsFactory={() => {
            const sock = new MockWebSocket();
            sockets.push(sock);
            return sock as unknown as WebSocket;
          }}
        >
          <div />
        </RealtimeProvider>
      </QueryClientProvider>,
    );

    await waitFor(() => expect(sockets).toHaveLength(1));
    const sock = sockets[0];
    act(() => {
      sock?.open();
      const initFrame = JSON.parse(sock?.sent[0] ?? "{}") as { id: number };
      sock?.receive({
        jsonrpc: "2.0",
        id: initFrame.id,
        result: { protocol_version: PROTOCOL_VERSION },
      });
    });

    // Project-scoped merge_queue_changed must preserve proj-b items in global cache.
    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        method: "subscription.event",
        params: {
          kind: "merge_queue_changed",
          topic: "merge_queue",
          project_id: "proj-a",
          status: {
            mode: "pr_api_strict",
            paused: false,
            items: [{ item_id: "mq-a-2", project_id: "proj-a", pr_number: 10, state: "syncing" }],
          },
        },
      });
    });

    const globalMq = queryClient.getQueryData<{ items: Array<{ item_id: string }> }>(
      queryKeys.mergeQueue(undefined),
    );
    expect(globalMq?.items.map((i) => i.item_id)).toEqual(["mq-b", "mq-a-2"]);

    // run_changed invalidates receipt, verify, metrics, and daemon status.
    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        method: "subscription.event",
        params: {
          kind: "run_changed",
          topic: "runs",
          change: {
            run_id: RUN_A.id,
            revision: 2,
            snapshot: { ...RUN_A, revision: 2, status: "finished", outcome: "delivered" },
          },
        },
      });
    });

    const keysAfterChange = invalidateSpy.mock.calls.map((c) => JSON.stringify(c[0]?.queryKey));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.runReceipt(RUN_A.id)));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.runVerify(RUN_A.id)));
    expect(keysAfterChange).toContain(JSON.stringify(["metricsSummary"]));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.daemonStatus));
    expect(keysAfterChange).toContain(JSON.stringify(["packs"]));
    expect(keysAfterChange).toContain(JSON.stringify(["config"]));

    // run_deleted immediately evicts the run from cached runs lists.
    queryClient.setQueryData(queryKeys.runs(true), { items: [RUN_A] });
    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        method: "subscription.event",
        params: {
          kind: "run_deleted",
          topic: "runs",
          run_id: RUN_A.id,
        },
      });
    });
    const allRunsAfterDelete = queryClient.getQueryData<{ items: Array<{ id: string }> }>(
      queryKeys.runs(true),
    );
    expect(allRunsAfterDelete?.items).toEqual([]);

    // resync_required invalidates workflowSource and preflight alongside workspace caches.
    invalidateSpy.mockClear();
    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        method: "subscription.event",
        params: {
          kind: "resync_required",
          topic: "runs",
        },
      });
    });
    const keysAfterResync = invalidateSpy.mock.calls.map((c) => JSON.stringify(c[0]?.queryKey));
    expect(keysAfterResync).toContain(JSON.stringify(["workflowSource"]));
    expect(keysAfterResync).toContain(JSON.stringify(["preflight"]));
    expect(keysAfterResync).toContain(JSON.stringify(["packs"]));
    expect(keysAfterResync).toContain(JSON.stringify(["config"]));
  });

  it("takes back nothing the daemon told while a question was on its way", async () => {
    const { queryClient, asked, deletes, moves, answers, shown } = await aPageThatWaits();
    const runB = { ...RUN_A, id: "01JTESTRUN0000000000000002" };
    const runC = { ...RUN_A, id: "01JTESTRUN0000000000000003" };

    // The first question is on its way when a run starts and another is deleted.
    moves(runC);
    deletes(runB.id);
    moves({ ...RUN_A, revision: 2 });
    await answers([RUN_A, runB], RUN_A);
    expect(shown()).toEqual({ list: ["3 at 1", "1 at 2"], run: "1 at 2" });

    // A later question is answered with what the daemon held before the run moved again.
    act(() => {
      void queryClient.invalidateQueries({ queryKey: ["runs"] });
      void queryClient.invalidateQueries({ queryKey: queryKeys.run(RUN_A.id) });
    });
    await waitFor(() => expect(asked).toHaveLength(2));
    moves({ ...RUN_A, revision: 3 });
    await answers([runC, { ...RUN_A, revision: 2 }], { ...RUN_A, revision: 2 });
    expect(shown()).toEqual({ list: ["3 at 1", "1 at 3"], run: "1 at 3" });
  });

  it("keeps the newest the daemon told of a run, in whatever order that comes", async () => {
    const { moves, answers, shown } = await aPageThatWaits();
    moves({ ...RUN_A, revision: 3 });
    moves({ ...RUN_A, revision: 2 });
    await answers([RUN_A], RUN_A);
    expect(shown()).toEqual({ list: ["1 at 3"], run: "1 at 3" });
  });

  it("keeps live usage when a slower read of the same revision arrives", async () => {
    const { queryClient, moves, answers } = await aPageThatWaits();
    const meter = meterOf("working");
    const active = { ...RUN_A, usage: { ...RUN_A.usage, meter } };
    moves(active);
    moves(RUN_A);
    await answers([RUN_A], RUN_A);
    const cached = () => queryClient.getQueryData<RunView>(queryKeys.run(RUN_A.id));
    expect(cached()?.usage.meter).toEqual(meter);
    moves({ ...RUN_A, revision: 2 });
    expect(cached()?.usage.meter).toBeUndefined();
  });

  it("keeps a pull request merged at the revision it was open at", async () => {
    const at = (state: string) => ({ ...RUN_A, pull_request: { state } });
    for (const [told, answered] of [
      ["merged", "open"],
      ["open", "merged"],
    ] as const) {
      const { moves, answers, shown } = await aPageThatWaits();
      moves(at(told));
      await answers([at(answered)], at(answered));
      expect(shown()).toEqual({ list: ["1 at 1, merged"], run: "1 at 1, merged" });
      cleanup();
    }
  });

  it("brings back no run deleted while it was read", async () => {
    const { queryClient, deletes, answers, shown } = await aPageThatWaits();
    deletes(RUN_A.id);
    await answers([RUN_A], RUN_A);
    expect(shown()).toEqual({ list: [], run: undefined });
    expect(queryClient.getQueryState(queryKeys.run(RUN_A.id))?.error).toMatchObject({
      code: "not_found",
    });
  });

  it("exposes non-401 WebSocket initialize errors as wsError and clears them on reconnect", async () => {
    (globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    const sockets: MockWebSocket[] = [];
    let latestRealtime: ReturnType<typeof useRealtime> | null = null;

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <QueryClientProvider client={queryClient}>
        <RealtimeProvider
          wsFactory={() => {
            const sock = new MockWebSocket();
            sockets.push(sock);
            return sock as unknown as WebSocket;
          }}
        >
          <WsErrorProbe
            onValue={(rt) => {
              latestRealtime = rt;
            }}
          />
        </RealtimeProvider>
      </QueryClientProvider>,
    );

    await waitFor(() => expect(sockets).toHaveLength(1));
    act(() => {
      sockets[0]?.open();
      const initFrame = JSON.parse(sockets[0]?.sent[0] ?? "{}") as { id: number };
      sockets[0]?.receive({
        jsonrpc: "2.0",
        id: initFrame.id,
        error: {
          code: -32006,
          message: "Protocol mismatch",
          data: {
            code: "incompatible",
            rule: "protocol_version_mismatch",
            problem: "Client protocol version is incompatible.",
            fix: "Reload the page.",
          },
        },
      });
    });

    await waitFor(() => {
      expect(view.container.textContent).toBe("Client protocol version is incompatible.");
    });

    act(() => {
      latestRealtime?.reconnectRealtime();
    });
    await waitFor(() => expect(sockets).toHaveLength(2));
    act(() => {
      sockets[1]?.open();
      const init2 = JSON.parse(sockets[1]?.sent[0] ?? "{}") as { id: number };
      sockets[1]?.receive({
        jsonrpc: "2.0",
        id: init2.id,
        result: { protocol_version: PROTOCOL_VERSION },
      });
    });

    await waitFor(() => {
      expect(view.container.textContent).toBe("ok");
    });
  });
});
