import { readdirSync, readFileSync } from "node:fs";
import { dirname, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it, vi } from "vitest";
import {
  extractConflictFoundSha,
  hasMinimumRole,
  isConflictError,
  isForbiddenError,
  isProtocolErrorShape,
  isReadOnlyRole,
  isUnauthenticatedError,
  YuntaRpcError,
  YuntaWebClient,
} from "./client";
import type { SubscriptionEvent } from "./generated";
import { PROTOCOL_VERSION } from "./generated";
import { buildWsUrl, YuntaWsStream } from "./ws";

describe("YuntaWebClient", () => {
  it("sends same-origin JSON-RPC 2.0 requests and decodes results", async () => {
    const fetchMock = vi.fn(async (_url: RequestInfo | URL, init?: RequestInit) => {
      expect(init?.credentials).toBe("same-origin");
      const body = JSON.parse(String(init?.body)) as { method: string; id: number };
      expect(body.method).toBe("daemon.status");
      return new Response(
        JSON.stringify({
          jsonrpc: "2.0",
          id: body.id,
          result: {
            version: "0.1.0",
            uptime_secs: 42,
            sandbox_backend: "seatbelt",
            live_runs: 1,
            waiting_runs: 0,
            socket_path: "/tmp/yunta.sock",
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    });

    const client = new YuntaWebClient({ fetchImpl: fetchMock as unknown as typeof fetch });
    const status = await client.call("daemon.status", {});
    expect(status.version).toBe("0.1.0");
    expect(status.live_runs).toBe(1);
  });

  it("emits auth error on HTTP 401 missing_web_session or missing_token", async () => {
    const fetchMock = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          jsonrpc: "2.0",
          id: null,
          error: {
            code: -32005,
            message: "missing web session",
            data: {
              code: "unauthenticated",
              rule: "missing_web_session",
              problem: "missing web session",
              data: null,
              fix: "run yunta open",
            },
          },
        }),
        { status: 401, headers: { "Content-Type": "application/json" } },
      );
    });

    const client = new YuntaWebClient({ fetchImpl: fetchMock as unknown as typeof fetch });
    const listener = vi.fn();
    client.onAuthError(listener);

    await expect(client.initialize()).rejects.toSatisfy((err: unknown) => {
      return isUnauthenticatedError(err);
    });
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("surfaces CAS conflict found SHA and RBAC forbidden errors over HTTP 200 JSON-RPC", async () => {
    const fetchConflict = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          error: {
            code: -32002,
            message: "stale revision",
            data: {
              code: "conflict",
              rule: "stale_revision",
              problem: "stale revision",
              data: { found: "abc1234567890" },
              fix: "reload and retry",
            },
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    });

    const conflictClient = new YuntaWebClient({
      fetchImpl: fetchConflict as unknown as typeof fetch,
    });
    let caught: unknown;
    try {
      await conflictClient.call("workflow.get", { name: "fragua" });
    } catch (e) {
      caught = e;
    }
    expect(isConflictError(caught)).toBe(true);
    expect(extractConflictFoundSha(caught)).toBe("abc1234567890");

    const fetchForbidden = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          error: {
            code: -32004,
            message: "forbidden",
            data: {
              code: "forbidden",
              rule: "role_denied",
              problem: "forbidden",
              data: null,
              fix: "requires approver role",
            },
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    });
    const forbiddenClient = new YuntaWebClient({
      fetchImpl: fetchForbidden as unknown as typeof fetch,
    });
    await expect(forbiddenClient.call("daemon.stop", {})).rejects.toSatisfy(isForbiddenError);
  });

  it("evaluates role hierarchy and read-only role mapping accurately", () => {
    expect(hasMinimumRole("viewer", "viewer")).toBe(true);
    expect(hasMinimumRole("viewer", "runner")).toBe(false);
    expect(hasMinimumRole("runner", "runner")).toBe(true);
    expect(hasMinimumRole("runner", "approver")).toBe(false);
    expect(hasMinimumRole("approver", "approver")).toBe(true);
    expect(hasMinimumRole("admin", "admin")).toBe(true);

    expect(isReadOnlyRole("viewer")).toBe(true);
    expect(isReadOnlyRole("worker")).toBe(true);
    expect(isReadOnlyRole("bridge_relay")).toBe(true);
    expect(isReadOnlyRole("deployer")).toBe(true);
    expect(isReadOnlyRole("runner")).toBe(false);
    expect(isReadOnlyRole("approver")).toBe(false);
    expect(isReadOnlyRole("admin")).toBe(false);
    expect(isReadOnlyRole(undefined)).toBe(false);
  });

  it("reads opened places via /internal/opened-places and records via decision.mark_opened RPC", async () => {
    const calls: Array<{ url: string; method: string; cache?: RequestCache; body?: string }> = [];
    const fetchMock = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
      expect(init?.credentials).toBe("same-origin");
      calls.push({
        url: String(url),
        method: init?.method ?? "GET",
        ...(init?.cache ? { cache: init.cache } : {}),
        ...(typeof init?.body === "string" ? { body: init.body } : {}),
      });
      if (String(url) === "/rpc") {
        const rpcBody = JSON.parse(String(init?.body)) as { id: number; method: string };
        expect(rpcBody.method).toBe("decision.mark_opened");
        return new Response(
          JSON.stringify({ jsonrpc: "2.0", id: rpcBody.id, result: { ok: true } }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ decision_id: "D-001", places: ["overview"] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    const client = new YuntaWebClient({ fetchImpl: fetchMock as unknown as typeof fetch });
    expect(await client.getOpenedPlaces("D-001")).toEqual(["overview"]);
    const ack = await client.call("decision.mark_opened", {
      run_id: "01JTEST000000000000000001",
      decision_id: "D-001",
      place: "step:auth",
    });
    expect(ack.ok).toBe(true);
    expect(calls[0]).toEqual({
      url: "/internal/opened-places?decision_id=D-001",
      method: "GET",
      cache: "no-store",
    });
    expect(calls[1]?.url).toBe("/rpc");
    expect(calls[1]?.method).toBe("POST");

    const failingClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () =>
          new Response(
            JSON.stringify({
              code: "unavailable",
              rule: "store_locked",
              problem: "Opened places could not be read.",
              fix: "Retry shortly.",
              retry_after_ms: 250,
            }),
            { status: 503, headers: { "Content-Type": "application/json" } },
          ),
      ) as unknown as typeof fetch,
    });
    await expect(failingClient.getOpenedPlaces("D-001")).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "unavailable" &&
        err.rule === "store_locked" &&
        err.problem === "Opened places could not be read." &&
        err.fix === "Retry shortly." &&
        err.retryAfterMs === 250 &&
        err.httpStatus === 503
      );
    });

    const unauthClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () =>
          new Response(
            JSON.stringify({
              code: "unauthenticated",
              rule: "missing_web_session",
              problem: "Web session is missing.",
              fix: "Run `yunta open`.",
            }),
            { status: 401, headers: { "Content-Type": "application/json" } },
          ),
      ) as unknown as typeof fetch,
    });
    const authListener = vi.fn();
    unauthClient.onAuthError(authListener);
    await expect(unauthClient.getOpenedPlaces("D-001")).rejects.toSatisfy(isUnauthenticatedError);
    expect(authListener).toHaveBeenCalledTimes(1);

    const malformedClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () =>
          new Response(JSON.stringify({ decision_id: "D-001" }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
      ) as unknown as typeof fetch,
    });
    await expect(malformedClient.getOpenedPlaces("D-001")).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError && err.code === "internal" && err.rule === "invalid_response"
      );
    });
  });

  it("distinguishes a null result from missing, malformed or mismatched replies", async () => {
    const call = (reply: unknown) =>
      new YuntaWebClient({ fetchImpl: async () => Response.json(reply) }).call("daemon.status", {});
    const frame = { jsonrpc: "2.0", id: 1 };
    await expect(call({ ...frame, result: null })).resolves.toBeNull();
    for (const reply of [
      frame,
      { ...frame, error: null },
      { ...frame, error: {} },
      { ...frame, error: { code: -32602, message: 123 } },
      { ...frame, error: { code: -32602, message: "Bad input." }, result: null },
      { ...frame, result: true, id: 2 },
      { ...frame, result: true, jsonrpc: "1.0" },
    ]) {
      await expect(call(reply)).rejects.toMatchObject({ rule: "invalid_rpc_response" });
    }
  });

  it("does not present unexpected proxy JSON as a daemon error", async () => {
    const client = new YuntaWebClient({
      fetchImpl: async () =>
        Response.json({ message: "private upstream diagnostic" }, { status: 502 }),
    });
    await expect(client.call("daemon.status", {})).rejects.toMatchObject({
      rule: "http_status",
      problem: "Daemon returned HTTP 502.",
    });
  });

  it("explains a version refusal from a daemon that only sends a fix", async () => {
    const client = new YuntaWebClient({
      fetchImpl: async () =>
        Response.json({
          jsonrpc: "2.0",
          id: 1,
          error: {
            code: -32006,
            message: "client protocol does not match server protocol",
            data: { code: "incompatible", rule: "protocol_version", fix: "different protocol" },
          },
        }),
    });
    await expect(client.initialize()).rejects.toMatchObject({
      code: "incompatible",
      rule: "protocol_version",
      fix: expect.stringContaining("reload"),
    });
  });

  it("validates protocol errors and normalizes HTTP and network failures", async () => {
    expect(isProtocolErrorShape({ code: "unknown", problem: "Bad input." })).toBe(false);
    expect(
      isProtocolErrorShape({ code: "invalid", problem: "Bad input.", retry_after_ms: 0.5 }),
    ).toBe(false);
    expect(isProtocolErrorShape({ code: "invalid", problem: "Bad input." })).toBe(true);
    expect(
      isProtocolErrorShape({
        code: "internal",
        rule: "internal",
        problem: "An internal daemon error occurred.",
        fix: "Check logs.",
        fault_id: "flt_1234",
        retry_after_ms: 1000,
      }),
    ).toBe(true);
    expect(isProtocolErrorShape({ code: "invalid", fix: "Missing problem field." })).toBe(false);
    expect(isProtocolErrorShape({ code: "invalid", problem: "ok", fix: 42 })).toBe(false);
    expect(isProtocolErrorShape({ code: "invalid", problem: "ok", fault_id: 99 })).toBe(false);
    expect(isProtocolErrorShape({ code: "invalid", problem: "ok", retry_after_ms: "100" })).toBe(
      false,
    );
    expect(isProtocolErrorShape({ code: "invalid", problem: "ok", retry_after_ms: -1 })).toBe(
      false,
    );

    const client = new YuntaWebClient({
      fetchImpl: async () =>
        Response.json(
          {
            code: "internal",
            rule: "internal",
            problem: "An internal daemon error occurred.",
            fix: "Retry with fault ID.",
            fault_id: "flt_abc",
            retry_after_ms: 500,
            data: { trace: false },
          },
          { status: 500 },
        ),
    });
    const direct: unknown = await client.call("daemon.status", {}).catch((error: unknown) => error);
    if (!(direct instanceof YuntaRpcError)) throw new Error("Expected a structured daemon error");
    expect(direct.message).toBe("An internal daemon error occurred.");
    expect(direct.problem).toBe("An internal daemon error occurred.");
    expect(direct.fix).toBe("Retry with fault ID.");
    expect(direct.faultId).toBe("flt_abc");
    expect(direct.retryAfterMs).toBe(500);
    expect(direct.rule).toBe("internal");
    expect(direct.data).toEqual({ trace: false });
    expect(direct.httpStatus).toBe(500);

    const emptyProblemErr = new YuntaRpcError({
      code: "refused",
      rule: "policy_denied",
      problem: "",
      fix: "Ask an admin.",
    });
    expect(emptyProblemErr.message).toBe("Ask an admin.");

    const networkClient = new YuntaWebClient({
      fetchImpl: vi.fn(async () => {
        throw new TypeError("fetch failed");
      }) as unknown as typeof fetch,
    });
    await expect(networkClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "unavailable" &&
        err.rule === "network_unreachable" &&
        err.problem === "Cannot reach the Yunta daemon." &&
        Boolean(err.fix)
      );
    });

    const forbiddenClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () => new Response("Forbidden", { status: 403 }),
      ) as unknown as typeof fetch,
    });
    await expect(forbiddenClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "forbidden" &&
        err.rule === "http_status" &&
        err.httpStatus === 403 &&
        err.problem.length > 0 &&
        Boolean(err.fix)
      );
    });

    const badGatewayClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () => new Response("<html>Bad Gateway</html>", { status: 502 }),
      ) as unknown as typeof fetch,
    });
    await expect(badGatewayClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "unavailable" &&
        err.rule === "http_status" &&
        err.httpStatus === 502 &&
        err.problem === "Daemon returned HTTP 502." &&
        Boolean(err.fix)
      );
    });

    const truncatedPayloadClient = new YuntaWebClient({
      fetchImpl: vi.fn(
        async () => new Response('{"jsonrpc":"2.0","id":1', { status: 200 }),
      ) as unknown as typeof fetch,
    });
    await expect(truncatedPayloadClient.call("daemon.status", {})).rejects.toSatisfy(
      (err: unknown) => {
        return (
          err instanceof YuntaRpcError &&
          err.code === "unavailable" &&
          err.rule === "http_body" &&
          err.httpStatus === 200 &&
          err.problem === "Daemon response could not be read." &&
          Boolean(err.fix)
        );
      },
    );

    const bodyReadFailClient = new YuntaWebClient({
      fetchImpl: vi.fn(async () => ({
        ok: true,
        status: 200,
        text: async () => {
          throw new TypeError("stream aborted");
        },
      })) as unknown as typeof fetch,
    });
    await expect(bodyReadFailClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "unavailable" &&
        err.rule === "http_body" &&
        err.httpStatus === 200
      );
    });

    for (const status of [408, 504] as const) {
      const timeoutClient = new YuntaWebClient({
        fetchImpl: vi.fn(
          async () => new Response("<html>Timeout</html>", { status }),
        ) as unknown as typeof fetch,
      });
      await expect(timeoutClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
        return (
          err instanceof YuntaRpcError &&
          err.code === "unavailable" &&
          err.rule === "request_timeout" &&
          err.httpStatus === status &&
          err.problem === "The request timed out before the daemon responded." &&
          Boolean(err.fix)
        );
      });
    }

    const nonObjectRpcClient = new YuntaWebClient({
      fetchImpl: vi.fn(async () => new Response("[]", { status: 200 })) as unknown as typeof fetch,
    });
    await expect(nonObjectRpcClient.call("daemon.status", {})).rejects.toSatisfy((err: unknown) => {
      return (
        err instanceof YuntaRpcError &&
        err.code === "internal" &&
        err.rule === "invalid_rpc_response" &&
        err.httpStatus === 200 &&
        err.problem === "Daemon returned an invalid JSON-RPC payload." &&
        Boolean(err.fix)
      );
    });
  });
});

class FakeWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;

  readyState = FakeWebSocket.CONNECTING;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;

  send(payload: string): void {
    this.sent.push(payload);
  }

  close(code = 1000): void {
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code });
  }

  open(): void {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.();
  }

  receive(obj: unknown): void {
    this.onmessage?.({ data: JSON.stringify(obj) });
  }
}

describe("YuntaWsStream", () => {
  it("never reports a connection after an incomplete initialize reply", () => {
    const socket = new FakeWebSocket();
    const failed = vi.fn();
    const stream = new YuntaWsStream(
      { onEvent: vi.fn(), onInitializeError: failed },
      { urlFactory: () => "ws://localhost/ws", wsFactory: () => socket as unknown as WebSocket },
    );
    stream.start();
    socket.open();
    const request = JSON.parse(socket.sent[0] ?? "{}") as { id: number };
    socket.receive({ jsonrpc: "2.0", id: request.id });
    expect(stream.getState()).not.toBe("connected");
    expect(failed).toHaveBeenCalledWith(expect.objectContaining({ rule: "invalid_rpc_response" }));
    stream.stop();
  });

  it("builds ws/wss URLs matching page protocol", () => {
    expect(buildWsUrl({ protocol: "http:", host: "127.0.0.1:8787" })).toBe(
      "ws://127.0.0.1:8787/ws",
    );
    expect(buildWsUrl({ protocol: "https:", host: "yunta.example.com" })).toBe(
      "wss://yunta.example.com/ws",
    );
  });

  it("handshakes initialize, subscribes active topics, detects revision gaps, and replays since_revision on reconnect", () => {
    vi.useFakeTimers();
    const sockets: FakeWebSocket[] = [];
    const received: Array<{ event: SubscriptionEvent; gap: boolean }> = [];
    const reconnected = vi.fn();

    // Ensure WebSocket constants exist in Node test env.
    if (typeof globalThis.WebSocket === "undefined") {
      (globalThis as unknown as { WebSocket: typeof FakeWebSocket }).WebSocket = FakeWebSocket;
    }

    const stream = new YuntaWsStream(
      {
        onEvent: (event, gap) => received.push({ event, gap }),
        onReconnected: reconnected,
      },
      {
        urlFactory: () => "ws://127.0.0.1:8787/ws",
        wsFactory: () => {
          const sock = new FakeWebSocket();
          sockets.push(sock);
          return sock as unknown as WebSocket;
        },
      },
    );

    const unsubRuns = stream.subscribeTopic("runs");
    const unsubRun = stream.subscribeTopic("run:01JTEST000000000000000001");
    stream.start();

    const first = sockets[0];
    expect(first).toBeDefined();
    first?.open();
    expect(first?.sent.length).toBe(1);
    const initFrame = JSON.parse(first?.sent[0] ?? "{}") as { id: number; method: string };
    expect(initFrame.method).toBe("initialize");

    // Acknowledge initialize -> should send subscribe for both active topics.
    first?.receive({
      jsonrpc: "2.0",
      id: initFrame.id,
      result: { protocol_version: PROTOCOL_VERSION },
    });
    expect(first?.sent.length).toBe(3);

    // Emit rev 1 then rev 3 (gap!).
    first?.receive({
      jsonrpc: "2.0",
      method: "subscription.event",
      params: {
        kind: "run_changed",
        topic: "run:01JTEST000000000000000001",
        change: { run_id: "01JTEST000000000000000001", revision: 1, snapshot: {} },
      },
    });
    first?.receive({
      jsonrpc: "2.0",
      method: "subscription.event",
      params: {
        kind: "run_changed",
        topic: "run:01JTEST000000000000000001",
        change: { run_id: "01JTEST000000000000000001", revision: 3, snapshot: {} },
      },
    });
    expect(received[0]?.gap).toBe(false);
    expect(received[1]?.gap).toBe(true);

    // Drop socket -> triggers jittered reconnect and replays since_revision: 3.
    first?.close(1006);
    vi.advanceTimersByTime(1_000);
    const second = sockets[1];
    expect(second).toBeDefined();
    second?.open();
    const init2 = JSON.parse(second?.sent[0] ?? "{}") as { id: number };
    second?.receive({
      jsonrpc: "2.0",
      id: init2.id,
      result: { protocol_version: PROTOCOL_VERSION },
    });
    expect(reconnected).toHaveBeenCalledTimes(1);

    const subFrames = second?.sent
      .slice(1)
      .map((s) => JSON.parse(s) as { params: { topic: string; since_revision?: number } });
    const runSub = subFrames?.find((f) => f.params.topic === "run:01JTEST000000000000000001");
    expect(runSub?.params.since_revision).toBe(3);

    unsubRuns();
    unsubRun();
    stream.stop();
    vi.useRealTimers();
  });

  it("stops reconnecting on unauthenticated initialize failure", () => {
    const sockets: FakeWebSocket[] = [];
    const states: string[] = [];
    if (typeof globalThis.WebSocket === "undefined") {
      (globalThis as unknown as { WebSocket: typeof FakeWebSocket }).WebSocket = FakeWebSocket;
    }

    const stream = new YuntaWsStream(
      {
        onEvent: () => {},
        onStateChange: (s) => states.push(s),
      },
      {
        urlFactory: () => "ws://127.0.0.1:8787/ws",
        wsFactory: () => {
          const sock = new FakeWebSocket();
          sockets.push(sock);
          return sock as unknown as WebSocket;
        },
      },
    );

    stream.start();
    const sock = sockets[0];
    sock?.open();
    const init = JSON.parse(sock?.sent[0] ?? "{}") as { id: number };
    sock?.receive({
      jsonrpc: "2.0",
      id: init.id,
      error: {
        code: -32005,
        message: "unauth",
        data: { code: "unauthenticated", problem: "Session missing or expired." },
      },
    });
    expect(stream.getState()).toBe("unauthenticated");
    expect(states).toContain("unauthenticated");
  });

  it("surfaces non-401 initialize errors via onInitializeError and stops reconnecting on incompatible/forbidden", () => {
    const sockets: FakeWebSocket[] = [];
    const initErrors: YuntaRpcError[] = [];
    if (typeof globalThis.WebSocket === "undefined") {
      (globalThis as unknown as { WebSocket: typeof FakeWebSocket }).WebSocket = FakeWebSocket;
    }

    const stream = new YuntaWsStream(
      {
        onEvent: () => {},
        onInitializeError: (err) => initErrors.push(err),
      },
      {
        urlFactory: () => "ws://127.0.0.1:8787/ws",
        wsFactory: () => {
          const sock = new FakeWebSocket();
          sockets.push(sock);
          return sock as unknown as WebSocket;
        },
      },
    );

    stream.start();
    const sock = sockets[0];
    sock?.open();
    const init = JSON.parse(sock?.sent[0] ?? "{}") as { id: number };
    sock?.receive({
      jsonrpc: "2.0",
      id: init.id,
      error: {
        code: -32006,
        message: "Protocol version mismatch.",
        data: {
          code: "incompatible",
          rule: "protocol_version_mismatch",
          problem: "Client protocol version is incompatible with this daemon.",
          fix: "Reload the page.",
        },
      },
    });

    expect(initErrors).toHaveLength(1);
    expect(initErrors[0]?.code).toBe("incompatible");
    expect(initErrors[0]?.problem).toBe(
      "Client protocol version is incompatible with this daemon.",
    );
    expect(initErrors[0]?.fix).toBe("Reload the page.");
    expect(stream.getState()).toBe("disconnected");
  });
});

function walkSourceFiles(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = resolve(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkSourceFiles(full));
    } else if (
      (entry.name.endsWith(".ts") || entry.name.endsWith(".tsx")) &&
      !entry.name.includes(".test.")
    ) {
      out.push(full);
    }
  }
  return out;
}

describe("Web protocol-only routing boundary", () => {
  it("routes all network fetch and WebSocket traffic strictly through src/protocol/client.ts and src/protocol/ws.ts", () => {
    const here = dirname(fileURLToPath(import.meta.url));
    const srcRoot = resolve(here, "..");
    const files = walkSourceFiles(srcRoot);
    expect(files.length).toBeGreaterThan(10);

    const directFetchCallers: string[] = [];
    const directWsCallers: string[] = [];
    const bypassTransportCallers: string[] = [];

    for (const file of files) {
      const rel = relative(srcRoot, file).replaceAll("\\", "/");
      const content = readFileSync(file, "utf8");
      if (/\bfetch\s*\(/.test(content) && rel !== "protocol/client.ts") {
        directFetchCallers.push(rel);
      }
      if (/\bnew\s+WebSocket\s*\(/.test(content) && rel !== "protocol/ws.ts") {
        directWsCallers.push(rel);
      }
      if (/\b(?:XMLHttpRequest|EventSource|sendBeacon)\b/.test(content)) {
        bypassTransportCallers.push(rel);
      }
    }

    expect(directFetchCallers).toEqual([]);
    expect(directWsCallers).toEqual([]);
    expect(bypassTransportCallers).toEqual([]);
  });
});
