import { version as clientVersion } from "../../package.json";
import {
  type InitializeResult,
  type MethodName,
  type MethodParams,
  type MethodResult,
  PROTOCOL_VERSION,
  type ProtocolError,
  type ProtocolErrorCode,
  type Role,
} from "./generated";

const ROLE_ORDER: Record<Role, number> = {
  viewer: 0,
  runner: 1,
  approver: 2,
  admin: 3,
  worker: 0,
  bridge_relay: 0,
  deployer: 0,
};

export interface JsonRpcErrorObject {
  code: number;
  message: string;
  data?: unknown;
}

interface JsonRpcResponse {
  jsonrpc?: string;
  id?: number | string | null;
  result?: unknown;
  error?: JsonRpcErrorObject;
}

export class YuntaRpcError extends Error {
  readonly code: ProtocolErrorCode;
  readonly rule: string | undefined;
  readonly data: unknown;
  readonly fix: string;
  readonly httpStatus: number | undefined;

  constructor(error: ProtocolError, httpStatus?: number) {
    super(error.fix || error.rule || error.code);
    this.name = "YuntaRpcError";
    this.code = error.code;
    this.rule = error.rule ?? undefined;
    this.data = error.data;
    this.fix = error.fix;
    this.httpStatus = httpStatus;
  }
}

export function isProtocolErrorShape(value: unknown): value is ProtocolError {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const obj = value as Record<string, unknown>;
  return typeof obj.code === "string" && typeof obj.fix === "string";
}

export function normalizeProtocolError(
  raw: unknown,
  fallbackCode: ProtocolErrorCode,
  fallbackFix: string,
  httpStatus?: number,
): YuntaRpcError {
  if (raw instanceof YuntaRpcError) {
    return raw;
  }
  if (isProtocolErrorShape(raw)) {
    return new YuntaRpcError(raw, httpStatus);
  }
  if (typeof raw === "object" && raw !== null) {
    const obj = raw as Record<string, unknown>;
    if (isProtocolErrorShape(obj.data)) {
      return new YuntaRpcError(obj.data, httpStatus);
    }
    if (typeof obj.error === "string") {
      return new YuntaRpcError(
        {
          code: fallbackCode,
          fix: obj.error,
        },
        httpStatus,
      );
    }
    if (typeof obj.message === "string") {
      return new YuntaRpcError(
        {
          code: fallbackCode,
          fix: obj.message,
        },
        httpStatus,
      );
    }
  }
  return new YuntaRpcError(
    {
      code: fallbackCode,
      fix: fallbackFix,
    },
    httpStatus,
  );
}

export function isUnauthenticatedError(error: unknown): boolean {
  if (error instanceof YuntaRpcError) {
    return error.code === "unauthenticated" || error.httpStatus === 401;
  }
  return false;
}

export function isForbiddenError(error: unknown): boolean {
  if (error instanceof YuntaRpcError) {
    return error.code === "forbidden" || error.httpStatus === 403;
  }
  return false;
}

export function isConflictError(error: unknown): boolean {
  return error instanceof YuntaRpcError && error.code === "conflict";
}

export function isFeatureDisabledError(error: unknown): boolean {
  return (
    error instanceof YuntaRpcError && error.code === "refused" && error.rule === "feature_disabled"
  );
}

export function extractConflictFoundSha(error: unknown): string | null {
  const rev = extractConflictRevision(error);
  return rev?.kind === "revision" ? rev.sha256 : null;
}

/**
 * Extracts the compare-and-swap revision state from a conflict error:
 * - `{ kind: "revision", sha256 }` when the server reports an existing revision (`found: "<sha>"`),
 * - `{ kind: "absent" }` when the server explicitly reports deletion (`found: null`),
 * - `null` when the conflict carries no `found` field (e.g., `workflow_draft_busy` contention).
 */
export function extractConflictRevision(
  error: unknown,
): { kind: "revision"; sha256: string } | { kind: "absent" } | null {
  if (!(error instanceof YuntaRpcError) || error.code !== "conflict") {
    return null;
  }
  if (typeof error.data === "object" && error.data !== null && "found" in error.data) {
    const found = (error.data as Record<string, unknown>).found;
    if (typeof found === "string" && found.length > 0) {
      return { kind: "revision", sha256: found };
    }
    if (found === null) {
      return { kind: "absent" };
    }
  }
  return null;
}

/** A place a request can be for, as the parameter that names it. */
export type Place = { readonly workspace: string } | { readonly project: string };

/** The places a refusal offers when a request does not say which one it is for. */
export function offeredPlaces(error: unknown): Place[] {
  const data: unknown = error instanceof YuntaRpcError ? error.data : null;
  if (typeof data !== "object" || data === null) return [];
  const { workspaces, projects } = data as Record<string, unknown>;
  return [
    ...idsOf(workspaces).map((workspace) => ({ workspace })),
    ...idsOf(projects).map((project) => ({ project })),
  ];
}

function idsOf(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((id) => typeof id === "string") : [];
}

export function hasMinimumRole(
  role: Role | undefined,
  minRole: "viewer" | "runner" | "approver" | "admin",
): boolean {
  if (!role) {
    return false;
  }
  return (ROLE_ORDER[role] ?? 0) >= ROLE_ORDER[minRole];
}

/** Returns true for roles that cannot trigger mutating workspace actions in Web UI. */
export function isReadOnlyRole(role: Role | undefined): boolean {
  return Boolean(role) && !hasMinimumRole(role, "runner");
}

export type AuthListener = (error: YuntaRpcError) => void;

export class YuntaWebClient {
  private nextId = 1;
  private readonly authListeners = new Set<AuthListener>();
  private readonly rpcUrl: string;
  private readonly fetchImpl: typeof fetch;

  constructor(options?: { rpcUrl?: string; fetchImpl?: typeof fetch }) {
    this.rpcUrl = options?.rpcUrl ?? "/rpc";
    this.fetchImpl = options?.fetchImpl ?? ((input, init) => globalThis.fetch(input, init));
  }

  onAuthError(listener: AuthListener): () => void {
    this.authListeners.add(listener);
    return () => {
      this.authListeners.delete(listener);
    };
  }

  private emitAuthError(err: YuntaRpcError): void {
    for (const listener of this.authListeners) {
      listener(err);
    }
  }

  async initialize(): Promise<InitializeResult> {
    return this.call("initialize", {
      protocol_version: PROTOCOL_VERSION,
      client_name: "yunta-web",
      client_version: clientVersion,
      surface: "web",
    });
  }

  async call<M extends MethodName>(
    method: M,
    params: MethodParams<M>,
    options?: { signal?: AbortSignal },
  ): Promise<MethodResult<M>> {
    const id = this.nextId++;
    let response: Response;
    try {
      const fetchInit: RequestInit = {
        method: "POST",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/json",
          Accept: "application/json",
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id,
          method,
          params,
        }),
      };
      if (options?.signal) {
        fetchInit.signal = options.signal;
      }
      response = await this.fetchImpl(this.rpcUrl, fetchInit);
    } catch (err) {
      if (err instanceof DOMException && err.name === "AbortError") {
        throw err;
      }
      throw new YuntaRpcError({
        code: "unavailable",
        rule: "network_unreachable",
        fix: "Cannot reach the Yunta daemon. Check that the daemon is running and retry.",
      });
    }

    let parsed: unknown = null;
    try {
      parsed = await response.json();
    } catch {
      parsed = null;
    }

    if (response.status === 401) {
      const payload =
        typeof parsed === "object" && parsed !== null && "error" in parsed
          ? (parsed as JsonRpcResponse).error
          : parsed;
      const err = normalizeProtocolError(
        payload,
        "unauthenticated",
        "Your web session expired. Run `yunta open` or open a fresh GateLink.",
        401,
      );
      this.emitAuthError(err);
      throw err;
    }

    if (response.status === 403) {
      throw normalizeProtocolError(
        parsed,
        "forbidden",
        "Request refused by origin or permission policy.",
        403,
      );
    }

    if (!response.ok) {
      throw normalizeProtocolError(
        parsed,
        "unavailable",
        `Daemon returned HTTP ${response.status}.`,
        response.status,
      );
    }

    const rpc = parsed as JsonRpcResponse | null;
    if (!rpc || typeof rpc !== "object") {
      throw new YuntaRpcError(
        {
          code: "internal",
          rule: "invalid_rpc_response",
          fix: "Daemon returned an invalid JSON-RPC payload.",
        },
        response.status,
      );
    }

    if (rpc.error) {
      const fallbackCode: ProtocolErrorCode =
        rpc.error.code === -32005
          ? "unauthenticated"
          : rpc.error.code === -32004
            ? "forbidden"
            : rpc.error.code === -32002
              ? "conflict"
              : rpc.error.code === -32001
                ? "not_found"
                : rpc.error.code === -32003
                  ? "refused"
                  : rpc.error.code === -32006
                    ? "incompatible"
                    : rpc.error.code === -32007
                      ? "unavailable"
                      : rpc.error.code === -32602
                        ? "invalid"
                        : "internal";
      const err = normalizeProtocolError(
        rpc.error,
        fallbackCode,
        rpc.error.message,
        response.status,
      );
      if (err.code === "unauthenticated") {
        this.emitAuthError(err);
      }
      throw err;
    }

    return rpc.result as MethodResult<M>;
  }

  async getOpenedPlaces(decisionId: string, options?: { signal?: AbortSignal }): Promise<string[]> {
    if (!decisionId) {
      return [];
    }
    try {
      const fetchInit: RequestInit = {
        method: "GET",
        credentials: "same-origin",
        cache: "no-store",
        headers: {
          Accept: "application/json",
        },
      };
      if (options?.signal) {
        fetchInit.signal = options.signal;
      }
      const url = `/internal/opened-places?decision_id=${encodeURIComponent(decisionId)}`;
      const response = await this.fetchImpl(url, fetchInit);
      if (!response.ok) {
        return [];
      }
      const parsed = (await response.json()) as { places?: unknown };
      if (!Array.isArray(parsed.places)) {
        return [];
      }
      return parsed.places.filter((p): p is string => typeof p === "string");
    } catch {
      return [];
    }
  }
}

export const yuntaClient = new YuntaWebClient();
