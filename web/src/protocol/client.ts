import { version as clientVersion } from "../../package.json";
import {
  type InitializeResult,
  type MethodName,
  type MethodParams,
  type MethodResult,
  PROTOCOL_ERROR_CODES,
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

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isProtocolErrorCode(value: unknown): value is ProtocolErrorCode {
  return PROTOCOL_ERROR_CODES.some((code) => code === value);
}

export class YuntaRpcError extends Error {
  readonly code: ProtocolErrorCode;
  readonly rule: string | undefined;
  readonly problem: string;
  readonly fix: string | undefined;
  readonly faultId: string | undefined;
  readonly retryAfterMs: number | undefined;
  readonly data: unknown;
  readonly httpStatus: number | undefined;

  constructor(error: ProtocolError, httpStatus?: number) {
    super(error.problem || error.fix || error.rule || error.code);
    this.name = "YuntaRpcError";
    this.code = error.code;
    this.rule = error.rule || undefined;
    this.problem = error.problem;
    this.fix = error.fix || undefined;
    this.faultId = error.fault_id || undefined;
    this.retryAfterMs = error.retry_after_ms ?? undefined;
    this.data = error.data;
    this.httpStatus = httpStatus;
  }
}

export function isProtocolErrorShape(obj: unknown): obj is ProtocolError {
  if (!isRecord(obj)) return false;
  if (!isProtocolErrorCode(obj.code) || typeof obj.problem !== "string") {
    return false;
  }
  if (obj.rule !== undefined && obj.rule !== null && typeof obj.rule !== "string") {
    return false;
  }
  if (obj.fix !== undefined && obj.fix !== null && typeof obj.fix !== "string") {
    return false;
  }
  if (obj.fault_id !== undefined && obj.fault_id !== null && typeof obj.fault_id !== "string") {
    return false;
  }
  if (
    obj.retry_after_ms !== undefined &&
    obj.retry_after_ms !== null &&
    (typeof obj.retry_after_ms !== "number" ||
      !Number.isSafeInteger(obj.retry_after_ms) ||
      obj.retry_after_ms < 0)
  ) {
    return false;
  }
  return true;
}

function rpcFallbackCode(code: number): ProtocolErrorCode {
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

/** A null result is a complete response. A missing result needs an error. */
export function readRpcReply(
  frame: unknown,
  id: number,
  status?: number,
): { result: unknown } | { error: YuntaRpcError } {
  const failure = (error: ProtocolError) => ({ error: new YuntaRpcError(error, status) });
  const invalid = () =>
    failure({
      code: "internal",
      rule: "invalid_rpc_response",
      problem: "Daemon returned an invalid JSON-RPC payload.",
      fix: "Check whether the operation took effect before retrying.",
    });
  if (
    !isRecord(frame) ||
    frame.jsonrpc !== "2.0" ||
    frame.id !== id ||
    "method" in frame ||
    "params" in frame
  ) {
    return invalid();
  }
  if ("result" in frame) {
    return "error" in frame ? invalid() : { result: frame.result };
  }
  const error = frame.error;
  if (
    !isRecord(error) ||
    typeof error.code !== "number" ||
    !Number.isSafeInteger(error.code) ||
    typeof error.message !== "string"
  ) {
    return invalid();
  }
  const { code, data } = error;
  if (isProtocolErrorShape(data)) return failure(data);
  if (
    code === -32006 &&
    isRecord(data) &&
    data.code === "incompatible" &&
    data.rule === "protocol_version" &&
    typeof data.fix === "string" &&
    !("problem" in data)
  ) {
    return failure({
      code: "incompatible",
      rule: "protocol_version",
      problem: "The web app and daemon use different protocol versions.",
      fix: "Use matching versions of the web app and daemon, then reload this page.",
    });
  }
  return failure({ code: rpcFallbackCode(code), problem: "Daemon request failed." });
}

function httpError(body: unknown, status: number, fallback: ProtocolError): YuntaRpcError {
  if (isProtocolErrorShape(body)) return new YuntaRpcError(body, status);
  if (isRecord(body) && isRecord(body.error) && isProtocolErrorShape(body.error.data)) {
    return new YuntaRpcError(body.error.data, status);
  }
  return new YuntaRpcError(fallback, status);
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
      // A failed fetch can mean the daemon accepted the start and the reply never arrived.
      if (method === "run.start") {
        throw new YuntaRpcError({
          code: "unavailable",
          rule: "daemon_disconnected",
          problem: "The daemon did not confirm whether the run started.",
          fix: "Check runs before retrying.",
        });
      }
      throw new YuntaRpcError({
        code: "unavailable",
        rule: "network_unreachable",
        problem: "Cannot reach the Yunta daemon.",
        fix: "Check that the daemon is running and retry.",
      });
    }

    const body = await readJsonBody(response);

    if (!response.ok) {
      this.throwHttpError(response, body.ok ? body.value : null);
    }

    if (!body.ok) {
      throw new YuntaRpcError(
        {
          code: "unavailable",
          rule: "http_body",
          problem: "Daemon response could not be read.",
          fix: "Check whether the operation took effect before retrying.",
        },
        response.status,
      );
    }

    const rpc = readRpcReply(body.value, id, response.status);
    if ("error" in rpc) {
      if (isUnauthenticatedError(rpc.error)) this.emitAuthError(rpc.error);
      throw rpc.error;
    }
    return rpc.result as MethodResult<M>;
  }

  async getOpenedPlaces(decisionId: string, options?: { signal?: AbortSignal }): Promise<string[]> {
    if (!decisionId) {
      return [];
    }
    let response: Response;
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
      response = await this.fetchImpl(url, fetchInit);
    } catch (err) {
      if (err instanceof DOMException && err.name === "AbortError") {
        throw err;
      }
      throw new YuntaRpcError({
        code: "unavailable",
        rule: "network_unreachable",
        problem: "Cannot reach the Yunta daemon.",
        fix: "Check that the daemon is running and retry.",
      });
    }

    const body = await readJsonBody(response);
    if (!response.ok) {
      this.throwHttpError(response, body.ok ? body.value : null);
    }
    if (!body.ok) {
      throw new YuntaRpcError(
        {
          code: "unavailable",
          rule: "http_body",
          problem: "Daemon response could not be read.",
          fix: "Retry or refresh the page.",
        },
        response.status,
      );
    }
    const parsed = body.value;
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      !Array.isArray((parsed as { places?: unknown }).places)
    ) {
      throw new YuntaRpcError(
        {
          code: "internal",
          rule: "invalid_response",
          problem: "Daemon returned an invalid opened-places payload.",
          fix: "Retry or refresh the page.",
        },
        response.status,
      );
    }
    const places = (parsed as { places: unknown[] }).places;
    return places.filter((p): p is string => typeof p === "string");
  }

  private throwHttpError(response: Response, body: unknown): never {
    const { status } = response;
    const error = httpError(body, status, fallbackHttpError(status));
    if (isUnauthenticatedError(error)) this.emitAuthError(error);
    throw error;
  }
}

function fallbackHttpError(status: number): ProtocolError {
  switch (status) {
    case 401:
      return {
        code: "unauthenticated",
        rule: "http_status",
        problem: "Your web session is missing or expired.",
        fix: "Run `yunta open` or open a fresh GateLink.",
      };
    case 403:
      return {
        code: "forbidden",
        rule: "http_status",
        problem: "Request refused by origin or permission policy.",
        fix: "Open the web UI from the daemon link or check your permissions.",
      };
    case 408:
    case 504:
      return {
        code: "unavailable",
        rule: "request_timeout",
        problem: "The request timed out before the daemon responded.",
        fix: "Check whether the operation took effect before retrying.",
      };
    default:
      return {
        code: "unavailable",
        rule: "http_status",
        problem: `Daemon returned HTTP ${status}.`,
        fix: "Retry the request or check the daemon status.",
      };
  }
}

type JsonBody = { readonly ok: true; readonly value: unknown } | { readonly ok: false };

async function readJsonBody(response: Response): Promise<JsonBody> {
  try {
    if (typeof response.text === "function") {
      const text = await response.text();
      if (text.trim().length === 0) {
        return { ok: false };
      }
      return { ok: true, value: JSON.parse(text) as unknown };
    }
    return { ok: true, value: await response.json() };
  } catch {
    return { ok: false };
  }
}

export const yuntaClient = new YuntaWebClient();
