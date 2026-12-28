import { describe, expect, it } from "vitest";
import { meterOf } from "../../components/usageCases";
import type { DecisionSummaryView, LimitReachedView, RunView } from "../../protocol/generated";
import { caseTitle, inboxFor } from "./inbox";

const gate = (id: string, expires_at?: number): DecisionSummaryView => ({
  id,
  node: "check",
  kind: "failure",
  open: true,
  note_count: 0,
  ...(expires_at ? { expires_at } : {}),
});
const run = (id: string, fields: Partial<RunView> = {}): RunView => ({
  id,
  revision: 1,
  workflow: "checks",
  base_sha: "a",
  head_commit: "a",
  status: "waiting",
  decisions: [],
  route: { nodes: [] },
  sessions: [],
  tasks: [],
  findings: [],
  trees: [],
  delivery: [],
  usage: { models: [], steps: [] },
  ...fields,
});

describe("Inbox", () => {
  it("distinguishes an eligible approver from someone who can only read the same project", () => {
    const restricted = { ...gate("1"), can_resolve: false };
    const allowed = { ...gate("2"), can_resolve: true };
    const list = inboxFor([run("a", { decisions: [restricted, allowed] })], "approver");
    expect(list.actionable.map((item) => item.decision?.id)).toEqual(["2"]);
    expect(list.observing.map((item) => item.decision?.id)).toEqual(["1"]);
  });
  it("keeps independent prompts, sorts real deadlines first and reconciles snapshots", () => {
    const a = run("a", { decisions: [gate("1", 200), gate("2"), gate("3")] });
    const b = run("b", { decisions: [gate("4", 100)] });
    const result = inboxFor([a, b, a], "approver");
    expect(result.actionable.map((item) => item.decision?.id)).toEqual(["4", "1", "2", "3"]);
    expect(
      inboxFor([a, { ...a, revision: 2, decisions: [] }, a], "approver").actionable,
    ).toHaveLength(0);
  });
  it("separates inspection, unplanned stops, deliberate stops, retries and receipts", () => {
    const runs = [
      run("a", { decisions: [gate("1")] }),
      run("b", { status: "stopped", stop_reason: { kind: "engine_fault", fault_id: "f1" } }),
      run("c", { status: "stopped", stop_reason: { kind: "person" } }),
      run("d", { status: "running" }),
      run("e", { status: "finished", receipt: "abc" }),
    ];
    expect(inboxFor(runs, "viewer").actionable).toHaveLength(0);
    expect(inboxFor(runs, "viewer").observing.map((i) => i.run.id)).toEqual(["a", "b"]);
    expect(inboxFor(runs, "runner").actionable.map((i) => i.run.id)).toEqual(["b"]);
    const inbox = inboxFor(runs, "admin");
    expect(inbox.actionable).toHaveLength(2);
    expect(inbox.paused.map((i) => i.id)).toEqual(["c"]);
    expect(inbox.running.map((i) => i.id)).toEqual(["d"]);
    expect(inbox.receipts.map((i) => i.id)).toEqual(["e"]);
  });
  it("reports the recorded process exit and keeps an absent diagnosis unknown", () => {
    const failed = run("f", {
      failures: [{ kind: "command", visit: 2, node: "check", at: 4, exit_code: 7 }],
    });
    const title = (view: RunView, node: string) =>
      caseTitle({ run: view, decision: { ...gate("1"), node }, key: node });
    expect(title(failed, "check")).toBe("check · Command failed · Attempt 2 · Exit 7");
    expect(title(failed, "other")).toContain("Details unavailable");
    expect(title(run("older"), "check")).toContain("Details unavailable");
  });
  it("says the checks failed of a step that never started", () => {
    const decision = { ...gate("1"), node: "ship", about_the_checks: true };
    const view = run("g", { decisions: [decision] });
    expect(caseTitle({ run: view, decision, key: "g" })).toBe("Checks failed before ship");
  });
  it("says who reached the limit a run asks about, or stopped at", () => {
    const ofSort: LimitReachedView = {
      title: "sort reached its limit",
      says: "$0.52, over its limit of $0.50 for one session",
      meter: meterOf("passed"),
      room: { kind: "grant", cap: "session_cost", node: "sort", given: false },
    };
    const ofProject: LimitReachedView = {
      title: "The project reached its daily limit",
      says: "$50.20, over the project's limit of $50 a day",
      room: { kind: "next_period", starts_at: 5 },
    };
    const asks = { ...gate("1"), kind: "cap" as const, limit_reached: ofSort };
    const other = { ...gate("2"), kind: "gate" as const };
    const view = run("h", { request: "Sort the list", limit_reached: ofProject });
    const title = (decision: DecisionSummaryView) => caseTitle({ run: view, decision, key: "h" });
    expect(title(asks)).toBe("sort reached its limit");
    expect(title(other)).toBe("Sort the list");
    expect(caseTitle({ run: view, key: "h" })).toBe("The project reached its daily limit");
  });
});
