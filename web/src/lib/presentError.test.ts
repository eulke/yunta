import { describe, expect, it } from "vitest";
import { YuntaRpcError } from "../protocol/client";
import type { ProtocolError } from "../protocol/generated";
import {
  copyText,
  formatTechnicalDetails,
  inlineText,
  presentError,
  presentInline,
} from "./presentError";

describe("presentError", () => {
  it("formats protocol errors cleanly and excludes raw data", () => {
    const err = new YuntaRpcError({
      code: "conflict",
      rule: "workflow_save",
      problem: "The workflow changed since you loaded it.",
      fix: "Reload the latest revision before saving.",
      fault_id: "flt_deadbeef",
      retry_after_ms: 2_500,
      data: {
        secret_workspace: "private-finance",
        hidden_project: "top-secret-repo",
      },
    });

    const presented = presentError(err);
    expect(presented).toEqual({
      problem: "The workflow changed since you loaded it.",
      fix: "Reload the latest revision before saving.",
      technical: {
        code: "conflict",
        rule: "workflow_save",
        faultId: "flt_deadbeef",
        retryAfterMs: 2_500,
      },
    });

    const copied = copyText(presented);
    expect(copied).toBe(
      "code: conflict\nrule: workflow_save\nfault_id: flt_deadbeef\nretry_after_ms: 2500",
    );
    expect(copied).not.toContain("private-finance");
    expect(copied).not.toContain("top-secret-repo");
    expect(inlineText(presented)).toBe(
      "The workflow changed since you loaded it. Reload the latest revision before saving.",
    );
  });

  it("trims problem and drops empty fix on wire protocol objects", () => {
    const wire: ProtocolError = {
      code: "unavailable",
      rule: "unrecognized_future_rule",
      problem: "  Upstream provider rejected the request.  ",
      fix: "   ",
      data: { workspaces: ["hidden-ws"] },
    };

    const presented = presentError(wire);
    expect(presented).toEqual({
      problem: "Upstream provider rejected the request.",
      technical: {
        code: "unavailable",
        rule: "unrecognized_future_rule",
      },
    });
    expect(presented.fix).toBeUndefined();
    expect(formatTechnicalDetails(presented.technical)).toBe(
      "code: unavailable\nrule: unrecognized_future_rule",
    );
    expect(inlineText(presented)).toBe("Upstream provider rejected the request.");
    expect(presentInline(wire)).toBe("Upstream provider rejected the request.");
  });

  it("falls back cleanly by ErrorCode when problem is blank", () => {
    const cases = [
      ["invalid", "The request is invalid."],
      ["not_found", "The requested item was not found."],
      ["conflict", "The state changed before this action finished."],
      ["refused", "Yunta refused this action."],
      ["forbidden", "You do not have permission to do this."],
      ["unauthenticated", "Authentication is required."],
      ["incompatible", "This client is incompatible with the daemon."],
      ["unavailable", "The daemon is unavailable."],
      ["internal", "An internal daemon error occurred."],
    ] as const;

    for (const [code, expected] of cases) {
      const presented = presentError({
        code,
        rule: "unrecognized_future_rule",
        problem: "   ",
      });
      expect(presented.problem).toBe(expected);
      expect(presented.problem).not.toContain("[unrecognized_future_rule]");
      expect(presented.problem).not.toContain("fix:");
      expect(presented.fix).toBeUndefined();
      expect(presented.technical).toEqual({
        code,
        rule: "unrecognized_future_rule",
      });
      const error = new YuntaRpcError({ code, problem: "", rule: "unrecognized_future_rule" });
      expect(presentError(error).problem).toBe(expected);
    }
  });

  it("handles non-protocol Error instances and unknown values without prefixes", () => {
    const fromError = presentError(new Error("  Connection reset by peer.  "));
    expect(fromError).toEqual({
      problem: "Connection reset by peer.",
      technical: { code: "internal" },
    });
    expect(formatTechnicalDetails(fromError.technical)).toBe("code: internal");

    const fromEmptyError = presentError(new Error("   "));
    expect(fromEmptyError.problem).toBe("An internal daemon error occurred.");

    const fromUnknown = presentError(null);
    expect(fromUnknown).toEqual({
      problem: "An internal daemon error occurred.",
      technical: { code: "internal" },
    });
  });
});
