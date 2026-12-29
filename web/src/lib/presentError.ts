import { isProtocolErrorShape, YuntaRpcError } from "../protocol/client";
import { PROTOCOL_ERROR_CODES, type ProtocolErrorCode } from "../protocol/generated";

/**
 * Allowlisted diagnostic metadata extracted from an error for copyable technical details.
 * Never carries `ProtocolError.data`.
 */
export interface TechnicalDetails {
  readonly code: ProtocolErrorCode;
  readonly rule?: string | undefined;
  readonly faultId?: string | undefined;
  readonly retryAfterMs?: number | undefined;
}

/**
 * Human-facing error presentation produced by `presentError`.
 */
export interface PresentedError {
  readonly problem: string;
  readonly fix?: string | undefined;
  readonly technical: TechnicalDetails;
}

const DEFAULT_PROBLEM_BY_CODE: Readonly<Record<ProtocolErrorCode, string>> = {
  invalid: "The request is invalid.",
  not_found: "The requested item was not found.",
  conflict: "The state changed before this action finished.",
  refused: "Yunta refused this action.",
  forbidden: "You do not have permission to do this.",
  unauthenticated: "Authentication is required.",
  incompatible: "This client is incompatible with the daemon.",
  unavailable: "The daemon is unavailable.",
  internal: "An internal daemon error occurred.",
};

function isProtocolErrorCode(value: unknown): value is ProtocolErrorCode {
  return typeof value === "string" && (PROTOCOL_ERROR_CODES as readonly string[]).includes(value);
}

function nonEmptyTrimmed(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function validRetryAfterMs(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function buildTechnical(
  code: ProtocolErrorCode,
  rule?: string,
  faultId?: string,
  retryAfterMs?: number,
): TechnicalDetails {
  return {
    code,
    ...(rule !== undefined ? { rule } : {}),
    ...(faultId !== undefined ? { faultId } : {}),
    ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
  };
}

/**
 * Extracts a clean human headline, optional recovery guidance, and strictly allowlisted
 * technical metadata from `error`. Unknown `rule` values fall back by `ProtocolErrorCode`,
 * and `error.data` never enters `TechnicalDetails`.
 */
export function presentError(error: unknown): PresentedError {
  if (error instanceof YuntaRpcError) {
    const code = isProtocolErrorCode(error.code) ? error.code : "internal";
    const problem = nonEmptyTrimmed(error.problem) ?? DEFAULT_PROBLEM_BY_CODE[code];
    const fix = nonEmptyTrimmed(error.fix);
    const rule = nonEmptyTrimmed(error.rule);
    const faultId = nonEmptyTrimmed(error.faultId);
    const retryAfterMs = validRetryAfterMs(error.retryAfterMs);
    return {
      problem,
      ...(fix !== undefined ? { fix } : {}),
      technical: buildTechnical(code, rule, faultId, retryAfterMs),
    };
  }

  if (isProtocolErrorShape(error)) {
    const raw = error as Record<string, unknown>;
    const code = isProtocolErrorCode(raw.code) ? raw.code : "internal";
    const problem = nonEmptyTrimmed(raw.problem) ?? DEFAULT_PROBLEM_BY_CODE[code];
    const fix = nonEmptyTrimmed(raw.fix);
    const rule = nonEmptyTrimmed(raw.rule);
    const faultId = nonEmptyTrimmed(raw.faultId) ?? nonEmptyTrimmed(raw.fault_id);
    const retryAfterMs =
      validRetryAfterMs(raw.retryAfterMs) ?? validRetryAfterMs(raw.retry_after_ms);
    return {
      problem,
      ...(fix !== undefined ? { fix } : {}),
      technical: buildTechnical(code, rule, faultId, retryAfterMs),
    };
  }

  if (error instanceof Error) {
    const problem = nonEmptyTrimmed(error.message) ?? DEFAULT_PROBLEM_BY_CODE.internal;
    return {
      problem,
      technical: buildTechnical("internal"),
    };
  }

  if (typeof error === "string") {
    const problem = nonEmptyTrimmed(error) ?? DEFAULT_PROBLEM_BY_CODE.internal;
    return {
      problem,
      technical: buildTechnical("internal"),
    };
  }

  if (typeof error === "object" && error !== null) {
    const obj = error as Record<string, unknown>;
    const code = isProtocolErrorCode(obj.code) ? obj.code : "internal";
    const problem =
      nonEmptyTrimmed(obj.problem) ?? nonEmptyTrimmed(obj.message) ?? DEFAULT_PROBLEM_BY_CODE[code];
    const fix = nonEmptyTrimmed(obj.fix);
    const rule = nonEmptyTrimmed(obj.rule);
    const faultId = nonEmptyTrimmed(obj.faultId) ?? nonEmptyTrimmed(obj.fault_id);
    const retryAfterMs =
      validRetryAfterMs(obj.retryAfterMs) ?? validRetryAfterMs(obj.retry_after_ms);
    return {
      problem,
      ...(fix !== undefined ? { fix } : {}),
      technical: buildTechnical(code, rule, faultId, retryAfterMs),
    };
  }

  return {
    problem: DEFAULT_PROBLEM_BY_CODE.internal,
    technical: buildTechnical("internal"),
  };
}

/**
 * Formats allowlisted technical metadata as stable plain-text lines for clipboard copy.
 */
export function formatTechnicalDetails(technical: TechnicalDetails): string {
  const lines = [`code: ${technical.code}`];
  if (technical.rule !== undefined) {
    lines.push(`rule: ${technical.rule}`);
  }
  if (technical.faultId !== undefined) {
    lines.push(`fault_id: ${technical.faultId}`);
  }
  if (technical.retryAfterMs !== undefined) {
    lines.push(`retry_after_ms: ${technical.retryAfterMs}`);
  }
  return lines.join("\n");
}

/**
 * Formats `problem` and optional `fix` on one line without technical prefixes.
 */
export function inlineText(presented: PresentedError): string {
  return presented.fix !== undefined ? `${presented.problem} ${presented.fix}` : presented.problem;
}

/**
 * Formats allowlisted technical metadata from a `PresentedError` for clipboard copy.
 */
export function copyText(presented: PresentedError): string {
  return formatTechnicalDetails(presented.technical);
}

/**
 * Presents `error` on a single plain-English line without technical prefixes.
 */
export function presentInline(error: unknown): string {
  return inlineText(presentError(error));
}
