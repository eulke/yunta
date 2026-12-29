import { isProtocolErrorCode } from "../protocol/client";
import type { ProtocolErrorCode } from "../protocol/generated";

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

function nonEmptyTrimmed(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

/** Only the named diagnostic fields can reach the clipboard. */
export function presentError(error: unknown): PresentedError {
  if (typeof error !== "object" || error === null) {
    return {
      problem: nonEmptyTrimmed(error) ?? DEFAULT_PROBLEM_BY_CODE.internal,
      technical: { code: "internal" },
    };
  }

  const code = "code" in error && isProtocolErrorCode(error.code) ? error.code : "internal";
  const headline =
    "problem" in error ? error.problem : "message" in error ? error.message : undefined;
  const fix = "fix" in error ? nonEmptyTrimmed(error.fix) : undefined;
  const rule = "rule" in error ? nonEmptyTrimmed(error.rule) : undefined;
  const faultId = nonEmptyTrimmed(
    "faultId" in error ? error.faultId : "fault_id" in error ? error.fault_id : undefined,
  );
  const delay =
    "retryAfterMs" in error
      ? error.retryAfterMs
      : "retry_after_ms" in error
        ? error.retry_after_ms
        : undefined;
  return {
    problem: nonEmptyTrimmed(headline) ?? DEFAULT_PROBLEM_BY_CODE[code],
    ...(fix ? { fix } : {}),
    technical: {
      code,
      ...(rule ? { rule } : {}),
      ...(faultId ? { faultId } : {}),
      ...(typeof delay === "number" && Number.isSafeInteger(delay) && delay >= 0
        ? { retryAfterMs: delay }
        : {}),
    },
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
