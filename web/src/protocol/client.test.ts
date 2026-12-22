import { readdirSync, readFileSync } from "node:fs";
import { dirname, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it, vi } from "vitest";
import {
  extractConflictFoundSha,
  hasMinimumRole,
  isConflictError,
  isForbiddenError,
  isReadOnlyRole,
  isUnauthenticatedError,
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
      place: "task:auth",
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
      fetchImpl: vi.fn(async () => new Response("err", { status: 500 })) as unknown as typeof fetch,
    });
    expect(await failingClient.getOpenedPlaces("D-001")).toEqual([]);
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
      error: { code: -32005, message: "unauth", data: { code: "unauthenticated" } },
    });
    expect(stream.getState()).toBe("unauthenticated");
    expect(states).toContain("unauthenticated");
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
