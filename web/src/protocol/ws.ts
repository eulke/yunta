import { version as clientVersion } from "../../package.json";
import { normalizeProtocolError, type YuntaRpcError } from "./client";
import {
  PROTOCOL_VERSION,
  type ProtocolErrorCode,
  SUBSCRIPTION_EVENT_METHOD,
  type SubscriptionEvent,
} from "./generated";

export type WsConnectionState =
  "connecting" | "connected" | "reconnecting" | "disconnected" | "unauthenticated";

export interface WsStreamHandlers {
  onEvent: (event: SubscriptionEvent, revisionGap: boolean) => void;
  onStateChange?: (state: WsConnectionState) => void;
  onReconnected?: () => void;
  onAuthProbeNeeded?: () => void;
  onInitializeError?: (error: YuntaRpcError) => void;
}

interface WsEnvelope {
  jsonrpc?: string;
  id?: number | string | null;
  method?: string;
  params?: unknown;
  result?: unknown;
  error?: {
    code?: number;
    message?: string;
    data?: unknown;
  };
}

function wsRpcFallbackCode(code: number | undefined): ProtocolErrorCode {
  switch (code) {
    case -32005:
      return "unauthenticated";
    case -32004:
      return "forbidden";
    case -32002:
      return "conflict";
    case -32001:
      return "not_found";
    case -32003:
      return "refused";
    case -32006:
      return "incompatible";
    case -32007:
      return "unavailable";
    case -32602:
      return "invalid";
    default:
      return "internal";
  }
}

const INITIAL_BACKOFF_MS = 500;
const MAX_BACKOFF_MS = 15_000;

export function buildWsUrl(
  locationLike: { protocol: string; host: string } = window.location,
): string {
  const scheme = locationLike.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${locationLike.host}/ws`;
}

export class YuntaWsStream {
  private ws: WebSocket | null = null;
  private state: WsConnectionState = "disconnected";
  private readonly topicRefs = new Map<string, number>();
  private readonly observedRunRevisions = new Map<string, number>();
  private readonly handlers: WsStreamHandlers;
  private readonly urlFactory: () => string;
  private readonly wsFactory: (url: string) => WebSocket;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private backoffMs = INITIAL_BACKOFF_MS;
  private nextId = 1;
  private stopped = false;
  private hasConnectedOnce = false;
  private initRequestId: number | null = null;
  private consecutiveFailedOpens = 0;

  constructor(
    handlers: WsStreamHandlers,
    options?: {
      urlFactory?: () => string;
      wsFactory?: (url: string) => WebSocket;
    },
  ) {
    this.handlers = handlers;
    this.urlFactory = options?.urlFactory ?? (() => buildWsUrl());
    this.wsFactory = options?.wsFactory ?? ((url) => new WebSocket(url));
  }

  getState(): WsConnectionState {
    return this.state;
  }

  private recordRunRevision(runId: string, revision: number): void {
    const prev = this.observedRunRevisions.get(runId) ?? 0;
    if (revision > prev) {
      this.observedRunRevisions.set(runId, revision);
    }
  }

  start(): void {
    this.stopped = false;
    if (
      this.ws &&
      (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING)
    ) {
      return;
    }
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.ws) {
      const socket = this.ws;
      this.ws = null;
      socket.onopen = null;
      socket.onmessage = null;
      socket.onerror = null;
      socket.onclose = null;
      if (socket.readyState === WebSocket.OPEN || socket.readyState === WebSocket.CONNECTING) {
        socket.close(1000, "client shutdown");
      }
    }
    this.setState("disconnected");
  }

  subscribeTopic(topic: string, sinceRevision?: number): () => void {
    if (sinceRevision !== undefined && topic.startsWith("run:") && !topic.endsWith("/voice")) {
      this.recordRunRevision(topic.slice(4), sinceRevision);
    }
    const prev = this.topicRefs.get(topic) ?? 0;
    this.topicRefs.set(topic, prev + 1);
    if (prev === 0 && this.state === "connected") {
      this.sendSubscribe(topic);
    }

    let released = false;
    return () => {
      if (released) {
        return;
      }
      released = true;
      const cur = this.topicRefs.get(topic) ?? 0;
      if (cur <= 1) {
        this.topicRefs.delete(topic);
        if (this.state === "connected") {
          this.sendRpc("unsubscribe", { topic });
        }
      } else {
        this.topicRefs.set(topic, cur - 1);
      }
    };
  }

  private setState(next: WsConnectionState): void {
    if (this.state === next) {
      return;
    }
    this.state = next;
    this.handlers.onStateChange?.(next);
  }

  private connect(): void {
    if (this.stopped) {
      return;
    }
    this.setState(this.hasConnectedOnce ? "reconnecting" : "connecting");
    let socket: WebSocket;
    try {
      socket = this.wsFactory(this.urlFactory());
    } catch {
      this.scheduleReconnect();
      return;
    }
    this.ws = socket;

    socket.onopen = () => {
      if (this.ws !== socket || this.stopped) {
        return;
      }
      this.consecutiveFailedOpens = 0;
      const reqId = this.sendRpc("initialize", {
        protocol_version: PROTOCOL_VERSION,
        client_name: "yunta-web",
        client_version: clientVersion,
        surface: "web",
      });
      this.initRequestId = reqId;
    };

    socket.onmessage = (msg) => {
      if (this.ws !== socket || this.stopped) {
        return;
      }
      if (typeof msg.data !== "string") {
        return;
      }
      let frame: WsEnvelope;
      try {
        frame = JSON.parse(msg.data) as WsEnvelope;
      } catch {
        return;
      }

      if (frame.id !== undefined && frame.id === this.initRequestId) {
        this.initRequestId = null;
        if (frame.error) {
          const rpcError = normalizeProtocolError(
            frame.error,
            wsRpcFallbackCode(frame.error.code),
            frame.error.message || "Realtime connection initialization failed.",
          );
          if (rpcError.code === "unauthenticated" || frame.error.code === -32005) {
            this.stopped = true;
            this.setState("unauthenticated");
            socket.close(1008, "unauthenticated");
            return;
          }
          this.handlers.onInitializeError?.(rpcError);
          if (
            rpcError.code === "incompatible" ||
            rpcError.code === "forbidden" ||
            rpcError.code === "invalid"
          ) {
            this.stopped = true;
            this.setState("disconnected");
          }
          socket.close(1011, "initialize failed");
          return;
        }
        const wasReconnect = this.hasConnectedOnce;
        this.hasConnectedOnce = true;
        this.backoffMs = INITIAL_BACKOFF_MS;
        this.setState("connected");
        for (const topic of this.topicRefs.keys()) {
          this.sendSubscribe(topic);
        }
        if (wasReconnect) {
          this.handlers.onReconnected?.();
        }
        return;
      }

      if (
        frame.method === SUBSCRIPTION_EVENT_METHOD &&
        frame.params &&
        typeof frame.params === "object"
      ) {
        const event = frame.params as SubscriptionEvent;
        let revisionGap = false;
        if (event.kind === "run_changed") {
          const prev = this.observedRunRevisions.get(event.change.run_id);
          if (prev !== undefined && event.change.revision > prev + 1) {
            revisionGap = true;
          }
          this.recordRunRevision(event.change.run_id, event.change.revision);
        }
        this.handlers.onEvent(event, revisionGap);
      }
    };

    socket.onerror = () => {
      // Closing triggers reconnect backoff cleanly.
    };

    socket.onclose = (ev) => {
      if (this.ws !== socket) {
        return;
      }
      const openedBeforeClose = this.state === "connected" || this.initRequestId !== null;
      this.ws = null;
      this.initRequestId = null;
      if (ev.code === 1008 || ev.code === 4401) {
        this.stopped = true;
        this.setState("unauthenticated");
        return;
      }
      if (this.stopped) {
        this.setState("disconnected");
        return;
      }
      if (!openedBeforeClose) {
        this.consecutiveFailedOpens += 1;
        if (this.consecutiveFailedOpens >= 2) {
          this.consecutiveFailedOpens = 0;
          this.handlers.onAuthProbeNeeded?.();
        }
      }
      this.scheduleReconnect();
    };
  }

  private scheduleReconnect(): void {
    if (this.stopped || this.reconnectTimer !== null) {
      return;
    }
    this.setState("reconnecting");
    const jitter = 0.75 + Math.random() * 0.5;
    const delay = Math.min(MAX_BACKOFF_MS, Math.round(this.backoffMs * jitter));
    this.backoffMs = Math.min(MAX_BACKOFF_MS, this.backoffMs * 2);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this.connect();
    }, delay);
  }

  private sendSubscribe(topic: string): void {
    const params: { topic: string; since_revision?: number } = { topic };
    if (topic.startsWith("run:") && !topic.endsWith("/voice")) {
      const rev = this.observedRunRevisions.get(topic.slice(4));
      if (rev !== undefined && rev > 0) {
        params.since_revision = rev;
      }
    }
    this.sendRpc("subscribe", params);
  }

  private sendRpc(method: string, params: Record<string, unknown>): number | null {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      return null;
    }
    const id = this.nextId++;
    this.ws.send(
      JSON.stringify({
        jsonrpc: "2.0",
        id,
        method,
        params,
      }),
    );
    return id;
  }
}
