import { expect, it } from "vitest";
import type { DecisionSummaryView, RunView } from "../../protocol/generated";
import {
  focusStep,
  groupedRuns,
  namedDecision,
  runGroup,
  runGroupSays,
  runStands,
  stepStands,
  taskStands,
  visitStands,
} from "./runView";

const decision = (id: string, fields: Partial<DecisionSummaryView> = {}): DecisionSummaryView => ({
  id,
  node: "ship",
  kind: "gate",
  open: true,
  note_count: 0,
  ...fields,
});
const run = (fields: Partial<RunView>) =>
  ({ status: "waiting", decisions: [], route: { nodes: [] }, ...fields }) as unknown as RunView;
const someoneElses = { can_resolve: false };

it("names the first to expire of the decisions its reader may answer, then the others", () => {
  const decisions = [
    decision("late", { expires_at: 9 }),
    decision("others", { ...someoneElses, expires_at: 1 }),
    decision("soon", { expires_at: 2 }),
    decision("answered", { open: false, expires_at: 0 }),
  ];
  expect(namedDecision(run({ decisions }))?.id).toBe("soon");
  expect(namedDecision(run({ decisions: decisions.slice(1, 2) }))?.id).toBe("others");
  expect(namedDecision(run({}))).toBeUndefined();
});

it("keeps a pull request wait out of the reader's and approvers' work", () => {
  const watch = decision("watch", { kind: "pull_request", expires_at: 1 });
  const watching = run({ decisions: [watch] });
  expect(runGroup(watching)).toBe("running");
  expect(runStands(watching)).toEqual({ mark: "running", word: "watching the pull request" });
  expect(stepStands(watching, "ship", { kind: "waiting", on: "pull_request" })).toEqual(
    runStands(watching),
  );
  const both = run({ decisions: [watch, decision("approve", someoneElses)] });
  expect(namedDecision(both)?.id).toBe("approve");
  expect(runGroup(both)).toBe("waiting_for_approver");
});

it.each<[string, Partial<RunView>, string, string]>([
  ["asks its reader", { decisions: [decision("a")] }, "Needs you", "needs you"],
  [
    "asks them that a step failed",
    { decisions: [decision("a", { kind: "failure" })] },
    "Needs you",
    "failed",
  ],
  [
    "works and asks them too",
    { status: "running", decisions: [decision("a")] },
    "Needs you",
    "needs you",
  ],
  [
    "asks somebody else",
    { decisions: [decision("a", someoneElses)] },
    "Waiting for an approver",
    "waiting for an approver",
  ],
  [
    "works while somebody else is asked",
    { status: "running", decisions: [decision("a", someoneElses)] },
    "Running",
    "running",
  ],
  ["stopped", { status: "stopped" }, "Stopped", "stopped"],
  ["delivered", { status: "finished", outcome: "delivered" }, "Finished and closed", "delivered"],
  ["closed", { status: "closed" }, "Finished and closed", "closed"],
])("lists a run that %s in its group, with its word", (_, fields, group, word) => {
  expect(runGroupSays(runGroup(run(fields)))).toBe(group);
  expect(runStands(run(fields)).word).toBe(word);
});

it("leaves out the groups without a run, and has what needs its reader first", () => {
  const runs = [run({ status: "stopped" }), run({ decisions: [decision("a")] })];
  expect(groupedRuns(runs).map(({ group }) => group)).toEqual(["needs_you", "stopped"]);
});

it("says who must answer a step that waits, also for a step inside a workflow it calls", () => {
  const waits = { kind: "waiting", on: "gate" } as const;
  const others = run({ decisions: [decision("a", { ...someoneElses, node: "deliver/ship" })] });
  expect(stepStands(others, "deliver", waits).word).toBe("waiting for an approver");
  const both = run({ decisions: [...others.decisions, decision("b", { node: "deliver/plan" })] });
  expect(stepStands(both, "deliver", waits).word).toBe("needs you");
  expect(stepStands(both, "deliver/ship", waits).word).toBe("waiting for an approver");
});

it("says who must answer a step that waits for a decision of another one", () => {
  const waits = { kind: "waiting", on: "reopen" } as const;
  const fields = { node: "plan", kind: "reopen" } as const;
  const others = run({ decisions: [decision("a", { ...fields, ...someoneElses })] });
  expect(stepStands(others, "build", waits).word).toBe("waiting for an approver");
  expect(stepStands(run({ decisions: [decision("a", fields)] }), "build", waits).word).toBe(
    "needs you",
  );
});

it("says who must answer each task, while the agents of several wait", () => {
  const reopens = decision("a", { node: "plan", kind: "reopen", ...someoneElses });
  const asks = decision("b", { node: "build", kind: "questions" });
  const word = (on: "reopen" | "questions") =>
    taskStands(run({ decisions: [reopens, asks] }), { kind: "waiting", on }).word;
  expect([word("reopen"), word("questions")]).toEqual(["waiting for an approver", "needs you"]);
  expect(taskStands(run({}), { kind: "waiting", on: "questions" }).word).toBe("needs you");
});

it("says who must answer the visit of a row, while its step waits for more than that", () => {
  const reopens = decision("a", { node: "plan", kind: "reopen", ...someoneElses });
  const asks = decision("b", { node: "build", kind: "questions" });
  const waits = run({ decisions: [reopens, asks] });
  const word = (on: "reopen" | "questions") =>
    visitStands(waits, { node: "build", state: { kind: "waiting", on } }).word;
  expect([word("reopen"), word("questions")]).toEqual(["waiting for an approver", "needs you"]);
  expect(stepStands(waits, "build", { kind: "waiting", on: "questions" }).word).toBe("needs you");
  expect(visitStands(waits, { node: "build", state: { kind: "failed" } }).word).toBe("failed");
});

it("gives the work on a step of a plan the word of the plan in its row", () => {
  const state = { kind: "running" } as const;
  const says = (task?: string) => visitStands(run({}), { node: "build", task, state }).word;
  expect(says("code")).toBe(taskStands(run({}), state).word);
  expect(says()).toBe("running");
});

it("names nobody when nothing says which of two decisions it waits for", () => {
  const reopens = (id: string, node: string, more: object = {}) =>
    decision(id, { node, kind: "reopen", ...more });
  const waits = { kind: "waiting", on: "reopen" } as const;
  const mixed = run({ decisions: [reopens("a", "plan"), reopens("b", "scope", someoneElses)] });
  expect(taskStands(mixed, waits).word).toBe("waiting for an answer");
  const word = (node: string) => visitStands(mixed, { node, state: waits }).word;
  expect(word("build")).toBe("waiting for an answer");
  expect(word("scope")).toBe("waiting for an approver");
  const same = run({ decisions: [reopens("a", "plan"), reopens("b", "scope")] });
  expect(taskStands(same, waits).word).toBe("needs you");
});

it("names the step a run asks about, works on or stopped at", () => {
  const node = (path: string, standing: "done" | "running" | "failed", visits = 1) =>
    ({ path, visits, standing: { kind: standing } }) as RunView["route"]["nodes"][number];
  const route = { nodes: [node("sort", "done"), node("build", "running"), node("test", "done")] };
  expect(focusStep(run({ route }), decision("a"))).toBe("ship");
  expect(focusStep(run({ route, status: "running" }))).toBe("build");
  const failures = [{ node: "sort", visit: 1, at: 1, kind: "command" as const }];
  expect(focusStep(run({ route, status: "stopped", failures }))).toBe("sort");
  expect(focusStep(run({ route, status: "finished" }))).toBe("test");
});
