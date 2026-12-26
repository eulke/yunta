// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, cleanup, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { yuntaClient } from "./client";
import type { InitializeResult, StandInView } from "./generated";
import { PROTOCOL_VERSION } from "./generated";
import {
  queryKeys,
  RealtimeProvider,
  useRecordOpenedPlace,
  useRunTopicSubscription,
  useVoiceMessages,
  voiceBufferStore,
} from "./queries";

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

function RunTopicSubscriber({
  runId,
  includeVoice,
  revision,
}: {
  runId: string;
  includeVoice: boolean;
  revision: number | undefined;
}) {
  useRunTopicSubscription(runId, includeVoice, revision);
  return null;
}

describe("RealtimeProvider & useRunTopicSubscription", () => {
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
          <RunTopicSubscriber runId="01JTEST000000000000000099" includeVoice revision={1} />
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
            <RunTopicSubscriber runId="01JTEST000000000000000099" includeVoice revision={rev} />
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

    const runA = {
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
      usage: {
        cache_hit_rate: 0,
        cap: 100,
        weighted_tokens: 10,
        tokens: {
          uncached_input: 5,
          output: 5,
          cache_read: 0,
          cache_write: 0,
          weighted_tokens: 10,
        },
      },
    };
    queryClient.setQueryData(queryKeys.runs(false), { items: [runA] });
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
            run_id: runA.id,
            revision: 2,
            snapshot: { ...runA, revision: 2, status: "finished", outcome: "delivered" },
          },
        },
      });
    });

    const keysAfterChange = invalidateSpy.mock.calls.map((c) => JSON.stringify(c[0]?.queryKey));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.runReceipt(runA.id)));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.runVerify(runA.id)));
    expect(keysAfterChange).toContain(JSON.stringify(["metricsSummary"]));
    expect(keysAfterChange).toContain(JSON.stringify(queryKeys.daemonStatus));
    expect(keysAfterChange).toContain(JSON.stringify(["packs"]));
    expect(keysAfterChange).toContain(JSON.stringify(["config"]));

    // run_deleted immediately evicts the run from cached runs lists and clears its voice buffer.
    queryClient.setQueryData(queryKeys.runs(true), { items: [runA] });
    voiceBufferStore.push(runA.id, {
      run_id: runA.id,
      session_id: "s1",
      seq: 1,
      text: "hello",
      kind: "voice",
    });
    expect(voiceBufferStore.get(runA.id)).toHaveLength(1);
    act(() => {
      sock?.receive({
        jsonrpc: "2.0",
        method: "subscription.event",
        params: {
          kind: "run_deleted",
          topic: "runs",
          run_id: runA.id,
        },
      });
    });
    const allRunsAfterDelete = queryClient.getQueryData<{ items: Array<{ id: string }> }>(
      queryKeys.runs(true),
    );
    expect(allRunsAfterDelete?.items).toEqual([]);
    expect(voiceBufferStore.get(runA.id)).toEqual([]);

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

  it("records opened places via typed decision.mark_opened JSON-RPC", async () => {
    const callSpy = vi.spyOn(yuntaClient, "call").mockResolvedValue({ ok: true } as never);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { result } = renderHook(() => useRecordOpenedPlace(), {
      wrapper: ({ children }) => (
        <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
      ),
    });

    await act(async () => {
      await result.current.mutateAsync({
        run_id: "01JTESTRUN0000000000000001",
        decision_id: "D-42",
        place: "task:auth",
      });
    });

    expect(callSpy).toHaveBeenCalledWith("decision.mark_opened", {
      run_id: "01JTESTRUN0000000000000001",
      decision_id: "D-42",
      place: "task:auth",
    });
    expect(queryClient.getQueryData(queryKeys.openedPlaces("D-42"))).toEqual(["task:auth"]);
  });
});

it("grows one live voice row across fragments and preserves message boundaries", () => {
  const run_id = "streamed";
  const { result } = renderHook(() => useVoiceMessages(run_id));
  const send = (seq: number, text: string, turn?: number, kind = "voice", session_id = "a") =>
    act(() => voiceBufferStore.push(run_id, { run_id, session_id, seq, text, kind, turn }));
  send(8, "tool_result (finished)", 1, "tool");
  send(9, "I asked yo", 1);
  const partial = result.current;
  send(10, "u three q", 1);
  send(10, "u three q", 1);
  expect(result.current[1]?.text).toBe("I asked you three q");
  expect(partial[1]?.text).toBe("I asked yo");
  send(11, "uestion", 1);
  send(12, "s.\n\n- **Which laye", 1);
  send(13, "r:** `docs/`\n- ¿Qué sigue?", 1);
  send(14, "Next turn", 2);
  send(15, "Bash (started)", 2, "tool");
  send(16, "After tool", 2);
  send(18, "After gap", 2);
  send(19, "Other session", 2, "voice", "b");
  send(20, "No ", undefined, "voice", "b");
  send(21, "turn", undefined, "voice", "b");
  expect(result.current.map(({ seq, text }) => [seq, text])).toEqual([
    [8, "tool_result (finished)"],
    [9, "I asked you three questions.\n\n- **Which layer:** `docs/`\n- ¿Qué sigue?"],
    [14, "Next turn"],
    [15, "Bash (started)"],
    [16, "After tool"],
    [18, "After gap"],
    [19, "Other session"],
    [20, "No turn"],
  ]);
});

// Reached by: `web/src/protocol/queries.tsx`
it("begins another row where another model takes over the answer, in the same turn", () => {
  const run_id = "one-author";
  const { result } = renderHook(() => useVoiceMessages(run_id));
  const opus: StandInView = { model_name: "Opus 4.8", from: "Fable 5.2", because: "down" };
  const send = (seq: number, text: string, stand_in?: StandInView) =>
    act(() =>
      voiceBufferStore.push(run_id, {
        run_id,
        session_id: "a",
        turn: 1,
        kind: "voice",
        seq,
        text,
        stand_in,
      }),
    );
  send(1, "The words of ");
  send(2, "the first model.");
  send(3, "The words of ", opus);
  send(4, "the other one.", { ...opus });
  send(5, "The first one again.");
  expect(result.current.map(({ text, stand_in }) => [text, stand_in?.model_name])).toEqual([
    ["The words of the first model.", undefined],
    ["The words of the other one.", "Opus 4.8"],
    ["The first one again.", undefined],
  ]);
});
