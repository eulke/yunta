import { expect, it } from "vitest";
import { MARK_WORDS, type Mark } from "../protocol/generated";
import {
  breakdownOf,
  doneOf,
  doneSays,
  exceptionsOf,
  failedOf,
  partSays,
  totalOf,
  totalSays,
} from "./breakdown";
import { marked, markedAs } from "./marks";
import { counted } from "./words";

const of = (...marks: Mark[]) => breakdownOf(marks.map((mark) => markedAs(mark)));
const said = (counts: ReturnType<typeof of>) => counts.map(partSays);
const TASKS = ["task", "tasks"] as const;

it("adds its parts up to the total, in the order of the marks", () => {
  const tasks = of("done", "failed", "running", "done");
  expect([totalOf(tasks), doneOf(tasks)]).toEqual([4, 2]);
  expect(said(tasks)).toEqual(["1 failed", "1 running", "2 done"]);
});

it("reads a total that fills up as a sentence", () => {
  const tasks = of("done", "failed_needs_you", "done");
  expect(doneSays(tasks, TASKS)).toBe("2 of 3 tasks done, 1 failed");
  expect(doneSays(tasks)).toBe("2 of 3 done, 1 failed");
  expect(doneSays(of("needs_you", "stopped", "needs_you", "done"))).toBe(
    "1 of 4 done, 2 need you, 1 stopped",
  );
  expect(doneSays(of("needs_you", "not_started"), TASKS)).toBe("0 of 2 tasks done, 1 needs you");
  expect(doneSays(of("running"), TASKS)).toBe("0 of 1 task done");
  expect(doneSays(of(...Array<Mark>(1200).fill("done")))).toBe("1,200 of 1,200 done");
});

it("writes only the exceptions beside a total that stays open", () => {
  expect(totalSays(of("done", "failed", "running", "done"), ["tool", "tools"])).toBe(
    "4 tools · 1 failed",
  );
  expect(totalSays(of("done"), ["tool", "tools"])).toBe("1 tool");
  const each = of(...(Object.keys(MARK_WORDS) as Mark[]));
  expect(said(exceptionsOf(each))).toEqual(["2 failed", "1 needs you", "1 stopped"]);
  expect(said(failedOf(each))).toEqual(["2 failed"]);
});

it("says of a part the word that all of it has", () => {
  const states = ["syncing", "merged", "repairing", "awaiting_reapproval", "awaiting_reapproval"];
  const queue = breakdownOf(
    states.map((state) => marked("MergeQueueItemState", state as "syncing")),
  );
  expect(said(queue)).toEqual(["2 waiting for an approver", "2 running", "1 merged"]);
  const tasks = breakdownOf([markedAs("needs_you"), markedAs("needs_you", "approver")]);
  expect(said(tasks)).toEqual(["2 waiting for an answer"]);
});

it("makes one part of what failed, which asks when any of it does", () => {
  expect(of("failed", "failed_needs_you", "failed").map(({ mark }) => mark)).toEqual([
    "failed_needs_you",
  ]);
  expect(of("failed", "failed").map(({ mark }) => mark)).toEqual(["failed"]);
});

it("has no parts when nothing is counted", () => {
  expect(of()).toEqual([]);
  expect([totalOf(of()), doneOf(of())]).toEqual([0, 0]);
});

it("reads right for one and for thousands", () => {
  expect(counted(0, "file", "files")).toBe("0 files");
  expect(counted(1, "file", "files")).toBe("1 file");
  expect(counted(1200, "file", "files")).toBe("1,200 files");
});
