// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError } from "../../protocol/client";
import type { Event, RunView } from "../../protocol/generated";
import { RunReceipt } from "./RunReceipt";
import { eventTitle, focusStep, reviewLabel, statusOf, stepState } from "./runView";

const mocks = vi.hoisted(() => ({ receipt: vi.fn(), verify: vi.fn() }));
vi.mock("../../protocol/queries", () => ({
  useRunReceipt: mocks.receipt,
  useRunVerify: mocks.verify,
}));
afterEach(() => {
  cleanup();
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});
const run = {
  id: "r",
  status: "waiting",
  route: {
    nodes: [
      { path: "review", status: "running", visits: 1, in_walk: true },
      { path: "other", visits: 0, in_walk: false },
    ],
  },
  decisions: [{ open: true, node: "review", kind: "gate", id: "d", can_resolve: false }],
} as RunView;
describe("Run status and evidence", () => {
  it("keeps a waiting gate distinct from work assigned to this person", () => {
    const gate = run.decisions[0];
    if (!gate) throw new Error("Expected the review gate");
    expect(focusStep(run, gate)).toBe("review");
    expect(statusOf(run, gate, true)).toBe("Awaiting an approver");
    expect(reviewLabel(gate, true)).toBe("View decision");
    expect(stepState(run, "review")).toBe("Awaiting review");
    expect(stepState(run, "other")).toBe("Optional");
    expect(stepState({ ...run, decisions: [{ ...gate, kind: "failure" }] }, "review")).toBe(
      "Failed · review",
    );
  });
  // An event says what a CLI said, as it said it: that it moved, or only the name it runs.
  it("says that a CLI moved to another model only when the CLI claims it", () => {
    const run = { decisions: [], sessions: [{ id: "s", cli: "claude", provider: "claude" }] };
    const says = (body: object) =>
      eventTitle(
        { body: { kind: "session_model_resolved", session: "s", ...body } } as Event,
        run as unknown as RunView,
      );
    const opus = { model: "claude-opus-4-8", model_name: "Opus 4.8" };
    expect(says({ ...opus, instead_of: "claude-opus-5-6", because: "flagged" })).toBe(
      "Claude Code moved to Opus 4.8 · flagged request",
    );
    expect(says({ ...opus, instead_of: "claude-opus-5-6" })).toBe(
      "Claude Code moved to Opus 4.8 · no reason given",
    );
    expect(says({ model: "corp-large", model_name: "Corp Large" })).toBe(
      "Claude Code says it runs Corp Large",
    );
  });
  it("says who answered in each conversation of a receipt, each figure once, and why", () => {
    const opus = {
      node: "draft",
      provider: "claude",
      model: "claude-opus-9-9",
      model_name: "Opus 9.9",
    };
    const stand_in = {
      model_name: "Haiku 5.5",
      from: "Opus 9.9",
      because: "unavailable",
    };
    const next = {
      ...opus,
      id: "e",
      provider: "codex",
      model: "gpt-6.2-sol",
      model_name: "GPT 6.2 Sol",
      goes_on_from: "d",
      took_over: { from: "Opus 9.9", because: "out_of_quota" },
    };
    const sessions = [
      { ...opus, id: "a" },
      { ...opus, id: "b" },
      { ...opus, id: "c", stand_in },
      { ...opus, id: "d" },
      next,
    ];
    mocks.receipt.mockReturnValue({
      isSuccess: true,
      data: { through: 10, log_digest: "abcdef", created_at: 100, sessions },
    });
    mocks.verify.mockReturnValue({ data: { ok: true, reasons: [] } });
    render(<RunReceipt run={run} />);
    const models = within(screen.getByRole("list")).getAllByRole("listitem");
    expect(models.map((model) => model.textContent)).toEqual([
      "Opus 9.9",
      "Opus 9.9 then Haiku 5.5 not available",
      "Opus 9.9 then GPT 6.2 Sol out of quota",
    ]);
  });
  it("distinguishes missing, unreadable, failed, pending and verified receipts", async () => {
    mocks.receipt.mockReturnValue({
      isError: true,
      error: new YuntaRpcError({ code: "not_found", fix: "No receipt" }),
    });
    mocks.verify.mockReturnValue({});
    const view = render(<RunReceipt run={run} />);
    expect(screen.getByText("No receipt yet")).toBeTruthy();
    mocks.receipt.mockReturnValue({ isError: true, error: new Error("offline") });
    view.rerender(<RunReceipt run={run} />);
    expect(screen.getByText("Could not read this receipt")).toBeTruthy();
    mocks.receipt.mockReturnValue({
      isSuccess: true,
      data: { through: 10, log_digest: "abcdef", created_at: 100 },
    });
    mocks.verify.mockReturnValue({ isFetching: true, data: { ok: true, reasons: [] } });
    view.rerender(<RunReceipt run={run} />);
    expect(screen.getByText("Verifying receipt…")).toBeTruthy();
    expect(screen.queryByText("Verified receipt")).toBeNull();
    mocks.verify.mockReturnValue({ data: { ok: false, reasons: ["Log mismatch"] } });
    view.rerender(<RunReceipt run={run} />);
    expect(screen.getByText("Verification failed")).toBeTruthy();
    expect(screen.getByText("Log mismatch")).toBeTruthy();
    mocks.verify.mockReturnValue({ isError: true, error: new Error("unavailable") });
    view.rerender(<RunReceipt run={run} />);
    expect(screen.getByText("Verification unavailable")).toBeTruthy();
    mocks.verify.mockReturnValue({ data: { ok: true, reasons: [] } });
    view.rerender(<RunReceipt run={run} />);
    expect(screen.getByText("Verified receipt")).toBeTruthy();
    vi.stubGlobal("navigator", {
      clipboard: { writeText: vi.fn().mockRejectedValue(new Error("Denied")) },
    });
    fireEvent.click(screen.getByRole("button", { name: "Copy digest" }));
    expect((await screen.findByLabelText<HTMLTextAreaElement>("Copy manually")).value).toBe(
      "abcdef",
    );
  });
});
