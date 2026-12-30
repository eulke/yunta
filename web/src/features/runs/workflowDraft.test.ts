import { assert, expect, it } from "vitest";
import type { DecisionView, Event, EventBody, VerifyReport } from "../../protocol/generated";
import { matchesReview, workflowDraft } from "./workflowDraft";

type Run = Parameters<typeof workflowDraft>[0];
type Reader = Parameters<typeof workflowDraft>[1];

const id = "01MAZYQJ8N00000000000007Y9";
const digest = `sha256:${"1".repeat(64)}`;
const source = "# Exact draft\r\nversion: 1\r\nnodes: {}  \r\n";
const review = { id: "second", node: "review", kind: "gate", open: true, note_count: 0 } as const;
const open: EventBody = {
  kind: "decision_opened",
  node: "review",
  decision_kind: "gate",
  decision: review.id,
  menu: [],
};
const draft = (value: unknown, visit = 2): EventBody => ({
  kind: "node_finished",
  node: "draft",
  visit,
  outputs: { source: value },
});

function history(...bodies: EventBody[]) {
  const events: Event[] = bodies.map((body, i) => ({
    body,
    run: id,
    seq: i + 1,
    actor: { kind: "engine", id: "engine", via: "engine" },
    at: i,
  }));
  const run: Run = {
    id,
    workflow: "yunta/workflow-builder",
    status: "waiting",
    revision: events.length,
    decisions: [review],
  };
  const read: Reader = {
    async verify() {
      throw new Error("No receipt while waiting");
    },
    async events({ run_id, limit, cursor }) {
      expect(run_id).toBe(id);
      assert(limit && limit > 0 && Number.isSafeInteger(limit));
      const start = Number(cursor ?? 0);
      const end = start + limit;
      return {
        items: events.slice(start, end),
        next_cursor: end < events.length ? String(end) : null,
      };
    },
  };
  return { run, read };
}

const finished: Run = {
  id,
  workflow: "another",
  status: "finished",
  revision: 20,
  receipt: digest,
  decisions: [],
};
const receipt = {
  run: id,
  through: 19,
  created_at: 20,
  log_digest: digest,
  spent: [],
  workflow_outputs: { workflow: source },
};
const valid: VerifyReport = { run_id: id, ok: true, reasons: [], receipt_digest: digest, receipt };
function verify(report: VerifyReport): Reader {
  return {
    async events() {
      throw new Error("A finished run has its own output");
    },
    async verify(request) {
      expect(request).toEqual({ run_id: id });
      return report;
    },
  };
}

it("binds the second draft to its open decision across page boundaries on reload", async () => {
  const { run, read } = history(
    draft("old", 1),
    { ...open, decision: "first" },
    draft(source),
    ...Array<EventBody>(72).fill({ kind: "run_linked", external_ref: "unrelated" }),
    open,
  );
  expect(await workflowDraft(run, read)).toEqual({
    kind: "review",
    source,
    decision: { run_id: id, decision_id: "second", expected_revision: 76 },
  });
});

it("binds a menu to the exact run, decision and revision", async () => {
  const { run, read } = history(draft(source), open);
  const shown = await workflowDraft(run, read);
  const menu: DecisionView = { ...review, run: id, question: "Accept?", menu: [], revision: 2 };
  expect(matchesReview(shown, menu)).toBe(true);
  for (const patch of [{ revision: 1 }, { id: "old" }, { run: "other" }, { open: false }]) {
    expect(matchesReview(shown, { ...menu, ...patch })).toBe(false);
  }
});

it("drops a preview when either the log or the active review moves", async () => {
  const { run, read } = history(draft(source), open, { kind: "run_linked", external_ref: "other" });
  expect(await workflowDraft({ ...run, revision: 2 }, read)).toEqual({ kind: "stale" });
  expect(await workflowDraft({ ...run, decisions: [{ ...review, id: "first" }] }, read)).toEqual({
    kind: "stale",
  });
  expect(await workflowDraft({ ...run, revision: 5 }, read)).toEqual({ kind: "stale" });
});

it("rejects events from another run or a draft after the decision opened", async () => {
  const { run, read } = history(draft(source), open);
  const foreign: Reader = {
    ...read,
    async events(params) {
      const { items } = await read.events(params);
      return { items: items.map((event) => ({ ...event, run: "other" })) };
    },
  };
  expect(await workflowDraft(run, foreign)).toEqual({ kind: "stale" });
  const later = history(draft("old", 1), open, draft(source));
  expect(await workflowDraft(later.run, later.read)).toEqual({ kind: "stale" });
});

it("never reuses an earlier visit after a retry, failure, or empty submission", async () => {
  const changed: EventBody[] = [
    { kind: "node_started", node: "draft", visit: 2, base_commit: "base" },
    { kind: "node_failed", node: "draft", visit: 2, failure: { kind: "command" } },
    { kind: "node_routed", from: "review", to: "draft", round: 2, rule: "revise" },
    draft("  \n"),
    draft({ text: source }),
  ];
  for (const change of changed) {
    const { run, read } = history(draft("old", 1), change, open);
    expect(await workflowDraft(run, read)).not.toHaveProperty("source");
  }
});

it("leaves other workflows, questions, and stopped or closed runs to the run window", async () => {
  const { run, read } = history(draft(source), open);
  for (const patch of [
    { workflow: "another" },
    { status: "stopped" },
    { status: "closed" },
    { status: "running" },
    { decisions: [{ ...review, kind: "questions" }] },
    { decisions: [{ ...review, kind: "reopen" }], receipt: digest },
    { decisions: [{ ...review, open: false }] },
  ] satisfies Partial<Run>[]) {
    expect(await workflowDraft({ ...run, ...patch }, read)).toEqual({ kind: "none" });
  }
});

it("uses the verified text output of any finished workflow verbatim", async () => {
  expect(await workflowDraft(finished, verify(valid))).toEqual({
    kind: "verified",
    source,
    digest,
  });
});

it("requires the run's verified receipt and a nonempty text output", async () => {
  expect(
    await workflowDraft(
      { ...finished, receipt: "broken" },
      verify({ ...valid, receipt_digest: "broken" }),
    ),
  ).toMatchObject({ kind: "invalid" });
  for (const patch of [
    { ok: false },
    { reasons: ["mismatch"] },
    { run_id: "other" },
    { receipt: null },
    { receipt_digest: null },
    { receipt_digest: `sha256:${"2".repeat(64)}` },
    { receipt: { ...receipt, run: "other" } },
    { receipt: { ...receipt, through: finished.revision } },
    ...[null, undefined, {}, " \n"].map((workflow) => ({
      receipt: { ...receipt, workflow_outputs: { workflow } },
    })),
  ]) {
    expect(await workflowDraft(finished, verify({ ...valid, ...patch }))).toMatchObject({
      kind: "invalid",
    });
  }
});

it("requires the exact accepted decision and bytes before a combined save", async () => {
  const { run, read } = history(draft(source), open);
  const shown = await workflowDraft(run, read);
  assert(shown.kind === "review");
  const result = {
    ...finished,
    workflow: run.workflow,
    decisions: [{ ...review, open: false, resolved_option: "accept" }],
  };
  expect(await workflowDraft(result, verify(valid), shown)).toEqual({
    kind: "verified",
    source,
    digest,
  });
  expect(await workflowDraft(finished, verify(valid), shown)).toEqual({ kind: "stale" });
  const reopened = { ...result, decisions: result.decisions.map((d) => ({ ...d, id: "third" })) };
  expect(await workflowDraft(reopened, verify(valid), shown)).toEqual({ kind: "stale" });
  const changed = {
    ...valid,
    receipt: { ...receipt, workflow_outputs: { workflow: source.trimEnd() } },
  };
  expect(await workflowDraft(result, verify(changed), shown)).toEqual({ kind: "stale" });
});
